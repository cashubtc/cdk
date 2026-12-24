//! Resume logic for send sagas after crash recovery.
//!
//! This module handles resuming incomplete send sagas that were interrupted
//! by a crash. It determines the actual state by querying the mint and
//! either completes the operation or compensates.

use cdk_common::database;
use cdk_common::wallet::{
    OperationData, ProofInfo, SendOperationData, SendSagaState, TransactionStatus, WalletSaga,
    WalletSagaState,
};
use tracing::instrument;

use crate::nuts::nut00::ProofsMethods;
use crate::nuts::{PublicKey, State};
use crate::wallet::recovery::{RecoveryAction, RecoveryHelpers};
use crate::wallet::saga::{CompensatingAction, RevertProofReservation};
use crate::wallet::util::escape_log_value;
use crate::{Error, Wallet};

/// Proofs that no other operation can take from a send.
#[derive(Debug, Default)]
pub(super) struct HeldProofs {
    /// Reserved by the send.
    owned: Vec<PublicKey>,
    /// Reserved without an owner, as the outputs of its swap are.
    unowned: Vec<PublicKey>,
}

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
                // Claim the saga at the version that was read, so that only one
                // of this recovery and the send itself can go on.
                let mut claimed = saga.clone();
                claimed.update_state(saga.state);
                if !self.localstore.update_saga(claimed).await? {
                    return Ok(RecoveryAction::Skipped);
                }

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
                self.protect_sent_proofs(saga_id, proof_ys).await?;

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

        // A swap that finished late may have stored the proofs again.
        self.protect_sent_proofs(saga_id, proof_ys.clone()).await?;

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

    /// Make sure no other operation can take the proofs of a send.
    ///
    /// They are reserved by the send, or without an owner if they came out of a
    /// swap. A swap that finishes late, or its recovery, may have stored them as
    /// unspent since. Those are reserved for this send, all of them or none, so
    /// that undoing the send releases them. Fails if any proof is held elsewhere.
    pub(super) async fn hold_sent_proofs(
        &self,
        saga_id: &uuid::Uuid,
        proof_ys: Vec<PublicKey>,
    ) -> Result<HeldProofs, Error> {
        let proofs = self.localstore.get_proofs_by_ys(proof_ys.clone()).await?;
        let mut held = HeldProofs::default();
        let mut missing = Vec::new();
        for y in proof_ys {
            let reserved = proofs
                .iter()
                .find(|proof| proof.y == y && proof.state == State::Reserved);
            match reserved.map(|proof| proof.used_by_operation) {
                Some(None) => held.unowned.push(y),
                Some(Some(owner)) if owner == *saga_id => held.owned.push(y),
                _ => missing.push(y),
            }
        }

        if !missing.is_empty() {
            match self
                .localstore
                .reserve_proofs(missing.clone(), saga_id)
                .await
            {
                Err(database::Error::ProofNotUnspent) => return Err(Error::ConcurrentUpdate),
                result => result?,
            }
            held.owned.extend(missing);
        }

        Ok(held)
    }

    /// Mark the proofs of a send as pending spent, before it is committed.
    ///
    /// Only counts proofs that this call changes from the state they were held
    /// in. Fails unless that is every one of them: any other one belongs to
    /// another operation or is spent. The two groups have no proof in common, so
    /// none can make up for another one that is missing.
    pub(super) async fn mark_sent_proofs(
        &self,
        saga_id: &uuid::Uuid,
        held: HeldProofs,
    ) -> Result<(), Error> {
        for (owner, proof_ys) in [(Some(saga_id), held.owned), (None, held.unowned)] {
            let expected = proof_ys.len();
            let marked = self
                .localstore
                .transition_proofs_state(proof_ys, owner, State::Reserved, State::PendingSpent)
                .await?;
            if marked != expected {
                return Err(Error::ConcurrentUpdate);
            }
        }

        Ok(())
    }

    /// Mark the proofs of a created token again where they are not.
    ///
    /// Only changes proofs that the send owns or that have no owner. Any other
    /// state is newer.
    pub(super) async fn protect_sent_proofs(
        &self,
        saga_id: &uuid::Uuid,
        proof_ys: Vec<PublicKey>,
    ) -> Result<(), Error> {
        for (owner, from) in [
            (Some(saga_id), State::Reserved),
            (None, State::Reserved),
            (None, State::Unspent),
        ] {
            self.localstore
                .transition_proofs_state(proof_ys.clone(), owner, from, State::PendingSpent)
                .await?;
        }

        Ok(())
    }

    /// Undo a send that lost its saga or a proof before its commit.
    ///
    /// Returns the error to report. After a storage error the send is left to
    /// recovery, since its saga may have been committed.
    pub(super) async fn undo_lost_send(
        &self,
        saga_id: uuid::Uuid,
        error: Error,
    ) -> Result<Error, Error> {
        if !matches!(error, Error::ConcurrentUpdate) {
            return Ok(error);
        }

        let prepared = WalletSagaState::Send(SendSagaState::ProofsReserved);
        let saga = self.localstore.get_saga(&saga_id).await?;
        if saga.is_none_or(|saga| saga.state == prepared) {
            self.mark_transaction_failed(saga_id).await?;
            self.compensate_send(&saga_id).await?;
        }

        Ok(error)
    }

    /// Compensate a send saga by releasing its proofs.
    ///
    /// A send marks its proofs before it is committed. The first release makes
    /// sure it cannot mark any more of them, the second one covers those it had
    /// marked by then.
    async fn compensate_send(&self, saga_id: &uuid::Uuid) -> Result<(), Error> {
        self.localstore.release_proofs(saga_id).await?;

        let proofs = self.localstore.get_reserved_proofs(saga_id).await?;
        let proof_ys: Vec<_> = proofs
            .iter()
            .filter(|proof| proof.state == State::PendingSpent)
            .map(|proof| proof.y)
            .collect();
        if !proof_ys.is_empty() {
            self.localstore
                .transition_proofs_state(
                    proof_ys.clone(),
                    Some(saga_id),
                    State::PendingSpent,
                    State::Reserved,
                )
                .await?;
            self.localstore.release_proofs(saga_id).await?;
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
        create_test_wallet, create_test_wallet_with_mock, GatedCall, GatedWalletDatabase,
        MockMintConnector,
    };
    use crate::Error;

    /// A proof that is stored again between the two writes does not count twice.
    #[tokio::test]
    async fn test_marking_counts_every_proof_once() {
        let db = create_test_db().await;
        let proofs =
            [(); 2].map(|_| test_proof_info(test_keyset_id(), 1, test_mint_url(), State::Unspent));
        let [owned, unowned] = proofs.each_ref().map(|proof| proof.y);
        db.update_proofs(proofs.to_vec(), vec![]).await.unwrap();
        let saga_id = uuid::Uuid::new_v4();
        db.reserve_proofs(vec![owned], &saga_id).await.unwrap();
        db.update_proofs_state(vec![unowned], State::Reserved)
            .await
            .unwrap();

        let (gated, reached, release) =
            GatedWalletDatabase::releasable(db.clone(), GatedCall::SecondProofTransition);
        let wallet = create_test_wallet(gated).await;
        let marking = tokio::spawn(async move {
            let held = wallet
                .hold_sent_proofs(&saga_id, vec![owned, unowned])
                .await?;
            wallet.mark_sent_proofs(&saga_id, held).await
        });
        reached.notified().await;
        let mut stored = db.get_proofs_by_ys(vec![owned]).await.unwrap();
        stored[0].state = State::Reserved;
        stored[0].used_by_operation = None;
        db.update_proofs(stored, vec![]).await.unwrap();
        db.update_proofs_state(vec![unowned], State::Unspent)
            .await
            .unwrap();
        release.notify_one();

        assert!(matches!(
            marking.await.unwrap(),
            Err(Error::ConcurrentUpdate)
        ));
    }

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
