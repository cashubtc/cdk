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

use std::collections::{HashMap, HashSet};

use cdk_common::wallet::{
    OperationData, ProofInfo, ReceiveOperationData, ReceiveSagaState, Transaction,
    TransactionDirection, TransactionId, TransactionStatus, WalletSaga,
};
use cdk_common::{Amount, ProofsMethods};
use tracing::instrument;

use crate::dhke::hash_to_curve;
use crate::nuts::{PreMintSecrets, Proofs, PublicKey, State};
use crate::util::unix_time;
use crate::wallet::receive::saga::compensation::RemovePendingProofs;
use crate::wallet::recovery::{
    OutputRecoveryMode, OutputRecoveryResult, RecoveryAction, RecoveryHelpers,
};
use crate::wallet::saga::CompensatingAction;
use crate::wallet::util::escape_log_value;
use crate::{Error, Wallet};

fn is_transient_mint_error(error: &Error) -> bool {
    matches!(
        error,
        Error::Timeout
            | Error::Busy
            | Error::Internal
            | Error::ShuttingDown
            | Error::HttpError(None, _)
            | Error::HttpError(Some(429 | 500..=599), _)
    )
}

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
                self.mark_transaction_failed(saga.id).await?;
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
    /// Uses a replay-first strategy: first checks whether the receive outputs
    /// were already persisted locally, then attempts to replay the original
    /// swap request (leveraging NUT-19 caching), and finally falls back to
    /// checking proof states and querying `/restore`.
    async fn recover_or_compensate_receive(
        &self,
        saga_id: &uuid::Uuid,
        data: &ReceiveOperationData,
    ) -> Result<RecoveryAction, Error> {
        let pending_proofs = self.localstore.get_reserved_proofs(saga_id).await?;

        if !pending_proofs.is_empty() {
            self.ensure_pending_receive_transaction(saga_id, data, &pending_proofs)
                .await?;
        } else {
            let transaction_id = TransactionId::from_saga_id(*saga_id);
            if let Some(transaction) = self.localstore.get_transaction(transaction_id).await? {
                let action = match transaction.status {
                    TransactionStatus::Completed => Some(RecoveryAction::Recovered),
                    TransactionStatus::Failed => Some(RecoveryAction::Compensated),
                    TransactionStatus::Pending => None,
                };
                if let Some(action) = action {
                    tracing::warn!(
                        "No pending proofs found for receive saga {} with terminal transaction ({}) - cleaning up orphaned saga",
                        saga_id,
                        transaction.status
                    );
                    self.localstore.delete_saga(saga_id).await?;
                    return Ok(action);
                }
            }
        }

        if self.has_persisted_receive_outputs(saga_id, data).await? {
            tracing::info!(
                "Receive saga {} - output proofs already in DB, finalizing",
                saga_id
            );
            if !pending_proofs.is_empty() {
                let input_ys: Vec<_> = pending_proofs.iter().map(|p| p.y).collect();
                self.localstore.update_proofs(vec![], input_ys).await?;
            }
            self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
                .await?;
            self.localstore.delete_saga(saga_id).await?;
            return Ok(RecoveryAction::Recovered);
        }

        if pending_proofs.is_empty() {
            tracing::warn!(
                "No pending proofs found for receive saga {} - attempting restore before finalizing",
                saga_id
            );
            return self
                .complete_receive_from_restore(saga_id, data, &pending_proofs)
                .await;
        }

        if let Some(new_proofs) = self
            .try_replay_swap_request(
                saga_id,
                "Receive",
                data.blinded_messages.as_deref(),
                data.counter_start,
                data.counter_end,
                &pending_proofs,
            )
            .await?
        {
            let input_ys: Vec<_> = pending_proofs.iter().map(|p| p.y).collect();
            self.localstore.update_proofs(new_proofs, input_ys).await?;
            self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
                .await?;
            self.localstore.delete_saga(saga_id).await?;
            return Ok(RecoveryAction::Recovered);
        }

        match self.are_proofs_spent(&pending_proofs).await {
            Ok(true) => {
                tracing::info!(
                    "Receive saga {} - input proofs spent, recovering outputs via /restore",
                    saga_id
                );
                self.complete_receive_from_restore(saga_id, data, &pending_proofs)
                    .await
            }
            Ok(false) => {
                tracing::info!(
                    "Receive saga {} - input proofs not spent, compensating",
                    saga_id
                );
                self.mark_transaction_failed(*saga_id).await?;
                self.compensate_receive(saga_id).await?;
                Ok(RecoveryAction::Compensated)
            }
            Err(e) => {
                tracing::warn!(
                    "Receive saga {} - can't check proof states ({}), skipping",
                    saga_id,
                    escape_log_value(&e)
                );
                Ok(RecoveryAction::Skipped)
            }
        }
    }

    /// Recreate the pending incoming transaction if a crash happened after the
    /// saga transitioned to `SwapRequested` and before the transaction row was
    /// written.
    async fn ensure_pending_receive_transaction(
        &self,
        saga_id: &uuid::Uuid,
        data: &ReceiveOperationData,
        pending_proofs: &[ProofInfo],
    ) -> Result<(), Error> {
        let transaction_id = TransactionId::from_saga_id(*saga_id);
        if self
            .localstore
            .get_transaction(transaction_id)
            .await?
            .is_some()
        {
            return Ok(());
        }

        let proof_ys: Vec<_> = pending_proofs.iter().map(|proof| proof.y).collect();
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
        .await
    }

    /// Return `true` when every expected output proof for this receive saga is
    /// already persisted in local storage.
    async fn has_persisted_receive_outputs(
        &self,
        saga_id: &uuid::Uuid,
        data: &ReceiveOperationData,
    ) -> Result<bool, Error> {
        let (blinded_messages, start, end) = match (
            data.blinded_messages.as_deref(),
            data.counter_start,
            data.counter_end,
        ) {
            (Some(messages), Some(start), Some(end)) if !messages.is_empty() => {
                (messages, start, end)
            }
            _ => return Ok(false),
        };

        let keyset_id = blinded_messages[0].keyset_id;
        if !blinded_messages
            .iter()
            .all(|output| output.keyset_id == keyset_id)
        {
            return Ok(false);
        }

        let premint_secrets = match PreMintSecrets::restore_batch(keyset_id, &self.seed, start, end)
        {
            Ok(secrets) => secrets,
            Err(_) => return Ok(false),
        };

        let premints_by_blinded_secret: HashMap<_, _> = premint_secrets
            .secrets
            .iter()
            .map(|premint| (premint.blinded_message.blinded_secret, premint))
            .collect();

        let mut expected_ys = Vec::with_capacity(blinded_messages.len());
        for output in blinded_messages {
            let premint = match premints_by_blinded_secret.get(&output.blinded_secret) {
                Some(premint) => premint,
                None => return Ok(false),
            };
            let y = match hash_to_curve(&premint.secret.to_bytes()) {
                Ok(y) => y,
                Err(_) => return Ok(false),
            };
            expected_ys.push(y);
        }

        let existing = self
            .localstore
            .get_proofs_by_ys(expected_ys.clone())
            .await?;
        let existing_ys: HashSet<_> = existing
            .into_iter()
            .filter(|proof| {
                proof.mint_url == self.mint_url
                    && proof.unit == self.unit
                    && proof.used_by_operation != Some(*saga_id)
            })
            .map(|proof| proof.y)
            .collect();

        Ok(expected_ys.iter().all(|y| existing_ys.contains(y)))
    }

    /// Complete a receive by restoring outputs from the mint.
    ///
    /// Only marks the incoming transaction `Completed` when the mint returns
    /// valid signatures covering every expected output. An empty restore
    /// response means the mint never signed this wallet's outputs because the
    /// inputs were spent elsewhere, so the transaction is marked `Failed` and
    /// compensated. When restore is unavailable, the saga and pending
    /// transaction remain intact for a later recovery pass.
    async fn complete_receive_from_restore(
        &self,
        saga_id: &uuid::Uuid,
        data: &ReceiveOperationData,
        pending_proofs: &[ProofInfo],
    ) -> Result<RecoveryAction, Error> {
        let recovery_result = match self
            .restore_outputs_with_result(
                saga_id,
                "Receive",
                data.blinded_messages.as_deref(),
                data.counter_start,
                data.counter_end,
                OutputRecoveryMode::CompleteOrEmpty,
            )
            .await
        {
            Ok(result) => result,
            Err(e) if is_transient_mint_error(&e) => {
                tracing::warn!(
                    "Receive saga {} - restore endpoint unavailable ({}), skipping",
                    saga_id,
                    escape_log_value(&e)
                );
                return Ok(RecoveryAction::Skipped);
            }
            Err(e) => return Err(e),
        };

        let input_ys: Vec<_> = pending_proofs.iter().map(|p| p.y).collect();

        match recovery_result {
            OutputRecoveryResult::Restored(proofs) => {
                if !self
                    .persist_restored_receive_outputs(saga_id, proofs, input_ys)
                    .await?
                {
                    return Ok(RecoveryAction::Skipped);
                }
                self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
                    .await?;
                self.localstore.delete_saga(saga_id).await?;
                Ok(RecoveryAction::Recovered)
            }
            OutputRecoveryResult::EmptyResponse => {
                tracing::warn!(
                    "Receive saga {} - mint returned no signatures for outputs; \
                     input proofs were spent elsewhere, compensating",
                    saga_id
                );
                self.mark_transaction_failed(*saga_id).await?;
                if !input_ys.is_empty() {
                    self.localstore.update_proofs(vec![], input_ys).await?;
                }
                self.localstore.delete_saga(saga_id).await?;
                Ok(RecoveryAction::Compensated)
            }
            OutputRecoveryResult::Unavailable => {
                tracing::warn!(
                    "Receive saga {} - output recovery is unavailable, keeping it pending",
                    saga_id
                );
                Ok(RecoveryAction::Skipped)
            }
        }
    }

    /// Reconcile restored receive outputs with the mint's current proof states
    /// and local wallet state before persisting them.
    ///
    /// Follows [`Wallet::restore_with_opts`]:
    /// - Queries the mint via NUT-07 so already-spent outputs are never
    ///   re-inserted as spendable balance.
    /// - Preserves any proof already stored locally (including `State::Reserved`
    ///   and its `used_by_operation` owner) instead of overwriting it.
    /// - Only inserts missing outputs that the mint reports `Unspent` or
    ///   `Pending`, using the mint-reported state.
    /// - Releases unowned local `Pending` proofs once the mint reports them
    ///   `Unspent`.
    ///
    /// Returns `Ok(true)` when reconciled and persisted, or `Ok(false)` when
    /// the mint state check encountered a transient error and recovery should
    /// be skipped for retry.
    async fn persist_restored_receive_outputs(
        &self,
        saga_id: &uuid::Uuid,
        proofs: Vec<ProofInfo>,
        input_ys: Vec<PublicKey>,
    ) -> Result<bool, Error> {
        let raw_proofs: Proofs = proofs.iter().map(|p| p.proof.clone()).collect();
        let states = match self.check_proofs_spent(raw_proofs).await {
            Ok(states) => states,
            Err(e) if is_transient_mint_error(&e) => {
                tracing::warn!(
                    "Receive saga {} - can't check restored output proof states ({}), skipping",
                    saga_id,
                    escape_log_value(&e)
                );
                return Ok(false);
            }
            Err(e) => return Err(e),
        };

        // The state of a proof the wallet already stores belongs to the
        // operation using it. The mint reporting it unspent does not mean
        // that operation is over, so only add proofs we don't have. A pending
        // proof no operation owns has nothing to wait for, so it becomes
        // unspent again once the mint says so. Spent ones were already removed
        // by `check_proofs_spent`.
        let stored_proofs = self
            .localstore
            .get_proofs_by_ys(states.iter().map(|state| state.y).collect())
            .await?;
        let known_ys: HashSet<_> = stored_proofs
            .iter()
            .map(|proof_info| proof_info.y)
            .collect();
        let unowned_pending_ys: HashSet<_> = stored_proofs
            .iter()
            .filter(|proof_info| {
                proof_info.state == State::Pending && proof_info.used_by_operation.is_none()
            })
            .map(|proof_info| proof_info.y)
            .collect();
        let released_ys: Vec<_> = states
            .iter()
            .filter(|state| state.state == State::Unspent && unowned_pending_ys.contains(&state.y))
            .map(|state| state.y)
            .collect();

        let mut proofs_to_add = Vec::new();
        for (mut proof_info, state) in proofs.into_iter().zip(states) {
            match state.state {
                State::Spent => {}
                State::Unspent | State::Pending => {
                    if !known_ys.contains(&proof_info.y) {
                        proof_info.state = state.state;
                        proofs_to_add.push(proof_info);
                    }
                }
                other => {
                    return Err(Error::InvalidMintResponse(format!(
                        "unexpected proof state from mint: {other}"
                    )));
                }
            }
        }

        if !proofs_to_add.is_empty() || !input_ys.is_empty() {
            self.localstore
                .update_proofs(proofs_to_add, input_ys)
                .await?;
        }

        if !released_ys.is_empty() {
            self.localstore
                .update_proofs_state(released_ys, State::Unspent)
                .await?;
        }

        Ok(true)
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

    use cdk_common::amount::{FeeAndAmounts, SplitTarget};
    use cdk_common::nuts::{
        BlindSignature, CheckStateResponse, CurrencyUnit, ProofState, RestoreResponse, State,
    };
    use cdk_common::wallet::{
        OperationData, ProofInfo, ReceiveOperationData, ReceiveSagaState, Transaction,
        TransactionDirection, TransactionId, TransactionStatus, WalletSaga, WalletSagaState,
    };
    use cdk_common::Amount;

    use crate::dhke::{construct_proofs, sign_message};
    use crate::nuts::PreMintSecrets;
    use crate::wallet::recovery::RecoveryAction;
    use crate::wallet::saga::test_utils::{
        create_test_db, test_keyset_id, test_mint_url, test_proof_info,
    };
    use crate::wallet::test_utils::{create_test_wallet_with_mock, MockMintConnector};
    use crate::Error;

    fn sign_blinded_messages(
        mock_client: &MockMintConnector,
        keyset_id: cdk_common::nuts::Id,
        outputs: &[cdk_common::BlindedMessage],
    ) -> Vec<BlindSignature> {
        let mint_keys = mock_client.mint_signing_keys.lock().unwrap();
        let mint_keys = mint_keys.as_ref().unwrap();
        outputs
            .iter()
            .map(|output| BlindSignature {
                amount: output.amount,
                keyset_id,
                c: sign_message(&mint_keys[&output.amount], &output.blinded_secret).unwrap(),
                dleq: None,
            })
            .collect()
    }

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
        for (status, expected_action) in [
            (TransactionStatus::Failed, RecoveryAction::Compensated),
            (TransactionStatus::Completed, RecoveryAction::Recovered),
        ] {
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
                status,
            })
            .await
            .unwrap();

            let wallet =
                create_test_wallet_with_mock(db.clone(), Arc::new(MockMintConnector::new())).await;
            let action = wallet
                .resume_receive_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
                .await
                .expect("orphaned saga should be cleaned up");

            assert_eq!(action, expected_action);
            assert!(db.get_saga(&saga_id).await.unwrap().is_none());
            let transactions = db.list_transactions(None, None, None).await.unwrap();
            assert_eq!(transactions.len(), 1);
            assert_eq!(transactions[0].status, status);
        }
    }

    #[tokio::test]
    async fn test_recover_receive_swap_requested_replay_succeeds() {
        // Mock: check_state returns Unspent when replay cannot run -> compensated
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

        // Mock: check_state returns Unspent (swap hasn't happened yet)
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Unspent, // Not spent yet
                witness: None,
            }],
        }));
        mock_client.set_post_swap_response(Ok(crate::nuts::SwapResponse { signatures: vec![] }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_receive_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await;

        // Verify compensation
        assert!(result.is_ok());
        let recovery_action = result.unwrap();
        assert_eq!(recovery_action, RecoveryAction::Compensated);

        // Saga should be deleted
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        // Proof should be removed (compensation deletes pending proofs)
        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert!(proofs.is_empty());

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Failed);
    }

    #[tokio::test]
    async fn test_recover_receive_swap_requested_proofs_spent() {
        // Mock: check_state returns Spent, restore returns valid signatures -> recovered
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let keyset_id = mock_client.keysets.lock().unwrap()[0].id;
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let amount = Amount::from(13);
        let premints = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            amount,
            &SplitTarget::None,
            &FeeAndAmounts::from((0, vec![1, 2, 4, 8])),
        )
        .unwrap();
        let outputs = premints.blinded_messages();
        let output_count = outputs.len() as u32;
        let signatures = sign_blinded_messages(&mock_client, keyset_id, &outputs);

        let mut proof_info = test_proof_info(keyset_id, 13, mint_url.clone(), State::Pending);
        proof_info.used_by_operation = Some(saga_id);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            amount,
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: Some(0),
                counter_end: Some(output_count),
                amount: Some(amount),
                blinded_messages: Some(outputs.clone()),
            }),
        );
        db.add_saga(saga).await.unwrap();

        mock_client.set_post_swap_response(Err(Error::TokenAlreadySpent));
        mock_client.set_proof_state(proof_y, State::Spent);
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs,
            signatures,
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert_eq!(report.compensated, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.failed, 0);

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        assert!(db.get_reserved_proofs(&saga_id).await.unwrap().is_empty());
        assert_eq!(wallet.total_balance().await.unwrap(), amount);

        let proofs = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), output_count as usize);

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Completed);
    }

    #[tokio::test]
    async fn test_recover_receive_empty_restore_marks_transaction_failed_and_compensates() {
        // Inputs are spent at the mint, but /restore returns no signatures for
        // this wallet's outputs -> token was spent elsewhere.
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let keyset_id = mock_client.keysets.lock().unwrap()[0].id;
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let amount = Amount::from(13);
        let premints = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            amount,
            &SplitTarget::None,
            &FeeAndAmounts::from((0, vec![1, 2, 4, 8])),
        )
        .unwrap();
        let outputs = premints.blinded_messages();
        let output_count = outputs.len() as u32;

        let mut proof_info = test_proof_info(keyset_id, 13, mint_url.clone(), State::Pending);
        proof_info.used_by_operation = Some(saga_id);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            amount,
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: Some(0),
                counter_end: Some(output_count),
                amount: Some(amount),
                blinded_messages: Some(outputs),
            }),
        );
        db.add_saga(saga).await.unwrap();
        db.add_transaction(Transaction {
            mint_url,
            direction: TransactionDirection::Incoming,
            amount,
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![proof_y],
            timestamp: 1,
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

        mock_client.set_post_swap_response(Err(Error::TokenAlreadySpent));
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Spent,
                witness: None,
            }],
        }));
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs: vec![],
            signatures: vec![],
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.compensated, 1);
        assert_eq!(report.recovered, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.failed, 0);

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        assert!(db
            .get_proofs(None, None, None, None)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);

        let transaction = db
            .get_transaction(TransactionId::from_saga_id(saga_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(transaction.status, TransactionStatus::Failed);
    }

    #[tokio::test]
    async fn test_recover_receive_unavailable_restore_skips_and_retries() {
        for restore_error in [
            Error::Timeout,
            Error::Busy,
            Error::HttpError(Some(503), "Service Unavailable".to_string()),
            Error::HttpError(None, "connection refused".to_string()),
            Error::HttpError(Some(404), "Not Found".to_string()),
            Error::HttpError(Some(429), "Too Many Requests".to_string()),
        ] {
            let db = create_test_db().await;
            let mint_url = test_mint_url();
            let saga_id = uuid::Uuid::new_v4();

            let mock_client = Arc::new(MockMintConnector::new());
            mock_client.enable_mint_signing();
            let keyset_id = mock_client.keysets.lock().unwrap()[0].id;
            let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

            let amount = Amount::from(13);
            let premints = PreMintSecrets::from_seed(
                keyset_id,
                0,
                &wallet.seed,
                amount,
                &SplitTarget::None,
                &FeeAndAmounts::from((0, vec![1, 2, 4, 8])),
            )
            .unwrap();
            let outputs = premints.blinded_messages();
            let output_count = outputs.len() as u32;
            let signatures = sign_blinded_messages(&mock_client, keyset_id, &outputs);

            let mut proof_info = test_proof_info(keyset_id, 13, mint_url.clone(), State::Pending);
            proof_info.used_by_operation = Some(saga_id);
            let proof_y = proof_info.y;
            db.update_proofs(vec![proof_info], vec![]).await.unwrap();

            let saga = WalletSaga::new(
                saga_id,
                WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
                amount,
                mint_url.clone(),
                CurrencyUnit::Sat,
                OperationData::Receive(ReceiveOperationData {
                    token: Some("test_token".to_string()),
                    counter_start: Some(0),
                    counter_end: Some(output_count),
                    amount: Some(amount),
                    blinded_messages: Some(outputs.clone()),
                }),
            );
            db.add_saga(saga).await.unwrap();
            db.add_transaction(Transaction {
                mint_url,
                direction: TransactionDirection::Incoming,
                amount,
                fee: Amount::ZERO,
                unit: CurrencyUnit::Sat,
                ys: vec![proof_y],
                timestamp: 1,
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

            // First recovery pass: restore endpoint is unavailable
            mock_client.set_post_swap_response(Err(Error::TokenAlreadySpent));
            mock_client.set_proof_state(proof_y, State::Spent);
            mock_client._set_restore_response(Err(restore_error));

            let first_report = wallet.recover_incomplete_sagas().await.unwrap();
            assert_eq!(first_report.skipped, 1);
            assert_eq!(first_report.recovered, 0);
            assert_eq!(first_report.compensated, 0);
            assert_eq!(first_report.failed, 0);
            assert!(db.get_saga(&saga_id).await.unwrap().is_some());
            assert_eq!(db.get_reserved_proofs(&saga_id).await.unwrap().len(), 1);
            let tx = db
                .get_transaction(TransactionId::from_saga_id(saga_id))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(tx.status, TransactionStatus::Pending);

            // Second recovery pass: restore succeeds
            mock_client.set_post_swap_response(Err(Error::TokenAlreadySpent));
            mock_client._set_restore_response(Ok(RestoreResponse {
                outputs,
                signatures,
            }));

            let second_report = wallet.recover_incomplete_sagas().await.unwrap();
            assert_eq!(second_report.recovered, 1);
            assert_eq!(second_report.compensated, 0);
            assert_eq!(second_report.skipped, 0);
            assert_eq!(second_report.failed, 0);
            assert!(db.get_saga(&saga_id).await.unwrap().is_none());
            assert_eq!(wallet.total_balance().await.unwrap(), amount);

            let tx = db
                .get_transaction(TransactionId::from_saga_id(saga_id))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(tx.status, TransactionStatus::Completed);
        }
    }

    #[tokio::test]
    async fn test_recover_receive_missing_recovery_data_skips_instead_of_completing() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let mut proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Pending);
        proof_info.used_by_operation = Some(saga_id);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            Amount::from(100),
            mint_url,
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

        assert_eq!(report.skipped, 1);
        assert_eq!(report.recovered, 0);
        assert_eq!(report.compensated, 0);
        assert_eq!(report.failed, 0);
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());

        let tx = db
            .get_transaction(TransactionId::from_saga_id(saga_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tx.status, TransactionStatus::Pending);
    }

    #[tokio::test]
    async fn test_recover_receive_idempotent_when_outputs_already_persisted() {
        for keep_pending_input in [false, true] {
            let db = create_test_db().await;
            let mint_url = test_mint_url();
            let saga_id = uuid::Uuid::new_v4();

            let mock_client = Arc::new(MockMintConnector::new());
            mock_client.enable_mint_signing();
            let keyset_id = mock_client.keysets.lock().unwrap()[0].id;
            let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

            let amount = Amount::from(13);
            let premints = PreMintSecrets::from_seed(
                keyset_id,
                0,
                &wallet.seed,
                amount,
                &SplitTarget::None,
                &FeeAndAmounts::from((0, vec![1, 2, 4, 8])),
            )
            .unwrap();
            let outputs = premints.blinded_messages();
            let output_count = outputs.len() as u32;
            let signatures = sign_blinded_messages(&mock_client, keyset_id, &outputs);
            let keys = wallet.keyset(keyset_id).await.unwrap().keys;
            let proofs =
                construct_proofs(signatures, premints.rs(), premints.secrets(), &keys).unwrap();
            let mut persisted_infos: Vec<_> = proofs
                .into_iter()
                .map(|proof| {
                    ProofInfo::new(proof, mint_url.clone(), State::Unspent, CurrencyUnit::Sat)
                        .unwrap()
                })
                .collect();
            let first_output_y = persisted_infos[0].y;
            if keep_pending_input {
                // Verify recovery does not reset already-spent output proofs back to Unspent.
                persisted_infos[0].state = State::Spent;
            }
            let expected_balance = if keep_pending_input {
                amount - persisted_infos[0].proof.amount
            } else {
                amount
            };
            db.update_proofs(persisted_infos, vec![]).await.unwrap();

            let mut input_info = test_proof_info(keyset_id, 13, mint_url.clone(), State::Pending);
            input_info.used_by_operation = Some(saga_id);
            let input_y = input_info.y;
            if keep_pending_input {
                db.update_proofs(vec![input_info], vec![]).await.unwrap();
            }

            let saga = WalletSaga::new(
                saga_id,
                WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
                amount,
                mint_url.clone(),
                CurrencyUnit::Sat,
                OperationData::Receive(ReceiveOperationData {
                    token: Some("test_token".to_string()),
                    counter_start: Some(0),
                    counter_end: Some(output_count),
                    amount: Some(amount),
                    blinded_messages: Some(outputs),
                }),
            );
            db.add_saga(saga).await.unwrap();
            db.add_transaction(Transaction {
                mint_url,
                direction: TransactionDirection::Incoming,
                amount,
                fee: Amount::ZERO,
                unit: CurrencyUnit::Sat,
                ys: vec![input_y],
                timestamp: 1,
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

            // No mock mint responses configured: recovery completes from persisted DB outputs.
            let report = wallet.recover_incomplete_sagas().await.unwrap();
            assert_eq!(report.recovered, 1);
            assert_eq!(report.compensated, 0);
            assert_eq!(report.skipped, 0);
            assert_eq!(report.failed, 0);

            assert!(db.get_saga(&saga_id).await.unwrap().is_none());
            assert!(db.get_proofs_by_ys(vec![input_y]).await.unwrap().is_empty());
            assert_eq!(wallet.total_balance().await.unwrap(), expected_balance);

            if keep_pending_input {
                let first_output = db.get_proofs_by_ys(vec![first_output_y]).await.unwrap();
                assert_eq!(first_output.len(), 1);
                assert_eq!(first_output[0].state, State::Spent);
            }

            let tx = db
                .get_transaction(TransactionId::from_saga_id(saga_id))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(tx.status, TransactionStatus::Completed);
        }
    }

    #[tokio::test]
    async fn test_recover_receive_orphaned_pending_saga_without_outputs_marks_failed_on_empty_restore(
    ) {
        // When a duplicate receive attempt overwrote `used_by_operation` on the
        // input proof, the earlier saga has no reserved proofs left. Recovery
        // must verify via /restore rather than blindly marking Completed.
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let keyset_id = mock_client.keysets.lock().unwrap()[0].id;
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let amount = Amount::from(13);
        let premints = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            amount,
            &SplitTarget::None,
            &FeeAndAmounts::from((0, vec![1, 2, 4, 8])),
        )
        .unwrap();
        let outputs = premints.blinded_messages();
        let output_count = outputs.len() as u32;

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            amount,
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: Some(0),
                counter_end: Some(output_count),
                amount: Some(amount),
                blinded_messages: Some(outputs),
            }),
        );
        db.add_saga(saga).await.unwrap();
        db.add_transaction(Transaction {
            mint_url,
            direction: TransactionDirection::Incoming,
            amount,
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![],
            timestamp: 1,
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

        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs: vec![],
            signatures: vec![],
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.compensated, 1);
        assert_eq!(report.recovered, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.failed, 0);

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);
        let tx = db
            .get_transaction(TransactionId::from_saga_id(saga_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tx.status, TransactionStatus::Failed);
    }

    #[tokio::test]
    async fn test_recover_receive_does_not_reinsert_spent_restored_outputs() {
        // Crash after outputs were persisted and inputs deleted, before the
        // transaction was marked Completed; the outputs were subsequently spent
        // and deleted locally by check_proofs_spent. Recovery restores via
        // /restore, sees all outputs are Spent at the mint, marks the receive
        // Completed, and adds zero spendable balance.
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let keyset_id = mock_client.keysets.lock().unwrap()[0].id;
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let amount = Amount::from(13);
        let premints = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            amount,
            &SplitTarget::None,
            &FeeAndAmounts::from((0, vec![1, 2, 4, 8])),
        )
        .unwrap();
        let outputs = premints.blinded_messages();
        let output_count = outputs.len() as u32;
        let signatures = sign_blinded_messages(&mock_client, keyset_id, &outputs);
        let keys = wallet.keyset(keyset_id).await.unwrap().keys;
        let proofs =
            construct_proofs(signatures.clone(), premints.rs(), premints.secrets(), &keys).unwrap();
        for proof in &proofs {
            mock_client.set_proof_state(proof.y().unwrap(), State::Spent);
        }

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            amount,
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: Some(0),
                counter_end: Some(output_count),
                amount: Some(amount),
                blinded_messages: Some(outputs.clone()),
            }),
        );
        db.add_saga(saga).await.unwrap();
        db.add_transaction(Transaction {
            mint_url,
            direction: TransactionDirection::Incoming,
            amount,
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![],
            timestamp: 1,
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

        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs,
            signatures,
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert_eq!(report.compensated, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.failed, 0);

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);
        assert!(db
            .get_proofs(None, None, None, None)
            .await
            .unwrap()
            .is_empty());

        let tx = db
            .get_transaction(TransactionId::from_saga_id(saga_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tx.status, TransactionStatus::Completed);
    }

    #[tokio::test]
    async fn test_recover_receive_preserves_reserved_proof_and_restores_missing_outputs() {
        // Partially stored output set:
        // - output[0] (1 sat): locally stored and reserved by a send operation
        // - output[1] (2 sats): missing locally, Unspent at mint -> must be added as Unspent
        // - output[2] (4 sats): missing locally, Pending at mint -> must be added as Pending
        // - output[3] (8 sats): missing locally, Spent at mint -> must NOT be added
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();
        let send_operation_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let keyset_id = mock_client.keysets.lock().unwrap()[0].id;
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let amount = Amount::from(15);
        let premints = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            amount,
            &SplitTarget::None,
            &FeeAndAmounts::from((0, vec![1, 2, 4, 8])),
        )
        .unwrap();
        let outputs = premints.blinded_messages();
        let output_count = outputs.len() as u32;
        assert_eq!(output_count, 4);
        let signatures = sign_blinded_messages(&mock_client, keyset_id, &outputs);
        let keys = wallet.keyset(keyset_id).await.unwrap().keys;
        let proofs =
            construct_proofs(signatures.clone(), premints.rs(), premints.secrets(), &keys).unwrap();
        let ys: Vec<_> = proofs.iter().map(|proof| proof.y().unwrap()).collect();

        // Persist only output[0] and reserve it for a separate send operation.
        let reserved_info = ProofInfo::new(
            proofs[0].clone(),
            mint_url.clone(),
            State::Unspent,
            CurrencyUnit::Sat,
        )
        .unwrap();
        db.update_proofs(vec![reserved_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![ys[0]], &send_operation_id)
            .await
            .unwrap();

        mock_client.set_proof_state(ys[0], State::Unspent);
        mock_client.set_proof_state(ys[1], State::Unspent);
        mock_client.set_proof_state(ys[2], State::Pending);
        mock_client.set_proof_state(ys[3], State::Spent);

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            amount,
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: Some(0),
                counter_end: Some(output_count),
                amount: Some(amount),
                blinded_messages: Some(outputs.clone()),
            }),
        );
        db.add_saga(saga).await.unwrap();
        db.add_transaction(Transaction {
            mint_url,
            direction: TransactionDirection::Incoming,
            amount,
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![],
            timestamp: 1,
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

        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs,
            signatures,
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert_eq!(report.compensated, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.failed, 0);

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        // Reserved proof retains State::Reserved and its send operation owner.
        let reserved = db.get_proofs_by_ys(vec![ys[0]]).await.unwrap();
        assert_eq!(reserved.len(), 1);
        assert_eq!(reserved[0].state, State::Reserved);
        assert_eq!(reserved[0].used_by_operation, Some(send_operation_id));

        // Missing Unspent proof is added as Unspent.
        let added_unspent = db.get_proofs_by_ys(vec![ys[1]]).await.unwrap();
        assert_eq!(added_unspent.len(), 1);
        assert_eq!(added_unspent[0].state, State::Unspent);
        assert_eq!(added_unspent[0].used_by_operation, None);

        // Missing Pending proof is added as Pending.
        let added_pending = db.get_proofs_by_ys(vec![ys[2]]).await.unwrap();
        assert_eq!(added_pending.len(), 1);
        assert_eq!(added_pending[0].state, State::Pending);
        assert_eq!(added_pending[0].used_by_operation, None);

        // Missing Spent proof is NOT added.
        assert!(db.get_proofs_by_ys(vec![ys[3]]).await.unwrap().is_empty());

        // Spendable balance counts only the newly added Unspent output.
        assert_eq!(wallet.total_balance().await.unwrap(), proofs[1].amount);

        let tx = db
            .get_transaction(TransactionId::from_saga_id(saga_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tx.status, TransactionStatus::Completed);
    }

    #[tokio::test]
    async fn test_recover_receive_releases_unowned_pending_and_skips_transient_check_state() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let keyset_id = mock_client.keysets.lock().unwrap()[0].id;
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let amount = Amount::from(3);
        let premints = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            amount,
            &SplitTarget::None,
            &FeeAndAmounts::from((0, vec![1, 2, 4, 8])),
        )
        .unwrap();
        let outputs = premints.blinded_messages();
        let output_count = outputs.len() as u32;
        assert_eq!(output_count, 2);
        let signatures = sign_blinded_messages(&mock_client, keyset_id, &outputs);
        let keys = wallet.keyset(keyset_id).await.unwrap().keys;
        let proofs =
            construct_proofs(signatures.clone(), premints.rs(), premints.secrets(), &keys).unwrap();
        let ys: Vec<_> = proofs.iter().map(|proof| proof.y().unwrap()).collect();

        // Store output[0] locally as an unowned Pending proof; output[1] is missing.
        let unowned_pending = ProofInfo::new(
            proofs[0].clone(),
            mint_url.clone(),
            State::Pending,
            CurrencyUnit::Sat,
        )
        .unwrap();
        db.update_proofs(vec![unowned_pending], vec![])
            .await
            .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            amount,
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: Some("test_token".to_string()),
                counter_start: Some(0),
                counter_end: Some(output_count),
                amount: Some(amount),
                blinded_messages: Some(outputs.clone()),
            }),
        );
        db.add_saga(saga).await.unwrap();
        db.add_transaction(Transaction {
            mint_url,
            direction: TransactionDirection::Incoming,
            amount,
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![],
            timestamp: 1,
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

        // First pass: /restore succeeds, but /checkstate fails transiently -> Skipped.
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs: outputs.clone(),
            signatures: signatures.clone(),
        }));
        mock_client.set_check_state_response(Err(Error::Timeout));

        let first_report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(first_report.skipped, 1);
        assert_eq!(first_report.recovered, 0);
        assert_eq!(first_report.failed, 0);
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
        assert!(db.get_proofs_by_ys(vec![ys[1]]).await.unwrap().is_empty());
        assert_eq!(
            db.get_proofs_by_ys(vec![ys[0]]).await.unwrap()[0].state,
            State::Pending
        );

        // Second pass: /checkstate reports both Unspent -> missing output added and unowned pending released.
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs,
            signatures,
        }));
        mock_client.set_proof_state(ys[0], State::Unspent);
        mock_client.set_proof_state(ys[1], State::Unspent);

        let second_report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(second_report.recovered, 1);
        assert_eq!(second_report.skipped, 0);
        assert_eq!(second_report.failed, 0);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        assert_eq!(wallet.total_balance().await.unwrap(), amount);
        assert_eq!(
            db.get_proofs_by_ys(vec![ys[0]]).await.unwrap()[0].state,
            State::Unspent
        );
        assert_eq!(
            db.get_proofs_by_ys(vec![ys[1]]).await.unwrap()[0].state,
            State::Unspent
        );
    }
}
