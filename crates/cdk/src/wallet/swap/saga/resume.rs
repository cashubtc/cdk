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

use cdk_common::wallet::{OperationData, SwapOperationData, SwapSagaState, WalletSaga};
use tracing::instrument;

use crate::dhke::hash_to_curve;
use crate::nuts::{PreMintSecrets, State};
use crate::wallet::recovery::{RecoveryAction, RecoveryHelpers};
use crate::wallet::saga::{CompensatingAction, RevertProofReservation};
use crate::wallet::util::escape_log_value;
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
                if !self.claim_saga(&mut saga.clone()).await? {
                    return Ok(RecoveryAction::Skipped);
                }
                self.compensate_swap(&saga.id).await?;
                Ok(RecoveryAction::Compensated)
            }
            SwapSagaState::SwapRequested => {
                tracing::info!(
                    "Swap saga {} in SwapRequested state - checking mint for proof states",
                    saga.id
                );
                self.recover_or_compensate_swap(saga.clone(), data).await
            }
        }
    }

    /// Check mint and either complete swap or compensate.
    ///
    /// Uses a replay-first strategy:
    /// 1. Check if new proofs are already in the DB (Local Success)
    /// 2. Try to replay the original swap request (leverages NUT-19 caching)
    /// 3. If replay fails or inputs missing, check proof states and /restore
    async fn recover_or_compensate_swap(
        &self,
        mut saga: WalletSaga,
        data: &SwapOperationData,
    ) -> Result<RecoveryAction, Error> {
        let id = saga.id;
        let saga_id = &id;

        // 1. Fast Path: Check if new proofs are already in the DB (Local Success)
        if self.check_db_for_swap_success(saga_id, data).await? {
            return Ok(RecoveryAction::Recovered);
        }

        // Before the request is sent once more: from here on, the swap itself does
        // not undo anything if the mint refuses its own request.
        if !self.claim_saga(&mut saga).await? {
            return Ok(RecoveryAction::Skipped);
        }

        let reserved_proofs = self.localstore.get_reserved_proofs(saga_id).await?;

        // 2. Replay Path: Try to replay if we have inputs
        // We can only replay if we have the inputs to construct the request
        if !reserved_proofs.is_empty() {
            if let Some(new_proofs) = self
                .try_replay_swap_request(
                    saga_id,
                    "Swap",
                    data.blinded_messages.as_deref(),
                    data.counter_start,
                    data.counter_end,
                    &reserved_proofs,
                )
                .await?
            {
                return self
                    .finish_recovered_swap(saga, new_proofs, &reserved_proofs)
                    .await;
            }
        }

        // 3. State Check & Restore Path
        // Determine if we should attempt restore. We restore if:
        // A) Inputs are missing (assumed spent/lost)
        // B) Inputs are present but marked SPENT at the mint
        let should_restore = if reserved_proofs.is_empty() {
            tracing::warn!(
                "Reserved proofs missing for swap saga {}, assuming spent and attempting restore.",
                saga_id
            );
            true
        } else {
            match self.are_proofs_spent(&reserved_proofs).await {
                Ok(true) => {
                    tracing::info!(
                        "Swap saga {} - input proofs spent, recovering outputs via /restore",
                        saga_id
                    );
                    true
                }
                Ok(false) => {
                    tracing::info!(
                        "Swap saga {} - input proofs not spent, compensating",
                        saga_id
                    );
                    false
                }
                Err(e) => {
                    tracing::warn!(
                        "Swap saga {} - can't check proof states ({}), skipping",
                        saga_id,
                        escape_log_value(&e)
                    );
                    return Ok(RecoveryAction::Skipped);
                }
            }
        };

        if should_restore {
            self.complete_swap_from_restore(saga, data, &reserved_proofs)
                .await
        } else {
            // Inputs exist and are Unspent -> Compensate
            if !self.claim_saga(&mut saga).await? {
                return Ok(RecoveryAction::Skipped);
            }
            self.compensate_swap(saga_id).await?;
            Ok(RecoveryAction::Compensated)
        }
    }

    /// Check if the new proofs for this swap are already in the database
    async fn check_db_for_swap_success(
        &self,
        saga_id: &uuid::Uuid,
        data: &SwapOperationData,
    ) -> Result<bool, Error> {
        if let (Some(blinded_messages), Some(start), Some(end)) = (
            data.blinded_messages.as_deref(),
            data.counter_start,
            data.counter_end,
        ) {
            if !blinded_messages.is_empty() {
                let keyset_id = blinded_messages[0].keyset_id;
                // Attempt to restore secrets to derive expected Ys
                if let Ok(premint_secrets) =
                    PreMintSecrets::restore_batch(keyset_id, &self.seed, start, end)
                {
                    // Derive Ys from secrets
                    let ys_result: Result<Vec<crate::nuts::PublicKey>, _> = premint_secrets
                        .secrets
                        .iter()
                        .map(|p| hash_to_curve(&p.secret.to_bytes()))
                        .collect();

                    if let Ok(ys) = ys_result {
                        let output_count = ys.len();
                        // Check if these Ys exist in the DB
                        if let Ok(existing_proofs) = self.localstore.get_proofs_by_ys(ys).await {
                            // If we find all proofs, it means the swap succeeded and we saved
                            // them. Only some of them can also come from restoring the wallet.
                            if output_count > 0 && existing_proofs.len() == output_count {
                                tracing::info!(
                                    "Swap saga {} - new proofs found in DB, cleaning up",
                                    saga_id
                                );
                                let mut reserved_proofs =
                                    self.localstore.get_reserved_proofs(saga_id).await?;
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
                                return Ok(true);
                            }
                        }
                    }
                }
            }
        }
        Ok(false)
    }

    /// Give recovered proofs the state the mint reports for them.
    ///
    /// Another wallet instance may have recovered the swap before. Its proofs can
    /// be spent and no longer stored, so the store alone cannot tell.
    pub(crate) async fn with_mint_states(
        &self,
        mut proofs: Vec<cdk_common::wallet::ProofInfo>,
    ) -> Result<Vec<cdk_common::wallet::ProofInfo>, Error> {
        let ys = proofs.iter().map(|proof| proof.y).collect();
        let states = self.mint_proof_states(ys).await?;
        for (proof, state) in proofs.iter_mut().zip(states) {
            proof.state = state.state;
        }

        Ok(proofs)
    }

    /// Store the proofs that are not stored yet, in the state the mint reports.
    ///
    /// For proofs of which some are stored: the others may have been spent and
    /// removed since.
    pub(crate) async fn add_missing_proofs(
        &self,
        mut proofs: Vec<cdk_common::wallet::ProofInfo>,
    ) -> Result<(), Error> {
        let ys = proofs.iter().map(|proof| proof.y).collect();
        let stored = self.localstore.get_proofs_by_ys(ys).await?;
        proofs.retain(|proof| stored.iter().all(|stored| stored.y != proof.y));
        if proofs.is_empty() {
            return Ok(());
        }

        let missing = self.with_mint_states(proofs).await?;
        if !self.localstore.add_proofs_if_absent(missing).await? {
            return Err(Error::ConcurrentUpdate);
        }
        Ok(())
    }

    /// Store the outputs of a swap and mark its inputs as Spent.
    ///
    /// Outputs that are stored already stay as they are. The inputs keep their
    /// row: another swap that finishes late could store them again otherwise.
    async fn store_recovered_swap(
        &self,
        new_proofs: Vec<cdk_common::wallet::ProofInfo>,
        inputs: &[cdk_common::wallet::ProofInfo],
    ) -> Result<(), Error> {
        if !self
            .localstore
            .add_proofs_if_absent(new_proofs.clone())
            .await?
        {
            self.add_missing_proofs(new_proofs).await?;
        }

        // A swap that is part of another operation has no inputs of its own.
        if !inputs.is_empty() {
            let input_ys = inputs.iter().map(|p| p.y).collect();
            self.localstore
                .update_proofs_state(input_ys, State::Spent)
                .await?;
        }

        Ok(())
    }

    /// Finish a swap whose outputs recovery got from the mint.
    ///
    /// The saga is claimed again, to keep others from releasing the inputs. The
    /// outputs are stored even if that fails: whoever has the saga now need not
    /// have them.
    async fn finish_recovered_swap(
        &self,
        mut saga: WalletSaga,
        new_proofs: Vec<cdk_common::wallet::ProofInfo>,
        inputs: &[cdk_common::wallet::ProofInfo],
    ) -> Result<RecoveryAction, Error> {
        let new_proofs = self.with_mint_states(new_proofs).await?;
        let claimed = self.claim_saga(&mut saga).await?;
        self.store_recovered_swap(new_proofs, inputs).await?;
        if !claimed {
            return Ok(RecoveryAction::Skipped);
        }

        self.localstore.delete_saga(&saga.id).await?;
        Ok(RecoveryAction::Recovered)
    }

    /// Complete a swap by restoring outputs from the mint.
    async fn complete_swap_from_restore(
        &self,
        mut saga: WalletSaga,
        data: &SwapOperationData,
        reserved_proofs: &[cdk_common::wallet::ProofInfo],
    ) -> Result<RecoveryAction, Error> {
        let new_proofs = self
            .restore_outputs(
                &saga.id,
                "Swap",
                data.blinded_messages.as_deref(),
                data.counter_start,
                data.counter_end,
            )
            .await?;
        if let Some(new_proofs) = new_proofs {
            return self
                .finish_recovered_swap(saga, new_proofs, reserved_proofs)
                .await;
        }

        if !self.claim_saga(&mut saga).await? {
            return Ok(RecoveryAction::Skipped);
        }
        tracing::warn!(
            "Swap saga {} - couldn't restore outputs, marking inputs as spent. \
             Run wallet.restore() to recover any missing proofs.",
            saga.id
        );
        if !reserved_proofs.is_empty() {
            let input_ys = reserved_proofs.iter().map(|p| p.y).collect();
            self.localstore
                .update_proofs_state(input_ys, State::Spent)
                .await?;
        }
        self.localstore.delete_saga(&saga.id).await?;

        Ok(RecoveryAction::Recovered)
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
        OperationData, ProofInfo, SwapOperationData, SwapSagaState, WalletSaga, WalletSagaState,
    };
    use cdk_common::Amount;

    use crate::nuts::{PreMintSecrets, SecretKey as NutSecretKey};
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
    async fn test_recover_swap_requested_proofs_not_spent() {
        // When proofs are NOT spent, the swap failed - should compensate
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

        // Should compensate (proofs not spent means swap failed)
        assert_eq!(report.compensated, 1);
        assert_eq!(report.recovered, 0);

        // Proofs should be released back to Unspent
        let proofs = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);

        // Saga should be deleted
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
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        let input = test_proof_info(test_keyset_id(), 5, mint_url.clone());
        let input_y = input.y;
        mock_client.set_proof_state(input_y, State::Spent);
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
}
