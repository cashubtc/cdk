//! Resume logic for send sagas after crash recovery.
//!
//! This module handles resuming incomplete send sagas that were interrupted
//! by a crash. It determines the actual state by querying the mint and
//! either completes the operation or compensates.

use cdk_common::wallet::{
    OperationData, ProofInfo, SendOperationData, SendSagaState, TransactionStatus, WalletSaga,
    WalletSagaState,
};
use tracing::instrument;

use crate::nuts::nut00::ProofsMethods;
use crate::nuts::State;
use crate::wallet::recovery::{RecoveryAction, RecoveryHelpers};
use crate::wallet::saga::{CompensatingAction, RevertProofReservation};
use crate::wallet::util::escape_log_value;
use crate::{Error, Wallet};

impl Wallet {
    /// Resume an incomplete send saga after crash recovery.
    #[instrument(skip(self, saga))]
    pub(crate) async fn resume_send_saga(
        &self,
        saga: &WalletSaga,
    ) -> Result<RecoveryAction, Error> {
        let state = match &saga.state {
            cdk_common::wallet::WalletSagaState::Send(s) => s,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid saga state type for send saga {}",
                    saga.id
                )))
            }
        };

        let data = match &saga.data {
            OperationData::Send(d) => d,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid operation data type for send saga {}",
                    saga.id
                )))
            }
        };

        match state {
            SendSagaState::ProofsReserved => {
                tracing::info!(
                    "Send saga {} in ProofsReserved state - compensating",
                    saga.id
                );
                if self
                    .claim_and_compensate_send(&saga.id, &[SendSagaState::ProofsReserved])
                    .await?
                {
                    Ok(RecoveryAction::Compensated)
                } else {
                    Ok(RecoveryAction::Skipped)
                }
            }
            SendSagaState::Confirming => {
                tracing::info!(
                    "Send saga {} in Confirming state - checking what the mint took",
                    saga.id
                );
                self.recover_confirming_send(&saga.id).await
            }
            SendSagaState::TokenCreated => {
                tracing::info!(
                    "Send saga {} in TokenCreated state - checking proof states",
                    saga.id
                );
                self.recover_or_complete_send(&saga.id, data).await
            }
            SendSagaState::RollingBack => {
                tracing::info!(
                    "Send saga {} in RollingBack state - checking proof states",
                    saga.id
                );
                self.recover_rolling_back_send(&saga.id, data).await
            }
        }
    }

    /// Proofs that make up the token of a send saga.
    ///
    /// Once the token is created the saga records its proofs. When the send had
    /// to swap first, the proofs the operation reserved also include the swap
    /// inputs, which the swap already spent, so the recorded token proofs are
    /// the authority. Only fall back to the reserved proofs when the saga has
    /// no token proofs recorded.
    async fn send_token_proofs(
        &self,
        saga_id: &uuid::Uuid,
        data: &SendOperationData,
    ) -> Result<Vec<ProofInfo>, Error> {
        if let Some(proofs) = &data.proofs {
            let token_proofs = self.localstore.get_proofs_by_ys(proofs.ys()?).await?;
            if !token_proofs.is_empty() {
                return Ok(token_proofs);
            }
        }

        Ok(self.localstore.get_reserved_proofs(saga_id).await?)
    }

    /// Recover a send saga whose confirm claimed it and never finished.
    ///
    /// A confirm holds `Confirming` across its nested swap, so the mint may
    /// have taken the operation's inputs. Releasing those would hand the sender
    /// a balance the mint has already spent, so the ones the mint reports spent
    /// are recorded as such and dropped from the reservation before the rest
    /// goes back; the swap's own saga is what restores the outputs they paid
    /// for.
    async fn recover_confirming_send(&self, saga_id: &uuid::Uuid) -> Result<RecoveryAction, Error> {
        let reserved = self.localstore.get_reserved_proofs(saga_id).await?;
        let spent_ys = match self.spent_proof_ys(&reserved).await {
            Ok(spent_ys) => spent_ys,
            Err(e) => {
                tracing::warn!(
                    "Send saga {} (Confirming) - can't check proof states ({}), skipping",
                    saga_id,
                    escape_log_value(&e)
                );
                return Ok(RecoveryAction::Skipped);
            }
        };

        if !self
            .claim_send_saga(saga_id, &[SendSagaState::Confirming])
            .await?
        {
            return Ok(RecoveryAction::Skipped);
        }

        let spent: Vec<ProofInfo> = self
            .localstore
            .get_reserved_proofs(saga_id)
            .await?
            .into_iter()
            .filter(|proof| spent_ys.contains(&proof.y))
            .map(|mut proof| {
                proof.state = State::Spent;
                proof.used_by_operation = None;
                proof
            })
            .collect();

        if !spent.is_empty() {
            tracing::warn!(
                "Send saga {} reserves {} proofs the mint has spent, so they are recorded spent rather than released",
                saga_id,
                spent.len()
            );
            self.localstore.update_proofs(spent, vec![]).await?;
        }

        self.compensate_send(saga_id).await?;
        Ok(RecoveryAction::Compensated)
    }

    /// Recover a saga that crashed during revocation (RollingBack state).
    async fn recover_rolling_back_send(
        &self,
        saga_id: &uuid::Uuid,
        data: &SendOperationData,
    ) -> Result<RecoveryAction, Error> {
        let token_proofs = self.send_token_proofs(saga_id, data).await?;

        if token_proofs.is_empty() {
            tracing::warn!(
                "No token proofs found for rolling back send saga {} - assuming swap success",
                saga_id
            );
            self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Failed)
                .await?;
            self.localstore.delete_saga(saga_id).await?;
            return Ok(RecoveryAction::Recovered);
        }

        match self.are_proofs_spent(&token_proofs).await {
            Ok(true) => {
                tracing::info!(
                    "Send saga {} (RollingBack) - proofs are spent, marking as complete",
                    saga_id
                );
                let proof_ys: Vec<_> = token_proofs.iter().map(|p| p.y).collect();
                self.localstore
                    .update_proofs_state(proof_ys, State::Spent)
                    .await?;
                self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Failed)
                    .await?;
                self.localstore.delete_saga(saga_id).await?;
                Ok(RecoveryAction::Recovered)
            }
            Ok(false) => {
                tracing::info!(
                    "Send saga {} (RollingBack) - proofs not spent, reverting to TokenCreated",
                    saga_id
                );

                let current_saga = self
                    .localstore
                    .get_saga(saga_id)
                    .await?
                    .ok_or(Error::Custom("Saga not found during recovery".to_string()))?;

                let mut revert_saga = current_saga;
                revert_saga.update_state(cdk_common::wallet::WalletSagaState::Send(
                    cdk_common::wallet::SendSagaState::TokenCreated,
                ));

                self.localstore.update_saga(revert_saga).await?;

                let proof_ys: Vec<_> = token_proofs.iter().map(|p| p.y).collect();
                self.localstore
                    .update_proofs_state(proof_ys, State::PendingSpent)
                    .await?;

                Ok(RecoveryAction::Recovered)
            }
            Err(e) => {
                tracing::warn!(
                    "Send saga {} (RollingBack) - can't check proof states ({}), skipping",
                    saga_id,
                    escape_log_value(&e)
                );
                Ok(RecoveryAction::Skipped)
            }
        }
    }

    /// Check mint and update send saga state accordingly.
    async fn recover_or_complete_send(
        &self,
        saga_id: &uuid::Uuid,
        data: &SendOperationData,
    ) -> Result<RecoveryAction, Error> {
        let token_proofs = self.send_token_proofs(saga_id, data).await?;

        if token_proofs.is_empty() {
            tracing::warn!(
                "No token proofs found for send saga {} - cleaning up orphaned saga",
                saga_id
            );
            self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
                .await?;
            self.localstore.delete_saga(saga_id).await?;
            return Ok(RecoveryAction::Recovered);
        }

        let proof_ys: Vec<_> = token_proofs.iter().map(|p| p.y).collect();

        match self.are_proofs_spent(&token_proofs).await {
            Ok(true) => {
                tracing::info!(
                    "Send saga {} - proofs are spent, marking as complete",
                    saga_id
                );
                self.localstore
                    .update_proofs_state(proof_ys, State::Spent)
                    .await?;
                self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
                    .await?;
                self.localstore.delete_saga(saga_id).await?;
                Ok(RecoveryAction::Recovered)
            }
            Ok(false) => {
                tracing::info!(
                    "Send saga {} - proofs not spent, token may still be valid",
                    saga_id
                );
                Ok(RecoveryAction::Recovered)
            }
            Err(e) => {
                tracing::warn!(
                    "Send saga {} - can't check proof states ({}), skipping",
                    saga_id,
                    escape_log_value(&e)
                );
                Ok(RecoveryAction::Skipped)
            }
        }
    }

    /// Compensate a send saga by failing its transaction and releasing its
    /// reserved proofs.
    ///
    /// Unguarded: reach it through [`Wallet::claim_and_compensate_send`] unless
    /// the caller already owns the saga.
    pub(crate) async fn compensate_send(&self, saga_id: &uuid::Uuid) -> Result<(), Error> {
        self.mark_transaction_failed(*saga_id).await?;

        let reserved_proofs = self.localstore.get_reserved_proofs(saga_id).await?;
        let proof_ys = reserved_proofs.iter().map(|p| p.y).collect();

        let mut pending_spent_proofs: Vec<_> = reserved_proofs
            .into_iter()
            .filter(|p| p.state == State::PendingSpent)
            .collect();

        for proof in pending_spent_proofs.iter_mut() {
            proof.state = State::Reserved;
        }

        if !pending_spent_proofs.is_empty() {
            tracing::warn!(
                "Send saga {} in ProofsReserved state has {} PendingSpent proofs; reverting them",
                saga_id,
                pending_spent_proofs.len()
            );
            self.localstore
                .update_proofs(pending_spent_proofs, vec![])
                .await?;
        }

        RevertProofReservation {
            localstore: self.localstore.clone(),
            proof_ys,
            saga_id: *saga_id,
        }
        .execute()
        .await
    }

    /// Take a send saga that is in one of `expected_states`.
    ///
    /// The version bump is the claim: a confirm or recovery pass that read the
    /// row before it fails its own next write, so nobody finishes an operation
    /// whose proofs the claimer is about to release. Returns false without
    /// writing anything when the saga is gone, belongs to another wallet, has
    /// moved out of those states, or lost the version race.
    async fn claim_send_saga(
        &self,
        saga_id: &uuid::Uuid,
        expected_states: &[SendSagaState],
    ) -> Result<bool, Error> {
        let Some(mut saga) = self.localstore.get_saga(saga_id).await? else {
            return Ok(false);
        };

        if saga.mint_url != self.mint_url || saga.unit != self.unit {
            return Ok(false);
        }

        let WalletSagaState::Send(current_state) = saga.state else {
            return Ok(false);
        };
        if !expected_states.contains(&current_state) {
            tracing::info!(
                "Send saga {} is in {} state, so another confirm or recovery owns it",
                saga_id,
                current_state
            );
            return Ok(false);
        }

        saga.update_state(WalletSagaState::Send(current_state));
        Ok(self.localstore.update_saga(saga).await?)
    }

    /// Claim a send saga in one of `expected_states`, then compensate it.
    ///
    /// Compensation starts from the operation's proofs, so a confirm that lost
    /// the race to another confirm, or a recovery pass holding a read from
    /// before one won, would otherwise fail the winner's transaction and
    /// release proofs it has already moved to `PendingSpent`, stripping a token
    /// the mint still honors.
    pub(super) async fn claim_and_compensate_send(
        &self,
        saga_id: &uuid::Uuid,
        expected_states: &[SendSagaState],
    ) -> Result<bool, Error> {
        if !self.claim_send_saga(saga_id, expected_states).await? {
            return Ok(false);
        }

        self.compensate_send(saga_id).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use cdk_common::nuts::{CheckStateResponse, CurrencyUnit, ProofState, State};
    use cdk_common::wallet::{
        OperationData, SendOperationData, SendSagaState, Transaction, TransactionDirection,
        TransactionStatus, WalletSaga, WalletSagaState,
    };
    use cdk_common::Amount;

    use crate::wallet::saga::test_utils::{
        create_test_db, test_keyset_id, test_mint_url, test_proof_info,
    };
    use crate::wallet::test_utils::{
        create_test_wallet, create_test_wallet_with_mock, MockMintConnector,
    };

    #[tokio::test]
    async fn test_recover_send_proofs_reserved() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        // Create and store proofs, then reserve them
        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(100),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: None,
                proofs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let wallet = create_test_wallet(db.clone()).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.compensated, 1);

        let proofs = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].used_by_operation, None);

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_send_proofs_reserved_with_pending_spent_proofs_reverts_them() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();
        db.update_proofs_state(vec![proof_y], State::PendingSpent)
            .await
            .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(100),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: None,
                proofs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let wallet = create_test_wallet(db.clone()).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.compensated, 1);

        let proofs = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].state, State::Unspent);
        assert_eq!(proofs[0].used_by_operation, None);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_send_proofs_reserved_without_operation_link_leaves_reserved_proof() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        db.update_proofs_state(vec![proof_y], State::Reserved)
            .await
            .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            Amount::from(100),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(100),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: None,
                proofs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let wallet = create_test_wallet(db.clone()).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 0);
        assert_eq!(report.compensated, 1);

        let reserved = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(reserved.len(), 1);
        assert_eq!(reserved[0].state, State::Reserved);
        assert_eq!(reserved[0].used_by_operation, None);

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_send_token_created_proofs_spent() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();
        db.update_proofs_state(vec![proof_y], State::PendingSpent)
            .await
            .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Send(SendSagaState::TokenCreated),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(100),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: Some("cashuA...".to_string()),
                proofs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();
        db.add_transaction(Transaction {
            mint_url: mint_url.clone(),
            direction: TransactionDirection::Outgoing,
            amount: Amount::from(100),
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![proof_y],
            timestamp: 42,
            memo: None,
            metadata: HashMap::new(),
            quote_id: None,
            payment_request: None,
            payment_proof: None,
            payment_method: None,
            saga_id: Some(saga_id),
            status: TransactionStatus::Pending,
        })
        .await
        .unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Spent,
                witness: None,
            }],
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 1);
        assert_eq!(report.compensated, 0);

        let proofs = db
            .get_proofs(None, None, Some(vec![State::Spent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions[0].status, TransactionStatus::Completed);
    }

    #[tokio::test]
    async fn test_recover_send_token_created_proofs_not_spent() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();
        db.update_proofs_state(vec![proof_y], State::PendingSpent)
            .await
            .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Send(SendSagaState::TokenCreated),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(100),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: Some("cashuA...".to_string()),
                proofs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Unspent,
                witness: None,
            }],
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 1);
        assert_eq!(report.compensated, 0);

        let proofs = db
            .get_proofs(None, None, Some(vec![State::PendingSpent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);

        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_recover_send_rolling_back_proofs_spent() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();
        db.update_proofs_state(vec![proof_y], State::PendingSpent)
            .await
            .unwrap();

        // Create saga in RollingBack state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Send(SendSagaState::RollingBack),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(100),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: Some("cashuA...".to_string()),
                proofs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();
        db.add_transaction(Transaction {
            mint_url: mint_url.clone(),
            direction: TransactionDirection::Outgoing,
            amount: Amount::from(100),
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![proof_y],
            timestamp: 42,
            memo: None,
            metadata: HashMap::new(),
            quote_id: None,
            payment_request: None,
            payment_proof: None,
            payment_method: None,
            saga_id: Some(saga_id),
            status: TransactionStatus::Pending,
        })
        .await
        .unwrap();

        // Mock: proofs are spent
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Spent,
                witness: None,
            }],
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 1);

        let proofs = db
            .get_proofs(None, None, Some(vec![State::Spent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions[0].status, TransactionStatus::Failed);
    }

    #[tokio::test]
    async fn test_recover_send_rolling_back_proofs_not_spent() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();
        db.update_proofs_state(vec![proof_y], State::PendingSpent)
            .await
            .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Send(SendSagaState::RollingBack),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(100),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: Some("cashuA...".to_string()),
                proofs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Unspent,
                witness: None,
            }],
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 1);

        let proofs = db
            .get_proofs(None, None, Some(vec![State::PendingSpent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);

        let saga = db.get_saga(&saga_id).await.unwrap().unwrap();
        assert!(matches!(
            saga.state,
            WalletSagaState::Send(SendSagaState::TokenCreated)
        ));
    }

    /// Store a send that swapped before creating its token: the 64 sat input is
    /// reserved by the operation and spent by the swap, while the 10 sat token
    /// proof came out of the swap and is not linked to the operation.
    async fn add_swapped_send(
        db: &Arc<
            dyn cdk_common::database::WalletDatabase<cdk_common::database::Error> + Send + Sync,
        >,
        saga_id: uuid::Uuid,
        state: SendSagaState,
    ) -> (cdk_common::PublicKey, cdk_common::PublicKey) {
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();

        let input = test_proof_info(keyset_id, 64, mint_url.clone(), State::Unspent);
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        db.reserve_proofs(vec![input_y], &saga_id).await.unwrap();
        db.update_proofs_state(vec![input_y], State::Spent)
            .await
            .unwrap();

        let token_proof = test_proof_info(keyset_id, 10, mint_url.clone(), State::PendingSpent);
        let token_y = token_proof.y;
        let proofs = vec![token_proof.proof.clone()];
        db.update_proofs(vec![token_proof], vec![]).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Send(state),
            Amount::from(10),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(10),
                memo: None,
                counter_start: Some(0),
                counter_end: Some(4),
                token: Some("cashuB...".to_string()),
                proofs: Some(proofs),
            }),
        );
        db.add_saga(saga).await.unwrap();
        db.add_transaction(Transaction {
            mint_url,
            direction: TransactionDirection::Outgoing,
            amount: Amount::from(10),
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![token_y],
            timestamp: 42,
            memo: None,
            metadata: HashMap::new(),
            quote_id: None,
            payment_request: None,
            payment_proof: None,
            payment_method: None,
            saga_id: Some(saga_id),
            status: TransactionStatus::Pending,
        })
        .await
        .unwrap();

        (input_y, token_y)
    }

    /// A send that swapped and then failed before creating its token leaves
    /// the saga in `ProofsReserved`. The swap's outputs are reserved under the
    /// operation, so recovery releases them even though the inputs it also
    /// reserved are already spent.
    #[tokio::test]
    async fn test_recover_send_proofs_reserved_releases_the_swap_outputs() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let input = test_proof_info(keyset_id, 64, mint_url.clone(), State::Unspent);
        let input_y = input.y;
        let output = test_proof_info(keyset_id, 32, mint_url.clone(), State::Unspent);
        let output_y = output.y;
        db.update_proofs(vec![input, output], vec![]).await.unwrap();

        db.reserve_proofs(vec![input_y, output_y], &saga_id)
            .await
            .unwrap();
        db.update_proofs_state(vec![input_y], State::Spent)
            .await
            .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            Amount::from(32),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(32),
                memo: None,
                counter_start: Some(0),
                counter_end: Some(2),
                token: None,
                proofs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let wallet =
            create_test_wallet_with_mock(db.clone(), Arc::new(MockMintConnector::new())).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.compensated, 1);

        let stored = db.get_proofs_by_ys(vec![output_y]).await.unwrap();
        assert_eq!(stored[0].state, State::Unspent, "the output is spendable");
        assert_eq!(
            stored[0].used_by_operation, None,
            "the released output is owned by nobody"
        );

        let stored = db.get_proofs_by_ys(vec![input_y]).await.unwrap();
        assert_eq!(
            stored[0].state,
            State::Spent,
            "the swap spent the input and recovery must not resurrect it"
        );

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_swapped_send_keeps_unclaimed_token() {
        let db = create_test_db().await;
        let saga_id = uuid::Uuid::new_v4();
        let (input_y, token_y) = add_swapped_send(&db, saga_id, SendSagaState::TokenCreated).await;

        // The swap spent the input; the recipient has not claimed the token.
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_proof_state(input_y, State::Spent);

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        wallet.recover_incomplete_sagas().await.unwrap();

        let saga = db
            .get_saga(&saga_id)
            .await
            .unwrap()
            .expect("send saga kept");
        assert!(matches!(
            saga.state,
            WalletSagaState::Send(SendSagaState::TokenCreated)
        ));

        let token = db.get_proofs_by_ys(vec![token_y]).await.unwrap();
        assert_eq!(token[0].state, State::PendingSpent);

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions[0].status, TransactionStatus::Pending);
    }

    #[tokio::test]
    async fn test_recover_swapped_send_marks_claimed_token_spent() {
        let db = create_test_db().await;
        let saga_id = uuid::Uuid::new_v4();
        let (input_y, token_y) = add_swapped_send(&db, saga_id, SendSagaState::TokenCreated).await;

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_proof_state(input_y, State::Spent);
        mock_client.set_proof_state(token_y, State::Spent);

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        wallet.recover_incomplete_sagas().await.unwrap();

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let token = db.get_proofs_by_ys(vec![token_y]).await.unwrap();
        assert_eq!(token[0].state, State::Spent);

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions[0].status, TransactionStatus::Completed);
    }

    #[tokio::test]
    async fn test_recover_rolling_back_swapped_send_restores_token() {
        let db = create_test_db().await;
        let saga_id = uuid::Uuid::new_v4();
        let (input_y, token_y) = add_swapped_send(&db, saga_id, SendSagaState::RollingBack).await;

        // The revoke swap never reached the mint, so the token is still unspent.
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_proof_state(input_y, State::Spent);

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        wallet.recover_incomplete_sagas().await.unwrap();

        let saga = db
            .get_saga(&saga_id)
            .await
            .unwrap()
            .expect("send saga kept");
        assert!(matches!(
            saga.state,
            WalletSagaState::Send(SendSagaState::TokenCreated)
        ));

        let token = db.get_proofs_by_ys(vec![token_y]).await.unwrap();
        assert_eq!(token[0].state, State::PendingSpent);

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions[0].status, TransactionStatus::Pending);
    }
}
