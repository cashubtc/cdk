//! Resume logic for receive sagas after crash recovery.
//!
//! Handles incomplete receive sagas interrupted by a crash.
//! Determines the actual state by querying the mint and either completes
//! the operation or compensates.
//!
//! # Recovery Strategy
//!
//! For `SwapRequested` state, uses a replay-first strategy:
//! - **Replay**: Attempt to replay the original `post_swap` request.
//!   If the mint cached the response (NUT-19), signatures are returned immediately.
//! - **Fallback**: If replay fails, check if inputs are spent and use `/restore`.

use std::collections::HashMap;

use cdk_common::wallet::{
    OperationData, ReceiveOperationData, ReceiveSagaState, Transaction, TransactionDirection,
    TransactionId, TransactionStatus, WalletSaga,
};
use cdk_common::{Amount, ProofsMethods};
use tracing::instrument;

use crate::util::unix_time;
use crate::wallet::receive::saga::compensation::RemovePendingProofs;
use crate::wallet::recovery::{
    InputStatus, OutputRecoveryMode, OutputRecoveryResult, RecoveryAction, RecoveryHelpers,
    ReplayOutcome,
};
use crate::wallet::saga::CompensatingAction;
use crate::wallet::util::escape_log_value;
use crate::{Error, Wallet};

impl Wallet {
    /// Resume an incomplete receive saga after crash recovery.
    ///
    /// For `ProofsPending` state, compensates by removing pending proofs.
    /// For `SwapRequested` state, checks if input proofs are spent and either
    /// recovers outputs or compensates.
    #[instrument(skip(self, saga))]
    pub(crate) async fn resume_receive_saga(
        &self,
        saga: &WalletSaga,
    ) -> Result<RecoveryAction, Error> {
        let saga = match self.localstore.get_saga(&saga.id).await? {
            Some(saga) => saga,
            None => {
                tracing::info!(
                    "Receive saga {} is gone, so another task already resolved it",
                    saga.id
                );
                return Ok(RecoveryAction::Skipped);
            }
        };

        let state = match &saga.state {
            cdk_common::wallet::WalletSagaState::Receive(s) => s,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid saga state type for receive saga {}",
                    saga.id
                )))
            }
        };

        let data = match &saga.data {
            OperationData::Receive(d) => d,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid operation data type for receive saga {}",
                    saga.id
                )))
            }
        };

        match state {
            ReceiveSagaState::ProofsPending => {
                tracing::info!(
                    "Receive saga {} in ProofsPending state - compensating",
                    saga.id
                );
                self.compensate_receive(&saga.id).await?;
                Ok(RecoveryAction::Compensated)
            }
            ReceiveSagaState::SwapRequested => {
                tracing::info!(
                    "Receive saga {} in SwapRequested state - checking mint for proof states",
                    saga.id
                );
                self.recover_or_compensate_receive(&saga.id, data).await
            }
        }
    }

    /// Check mint and either complete receive or compensate.
    ///
    /// Uses a replay-first strategy: first attempts to replay the original swap
    /// request (leverages NUT-19 caching). If replay fails, falls back to
    /// checking proof states and using /restore.
    ///
    /// Unspent inputs alone do not remove the pending proofs. The mint keeps
    /// working after the caller goes away, so the wallet removes them only once
    /// the mint has refused the same request.
    async fn recover_or_compensate_receive(
        &self,
        saga_id: &uuid::Uuid,
        data: &ReceiveOperationData,
    ) -> Result<RecoveryAction, Error> {
        let pending_proofs = self.localstore.get_reserved_proofs(saga_id).await?;

        if pending_proofs.is_empty() {
            tracing::warn!(
                "No pending proofs found for receive saga {} - cleaning up orphaned saga",
                saga_id
            );
            self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
                .await?;
            self.localstore.delete_saga(saga_id).await?;
            return Ok(RecoveryAction::Recovered);
        }

        let proof_ys: Vec<_> = pending_proofs.iter().map(|proof| proof.y).collect();
        let transaction_id = TransactionId::from_saga_id(*saga_id);
        if self
            .localstore
            .get_transaction(transaction_id)
            .await?
            .is_none()
        {
            let proofs = pending_proofs
                .iter()
                .map(|proof| proof.proof.clone())
                .collect::<Vec<_>>();
            let input_amount = proofs.total_amount()?;
            let fee = match self.get_proofs_fee(&proofs).await {
                Ok(fee) => fee.total,
                Err(error) => {
                    tracing::warn!(
                        "Receive saga {} - couldn't reconstruct the historical fee ({}), \
                         recording the pending transaction with zero fee",
                        saga_id,
                        escape_log_value(&error)
                    );
                    Amount::ZERO
                }
            };
            let amount = data
                .amount
                .unwrap_or(input_amount)
                .checked_sub(fee)
                .unwrap_or(Amount::ZERO);

            self.upsert_transaction(Transaction {
                mint_url: self.mint_url.clone(),
                direction: TransactionDirection::Incoming,
                amount,
                fee,
                unit: self.unit.clone(),
                ys: proof_ys,
                timestamp: unix_time(),
                memo: None,
                metadata: HashMap::new(),
                quote_id: None,
                payment_request: None,
                payment_proof: None,
                payment_method: None,
                saga_id: Some(*saga_id),
                status: TransactionStatus::Pending,
            })
            .await?;
        }

        let mut replay_refused = false;

        match self
            .try_replay_swap_request(
                saga_id,
                "Receive",
                data.blinded_messages.as_deref(),
                data.counter_start,
                data.counter_end,
                None,
                &pending_proofs,
            )
            .await?
        {
            ReplayOutcome::Replayed(new_proofs) => {
                let input_ys: Vec<_> = pending_proofs.iter().map(|p| p.y).collect();
                self.localstore.update_proofs(new_proofs, input_ys).await?;
                self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
                    .await?;
                self.localstore.delete_saga(saga_id).await?;
                return Ok(RecoveryAction::Recovered);
            }
            ReplayOutcome::Refused => replay_refused = true,
            ReplayOutcome::Unavailable => {}
        }

        match self.input_status(&pending_proofs).await? {
            InputStatus::AllSpent => {
                tracing::info!(
                    "Receive saga {} - input proofs spent, recovering outputs via /restore",
                    saga_id
                );
                self.complete_receive_from_restore(saga_id, data, &pending_proofs)
                    .await
            }
            InputStatus::AllUnspent if replay_refused => {
                tracing::info!(
                    "Receive saga {} - the mint refused the request and holds no input, compensating",
                    saga_id
                );
                self.mark_transaction_failed(*saga_id).await?;
                self.compensate_receive(saga_id).await?;
                Ok(RecoveryAction::Compensated)
            }
            InputStatus::AllUnspent => {
                tracing::info!(
                    "Receive saga {} - input proofs are unspent, and the mint can still be \
                     running the request, so the pending proofs stay",
                    saga_id
                );
                Ok(RecoveryAction::Skipped)
            }
            InputStatus::Pending => {
                tracing::info!(
                    "Receive saga {} - the mint still holds the inputs, so the pending proofs stay",
                    saga_id
                );
                Ok(RecoveryAction::Skipped)
            }
            InputStatus::Inconsistent { spent, unspent } => {
                tracing::warn!(
                    "Receive saga {} - the mint spent {} of the token's inputs and holds none of \
                     the other {}, so this swap never ran and the token can never be redeemed \
                     whole, compensating",
                    saga_id,
                    spent.len(),
                    unspent.len()
                );
                self.mark_transaction_failed(*saga_id).await?;
                self.compensate_receive(saga_id).await?;
                Ok(RecoveryAction::CompensatedInconsistent)
            }
            InputStatus::Unknown => {
                tracing::warn!(
                    "Receive saga {} - the mint did not answer, so recovery retries it later",
                    saga_id
                );
                Ok(RecoveryAction::Skipped)
            }
        }
    }

    /// Complete a receive from the outputs the mint can still sign for.
    ///
    /// Outputs the wallet cannot recover are not a completed receive. The saga
    /// and its recovery material stay, because they are the only way back to the
    /// proofs the token paid for.
    ///
    /// # Errors
    ///
    /// Reports spent inputs for which the mint holds no signature at all, which
    /// no amount of retrying repairs.
    async fn complete_receive_from_restore(
        &self,
        saga_id: &uuid::Uuid,
        data: &ReceiveOperationData,
        pending_proofs: &[cdk_common::wallet::ProofInfo],
    ) -> Result<RecoveryAction, Error> {
        let recovered = self
            .restore_outputs_with_result(
                saga_id,
                "Receive",
                data.blinded_messages.as_deref(),
                data.counter_start,
                data.counter_end,
                None,
                OutputRecoveryMode::Complete,
            )
            .await?;

        let input_ys: Vec<_> = pending_proofs.iter().map(|p| p.y).collect();

        match recovered {
            OutputRecoveryResult::Restored(proofs) => {
                self.localstore.update_proofs(proofs, input_ys).await?;
                self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
                    .await?;
                self.localstore.delete_saga(saga_id).await?;
                Ok(RecoveryAction::Recovered)
            }
            OutputRecoveryResult::EmptyResponse => Err(Error::Custom(format!(
                "receive saga {saga_id} has spent inputs and the mint holds no signature for its \
                 outputs"
            ))),
            OutputRecoveryResult::Unavailable => {
                tracing::warn!(
                    "Receive saga {} - the outputs could not be restored, so the saga and its \
                     recovery material stay for a later pass",
                    saga_id
                );
                Ok(RecoveryAction::Skipped)
            }
        }
    }

    /// Compensate a receive saga by removing pending proofs.
    async fn compensate_receive(&self, saga_id: &uuid::Uuid) -> Result<(), Error> {
        let pending_proofs = self.localstore.get_reserved_proofs(saga_id).await?;
        let proof_ys = pending_proofs.iter().map(|p| p.y).collect();

        RemovePendingProofs {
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

    use cdk_common::nuts::{CheckStateResponse, CurrencyUnit, ProofState, RestoreResponse, State};
    use cdk_common::wallet::{
        OperationData, ReceiveOperationData, ReceiveSagaState, Transaction, TransactionDirection,
        TransactionStatus, WalletSaga, WalletSagaState,
    };
    use cdk_common::Amount;

    use crate::wallet::recovery::RecoveryAction;
    use crate::wallet::saga::test_utils::{
        create_test_db, test_keyset_id, test_mint_url, test_proof_info,
    };
    use crate::wallet::test_utils::{create_test_wallet_with_mock, MockMintConnector};

    #[tokio::test]
    async fn test_recover_receive_proofs_pending() {
        // Compensate: remove pending proofs
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        // Create proofs in Unspent state and reserve them
        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        // Create saga in ProofsPending state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::ProofsPending),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: None,
                counter_end: None,
                amount: Some(Amount::from(100)),
                blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        // Create wallet and recover
        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_receive_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await;

        // Verify compensation
        assert!(result.is_ok());
        let recovery_action = result.unwrap();
        assert_eq!(recovery_action, RecoveryAction::Compensated);

        // Pending proofs should be removed
        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert!(proofs.is_empty());

        // Saga should be deleted
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn failed_receive_transaction_stays_failed_during_orphan_cleanup() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: Some(0),
                counter_end: Some(1),
                amount: Some(Amount::from(100)),
                blinded_messages: Some(vec![]),
            }),
        );
        db.add_saga(saga).await.unwrap();
        db.add_transaction(Transaction {
            mint_url,
            direction: TransactionDirection::Incoming,
            amount: Amount::from(100),
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![],
            timestamp: 0,
            memo: None,
            metadata: HashMap::new(),
            quote_id: None,
            payment_request: None,
            payment_proof: None,
            payment_method: None,
            saga_id: Some(saga_id),
            status: TransactionStatus::Failed,
        })
        .await
        .unwrap();

        let wallet =
            create_test_wallet_with_mock(db.clone(), Arc::new(MockMintConnector::new())).await;
        let action = wallet
            .resume_receive_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .expect("orphaned saga should be cleaned up");

        assert_eq!(action, RecoveryAction::Recovered);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Failed);
    }

    /// Unspent inputs alone do not remove the pending proofs: with no stored
    /// outputs the wallet cannot replay, so a mint that is still running the
    /// original request cannot be ruled out.
    #[tokio::test]
    async fn test_recover_receive_swap_requested_unspent_without_a_replay_keeps_pending_proofs() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        // Create proofs in Unspent state and reserve them
        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        // Create saga in SwapRequested state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: Some(0),
                counter_end: Some(10),
                amount: Some(Amount::from(100)),
                blinded_messages: Some(vec![]), // Empty for simplicity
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
        let recovery_action = wallet
            .resume_receive_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        assert_eq!(recovery_action, RecoveryAction::Skipped);

        assert!(
            db.get_saga(&saga_id).await.unwrap().is_some(),
            "the saga stays for a later pass"
        );

        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert_eq!(proofs.len(), 1, "the pending proof stays");

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(
            transactions[0].status,
            TransactionStatus::Pending,
            "an unresolved receive is not a failed one"
        );
    }

    /// A mint that refuses the replay has resolved the request, so unspent
    /// inputs are then evidence that the receive did not happen.
    #[tokio::test]
    async fn unspent_inputs_after_a_refused_replay_compensate_the_receive() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        let seed = bip39::Mnemonic::generate(12)
            .unwrap()
            .to_seed_normalized("");
        let premint_secrets =
            crate::nuts::PreMintSecrets::restore_batch(keyset_id, &seed, 0, 1).unwrap();
        let blinded_messages: Vec<_> = premint_secrets
            .secrets
            .iter()
            .map(|secret| secret.blinded_message.clone())
            .collect();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: Some(0),
                counter_end: Some(1),
                amount: Some(Amount::from(100)),
                blinded_messages: Some(blinded_messages),
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_post_swap_response(Err(crate::Error::DuplicateInputs));
        mock_client.set_standing_check_state_response(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Unspent,
                witness: None,
            }],
        });

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let action = wallet
            .resume_receive_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        assert_eq!(action, RecoveryAction::Compensated);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert!(proofs.is_empty(), "compensation removes the pending proofs");

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Failed);
    }

    /// A token whose inputs the mint spent only in part can never be redeemed
    /// whole, so recovery has to drain the saga instead of reporting the
    /// anomaly again on every pass.
    #[tokio::test]
    async fn partly_spent_inputs_compensate_the_receive() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let spent_proof = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let unspent_proof = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let spent_y = spent_proof.y;
        let unspent_y = unspent_proof.y;
        db.update_proofs(vec![spent_proof, unspent_proof], vec![])
            .await
            .unwrap();
        db.reserve_proofs(vec![spent_y, unspent_y], &saga_id)
            .await
            .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            Amount::from(200),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: Some(0),
                counter_end: Some(1),
                amount: Some(Amount::from(200)),
                blinded_messages: Some(vec![]),
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_proof_state(spent_y, State::Spent);
        mock_client.set_proof_state(unspent_y, State::Unspent);

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let action = wallet
            .resume_receive_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        assert_eq!(action, RecoveryAction::CompensatedInconsistent);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert!(
            proofs.is_empty(),
            "the token's proofs leave a wallet that never received them"
        );

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Failed);

        let calls_before = mock_client.check_state_requests.lock().unwrap().len();
        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert!(report.is_empty(), "a drained saga is not read again");
        assert_eq!(
            mock_client.check_state_requests.lock().unwrap().len(),
            calls_before,
            "a drained saga asks the mint nothing"
        );
    }

    /// Spent inputs with no recorded outputs are not a finished receive. The
    /// wallet cannot name what the mint owes it, so deleting the inputs would
    /// destroy the only record of the operation.
    #[tokio::test]
    async fn test_recover_receive_spent_inputs_without_recorded_outputs_keep_the_saga() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        // Create proofs in Unspent state and reserve them
        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        // Create saga in SwapRequested state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: Some(0),
                counter_end: Some(10),
                amount: Some(Amount::from(100)),
                blinded_messages: Some(vec![]),
            }),
        );
        db.add_saga(saga).await.unwrap();

        // Mock: check_state returns Spent (swap happened at mint)
        // and restore returns new proofs
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Spent, // Spent at mint
                witness: None,
            }],
        }));
        mock_client.set_restore_response(Ok(RestoreResponse {
            signatures: vec![],
            outputs: vec![],
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let recovery_action = wallet
            .resume_receive_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        assert_eq!(recovery_action, RecoveryAction::Skipped);

        assert!(
            db.get_saga(&saga_id).await.unwrap().is_some(),
            "the saga stays until the outputs are recovered"
        );

        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert_eq!(proofs.len(), 1, "the inputs are not deleted");
        let reserved = db.get_reserved_proofs(&saga_id).await.unwrap();
        assert_eq!(reserved.len(), 1, "the inputs stay with their operation");

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(
            transactions[0].status,
            TransactionStatus::Pending,
            "an unresolved receive is not a completed one"
        );
    }

    /// A restore that covers every recorded output finishes the receive: the new
    /// proofs arrive and the inputs the token paid with go.
    #[tokio::test]
    async fn spent_inputs_with_a_complete_restore_recover_the_receive() {
        use cdk_common::amount::{FeeAndAmounts, SplitTarget};
        use cdk_common::nuts::{BlindSignature, PreMintSecrets};

        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let keyset_id = mock_client.keysets.lock().unwrap()[0].id;
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let saga_id = uuid::Uuid::new_v4();
        let proof_info = test_proof_info(keyset_id, 100, test_mint_url(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        let premints = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            Amount::from(13),
            &SplitTarget::None,
            &FeeAndAmounts::from((0, vec![1, 2, 4, 8])),
        )
        .unwrap();
        let outputs = premints.blinded_messages();
        let signatures: Vec<_> = outputs
            .iter()
            .map(|output| BlindSignature {
                amount: output.amount,
                keyset_id,
                c: crate::dhke::sign_message(
                    &mock_client
                        .mint_signing_keys
                        .lock()
                        .unwrap()
                        .as_ref()
                        .unwrap()[&output.amount],
                    &output.blinded_secret,
                )
                .unwrap(),
                dleq: None,
            })
            .collect();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            Amount::from(13),
            test_mint_url(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: Some(0),
                counter_end: Some(outputs.len() as u32),
                amount: Some(Amount::from(13)),
                blinded_messages: Some(outputs.clone()),
            }),
        );
        db.add_saga(saga).await.unwrap();

        mock_client.set_post_swap_response(Err(crate::Error::DuplicateInputs));
        mock_client.set_standing_check_state_response(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Spent,
                witness: None,
            }],
        });
        mock_client.set_restore_response(Ok(RestoreResponse {
            outputs,
            signatures,
        }));

        let action = wallet
            .resume_receive_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        assert_eq!(action, RecoveryAction::Recovered);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert_eq!(proofs.len(), 3, "the restored outputs replace the inputs");
        assert!(proofs.iter().all(|proof| proof.y != proof_y));

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Completed);
    }
}
