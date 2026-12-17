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

use cdk_common::wallet::{
    OperationData, ProofInfo, SendSagaState, SwapOperationData, SwapSagaState, WalletSaga,
    WalletSagaState,
};
use tracing::instrument;

use crate::nuts::State;
use crate::wallet::recovery::{DetailedOutputRecoveryResult, MintProofStates, RecoveryAction};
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
            WalletSagaState::Swap(s) => s,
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

        if let Some(parent_id) = data.parent_operation_id {
            if let Some(parent) = self.localstore.get_saga(&parent_id).await? {
                match &parent.state {
                    WalletSagaState::Send(SendSagaState::ProofsReserved) => {
                        let is_active_prep = match &parent.data {
                            OperationData::Send(send_data) => send_data
                                .swap_preparation
                                .as_ref()
                                .is_some_and(|prep| prep.swap_operation_id == saga.id),
                            _ => false,
                        };
                        if is_active_prep {
                            tracing::info!(
                                "Swap saga {} is owned by parent send saga {} in ProofsReserved - deferring to parent recovery",
                                saga.id,
                                parent_id
                            );
                            return Ok(RecoveryAction::Skipped);
                        }
                    }
                    WalletSagaState::Send(
                        SendSagaState::TokenCreated | SendSagaState::RollingBack,
                    ) => {
                        tracing::info!(
                            "Swap saga {} belongs to parent send saga {} past preparation - cleaning up child saga",
                            saga.id,
                            parent_id
                        );
                        self.cleanup_stale_parent_swap(&saga.id, data).await?;
                        return Ok(RecoveryAction::Recovered);
                    }
                    _ => {}
                }
            }
        }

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

    /// Clean up a child swap saga whose parent send saga has already moved past
    /// preparation.
    async fn cleanup_stale_parent_swap(
        &self,
        saga_id: &uuid::Uuid,
        data: &SwapOperationData,
    ) -> Result<(), Error> {
        if self.find_existing_swap_outputs(data).await?.is_some() {
            if let Some(ref input_ys) = data.input_ys {
                let mut inputs = self.localstore.get_proofs_by_ys(input_ys.clone()).await?;
                let mut dirty = Vec::new();
                for proof in &mut inputs {
                    if proof.state != State::Spent || proof.used_by_operation.is_some() {
                        proof.state = State::Spent;
                        proof.used_by_operation = None;
                        dirty.push(proof.clone());
                    }
                }
                if !dirty.is_empty() {
                    self.localstore.update_proofs(dirty, vec![]).await?;
                }
            }
        }

        self.localstore.delete_saga(saga_id).await?;
        Ok(())
    }

    /// Load the swap's input proofs from persisted `input_ys`, falling back to
    /// reservations owned by `saga_id` for legacy sagas.
    async fn load_swap_input_proofs(
        &self,
        saga_id: &uuid::Uuid,
        data: &SwapOperationData,
    ) -> Result<Vec<ProofInfo>, Error> {
        match &data.input_ys {
            Some(ys) if !ys.is_empty() => Ok(self.localstore.get_proofs_by_ys(ys.clone()).await?),
            _ => Ok(self.localstore.get_reserved_proofs(saga_id).await?),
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
        saga_id: &uuid::Uuid,
        data: &SwapOperationData,
    ) -> Result<RecoveryAction, Error> {
        // 1. Fast Path: Check if new proofs are already in the DB (Local Success)
        if self.check_db_for_swap_success(saga_id, data).await? {
            return Ok(RecoveryAction::Recovered);
        }

        let input_proofs = self.load_swap_input_proofs(saga_id, data).await?;

        // 2. Replay Path: Try to replay if we have inputs
        // We can only replay if we have the inputs to construct the request
        if !input_proofs.is_empty() {
            if let Some(recovered) = self
                .try_replay_swap_outputs(saga_id, "Swap", data, &input_proofs)
                .await?
            {
                let new_proofs: Vec<_> = recovered.into_iter().map(|o| o.proof_info).collect();
                let input_ys: Vec<_> = input_proofs.iter().map(|p| p.y).collect();
                self.localstore.update_proofs(new_proofs, input_ys).await?;
                self.localstore.delete_saga(saga_id).await?;
                return Ok(RecoveryAction::Recovered);
            }
        }

        // 3. State Check & Restore Path
        // Determine if we should attempt restore. We restore if:
        // A) Inputs are missing (assumed spent/lost)
        // B) Inputs are present and all reported SPENT at the mint
        let check_ys: Vec<_> = match &data.input_ys {
            Some(ys) if !ys.is_empty() => ys.clone(),
            _ => input_proofs.iter().map(|p| p.y).collect(),
        };

        let should_restore = if check_ys.is_empty() {
            tracing::warn!(
                "Reserved proofs missing for swap saga {}, assuming spent and attempting restore.",
                saga_id
            );
            true
        } else {
            match self.check_mint_proof_states(&check_ys).await {
                Ok(MintProofStates::AllSpent) => {
                    tracing::info!(
                        "Swap saga {} - input proofs spent, recovering outputs via /restore",
                        saga_id
                    );
                    true
                }
                Ok(MintProofStates::AllUnspent) => {
                    tracing::info!(
                        "Swap saga {} - input proofs not spent, compensating",
                        saga_id
                    );
                    false
                }
                Ok(MintProofStates::Ambiguous) => {
                    tracing::warn!(
                        "Swap saga {} - input proof states are ambiguous (e.g. pending), skipping",
                        saga_id
                    );
                    return Ok(RecoveryAction::Skipped);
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
            self.complete_swap_from_restore(saga_id, data, &input_proofs)
                .await?;
            Ok(RecoveryAction::Recovered)
        } else {
            // Inputs exist and are Unspent -> Compensate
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
        if self.find_existing_swap_outputs(data).await?.is_some() {
            tracing::info!(
                "Swap saga {} - new proofs found in DB, cleaning up",
                saga_id
            );
            let mut input_proofs = self.load_swap_input_proofs(saga_id, data).await?;
            for proof in input_proofs.iter_mut() {
                proof.state = State::Spent;
                proof.used_by_operation = None;
            }

            if !input_proofs.is_empty() {
                self.localstore.update_proofs(input_proofs, vec![]).await?;
            }

            self.localstore.delete_saga(saga_id).await?;
            return Ok(true);
        }

        Ok(false)
    }

    /// Complete a swap by restoring outputs from the mint.
    async fn complete_swap_from_restore(
        &self,
        saga_id: &uuid::Uuid,
        data: &SwapOperationData,
        input_proofs: &[ProofInfo],
    ) -> Result<(), Error> {
        let input_ys: Vec<_> = input_proofs.iter().map(|p| p.y).collect();

        match self.restore_swap_outputs(saga_id, "Swap", data).await? {
            DetailedOutputRecoveryResult::Restored(recovered) => {
                let proofs: Vec<_> = recovered.into_iter().map(|o| o.proof_info).collect();
                self.localstore.update_proofs(proofs, input_ys).await?;
            }
            DetailedOutputRecoveryResult::EmptyResponse
            | DetailedOutputRecoveryResult::Unavailable => {
                tracing::warn!(
                    "Swap saga {} - couldn't restore outputs, marking inputs as spent. \
                     Run wallet.restore() to recover any missing proofs.",
                    saga_id
                );
                if !input_ys.is_empty() {
                    self.localstore
                        .update_proofs_state(input_ys, State::Spent)
                        .await?;
                }
            }
        }

        self.localstore.delete_saga(saga_id).await?;

        Ok(())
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
                pre_mint_secrets: None,
                send_blinded_secrets: None,
                input_ys: None,
                parent_operation_id: None,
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
                pre_mint_secrets: None,
                send_blinded_secrets: None,
                input_ys: None,
                parent_operation_id: None,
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
                pre_mint_secrets: None,
                send_blinded_secrets: None,
                input_ys: None,
                parent_operation_id: None,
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
                pre_mint_secrets: None,
                send_blinded_secrets: None,
                input_ys: None,
                parent_operation_id: None,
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
                pre_mint_secrets: None,
                send_blinded_secrets: None,
                input_ys: None,
                parent_operation_id: None,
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
                pre_mint_secrets: None,
                send_blinded_secrets: None,
                input_ys: None,
                parent_operation_id: None,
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

    #[tokio::test]
    async fn test_recover_standalone_conditional_swap_via_restore() {
        use cdk_common::amount::{FeeAndAmounts, SplitTarget};
        use cdk_common::wallet::PersistedPreMint;

        use crate::nuts::{BlindSignature, RestoreResponse, SpendingConditions};

        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        let input = test_proof_info(keyset_id, 16, mint_url.clone());
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        db.reserve_proofs(vec![input_y], &saga_id).await.unwrap();

        let receiver_sk = NutSecretKey::generate();
        let conditions = SpendingConditions::new_p2pk(receiver_sk.public_key(), None);
        let fee_and_amounts = FeeAndAmounts::from((0, vec![1, 2, 4, 8, 16]));

        let mut conditional = PreMintSecrets::with_conditions(
            keyset_id,
            Amount::from(8),
            &SplitTarget::default(),
            &conditions,
            &fee_and_amounts,
        )
        .unwrap();
        let change = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            Amount::from(8),
            &SplitTarget::default(),
            &fee_and_amounts,
        )
        .unwrap();
        let persisted_premints: Vec<PersistedPreMint> = conditional
            .secrets
            .iter()
            .map(|pm| PersistedPreMint {
                pre_mint: pm.clone(),
                p2pk_e: None,
            })
            .collect();
        conditional.combine(change);
        conditional.sort_secrets();

        let outputs = conditional.blinded_messages();
        let signatures: Vec<BlindSignature> = {
            let signing_keys = mock_client.mint_signing_keys.lock().unwrap();
            let signing_keys = signing_keys.as_ref().unwrap();
            outputs
                .iter()
                .map(|output| BlindSignature {
                    amount: output.amount,
                    keyset_id: output.keyset_id,
                    c: crate::dhke::sign_message(
                        &signing_keys[&output.amount],
                        &output.blinded_secret,
                    )
                    .unwrap(),
                    dleq: None,
                })
                .collect()
        };

        mock_client.set_post_swap_response(Err(crate::Error::TokenAlreadySpent));
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: input_y,
                state: State::Spent,
                witness: None,
            }],
        }));
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs: outputs.clone(),
            signatures,
        }));

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(16),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(16),
                output_amount: Amount::from(16),
                counter_start: Some(0),
                counter_end: Some(1),
                blinded_messages: Some(outputs),
                pre_mint_secrets: Some(persisted_premints),
                send_blinded_secrets: None,
                input_ys: Some(vec![input_y]),
                parent_operation_id: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert_eq!(report.failed, 0);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let proofs = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 2);
        for proof_info in &proofs {
            assert_valid_mock_signature(&proof_info.proof);
        }
        assert_eq!(
            proofs
                .iter()
                .filter(|p| p.spending_condition.is_some())
                .count(),
            1
        );
        assert_eq!(
            proofs
                .iter()
                .filter(|p| p.derivation_index == Some(0))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn test_recover_swap_requested_pending_inputs_skips() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(100),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(100),
                output_amount: Amount::from(100),
                counter_start: Some(0),
                counter_end: Some(1),
                blinded_messages: None,
                pre_mint_secrets: None,
                send_blinded_secrets: None,
                input_ys: Some(vec![proof_y]),
                parent_operation_id: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: proof_y,
                state: State::Pending,
                witness: None,
            }],
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.skipped, 1);
        assert_eq!(report.compensated, 0);
        assert_eq!(report.recovered, 0);
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
        assert_eq!(db.get_reserved_proofs(&saga_id).await.unwrap().len(), 1);
    }
}
