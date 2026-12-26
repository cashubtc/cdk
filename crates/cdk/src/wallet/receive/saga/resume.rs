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
//!
//! Either way, only outputs that the wallet doesn't store and the mint reports
//! unspent are stored.

use std::collections::{HashMap, HashSet};

use cdk_common::wallet::{
    OperationData, ProofInfo, ReceiveOperationData, ReceiveSagaState, Transaction,
    TransactionDirection, TransactionId, TransactionStatus, WalletSaga,
};
use cdk_common::{Amount, ProofsMethods};
use tracing::instrument;

use crate::dhke::hash_to_curve;
use crate::nuts::{PreMintSecrets, PublicKey, State};
use crate::util::unix_time;
use crate::wallet::receive::saga::compensation::RemovePendingProofs;
use crate::wallet::recovery::{
    MintProofsState, OutputRecoveryMode, OutputRecoveryResult, RecoveryAction, RecoveryHelpers,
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
    /// were already persisted locally, then asks the mint which of the missing
    /// ones are unspent, attempts to replay the original swap request
    /// (leveraging NUT-19 caching), and finally falls back to checking the
    /// input states and querying `/restore`.
    async fn recover_or_compensate_receive(
        &self,
        saga_id: &uuid::Uuid,
        data: &ReceiveOperationData,
    ) -> Result<RecoveryAction, Error> {
        let pending_proofs = self.localstore.get_reserved_proofs(saga_id).await?;

        if !pending_proofs.is_empty() {
            self.ensure_pending_receive_transaction(saga_id, data, &pending_proofs)
                .await?;
        }

        let missing_output_ys = self.missing_receive_outputs(saga_id, data).await?;
        if missing_output_ys.as_ref().is_some_and(Vec::is_empty) {
            tracing::info!(
                "Receive saga {} - output proofs already in DB, finalizing",
                saga_id
            );
            return self
                .finalize_receive(saga_id, vec![], &pending_proofs)
                .await;
        }

        let transaction_id = TransactionId::from_saga_id(*saga_id);
        if let Some(transaction) = self.localstore.get_transaction(transaction_id).await? {
            // A settled transaction means an earlier run stopped before it
            // finished cleaning up. Don't retry the swap: its result could no
            // longer be recorded on the transaction.
            let action = match transaction.status {
                TransactionStatus::Pending => None,
                TransactionStatus::Completed => Some(RecoveryAction::Recovered),
                TransactionStatus::Failed => Some(RecoveryAction::Compensated),
            };
            if let Some(action) = action {
                tracing::warn!(
                    "Receive saga {} has a terminal transaction ({}) - cleaning up",
                    saga_id,
                    transaction.status
                );
                self.compensate_receive(saga_id).await?;
                return Ok(action);
            }
        }

        // The wallet deletes spent proofs, so a missing output may have been
        // stored and spent since. Ask before the replay: that may be what
        // executes the swap, and its signatures must not be lost because this
        // request failed.
        let unspent_output_ys = match missing_output_ys {
            Some(ys) => match self.unspent_receive_outputs(saga_id, &ys).await {
                Some(unspent_ys) if unspent_ys.is_empty() => {
                    tracing::info!(
                        "Receive saga {} - missing output proofs are spent, finalizing",
                        saga_id
                    );
                    return self
                        .finalize_receive(saga_id, vec![], &pending_proofs)
                        .await;
                }
                Some(unspent_ys) => unspent_ys,
                None => return Ok(RecoveryAction::Skipped),
            },
            None => HashSet::new(),
        };

        if let Some(mut new_proofs) = self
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
            new_proofs.retain(|proof| unspent_output_ys.contains(&proof.y));
            return self
                .finalize_receive(saga_id, new_proofs, &pending_proofs)
                .await;
        }

        let input_ys = self.receive_input_ys(saga_id).await?;
        if input_ys.is_empty() {
            tracing::warn!(
                "Receive saga {} - no record of the inputs, attempting restore",
                saga_id
            );
            return self
                .complete_receive_from_restore(
                    saga_id,
                    data,
                    &pending_proofs,
                    &unspent_output_ys,
                    RecoveryAction::Compensated,
                )
                .await;
        }

        // Check the inputs before asking for the outputs. In the other order, a
        // swap that settles between the two requests looks spent elsewhere.
        match self.mint_proofs_state(input_ys).await {
            Ok(MintProofsState::Spent) => {
                tracing::info!(
                    "Receive saga {} - input proofs spent, recovering outputs via /restore",
                    saga_id
                );
                self.complete_receive_from_restore(
                    saga_id,
                    data,
                    &pending_proofs,
                    &unspent_output_ys,
                    RecoveryAction::SpentElsewhere,
                )
                .await
            }
            Ok(MintProofsState::Pending) => {
                tracing::info!(
                    "Receive saga {} - input proofs pending at the mint, skipping",
                    saga_id
                );
                Ok(RecoveryAction::Skipped)
            }
            Ok(MintProofsState::NotSpent) => {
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

    /// Ys of the outputs of this receive saga that the wallet doesn't store.
    ///
    /// Returns `None` if the outputs can't be derived from the saga. Neither the
    /// replay nor `/restore` can construct proofs then.
    async fn missing_receive_outputs(
        &self,
        saga_id: &uuid::Uuid,
        data: &ReceiveOperationData,
    ) -> Result<Option<Vec<PublicKey>>, Error> {
        let (blinded_messages, start, end) = match (
            data.blinded_messages.as_deref(),
            data.counter_start,
            data.counter_end,
        ) {
            (Some(messages), Some(start), Some(end)) if !messages.is_empty() => {
                (messages, start, end)
            }
            _ => return Ok(None),
        };

        let keyset_id = blinded_messages[0].keyset_id;
        if !blinded_messages
            .iter()
            .all(|output| output.keyset_id == keyset_id)
        {
            return Ok(None);
        }

        let premint_secrets = match PreMintSecrets::restore_batch(keyset_id, &self.seed, start, end)
        {
            Ok(secrets) => secrets,
            Err(_) => return Ok(None),
        };

        let premints_by_blinded_secret: HashMap<_, _> = premint_secrets
            .secrets
            .iter()
            .map(|premint| (premint.blinded_message.blinded_secret, premint))
            .collect();

        let mut output_ys = Vec::with_capacity(blinded_messages.len());
        for output in blinded_messages {
            let premint = match premints_by_blinded_secret.get(&output.blinded_secret) {
                Some(premint) => premint,
                None => return Ok(None),
            };
            let y = match hash_to_curve(&premint.secret.to_bytes()) {
                Ok(y) => y,
                Err(_) => return Ok(None),
            };
            output_ys.push(y);
        }

        let stored_ys: HashSet<_> = self
            .localstore
            .get_proofs_by_ys(output_ys.clone())
            .await?
            .into_iter()
            .filter(|proof| {
                proof.mint_url == self.mint_url
                    && proof.unit == self.unit
                    && proof.used_by_operation != Some(*saga_id)
            })
            .map(|proof| proof.y)
            .collect();
        output_ys.retain(|y| !stored_ys.contains(y));

        Ok(Some(output_ys))
    }

    /// The given output Ys that the mint reports unspent.
    ///
    /// Returns `None` if that isn't settled, because the mint can't be asked or
    /// has a request in progress that uses one of the outputs.
    async fn unspent_receive_outputs(
        &self,
        saga_id: &uuid::Uuid,
        output_ys: &[PublicKey],
    ) -> Option<HashSet<PublicKey>> {
        let states = match self.mint_states_by_y(output_ys).await {
            Ok(states) => states,
            Err(e) => {
                tracing::warn!(
                    "Receive saga {} - can't check output states ({}), skipping",
                    saga_id,
                    escape_log_value(&e)
                );
                return None;
            }
        };

        let mut unspent_ys = HashSet::new();
        for (y, state) in states {
            match state {
                State::Spent => {}
                State::Unspent => {
                    unspent_ys.insert(y);
                }
                State::Pending | State::Reserved | State::PendingSpent => {
                    tracing::info!(
                        "Receive saga {} - output proofs pending at the mint, skipping",
                        saga_id
                    );
                    return None;
                }
            }
        }

        Some(unspent_ys)
    }

    /// Complete a receive by restoring outputs from the mint.
    ///
    /// Only marks the incoming transaction `Completed` when the mint returns
    /// valid signatures covering every expected output, of which it stores the
    /// ones in `unspent_output_ys`. An empty restore response means the mint
    /// never signed this wallet's outputs, so the transaction is marked
    /// `Failed`, the inputs are removed, and `empty_action` is returned. When
    /// restore is unavailable, the saga and pending transaction remain intact
    /// for a later recovery pass.
    async fn complete_receive_from_restore(
        &self,
        saga_id: &uuid::Uuid,
        data: &ReceiveOperationData,
        pending_proofs: &[ProofInfo],
        unspent_output_ys: &HashSet<PublicKey>,
        empty_action: RecoveryAction,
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
            Err(
                e @ (Error::Timeout
                | Error::Busy
                | Error::Internal
                | Error::ShuttingDown
                | Error::HttpError(None, _)
                | Error::HttpError(Some(500..=599), _)),
            ) => {
                tracing::warn!(
                    "Receive saga {} - restore endpoint unavailable ({}), skipping",
                    saga_id,
                    escape_log_value(&e)
                );
                return Ok(RecoveryAction::Skipped);
            }
            Err(e) => return Err(e),
        };

        match recovery_result {
            OutputRecoveryResult::Restored(mut proofs) => {
                proofs.retain(|proof| unspent_output_ys.contains(&proof.y));
                self.finalize_receive(saga_id, proofs, pending_proofs).await
            }
            OutputRecoveryResult::EmptyResponse => {
                tracing::warn!(
                    "Receive saga {} - mint returned no signatures for outputs, compensating",
                    saga_id
                );
                self.mark_transaction_failed(*saga_id).await?;
                let input_ys: Vec<_> = pending_proofs.iter().map(|p| p.y).collect();
                if !input_ys.is_empty() {
                    self.localstore.update_proofs(vec![], input_ys).await?;
                }
                self.localstore.delete_saga(saga_id).await?;
                Ok(empty_action)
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

    /// Store the new proofs, remove the inputs and complete the transaction.
    async fn finalize_receive(
        &self,
        saga_id: &uuid::Uuid,
        new_proofs: Vec<ProofInfo>,
        pending_proofs: &[ProofInfo],
    ) -> Result<RecoveryAction, Error> {
        let input_ys: Vec<_> = pending_proofs.iter().map(|p| p.y).collect();
        self.localstore.update_proofs(new_proofs, input_ys).await?;
        self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
            .await?;
        self.localstore.delete_saga(saga_id).await?;
        Ok(RecoveryAction::Recovered)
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
        OperationData, OperationKind, ProofInfo, ReceiveOperationData, ReceiveSagaState,
        Transaction, TransactionDirection, TransactionId, TransactionStatus, WalletSaga,
        WalletSagaState,
    };
    use cdk_common::Amount;

    use crate::dhke::{construct_proofs, hash_to_curve, sign_message};
    use crate::nuts::{PreMintSecrets, PublicKey};
    use crate::wallet::recovery::{RecoveredOperation, RecoveryAction, RecoveryOutcome};
    use crate::wallet::saga::test_utils::{
        create_test_db, test_keyset_id, test_mint_url, test_proof_info,
    };
    use crate::wallet::test_utils::{create_test_wallet_with_mock, MockMintConnector};
    use crate::{Error, Wallet};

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

        assert_eq!(action, RecoveryAction::Compensated);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Failed);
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
        mock_client.set_proof_state(proof_y, State::Spent);
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs: vec![],
            signatures: vec![],
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.compensated, 1);
        assert_eq!(report.recovered, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.failed, 0);
        assert_eq!(
            report.operations,
            vec![RecoveredOperation {
                operation_id: saga_id,
                kind: OperationKind::Receive,
                token: Some("test_token".to_string()),
                input_ys: vec![proof_y],
                outcome: RecoveryOutcome::SpentElsewhere,
            }]
        );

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
            mock_client.set_proof_state(proof_y, State::Spent);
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

        // The input that the other attempt took over.
        let input_y = test_proof_info(keyset_id, 13, test_mint_url(), State::Pending).y;
        mock_client.set_proof_state(input_y, State::Spent);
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

    /// A receive saga the mint signed nothing for is reported from its
    /// transaction and from what the mint says about the inputs, whether the
    /// inputs are still stored or only recorded on the transaction.
    #[tokio::test]
    async fn test_recover_receive_outcome_follows_transaction_and_inputs() {
        use TransactionStatus::{Completed, Failed, Pending};

        let states = |state| Some(vec![state]);
        let cases = [
            (
                Pending,
                states(State::Spent),
                RecoveryOutcome::SpentElsewhere,
                Failed,
            ),
            (
                Pending,
                states(State::Unspent),
                RecoveryOutcome::Compensated,
                Failed,
            ),
            // The swap may still settle, so the outcome is not known yet.
            (
                Pending,
                states(State::Pending),
                RecoveryOutcome::Skipped,
                Pending,
            ),
            // A response without the input says nothing about it.
            (Pending, Some(vec![]), RecoveryOutcome::Skipped, Pending),
            (Pending, None, RecoveryOutcome::Skipped, Pending),
            (
                Failed,
                states(State::Spent),
                RecoveryOutcome::Compensated,
                Failed,
            ),
            (
                Completed,
                states(State::Spent),
                RecoveryOutcome::Completed,
                Completed,
            ),
        ];
        for ((status, input_states, outcome, final_status), inputs_stored) in cases
            .into_iter()
            .flat_map(|case| [(case.clone(), false), (case, true)])
        {
            let db = create_test_db().await;
            let mint_url = test_mint_url();
            let saga_id = uuid::Uuid::new_v4();
            let mock_client = Arc::new(MockMintConnector::new());
            mock_client.enable_mint_signing();
            let keyset_id = mock_client.keysets.lock().unwrap()[0].id;
            let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
            let premints = PreMintSecrets::restore_batch(keyset_id, &wallet.seed, 0, 1).unwrap();
            let outputs = premints.blinded_messages();
            let output_y = hash_to_curve(premints.secrets[0].secret.as_bytes()).unwrap();
            let mut input = test_proof_info(keyset_id, 1, mint_url.clone(), State::Pending);
            input.used_by_operation = Some(saga_id);
            let input_y = input.y;
            if inputs_stored {
                db.update_proofs(vec![input], vec![]).await.unwrap();
            }

            db.add_saga(WalletSaga::new(
                saga_id,
                WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
                Amount::ONE,
                mint_url.clone(),
                CurrencyUnit::Sat,
                OperationData::Receive(ReceiveOperationData {
                    token: None,
                    counter_start: Some(0),
                    counter_end: Some(1),
                    amount: Some(Amount::ONE),
                    blinded_messages: Some(outputs),
                }),
            ))
            .await
            .unwrap();
            db.add_transaction(Transaction {
                mint_url,
                direction: TransactionDirection::Incoming,
                amount: Amount::ONE,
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
                status,
            })
            .await
            .unwrap();
            mock_client._set_restore_response(Ok(RestoreResponse {
                outputs: vec![],
                signatures: vec![],
            }));
            mock_client.set_post_swap_response(Err(Error::TokenAlreadySpent));
            // The first request asks for the output, the next one for the input.
            let mint_answers = input_states.is_some();
            mock_client.set_check_state_response(if mint_answers {
                Ok(CheckStateResponse {
                    states: vec![(output_y, State::Unspent).into()],
                })
            } else {
                Err(Error::Timeout)
            });
            mock_client.set_standing_check_state_response(CheckStateResponse {
                states: input_states
                    .into_iter()
                    .flatten()
                    .map(|state| (input_y, state).into())
                    .collect(),
            });

            let report = wallet.recover_incomplete_sagas().await.unwrap();

            assert_eq!(
                report.operations,
                vec![RecoveredOperation {
                    operation_id: saga_id,
                    kind: OperationKind::Receive,
                    token: None,
                    input_ys: vec![input_y],
                    outcome,
                }]
            );
            let kept = outcome == RecoveryOutcome::Skipped;
            assert_eq!(db.get_saga(&saga_id).await.unwrap().is_some(), kept);
            assert_eq!(
                db.get_reserved_proofs(&saga_id).await.unwrap().len(),
                usize::from(kept && inputs_stored)
            );
            // A settled transaction must not be swapped again, and the result of
            // a swap can't be stored without knowing which outputs are unspent.
            assert_eq!(
                mock_client.captured_swap_requests().len(),
                usize::from(status == Pending && inputs_stored && mint_answers)
            );
            // Restore is only asked once the inputs are known to be spent, so an
            // empty answer can't predate the swap.
            assert_eq!(
                mock_client.restore_response.lock().unwrap().is_none(),
                outcome == RecoveryOutcome::SpentElsewhere
            );
            let transaction = db
                .get_transaction(TransactionId::from_saga_id(saga_id))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(transaction.status, final_status);
        }
    }
    /// Once the outputs were persisted, the wallet may have spent some of them
    /// before recovery runs. Those must not come back as unspent.
    #[tokio::test]
    async fn test_recover_receive_does_not_restore_outputs_spent_since() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let keyset_id = mock_client.keysets.lock().unwrap()[0].id;
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let premints = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            Amount::from(3),
            &SplitTarget::None,
            &FeeAndAmounts::from((0, vec![1, 2, 4, 8])),
        )
        .unwrap();
        let outputs = premints.blinded_messages();
        assert_eq!(outputs.len(), 2);
        let signatures = sign_blinded_messages(&mock_client, keyset_id, &outputs);
        let keys = wallet.keyset(keyset_id).await.unwrap().keys;
        let remaining =
            construct_proofs(signatures.clone(), premints.rs(), premints.secrets(), &keys)
                .unwrap()
                .pop()
                .unwrap();
        let remaining_amount = remaining.amount;
        let spent_y = hash_to_curve(premints.secrets[0].secret.as_bytes()).unwrap();
        mock_client.set_proof_state(spent_y, State::Spent);
        db.update_proofs(
            vec![ProofInfo::new(
                remaining,
                mint_url.clone(),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .unwrap()],
            vec![],
        )
        .await
        .unwrap();

        db.add_saga(WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            Amount::from(3),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: None,
                counter_start: Some(0),
                counter_end: Some(2),
                amount: Some(Amount::from(3)),
                blinded_messages: Some(outputs.clone()),
            }),
        ))
        .await
        .unwrap();
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs,
            signatures,
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 1);
        assert_eq!(wallet.total_balance().await.unwrap(), remaining_amount);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    /// A wallet with a receive of 3 that stopped after sending its swap request,
    /// and the Ys of its two outputs.
    async fn interrupted_receive(
        inputs_stored: bool,
    ) -> (Wallet, Arc<MockMintConnector>, uuid::Uuid, Vec<PublicKey>) {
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
        let output_ys: Vec<_> = premints
            .secrets
            .iter()
            .map(|premint| hash_to_curve(premint.secret.as_bytes()).unwrap())
            .collect();
        assert_eq!(output_ys.len(), 2);

        let mut input = test_proof_info(keyset_id, 3, mint_url.clone(), State::Pending);
        input.used_by_operation = Some(saga_id);
        let input_y = input.y;
        if inputs_stored {
            db.update_proofs(vec![input], vec![]).await.unwrap();
        }
        db.add_saga(WalletSaga::new(
            saga_id,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
            amount,
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Receive(ReceiveOperationData {
                token: None,
                counter_start: Some(0),
                counter_end: Some(2),
                amount: Some(amount),
                blinded_messages: Some(premints.blinded_messages()),
            }),
        ))
        .await
        .unwrap();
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
        mock_client.set_proof_state(input_y, State::Spent);

        (wallet, mock_client, saga_id, output_ys)
    }

    /// While the mint doesn't settle whether the missing outputs are unspent,
    /// the receive is kept and nothing is requested that would have to be stored.
    #[tokio::test]
    async fn test_recover_receive_keeps_saga_until_output_states_are_known() {
        for inputs_stored in [false, true] {
            let (wallet, mock_client, saga_id, output_ys) =
                interrupted_receive(inputs_stored).await;
            let answers = [
                Err(Error::Timeout),
                Ok(CheckStateResponse {
                    states: vec![(output_ys[0], State::Spent).into()],
                }),
                Ok(CheckStateResponse {
                    states: vec![
                        (output_ys[0], State::Spent).into(),
                        (output_ys[1], State::Pending).into(),
                    ],
                }),
            ];
            for answer in answers {
                mock_client.set_check_state_response(answer);

                let report = wallet.recover_incomplete_sagas().await.unwrap();

                assert_eq!(report.operations[0].outcome, RecoveryOutcome::Skipped);
                let saga = wallet.localstore.get_saga(&saga_id).await.unwrap();
                assert!(saga.is_some());
                let inputs = wallet
                    .localstore
                    .get_reserved_proofs(&saga_id)
                    .await
                    .unwrap();
                assert_eq!(inputs.len(), usize::from(inputs_stored));
                assert!(mock_client.captured_swap_requests().is_empty());
            }

            for y in output_ys {
                mock_client.set_proof_state(y, State::Spent);
            }
            let report = wallet.recover_incomplete_sagas().await.unwrap();

            assert_eq!(report.operations[0].outcome, RecoveryOutcome::Completed);
            let saga = wallet.localstore.get_saga(&saga_id).await.unwrap();
            assert!(saga.is_none());
            let proofs = wallet.localstore.get_proofs(None, None, None, None).await;
            assert!(proofs.unwrap().is_empty());
        }
    }

    /// `Wallet::restore` can store the outputs while the receive still holds its
    /// inputs. If the wallet then spends some, a mint that cached the swap still
    /// returns the signatures of all of them.
    #[tokio::test]
    async fn test_recover_receive_replay_stores_only_unspent_outputs() {
        let (wallet, mock_client, _, output_ys) = interrupted_receive(true).await;
        mock_client.set_proof_state(output_ys[0], State::Spent);

        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.operations[0].outcome, RecoveryOutcome::Completed);
        assert_eq!(mock_client.captured_swap_requests().len(), 1);
        let proofs = wallet
            .localstore
            .get_proofs(None, None, None, None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].y, output_ys[1]);
        assert_eq!(proofs[0].state, State::Unspent);
    }
}
