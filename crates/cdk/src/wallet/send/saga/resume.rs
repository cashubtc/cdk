//! Resume logic for send sagas after crash recovery.
//!
//! This module handles resuming incomplete send sagas that were interrupted
//! by a crash. It determines the actual state by querying the mint and
//! either completes the operation or compensates.

use cdk_common::util::unix_time;
use cdk_common::wallet::{
    OperationData, ProofInfo, SendOperationData, SendSagaState, Transaction, TransactionDirection,
    TransactionStatus, WalletSaga, WalletSagaState,
};
use tracing::instrument;

use crate::nuts::nut00::ProofsMethods;
use crate::nuts::{Proofs, State, Token};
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
                // If an incomplete child swap saga still references this send
                // (for example, the mint was unreachable when the child swap
                // tried to recover), keep the parent send intact until the
                // child swap resolves.
                let has_child_swap = self
                    .localstore
                    .get_incomplete_sagas()
                    .await?
                    .into_iter()
                    .any(|other| match &other.data {
                        OperationData::Swap(swap_data) => {
                            swap_data.parent_operation_id == Some(saga.id)
                        }
                        _ => false,
                    });
                if has_child_swap {
                    tracing::info!(
                        "Send saga {} in ProofsReserved state has an incomplete child swap - skipping",
                        saga.id
                    );
                    return Ok(RecoveryAction::Skipped);
                }

                // If a child swap already saved locked outgoing outputs linked
                // to this send and deleted itself before the send transitioned
                // to `TokenCreated`, promote the send to `TokenCreated` directly
                // so the locked token is never stranded.
                let mut reserved = self.localstore.get_reserved_proofs(&saga.id).await?;
                let has_created_locked_outputs = reserved.iter().any(|p| {
                    p.created_by_operation == Some(saga.id)
                        && p.proof.spend_info.is_some()
                        && p.state != State::Spent
                });
                if has_created_locked_outputs {
                    let mut locked_proofs: Proofs = Vec::new();
                    let mut to_update: Vec<ProofInfo> = Vec::new();
                    for mut proof_info in reserved.drain(..) {
                        if proof_info.created_by_operation == Some(saga.id)
                            && proof_info.proof.spend_info.is_some()
                            && proof_info.state != State::Spent
                        {
                            proof_info.state = State::PendingSpent;
                            proof_info.used_by_operation = Some(saga.id);
                            locked_proofs.push(proof_info.proof.clone());
                            to_update.push(proof_info);
                        }
                    }
                    self.localstore.update_proofs(to_update, vec![]).await?;

                    let token_memo = if data.include_memo {
                        data.memo.clone()
                    } else {
                        None
                    };
                    let token = Token::try_new(
                        self.mint_url.clone(),
                        locked_proofs.clone(),
                        token_memo.clone(),
                        self.unit.clone(),
                    )?;
                    let sent_ys = locked_proofs.ys()?;

                    // Persist the outgoing transaction BEFORE promoting the
                    // parent saga to TokenCreated so a failure or crash here
                    // leaves the saga in ProofsReserved and retries cleanly.
                    self.upsert_transaction(Transaction {
                        mint_url: self.mint_url.clone(),
                        direction: TransactionDirection::Outgoing,
                        amount: data.amount,
                        fee: data.fee.unwrap_or(crate::Amount::ZERO),
                        unit: self.unit.clone(),
                        ys: sent_ys,
                        timestamp: unix_time(),
                        memo: token_memo,
                        metadata: data.metadata.clone(),
                        quote_id: None,
                        payment_request: None,
                        payment_proof: None,
                        payment_method: None,
                        saga_id: Some(saga.id),
                        status: TransactionStatus::Pending,
                    })
                    .await?;

                    let mut updated_saga = saga.clone();
                    if let OperationData::Send(ref mut send_data) = updated_saga.data {
                        send_data.token = Some(token.to_string());
                        send_data.proofs = Some(locked_proofs);
                    }
                    updated_saga.update_state(WalletSagaState::Send(SendSagaState::TokenCreated));
                    if !self.localstore.update_saga(updated_saga).await? {
                        return Err(Error::ConcurrentUpdate);
                    }

                    return Ok(RecoveryAction::Recovered);
                }

                tracing::info!(
                    "Send saga {} in ProofsReserved state - compensating",
                    saga.id
                );
                self.mark_transaction_failed(saga.id).await?;
                self.compensate_send(&saga.id).await?;
                Ok(RecoveryAction::Compensated)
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
    /// Once the token is created the saga records its proofs. When the send
    /// had to swap first, those are new proofs that are not linked to the
    /// operation, and the proofs reserved by the operation are the swap inputs,
    /// which the swap already spent. Only fall back to the reserved proofs when
    /// the saga has no token proofs recorded.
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

        // Ensure an outgoing transaction record exists for this TokenCreated
        // saga before completing or deleting it (handles interrupted writes
        // from earlier versions as well).
        if self
            .localstore
            .get_transaction(cdk_common::wallet::TransactionId::from_saga_id(*saga_id))
            .await?
            .is_none()
            && data.proofs.is_some()
        {
            let token_memo = if data.include_memo {
                data.memo.clone()
            } else {
                None
            };
            self.upsert_transaction(Transaction {
                mint_url: self.mint_url.clone(),
                direction: TransactionDirection::Outgoing,
                amount: data.amount,
                fee: data.fee.unwrap_or(crate::Amount::ZERO),
                unit: self.unit.clone(),
                ys: proof_ys.clone(),
                timestamp: unix_time(),
                memo: token_memo,
                metadata: data.metadata.clone(),
                quote_id: None,
                payment_request: None,
                payment_proof: None,
                payment_method: None,
                saga_id: Some(*saga_id),
                status: TransactionStatus::Pending,
            })
            .await?;
        }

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

    /// Compensate a send saga by releasing reserved proofs.
    async fn compensate_send(&self, saga_id: &uuid::Uuid) -> Result<(), Error> {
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
                ..Default::default()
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
                ..Default::default()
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
                ..Default::default()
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
                ..Default::default()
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
                input_digest: None,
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
                ..Default::default()
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Unspent,
                witness: None,
                input_digest: None,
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
                ..Default::default()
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
                input_digest: None,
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
                ..Default::default()
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Unspent,
                witness: None,
                input_digest: None,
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
    ) -> (cdk_common::ProofId, cdk_common::ProofId) {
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
                ..Default::default()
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

    #[tokio::test]
    async fn test_send_recovery_preserves_transaction_history_after_interruption_and_redemption() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        // Simulate a TokenCreated send saga whose transaction write was
        // interrupted before completing (no transaction row yet in DB).
        let mut stored_token =
            test_proof_info(keyset_id, 64, mint_url.clone(), State::PendingSpent);
        let token_y = stored_token.y;
        let token_proof = stored_token.proof.clone();
        stored_token.used_by_operation = Some(saga_id);
        db.update_proofs(vec![stored_token], vec![]).await.unwrap();

        let mut metadata = std::collections::HashMap::new();
        metadata.insert("invoice".to_string(), "inv-42".to_string());

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Send(SendSagaState::TokenCreated),
            Amount::from(64),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(64),
                memo: Some("order-42".to_string()),
                include_memo: true,
                fee: Some(Amount::from(2)),
                metadata: metadata.clone(),
                counter_start: Some(0),
                counter_end: Some(1),
                token: Some("cashuBexample".to_string()),
                proofs: Some(vec![token_proof]),
            }),
        );
        db.add_saga(saga).await.unwrap();
        assert!(db
            .list_transactions(None, None, None)
            .await
            .unwrap()
            .is_empty());

        // Recipient redeems the token before the wallet restarts and recovers.
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_proof_state(token_y, State::Spent);

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].amount, Amount::from(64));
        assert_eq!(transactions[0].fee, Amount::from(2));
        assert_eq!(transactions[0].memo.as_deref(), Some("order-42"));
        assert_eq!(transactions[0].metadata, metadata);
        assert_eq!(transactions[0].status, TransactionStatus::Completed);
    }
}
