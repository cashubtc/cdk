//! Resume logic for swap sagas after crash recovery.
//!
//! This module handles resuming incomplete swap sagas that were interrupted
//! by a crash. It determines the actual state by querying the mint and
//! either completes the operation or compensates.
//!
//! # Recovery Strategy
//!
//! For `SwapRequested` state, we use a replay-first strategy:
//! 1. **Replay**: Attempt to replay the original `post_swap` request.
//!    If the mint cached the response (NUT-19), we get signatures immediately.
//! 2. **Fallback**: If replay fails, check if inputs are spent and use `/restore`.

use std::collections::HashMap;

use cdk_common::wallet::{OperationData, SwapOperationData, SwapSagaState, WalletSaga};
use cdk_common::Amount;
use tracing::instrument;

use crate::nuts::State;
use crate::wallet::recovery::{
    InputStatus, OutputRecoveryMode, OutputRecoveryResult, RecoveryAction, RecoveryHelpers,
    ReplayOutcome,
};
use crate::wallet::saga::{CompensatingAction, RevertProofReservation};
use crate::{Error, Wallet};

impl Wallet {
    /// Resume an incomplete swap saga after crash recovery.
    ///
    /// # Recovery Logic
    ///
    /// - **ProofsReserved**: The swap request hasn't been sent to the mint yet.
    ///   Safe to compensate by releasing the reserved proofs.
    ///
    /// - **SwapRequested**: The swap request was sent but we don't know the outcome.
    ///   Check the mint to determine if the swap succeeded, then either
    ///   complete the operation or compensate.
    #[instrument(skip(self, saga))]
    pub(crate) async fn resume_swap_saga(
        &self,
        saga: &WalletSaga,
    ) -> Result<RecoveryAction, Error> {
        let saga = match self.localstore.get_saga(&saga.id).await? {
            Some(saga) => saga,
            None => {
                tracing::info!(
                    "Swap saga {} is gone, so another task already resolved it",
                    saga.id
                );
                return Ok(RecoveryAction::Skipped);
            }
        };

        let state = match &saga.state {
            cdk_common::wallet::WalletSagaState::Swap(s) => s,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid saga state type for swap saga {}",
                    saga.id
                )))
            }
        };

        let data = match &saga.data {
            OperationData::Swap(d) => d,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid operation data type for swap saga {}",
                    saga.id
                )))
            }
        };

        match state {
            SwapSagaState::ProofsReserved => {
                tracing::info!(
                    "Swap saga {} in ProofsReserved state - compensating",
                    saga.id
                );
                self.compensate_swap(&saga.id).await?;
                Ok(RecoveryAction::Compensated)
            }
            SwapSagaState::SwapRequested => {
                tracing::info!(
                    "Swap saga {} in SwapRequested state - checking mint for proof states",
                    saga.id
                );
                self.recover_or_compensate_swap(&saga.id, data).await
            }
        }
    }

    /// Check mint and either complete swap or compensate.
    ///
    /// Uses a replay-first strategy:
    /// 1. Check if new proofs are already in the DB (Local Success)
    /// 2. Try to replay the original swap request (leverages NUT-19 caching)
    /// 3. If replay fails or inputs missing, check proof states and /restore
    ///
    /// Unspent inputs alone do not release the reservation. The mint keeps
    /// working after the caller goes away, so the wallet releases them only once
    /// the mint has refused the same request.
    async fn recover_or_compensate_swap(
        &self,
        saga_id: &uuid::Uuid,
        data: &SwapOperationData,
    ) -> Result<RecoveryAction, Error> {
        // 1. Fast Path: Check if new proofs are already in the DB (Local Success)
        if self.check_db_for_swap_success(saga_id, data).await? {
            return Ok(RecoveryAction::Recovered);
        }

        let reserved_proofs = self.localstore.get_reserved_proofs(saga_id).await?;

        // 2. Replay Path: Try to replay if we have inputs
        // We can only replay if we have the inputs to construct the request
        let mut replay_refused = false;

        if !reserved_proofs.is_empty() {
            match self
                .try_replay_swap_request(
                    saga_id,
                    "Swap",
                    data.blinded_messages.as_deref(),
                    data.counter_start,
                    data.counter_end,
                    data.conditional_outputs.as_deref(),
                    &reserved_proofs,
                )
                .await?
            {
                ReplayOutcome::Replayed(new_proofs) => {
                    let input_ys: Vec<_> = reserved_proofs.iter().map(|p| p.y).collect();
                    self.localstore.update_proofs(new_proofs, input_ys).await?;
                    self.localstore.delete_saga(saga_id).await?;
                    return Ok(RecoveryAction::Recovered);
                }
                ReplayOutcome::Refused => replay_refused = true,
                ReplayOutcome::Unavailable => {}
            }
        }

        // 3. State Check & Restore Path
        if reserved_proofs.is_empty() {
            if data.blinded_messages.as_deref().is_none_or(<[_]>::is_empty) {
                tracing::warn!(
                    "Swap saga {} holds no input to release and no output to recover, so only its \
                     record is left",
                    saga_id
                );
                self.localstore.delete_saga(saga_id).await?;
                return Ok(RecoveryAction::Recovered);
            }

            tracing::warn!(
                "Reserved proofs missing for swap saga {}, assuming spent and attempting restore.",
                saga_id
            );
            return self
                .complete_swap_from_restore(saga_id, data, &reserved_proofs)
                .await;
        }

        match self.input_status(&reserved_proofs).await? {
            InputStatus::AllSpent => {
                tracing::info!(
                    "Swap saga {} - input proofs spent, recovering outputs via /restore",
                    saga_id
                );
                self.complete_swap_from_restore(saga_id, data, &reserved_proofs)
                    .await
            }
            InputStatus::AllUnspent if replay_refused => {
                tracing::info!(
                    "Swap saga {} - the mint refused the request and holds no input, compensating",
                    saga_id
                );
                self.compensate_swap(saga_id).await?;
                Ok(RecoveryAction::Compensated)
            }
            InputStatus::AllUnspent => {
                tracing::info!(
                    "Swap saga {} - inputs are unspent, and the mint can still be running the \
                     request, so the reservation stays",
                    saga_id
                );
                Ok(RecoveryAction::Skipped)
            }
            InputStatus::Pending => {
                tracing::info!(
                    "Swap saga {} - the mint still holds the inputs, so the reservation stays",
                    saga_id
                );
                Ok(RecoveryAction::Skipped)
            }
            InputStatus::Inconsistent { spent, unspent } => {
                tracing::warn!(
                    "Swap saga {} - the mint spent {} of the inputs and holds none of the other \
                     {}, so this swap never ran, recording the spent inputs before the rest go \
                     back to the balance",
                    saga_id,
                    spent.len(),
                    unspent.len()
                );
                self.localstore
                    .update_proofs_state(spent, State::Spent)
                    .await?;
                self.compensate_swap(saga_id).await?;
                Ok(RecoveryAction::CompensatedInconsistent)
            }
            InputStatus::Unknown => {
                tracing::warn!(
                    "Swap saga {} - the mint did not answer, so recovery retries it later",
                    saga_id
                );
                Ok(RecoveryAction::Skipped)
            }
        }
    }

    /// Whether every output this swap asked for is already a proof in the
    /// database, which is the only local evidence that the swap went through.
    ///
    /// A subset is not evidence. The wallet writes the outputs of a swap in one
    /// call, so a partial set means something else wrote them, and finishing the
    /// operation on it spends the inputs for proofs the wallet does not hold.
    ///
    /// A recorded output amount of zero is a placeholder the mint fills in, so
    /// only a recorded amount is compared.
    ///
    /// # Errors
    ///
    /// Reports stored outputs that name the same proof two times, and a stored
    /// proof that does not match the output it was requested for. Both mean the
    /// local store no longer describes this operation.
    async fn check_db_for_swap_success(
        &self,
        saga_id: &uuid::Uuid,
        data: &SwapOperationData,
    ) -> Result<bool, Error> {
        let (Some(blinded_messages), Some(start), Some(end)) = (
            data.blinded_messages.as_deref(),
            data.counter_start,
            data.counter_end,
        ) else {
            return Ok(false);
        };

        if blinded_messages.is_empty() {
            return Ok(false);
        }

        let keyset_id = blinded_messages[0].keyset_id;
        let recoverable =
            self.recoverable_outputs(keyset_id, start, end, data.conditional_outputs.as_deref())?;

        let mut expected = HashMap::new();

        for output in blinded_messages {
            let Some(premint) = recoverable.get(&output.blinded_secret) else {
                tracing::debug!(
                    "Swap saga {} - the stored outputs are not covered by counters {}..{} or by \
                     the recorded conditional outputs, so the database cannot answer whether the \
                     swap went through",
                    saga_id,
                    start,
                    end
                );
                return Ok(false);
            };

            if expected
                .insert(premint.y()?, (output.amount, output.keyset_id))
                .is_some()
            {
                return Err(Error::DuplicateOutputs);
            }
        }

        let stored = self
            .localstore
            .get_proofs_by_ys(expected.keys().copied().collect())
            .await?;

        let mut outstanding = expected.clone();

        for proof in &stored {
            let Some((amount, keyset_id)) = outstanding.remove(&proof.y) else {
                return Err(Error::Custom(format!(
                    "swap saga {saga_id} read a proof the database was not asked for"
                )));
            };

            let amount_matches = amount == Amount::ZERO || proof.proof.amount == amount;

            if !amount_matches || proof.proof.keyset_id != keyset_id {
                return Err(Error::Custom(format!(
                    "swap saga {saga_id} holds an output proof whose amount or keyset does not \
                     match the output it was requested for"
                )));
            }
        }

        if !outstanding.is_empty() {
            tracing::info!(
                "Swap saga {} - the database holds {} of {} expected outputs, so the swap is not \
                 finished here",
                saga_id,
                stored.len(),
                expected.len()
            );
            return Ok(false);
        }

        tracing::info!(
            "Swap saga {} - every expected output is in the database, cleaning up",
            saga_id
        );

        let mut reserved_proofs = self.localstore.get_reserved_proofs(saga_id).await?;
        for proof in reserved_proofs.iter_mut() {
            proof.state = State::Spent;
            proof.used_by_operation = None;
        }

        if !reserved_proofs.is_empty() {
            self.localstore
                .update_proofs(reserved_proofs, vec![])
                .await?;
        }

        self.localstore.delete_saga(saga_id).await?;

        Ok(true)
    }

    /// Complete a swap from the outputs the mint can still sign for.
    ///
    /// Outputs the wallet cannot recover are not a completed swap. The saga and
    /// its recovery material stay, because they are the only way back to the
    /// proofs the inputs paid for.
    ///
    /// # Errors
    ///
    /// Reports spent inputs for which the mint holds no signature at all, which
    /// no amount of retrying repairs.
    async fn complete_swap_from_restore(
        &self,
        saga_id: &uuid::Uuid,
        data: &SwapOperationData,
        reserved_proofs: &[cdk_common::wallet::ProofInfo],
    ) -> Result<RecoveryAction, Error> {
        let recovered = self
            .restore_outputs_with_result(
                saga_id,
                "Swap",
                data.blinded_messages.as_deref(),
                data.counter_start,
                data.counter_end,
                data.conditional_outputs.as_deref(),
                OutputRecoveryMode::Complete,
            )
            .await?;

        let input_ys: Vec<_> = reserved_proofs.iter().map(|p| p.y).collect();

        match recovered {
            OutputRecoveryResult::Restored(proofs) => {
                self.localstore.update_proofs(proofs, input_ys).await?;
                self.localstore.delete_saga(saga_id).await?;
                Ok(RecoveryAction::Recovered)
            }
            OutputRecoveryResult::EmptyResponse => Err(Error::Custom(format!(
                "swap saga {saga_id} has spent inputs and the mint holds no signature for its \
                 outputs"
            ))),
            OutputRecoveryResult::Unavailable => {
                tracing::warn!(
                    "Swap saga {} - the outputs could not be restored, so the saga and its \
                     recovery material stay for a later pass",
                    saga_id
                );
                Ok(RecoveryAction::Skipped)
            }
        }
    }

    /// Compensate a swap saga by releasing reserved proofs.
    async fn compensate_swap(&self, saga_id: &uuid::Uuid) -> Result<(), Error> {
        let reserved_proofs = self.localstore.get_reserved_proofs(saga_id).await?;
        let proof_ys = reserved_proofs.iter().map(|p| p.y).collect();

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
    use std::sync::Arc;

    use bip39::Mnemonic;
    use cdk_common::nuts::{CheckStateResponse, CurrencyUnit, Proof, ProofState, State};
    use cdk_common::wallet::{
        ConditionalOutput, OperationData, ProofInfo, SwapOperationData, SwapSagaState, WalletSaga,
        WalletSagaState,
    };
    use cdk_common::Amount;

    use crate::amount::{FeeAndAmounts, SplitTarget};
    use crate::cdk_database::WalletDatabase;
    use crate::nuts::{
        BlindSignature, BlindedMessage, PreMint, PreMintSecrets, PublicKey, RestoreResponse,
        SecretKey as NutSecretKey, SpendingConditions,
    };
    use crate::wallet::recovery::RecoveryAction;
    use crate::wallet::test_utils::*;

    #[tokio::test]
    async fn test_recover_swap_proofs_reserved() {
        // Test that swap saga in ProofsReserved state gets compensated:
        // - Reserved proofs are released back to Unspent
        // - Saga record is deleted
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        // Create and store proofs, then reserve them
        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        // Create saga in ProofsReserved state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::ProofsReserved),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(100),
                output_amount: Amount::from(90),
                counter_start: Some(0),
                counter_end: Some(10),
                blinded_messages: None,
                conditional_outputs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        // Create wallet and run recovery
        let wallet = create_test_wallet(db.clone()).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        // Verify compensation occurred
        assert_eq!(report.compensated, 1);
        assert_eq!(report.recovered, 0);
        assert_eq!(report.failed, 0);

        // Verify proofs are released (back to Unspent)
        let proofs = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].y, proof_y);

        // Verify saga is deleted
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_swap_requested_unspent_without_a_replay_keeps_the_reservation() {
        // Unspent inputs alone do not prove the swap failed: without the stored
        // outputs the wallet cannot replay, so it cannot rule out a mint that is
        // still running the original request.
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        // Create and reserve proofs
        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        // Create saga in SwapRequested state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(100),
                output_amount: Amount::from(90),
                counter_start: Some(0),
                counter_end: Some(10),
                blinded_messages: None,
                conditional_outputs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        // Mock: proofs are NOT spent (swap failed)
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Unspent, // NOT spent - swap failed
                witness: None,
            }],
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.skipped, 1);
        assert_eq!(report.compensated, 0);
        assert_eq!(report.recovered, 0);

        let reserved = db.get_reserved_proofs(&saga_id).await.unwrap();
        assert_eq!(reserved.len(), 1, "the reservation stays");

        assert!(
            db.get_saga(&saga_id).await.unwrap().is_some(),
            "the saga stays for a later pass"
        );
    }

    /// Builds a `SwapRequested` saga whose stored outputs make a replay possible.
    async fn swap_saga_with_replay_material(
        db: &Arc<dyn WalletDatabase<cdk_common::database::Error> + Send + Sync>,
        seed: &[u8; 64],
        inputs: usize,
        outputs: u32,
    ) -> (uuid::Uuid, Vec<crate::nuts::PublicKey>, PreMintSecrets) {
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let mut input_ys = Vec::new();
        for _ in 0..inputs {
            let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());
            input_ys.push(proof_info.y);
            db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        }
        db.reserve_proofs(input_ys.clone(), &saga_id).await.unwrap();

        let premint_secrets = PreMintSecrets::restore_batch(keyset_id, seed, 0, outputs).unwrap();
        let blinded_messages: Vec<_> = premint_secrets
            .secrets
            .iter()
            .map(|p| p.blinded_message.clone())
            .collect();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(100),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(100),
                output_amount: Amount::from(90),
                counter_start: Some(0),
                counter_end: Some(outputs),
                blinded_messages: Some(blinded_messages),
                conditional_outputs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        (saga_id, input_ys, premint_secrets)
    }

    fn states_of(ys: &[crate::nuts::PublicKey], state: State) -> CheckStateResponse {
        CheckStateResponse {
            states: ys
                .iter()
                .map(|y| ProofState {
                    y: *y,
                    state,
                    witness: None,
                })
                .collect(),
        }
    }

    /// Stores a proof for `premint`, so the local database holds one of the
    /// outputs the saga asked for.
    async fn store_output_proof(
        db: &Arc<dyn WalletDatabase<cdk_common::database::Error> + Send + Sync>,
        premint: &PreMint,
        keyset_id: cdk_common::nuts::Id,
        amount: u64,
    ) {
        let proof = Proof {
            amount: Amount::from(amount),
            keyset_id,
            secret: premint.secret.clone(),
            c: NutSecretKey::generate().public_key(),
            witness: None,
            dleq: None,
            p2pk_e: None,
        };
        let proof_info =
            ProofInfo::new(proof, test_mint_url(), State::Unspent, CurrencyUnit::Sat).unwrap();
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
    }

    /// One output of a swap is not the swap. The wallet writes the outputs of a
    /// swap in one call, so a partial set means something else wrote them.
    #[tokio::test]
    async fn a_partial_set_of_outputs_does_not_finish_the_swap() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        let (saga_id, _, premints) = swap_saga_with_replay_material(&db, &seed, 1, 2).await;

        store_output_proof(&db, &premints.secrets[0], test_keyset_id(), 50).await;

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client
            .set_post_swap_response(Err(crate::Error::Custom("Connection refused".to_string())));
        mock_client
            .set_check_state_response(Err(crate::Error::Custom("Connection refused".to_string())));

        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client, seed).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.skipped, 1, "{report:?}");
        assert_eq!(report.recovered, 0);

        let reserved = db.get_reserved_proofs(&saga_id).await.unwrap();
        assert_eq!(reserved.len(), 1, "the inputs are not spent for one output");
        assert!(
            db.get_saga(&saga_id).await.unwrap().is_some(),
            "the saga keeps the material for the missing output"
        );
    }

    /// A proof whose secret matches an output but whose keyset does not is not
    /// that output, so recovery reports it rather than counting it.
    #[tokio::test]
    async fn an_output_proof_from_a_foreign_keyset_is_reported() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        let (saga_id, _, premints) = swap_saga_with_replay_material(&db, &seed, 1, 1).await;

        store_output_proof(&db, &premints.secrets[0], make_inactive_keyset().id, 50).await;

        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client, seed).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.failed, 1, "{report:?}");

        let reserved = db.get_reserved_proofs(&saga_id).await.unwrap();
        assert_eq!(reserved.len(), 1);
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
    }

    /// A mint that refuses the replay has resolved the request, so unspent
    /// inputs are then evidence that the swap did not happen.
    #[tokio::test]
    async fn unspent_inputs_after_a_refused_replay_compensate() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        let (saga_id, input_ys, _) = swap_saga_with_replay_material(&db, &seed, 1, 1).await;

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_post_swap_response(Err(crate::Error::DuplicateInputs));
        mock_client.set_standing_check_state_response(states_of(&input_ys, State::Unspent));

        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client, seed).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.compensated, 1, "{report:?}");

        let proofs = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1, "the input is spendable again");
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    /// The mint reserved the inputs, so a request is still holding them and the
    /// wallet must not take them back.
    #[tokio::test]
    async fn pending_inputs_keep_the_reservation() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        let (saga_id, input_ys, _) = swap_saga_with_replay_material(&db, &seed, 1, 1).await;

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_post_swap_response(Err(crate::Error::DuplicateInputs));
        mock_client.set_standing_check_state_response(states_of(&input_ys, State::Pending));

        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client, seed).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.skipped, 1, "{report:?}");
        assert_eq!(report.compensated, 0);

        let reserved = db.get_reserved_proofs(&saga_id).await.unwrap();
        assert_eq!(reserved.len(), 1);
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
    }

    /// Some inputs spent and the rest unspent is a state no single swap
    /// produces, so this swap never ran. Recovery takes the mint's word on each
    /// input and drains the saga, because a reservation it keeps instead has no
    /// way out.
    #[tokio::test]
    async fn mixed_input_states_drain_the_saga() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        let (saga_id, input_ys, _) = swap_saga_with_replay_material(&db, &seed, 2, 1).await;

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_post_swap_response(Err(crate::Error::DuplicateInputs));
        mock_client.set_proof_state(input_ys[0], State::Spent);
        mock_client.set_proof_state(input_ys[1], State::Unspent);

        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client.clone(), seed).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.compensated, 1, "{report:?}");
        assert_eq!(report.inconsistent, 1, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");

        let by_y = db
            .get_proofs_by_ys(input_ys.clone())
            .await
            .unwrap()
            .into_iter()
            .map(|proof| (proof.y, proof.state))
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(by_y.get(&input_ys[0]), Some(&State::Spent));
        assert_eq!(
            by_y.get(&input_ys[1]),
            Some(&State::Unspent),
            "the input the mint never took is spendable again"
        );

        assert!(
            db.get_proofs(None, None, Some(vec![State::Reserved]), None)
                .await
                .unwrap()
                .is_empty(),
            "no input is left reserved for a saga that is gone"
        );
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let calls_before = mock_client.check_state_requests.lock().unwrap().len();
        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert!(report.is_empty(), "a drained saga is not read again");
        assert_eq!(
            mock_client.check_state_requests.lock().unwrap().len(),
            calls_before,
            "a drained saga asks the mint nothing"
        );
    }

    /// NUT-07 answers with one state per requested proof, in request order. An
    /// answer that breaks it cannot be read as "every input is spent".
    #[tokio::test]
    async fn a_check_state_response_that_omits_a_proof_is_rejected() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        let (saga_id, _, _) = swap_saga_with_replay_material(&db, &seed, 1, 1).await;

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_post_swap_response(Err(crate::Error::DuplicateInputs));
        mock_client.set_standing_check_state_response(CheckStateResponse { states: Vec::new() });

        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client, seed).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.failed, 1, "{report:?}");

        let reserved = db.get_reserved_proofs(&saga_id).await.unwrap();
        assert_eq!(reserved.len(), 1);
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_check_state_response_with_a_duplicate_proof_is_rejected() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        let (saga_id, input_ys, _) = swap_saga_with_replay_material(&db, &seed, 1, 1).await;

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_post_swap_response(Err(crate::Error::DuplicateInputs));
        mock_client.set_standing_check_state_response(CheckStateResponse {
            states: vec![
                ProofState {
                    y: input_ys[0],
                    state: State::Spent,
                    witness: None,
                },
                ProofState {
                    y: input_ys[0],
                    state: State::Spent,
                    witness: None,
                },
            ],
        });

        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client, seed).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.failed, 1, "{report:?}");
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
    }

    /// Recovery reads every saga and then awaits, so a snapshot can name an
    /// operation another task has already resolved.
    #[tokio::test]
    async fn a_saga_resolved_under_the_snapshot_is_skipped() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        let (saga_id, input_ys, _) = swap_saga_with_replay_material(&db, &seed, 1, 1).await;

        let snapshot = db.get_saga(&saga_id).await.unwrap().unwrap();
        db.delete_saga(&saga_id).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_standing_check_state_response(states_of(&input_ys, State::Unspent));
        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client, seed).await;

        let action = wallet.resume_swap_saga(&snapshot).await.unwrap();

        assert_eq!(action, RecoveryAction::Skipped);
        let reserved = db.get_reserved_proofs(&saga_id).await.unwrap();
        assert_eq!(reserved.len(), 1, "a stale snapshot releases nothing");
    }

    /// A second pass over an operation the first one resolved must not repeat
    /// its financial effect.
    #[tokio::test]
    async fn repeated_recovery_has_one_financial_effect() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        let (saga_id, input_ys, _) = swap_saga_with_replay_material(&db, &seed, 1, 1).await;

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_post_swap_response(Err(crate::Error::DuplicateInputs));
        mock_client.set_standing_check_state_response(states_of(&input_ys, State::Unspent));

        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client, seed).await;

        let first = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(first.compensated, 1, "{first:?}");

        let second = wallet.recover_incomplete_sagas().await.unwrap();
        assert!(
            second.is_empty(),
            "the second pass finds nothing: {second:?}"
        );

        let proofs = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_swap_proofs_reserved_without_operation_link_leaves_reserved_proof() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.update_proofs_state(vec![proof_y], State::Reserved)
            .await
            .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::ProofsReserved),
            Amount::from(100),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(100),
                output_amount: Amount::from(90),
                counter_start: Some(0),
                counter_end: Some(10),
                blinded_messages: None,
                conditional_outputs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let wallet = create_test_wallet(db.clone()).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.compensated, 1);
        assert_eq!(report.recovered, 0);

        let reserved = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(reserved.len(), 1);
        assert_eq!(reserved[0].state, State::Reserved);
        assert_eq!(reserved[0].used_by_operation, None);

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_swap_requested_mint_unreachable() {
        // When mint is unreachable, should skip (retry later)
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        // Create and reserve proofs
        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        // Create saga in SwapRequested state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(100),
                output_amount: Amount::from(90),
                counter_start: Some(0),
                counter_end: Some(10),
                blinded_messages: None,
                conditional_outputs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        // Mock: mint is unreachable
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client
            .set_check_state_response(Err(crate::Error::Custom("Connection refused".to_string())));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        // Should skip (mint unreachable, retry later)
        assert_eq!(report.skipped, 1);
        assert_eq!(report.compensated, 0);
        assert_eq!(report.recovered, 0);

        // Proofs should still be reserved
        let reserved = db.get_reserved_proofs(&saga_id).await.unwrap();
        assert_eq!(reserved.len(), 1);

        // Saga should still exist
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_recover_swap_requested_fast_path_spends_reserved_inputs() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");

        let input_proof_info = test_proof_info(keyset_id, 100, mint_url.clone());
        let input_y = input_proof_info.y;
        db.update_proofs(vec![input_proof_info], vec![])
            .await
            .unwrap();
        db.reserve_proofs(vec![input_y], &saga_id).await.unwrap();

        let counter_start = 0;
        let counter_end = 1;
        let premint_secrets =
            PreMintSecrets::restore_batch(keyset_id, &seed, counter_start, counter_end).unwrap();

        let output_proofs = premint_secrets
            .secrets
            .iter()
            .map(|p| {
                let proof = Proof {
                    amount: Amount::from(50),
                    keyset_id,
                    secret: p.secret.clone(),
                    c: NutSecretKey::generate().public_key(),
                    witness: None,
                    dleq: None,
                    p2pk_e: None,
                };
                ProofInfo::new(proof, mint_url.clone(), State::Unspent, CurrencyUnit::Sat).unwrap()
            })
            .collect();
        db.update_proofs(output_proofs, vec![]).await.unwrap();

        let blinded_messages = premint_secrets
            .secrets
            .iter()
            .map(|p| p.blinded_message.clone())
            .collect();
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(100),
                output_amount: Amount::from(50),
                counter_start: Some(counter_start),
                counter_end: Some(counter_end),
                blinded_messages: Some(blinded_messages),
                conditional_outputs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let wallet = crate::wallet::WalletBuilder::new()
            .mint_url(mint_url)
            .unit(CurrencyUnit::Sat)
            .localstore(db.clone())
            .seed(seed)
            .build()
            .unwrap();

        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 1);
        assert_eq!(report.failed, 0);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let stored = db.get_proofs_by_ys(vec![input_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Spent);
        assert_eq!(stored[0].used_by_operation, None);
    }

    /// Check that a stored proof is the mock mint's valid signature on its secret.
    fn assert_valid_mock_signature(proof: &Proof) {
        let power = proof.amount.to_u64().trailing_zeros() as u8;
        let mint_key = NutSecretKey::from_slice(&[power + 1; 32]).unwrap();
        crate::dhke::verify_message(&mint_key, proof.c, &proof.secret.to_bytes())
            .expect("proof should carry a valid signature for its secret");
    }

    /// A swap sorts its outputs by amount, so they are not in counter order.
    /// Replaying it must unblind each signature with the secret of its own output.
    #[tokio::test]
    async fn test_recover_swap_replay_with_outputs_out_of_counter_order() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        let input = test_proof_info(test_keyset_id(), 5, mint_url.clone());
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        db.reserve_proofs(vec![input_y], &saga_id).await.unwrap();

        // Counters 0 and 1 hold 4 and 1 sat; sorted by amount, counter 1 comes first
        let mut premint_secrets =
            PreMintSecrets::restore_batch(keyset_id, &wallet.seed, 0, 2).unwrap();
        for (premint, amount) in premint_secrets.secrets.iter_mut().zip([4u64, 1]) {
            premint.amount = Amount::from(amount);
            premint.blinded_message.amount = Amount::from(amount);
        }
        premint_secrets.sort_secrets();
        assert_eq!(premint_secrets.secrets[0].derivation_index, Some(1));

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(5),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(5),
                output_amount: Amount::from(5),
                counter_start: Some(0),
                counter_end: Some(2),
                blinded_messages: Some(premint_secrets.blinded_messages()),
                conditional_outputs: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);

        let proofs = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 2);
        for proof_info in &proofs {
            assert_valid_mock_signature(&proof_info.proof);
        }
    }

    /// Every denomination the mock mint signs for.
    fn mock_fee_and_amounts() -> FeeAndAmounts {
        FeeAndAmounts::from((0, (0..32).map(|power| 1u64 << power).collect::<Vec<_>>()))
    }

    /// The mock mint's signature on one requested output.
    fn mock_signature(output: &BlindedMessage) -> BlindSignature {
        let power = output.amount.to_u64().trailing_zeros() as u8;
        let mint_key = NutSecretKey::from_slice(&[power + 1; 32]).unwrap();
        BlindSignature {
            amount: output.amount,
            keyset_id: output.keyset_id,
            c: crate::dhke::sign_message(&mint_key, &output.blinded_secret).unwrap(),
            dleq: None,
        }
    }

    /// Builds a `SwapRequested` saga whose outputs mix deterministic change
    /// with one output that carries a spending condition.
    ///
    /// Pass `record` as false to get the saga a wallet of an earlier release
    /// wrote, which names the conditional output and nothing else about it.
    async fn swap_saga_with_a_conditional_output(
        db: &Arc<dyn WalletDatabase<cdk_common::database::Error> + Send + Sync>,
        seed: &[u8; 64],
        keyset_id: cdk_common::nuts::Id,
        change_amounts: &[u64],
        conditional_amount: u64,
        p2pk_e: Option<PublicKey>,
        record: bool,
    ) -> (uuid::Uuid, PublicKey, PreMintSecrets, PreMint) {
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let input = test_proof_info(keyset_id, 100, mint_url.clone());
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        db.reserve_proofs(vec![input_y], &saga_id).await.unwrap();

        let mut change =
            PreMintSecrets::restore_batch(keyset_id, seed, 0, change_amounts.len() as u32).unwrap();
        for (premint, amount) in change.secrets.iter_mut().zip(change_amounts) {
            premint.amount = Amount::from(*amount);
            premint.blinded_message.amount = Amount::from(*amount);
        }

        let conditions = SpendingConditions::new_p2pk(NutSecretKey::generate().public_key(), None);
        let conditional = PreMintSecrets::with_conditions(
            keyset_id,
            Amount::from(conditional_amount),
            &SplitTarget::default(),
            &conditions,
            &mock_fee_and_amounts(),
        )
        .unwrap()
        .secrets
        .remove(0);

        let mut blinded_messages = change.blinded_messages();
        blinded_messages.push(conditional.blinded_message.clone());

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(100),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(100),
                output_amount: Amount::from(90),
                counter_start: Some(0),
                counter_end: Some(change_amounts.len() as u32),
                blinded_messages: Some(blinded_messages),
                conditional_outputs: record.then(|| {
                    vec![ConditionalOutput {
                        blinded_secret: conditional.blinded_message.blinded_secret,
                        secret: conditional.secret.clone(),
                        r: conditional.r.clone(),
                        p2pk_e,
                    }]
                }),
            }),
        );
        db.add_saga(saga).await.unwrap();

        (saga_id, input_y, change, conditional)
    }

    /// The secret of an output with a spending condition comes from no counter,
    /// so the saga's own record is what lets recovery find its proof.
    #[tokio::test]
    async fn the_outputs_of_a_conditional_swap_finish_the_swap() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        let keyset_id = test_keyset_id();
        let (saga_id, input_y, change, conditional) =
            swap_saga_with_a_conditional_output(&db, &seed, keyset_id, &[0], 2, None, true).await;

        store_output_proof(&db, &change.secrets[0], keyset_id, 50).await;
        store_output_proof(&db, &conditional, keyset_id, 2).await;

        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client, seed).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 1, "{report:?}");
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let stored = db.get_proofs_by_ys(vec![input_y]).await.unwrap();
        assert_eq!(stored[0].state, State::Spent);
    }

    /// A saga an earlier release wrote names its conditional output and records
    /// nothing else about it, so recovery cannot read the database for an
    /// outcome and has to keep the material.
    #[tokio::test]
    async fn a_conditional_swap_with_no_record_keeps_its_material() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        let keyset_id = test_keyset_id();
        let (saga_id, _, change, conditional) =
            swap_saga_with_a_conditional_output(&db, &seed, keyset_id, &[0], 2, None, false).await;

        store_output_proof(&db, &change.secrets[0], keyset_id, 50).await;
        store_output_proof(&db, &conditional, keyset_id, 2).await;

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client
            .set_post_swap_response(Err(crate::Error::Custom("Connection refused".to_string())));
        mock_client
            .set_check_state_response(Err(crate::Error::Custom("Connection refused".to_string())));

        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client, seed).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.skipped, 1, "{report:?}");
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
    }

    /// A replay has to unblind the signature of a conditional output with the
    /// recorded secret, and the proof keeps the ephemeral key its receiver
    /// needs.
    #[tokio::test]
    async fn a_replay_rebuilds_a_conditional_output() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client.clone(), seed).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        let ephemeral_key = NutSecretKey::generate().public_key();
        let (saga_id, _, _, conditional) = swap_saga_with_a_conditional_output(
            &db,
            &seed,
            keyset_id,
            &[4],
            2,
            Some(ephemeral_key),
            true,
        )
        .await;

        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 1, "{report:?}");
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let conditional_y = crate::dhke::hash_to_curve(&conditional.secret.to_bytes()).unwrap();
        let stored = db.get_proofs_by_ys(vec![conditional_y]).await.unwrap();
        assert_eq!(stored.len(), 1, "the conditional output is rebuilt");
        assert_eq!(stored[0].proof.amount, Amount::from(2));
        assert_eq!(stored[0].proof.p2pk_e, Some(ephemeral_key));
        assert_valid_mock_signature(&stored[0].proof);

        let reserved = db.get_reserved_proofs(&saga_id).await.unwrap();
        assert!(reserved.is_empty(), "the inputs paid for the outputs");
    }

    /// A `/restore` of a conditional swap has to cover its conditional output
    /// too, and the rebuilt proof keeps the ephemeral key.
    #[tokio::test]
    async fn a_restore_rebuilds_a_conditional_output() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client.clone(), seed).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        let ephemeral_key = NutSecretKey::generate().public_key();
        let (saga_id, input_y, change, conditional) = swap_saga_with_a_conditional_output(
            &db,
            &seed,
            keyset_id,
            &[4],
            2,
            Some(ephemeral_key),
            true,
        )
        .await;

        let mut outputs = change.blinded_messages();
        outputs.push(conditional.blinded_message.clone());
        let signatures = outputs.iter().map(mock_signature).collect();

        mock_client.set_post_swap_response(Err(crate::Error::DuplicateInputs));
        mock_client.set_standing_check_state_response(states_of(&[input_y], State::Spent));
        mock_client.set_restore_response(Ok(RestoreResponse {
            outputs,
            signatures,
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 1, "{report:?}");
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let conditional_y = crate::dhke::hash_to_curve(&conditional.secret.to_bytes()).unwrap();
        let stored = db.get_proofs_by_ys(vec![conditional_y]).await.unwrap();
        assert_eq!(stored.len(), 1, "the conditional output is rebuilt");
        assert_eq!(stored[0].proof.p2pk_e, Some(ephemeral_key));
        assert_valid_mock_signature(&stored[0].proof);
    }

    /// A signature the wallet cannot unblind is not a recovered proof. Reading
    /// the rest as the whole operation would spend the inputs for an output the
    /// wallet never holds.
    #[tokio::test]
    async fn a_restore_the_wallet_cannot_rebuild_is_reported() {
        let db = create_test_db().await;
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock_seed(db.clone(), mock_client.clone(), seed).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        let (saga_id, input_y, change, conditional) =
            swap_saga_with_a_conditional_output(&db, &seed, keyset_id, &[4], 2, None, false).await;

        let mut outputs = change.blinded_messages();
        outputs.push(conditional.blinded_message.clone());
        let signatures = outputs.iter().map(mock_signature).collect();

        mock_client.set_post_swap_response(Err(crate::Error::DuplicateInputs));
        mock_client.set_standing_check_state_response(states_of(&[input_y], State::Spent));
        mock_client.set_restore_response(Ok(RestoreResponse {
            outputs,
            signatures,
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.failed, 1, "{report:?}");
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());

        let inputs = db.get_proofs_by_ys(vec![input_y]).await.unwrap();
        assert_eq!(inputs[0].state, State::Reserved, "nothing is spent");
    }
}
