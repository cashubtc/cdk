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

use cdk_common::util::unix_time;
use cdk_common::wallet::{
    OperationData, ProofInfo, SendSagaState, SwapOperationData, SwapSagaState, Transaction,
    TransactionDirection, TransactionStatus, WalletSaga, WalletSagaState,
};
use tracing::instrument;

use crate::dhke::hash_secret_to_curve;
use crate::nuts::nut00::ProofsMethods;
use crate::nuts::{ProofId, Proofs, State, Token};
use crate::wallet::recovery::{InputProofState, RecoveryAction, RecoveryHelpers};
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
    async fn recover_or_compensate_swap(
        &self,
        saga_id: &uuid::Uuid,
        data: &SwapOperationData,
    ) -> Result<RecoveryAction, Error> {
        // 1. Fast Path: Check if new proofs are already in the DB (Local Success)
        if self.check_db_for_swap_success(saga_id, data).await? {
            return Ok(RecoveryAction::Recovered);
        }

        let (reserved_proofs, state_check_proofs) = if data.input_ys.is_empty() {
            let reserved = self.localstore.get_reserved_proofs(saga_id).await?;
            let state_check = reserved.clone();
            (reserved, state_check)
        } else {
            // Restore the exact original `input_ys` order required by v3
            // transaction transcripts.
            let fetched = crate::wallet::recovery::order_proofs_by_ys(
                self.localstore
                    .get_proofs_by_ys(data.input_ys.clone())
                    .await?,
                &data.input_ys,
            );
            // Only inputs still in a state this saga can own (`Reserved` or
            // `PendingSpent`). `Unspent` proofs are excluded so recovery never
            // replays inputs already released back to the wallet.
            let reserved: Vec<_> = fetched
                .iter()
                .filter(|proof| matches!(proof.state, State::Reserved | State::PendingSpent))
                .cloned()
                .collect();
            let state_check = if reserved.is_empty() {
                fetched
            } else {
                reserved.clone()
            };
            (reserved, state_check)
        };

        // An input another operation now holds was released and reserved
        // again, so this swap may never have reached the mint. Replaying it
        // would spend that operation's proofs.
        let held_elsewhere = reserved_proofs.iter().any(|proof| {
            proof
                .used_by_operation
                .is_some_and(|op| op != *saga_id && Some(op) != data.parent_operation_id)
        });

        // Never replay a child swap owned by a parent saga (e.g. a locked
        // send): if the original request never reached the mint, replaying
        // would execute an abandoned send (and for pre-v3 P2PK outputs without
        // stored pending_outputs, strand the locked output).
        let can_replay =
            data.parent_operation_id.is_none() && !held_elsewhere && !reserved_proofs.is_empty();

        // 2. Replay Path: Try to replay if this standalone swap still owns its inputs
        let mut replay_ambiguous = false;
        if !can_replay {
            tracing::info!(
                "Swap saga {} - skipping replay (parent={:?}), using state check and /restore",
                saga_id,
                data.parent_operation_id
            );
        } else {
            match self
                .try_replay_swap_request_outcome(
                    saga_id,
                    "Swap",
                    data.blinded_messages.as_deref(),
                    data.counter_start,
                    data.counter_end,
                    &reserved_proofs,
                )
                .await?
            {
                crate::wallet::recovery::ReplaySwapOutcome::Replayed(new_proofs) => {
                    let input_ys: Vec<_> = reserved_proofs.iter().map(|p| p.y).collect();
                    self.finalize_recovered_swap_proofs(saga_id, data, new_proofs, input_ys)
                        .await?;
                    return Ok(RecoveryAction::Recovered);
                }
                crate::wallet::recovery::ReplaySwapOutcome::AmbiguousFailure => {
                    replay_ambiguous = true;
                }
                crate::wallet::recovery::ReplaySwapOutcome::NotRecovered => {}
            }
        }

        // 3. State Check & Restore Path
        // Determine if we should attempt restore. We restore if:
        // A) Inputs are missing (assumed spent/lost)
        // B) Inputs are present and all marked SPENT at the mint
        // If any input is PENDING at the mint, or replay failed ambiguously and
        // inputs still appear UNSPENT (the mint may still be verifying the
        // original swap asynchronously before committing PENDING), we MUST skip
        // and retain both this swap saga and any parent send saga.
        let should_restore = if state_check_proofs.is_empty() {
            tracing::warn!(
                "Reserved proofs missing for swap saga {}, assuming spent and attempting restore.",
                saga_id
            );
            true
        } else {
            match self.check_input_proof_states(&state_check_proofs).await {
                Ok(InputProofState::AllSpent) => {
                    tracing::info!(
                        "Swap saga {} - input proofs spent, recovering outputs via /restore",
                        saga_id
                    );
                    true
                }
                Ok(InputProofState::AnyPending) => {
                    tracing::info!(
                        "Swap saga {} - input proofs are PENDING on mint, skipping to avoid premature compensation",
                        saga_id
                    );
                    return Ok(RecoveryAction::Skipped);
                }
                Ok(InputProofState::Unspent) if replay_ambiguous => {
                    tracing::info!(
                        "Swap saga {} - replay failed ambiguously and inputs appear UNSPENT; skipping to preserve recovery material",
                        saga_id
                    );
                    return Ok(RecoveryAction::Skipped);
                }
                Ok(InputProofState::Unspent) => {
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
            self.complete_swap_from_restore(saga_id, data, &reserved_proofs)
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
        if let (Some(blinded_messages), Some(start), Some(end)) = (
            data.blinded_messages.as_deref(),
            data.counter_start,
            data.counter_end,
        ) {
            if !blinded_messages.is_empty() {
                let keyset_id = blinded_messages[0].keyset_id;
                // Attempt to restore secrets to derive expected Ys
                if let Ok(premint_secrets) =
                    self.recovery_outputs(saga_id, keyset_id, start, end).await
                {
                    let ys_result: Result<Vec<crate::nuts::ProofId>, _> = premint_secrets
                        .iter()
                        .map(|p| {
                            hash_secret_to_curve(&p.secret, keyset_id.get_version()).map(Into::into)
                        })
                        .collect();

                    if let Ok(ys) = ys_result {
                        let expected_count = ys.len();
                        // Check if these Ys exist in the DB
                        if let Ok(existing_proofs) = self.localstore.get_proofs_by_ys(ys).await {
                            if expected_count > 0 && existing_proofs.len() == expected_count {
                                tracing::info!(
                                    "Swap saga {} - new proofs found in DB, finalizing",
                                    saga_id
                                );
                                if !data.input_ys.is_empty() {
                                    self.localstore
                                        .update_proofs_state(data.input_ys.clone(), State::Spent)
                                        .await?;
                                }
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

                                // Promote parent send saga if this swap produced
                                // locked outgoing outputs, then delete swap saga.
                                self.finalize_recovered_swap_proofs(
                                    saga_id,
                                    data,
                                    existing_proofs,
                                    vec![],
                                )
                                .await?;
                                return Ok(true);
                            }
                        }
                    }
                }
            }
        }
        Ok(false)
    }

    /// Complete a swap by restoring outputs from the mint.
    async fn complete_swap_from_restore(
        &self,
        saga_id: &uuid::Uuid,
        data: &SwapOperationData,
        reserved_proofs: &[cdk_common::wallet::ProofInfo],
    ) -> Result<(), Error> {
        let new_proofs = self
            .restore_outputs(
                saga_id,
                "Swap",
                data.blinded_messages.as_deref(),
                data.counter_start,
                data.counter_end,
            )
            .await?;

        let input_ys: Vec<_> = reserved_proofs.iter().map(|p| p.y).collect();

        match new_proofs {
            Some(proofs) => {
                self.finalize_recovered_swap_proofs(saga_id, data, proofs, input_ys)
                    .await?;
            }
            None => {
                if data.pending_outputs.is_some() {
                    return Err(Error::Custom(
                        "Pending swap outputs are unavailable; retaining the saga for retry"
                            .to_owned(),
                    ));
                }
                tracing::warn!(
                    "Swap saga {} - couldn't restore outputs, marking inputs as spent. \
                     Run wallet.restore() to recover any missing proofs.",
                    saga_id
                );
                self.localstore
                    .update_proofs_state(input_ys, State::Spent)
                    .await?;
                self.localstore.delete_saga(saga_id).await?;
            }
        }

        Ok(())
    }

    /// Persist recovered swap outputs, promoting a parent send saga to
    /// `TokenCreated` when the swap produced locked outgoing outputs (e.g. a
    /// Nutroot send) so the token remains discoverable via `get_pending_sends`.
    async fn finalize_recovered_swap_proofs(
        &self,
        saga_id: &uuid::Uuid,
        data: &SwapOperationData,
        mut new_proofs: Vec<ProofInfo>,
        input_ys: Vec<ProofId>,
    ) -> Result<(), Error> {
        if let Some(parent_id) = data.parent_operation_id {
            let has_locked_send_outputs = new_proofs.iter().any(|p| p.proof.spend_info.is_some());
            if has_locked_send_outputs {
                if let Some(mut parent_saga) = self.localstore.get_saga(&parent_id).await? {
                    if let OperationData::Send(ref mut send_data) = parent_saga.data {
                        let mut locked_proofs: Proofs = Vec::new();
                        for proof_info in &mut new_proofs {
                            if proof_info.proof.spend_info.is_some() {
                                proof_info.state = State::PendingSpent;
                                proof_info.used_by_operation = Some(parent_id);
                                locked_proofs.push(proof_info.proof.clone());
                            }
                        }

                        self.localstore.update_proofs(new_proofs, input_ys).await?;

                        let token_memo = if send_data.include_memo {
                            send_data.memo.clone()
                        } else {
                            None
                        };
                        let tx_amount = send_data.amount;
                        let tx_fee = send_data.fee.unwrap_or_else(|| {
                            data.input_amount
                                .checked_sub(data.output_amount)
                                .unwrap_or(crate::Amount::ZERO)
                        });
                        let tx_metadata = send_data.metadata.clone();
                        let token = Token::try_new(
                            self.mint_url.clone(),
                            locked_proofs.clone(),
                            token_memo.clone(),
                            self.unit.clone(),
                        )?;
                        let sent_ys = locked_proofs.ys()?;

                        // Persist the outgoing transaction BEFORE promoting the
                        // parent saga to TokenCreated so an interruption or
                        // write failure cannot leave a redeemable TokenCreated
                        // send permanently missing from transaction history.
                        self.upsert_transaction(Transaction {
                            mint_url: self.mint_url.clone(),
                            direction: TransactionDirection::Outgoing,
                            amount: tx_amount,
                            fee: tx_fee,
                            unit: self.unit.clone(),
                            ys: sent_ys,
                            timestamp: unix_time(),
                            memo: token_memo,
                            metadata: tx_metadata,
                            quote_id: None,
                            payment_request: None,
                            payment_proof: None,
                            payment_method: None,
                            saga_id: Some(parent_id),
                            status: TransactionStatus::Pending,
                        })
                        .await?;

                        send_data.counter_start = data.counter_start;
                        send_data.counter_end = data.counter_end;
                        send_data.token = Some(token.to_string());
                        send_data.proofs = Some(locked_proofs);
                        parent_saga
                            .update_state(WalletSagaState::Send(SendSagaState::TokenCreated));

                        if !self.localstore.update_saga(parent_saga).await? {
                            return Err(Error::ConcurrentUpdate);
                        }

                        self.localstore.delete_saga(saga_id).await?;
                        return Ok(());
                    }
                }
            }
        }

        self.localstore.update_proofs(new_proofs, input_ys).await?;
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

    use crate::nuts::{MintSecretKey, PreMintSecrets, SecretKey as NutSecretKey};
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
                parent_operation_id: None,
                input_amount: Amount::from(100),
                output_amount: Amount::from(90),
                counter_start: Some(0),
                counter_end: Some(10),
                blinded_messages: None,
                pending_outputs: None,
                input_ys: vec![],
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
                parent_operation_id: None,
                input_amount: Amount::from(100),
                output_amount: Amount::from(90),
                counter_start: Some(0),
                counter_end: Some(10),
                blinded_messages: None,
                pending_outputs: None,
                input_ys: vec![],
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
                input_digest: None,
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
                parent_operation_id: None,
                input_amount: Amount::from(100),
                output_amount: Amount::from(90),
                counter_start: Some(0),
                counter_end: Some(10),
                blinded_messages: None,
                pending_outputs: None,
                input_ys: vec![],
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
                parent_operation_id: None,
                input_amount: Amount::from(100),
                output_amount: Amount::from(90),
                counter_start: Some(0),
                counter_end: Some(10),
                blinded_messages: None,
                pending_outputs: None,
                input_ys: vec![],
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
                    c_pq: None,
                    amount: Amount::from(50),
                    keyset_id,
                    secret: p.secret.clone(),
                    c: NutSecretKey::generate().public_key().into(),
                    witness: None,
                    dleq: None,
                    p2pk_e: None,
                    spend_info: None,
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
                parent_operation_id: None,
                input_amount: Amount::from(100),
                output_amount: Amount::from(50),
                counter_start: Some(counter_start),
                counter_end: Some(counter_end),
                blinded_messages: Some(blinded_messages),
                pending_outputs: None,
                input_ys: vec![],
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
        let mint_key = MintSecretKey::from_slice(&[power + 1; 32]).unwrap();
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
                parent_operation_id: None,
                input_amount: Amount::from(5),
                output_amount: Amount::from(5),
                counter_start: Some(0),
                counter_end: Some(2),
                blinded_messages: Some(premint_secrets.blinded_messages()),
                pending_outputs: None,
                input_ys: vec![],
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

    /// A replay only includes saga inputs in a state the saga can own.
    #[tokio::test]
    async fn test_recover_swap_replay_skips_inputs_the_saga_no_longer_holds() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        let reserved = test_proof_info(test_keyset_id(), 4, mint_url.clone());
        let incoming = test_proof_info(test_keyset_id(), 2, mint_url.clone());
        let spent = test_proof_info(test_keyset_id(), 1, mint_url.clone());
        let (reserved_y, incoming_y, spent_y) = (reserved.y, incoming.y, spent.y);
        db.update_proofs(vec![reserved, incoming, spent], vec![])
            .await
            .unwrap();
        db.reserve_proofs(vec![reserved_y], &saga_id).await.unwrap();
        db.update_proofs_state(vec![spent_y], State::Spent)
            .await
            .unwrap();
        db.update_proofs_state(vec![incoming_y], State::Pending)
            .await
            .unwrap();

        let mut premint_secrets =
            PreMintSecrets::restore_batch(keyset_id, &wallet.seed, 0, 1).unwrap();
        for premint in premint_secrets.secrets.iter_mut() {
            premint.amount = Amount::from(4);
            premint.blinded_message.amount = Amount::from(4);
        }

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(7),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                parent_operation_id: None,
                input_amount: Amount::from(7),
                output_amount: Amount::from(4),
                counter_start: Some(0),
                counter_end: Some(1),
                blinded_messages: Some(premint_secrets.blinded_messages()),
                pending_outputs: None,
                input_ys: vec![reserved_y, incoming_y, spent_y],
            }),
        );
        db.add_saga(saga).await.unwrap();

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);

        let requests = mock_client.captured_swap_requests();
        assert_eq!(requests.len(), 1);
        let replayed = requests[0]
            .inputs()
            .iter()
            .map(|proof| proof.y().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(replayed, vec![reserved_y]);

        // Inputs the saga did not hold keep their state.
        let incoming = db.get_proofs_by_ys(vec![incoming_y]).await.unwrap();
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].state, State::Pending);
        let spent = db.get_proofs_by_ys(vec![spent_y]).await.unwrap();
        assert_eq!(spent.len(), 1);
        assert_eq!(spent[0].state, State::Spent);
        assert!(db
            .get_proofs_by_ys(vec![reserved_y])
            .await
            .unwrap()
            .is_empty());
    }

    /// A `SwapRequested` swap whose single 4-sat input is reserved by
    /// `holder`, started by `parent`
    async fn swap_with_input_held_by(
        parent: uuid::Uuid,
        holder: uuid::Uuid,
    ) -> (
        Arc<dyn cdk_common::database::WalletDatabase<cdk_common::database::Error> + Send + Sync>,
        Arc<MockMintConnector>,
        crate::Wallet,
        uuid::Uuid,
        cdk_common::ProofId,
    ) {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        let input = test_proof_info(test_keyset_id(), 4, mint_url.clone());
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        db.reserve_proofs(vec![input_y], &holder).await.unwrap();

        let mut premint_secrets =
            PreMintSecrets::restore_batch(keyset_id, &wallet.seed, 0, 1).unwrap();
        for premint in premint_secrets.secrets.iter_mut() {
            premint.amount = Amount::from(4);
            premint.blinded_message.amount = Amount::from(4);
        }

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(4),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                parent_operation_id: Some(parent),
                input_amount: Amount::from(4),
                output_amount: Amount::from(4),
                counter_start: Some(0),
                counter_end: Some(1),
                blinded_messages: Some(premint_secrets.blinded_messages()),
                pending_outputs: None,
                input_ys: vec![input_y],
            }),
        );
        db.add_saga(saga).await.unwrap();

        (db, mock_client, wallet, saga_id, input_y)
    }

    /// Child swaps owned by a parent operation do not replay `post_swap`; when
    /// the mint reports their inputs spent, recovery restores the outputs via
    /// `/restore`.
    #[tokio::test]
    async fn test_recover_child_swap_restores_without_replaying_when_spent() {
        let parent = uuid::Uuid::new_v4();
        let (db, mock_client, wallet, saga_id, input_y) =
            swap_with_input_held_by(parent, parent).await;
        let saga = db.get_saga(&saga_id).await.unwrap().unwrap();
        let OperationData::Swap(swap_data) = saga.data else {
            panic!("expected swap saga");
        };
        let outputs = swap_data.blinded_messages.unwrap();
        let power = outputs[0].amount.to_u64().trailing_zeros() as u8;
        let mint_key = MintSecretKey::from_slice(&[power + 1; 32]).unwrap();
        let sig = crate::nuts::BlindSignature::new(
            outputs[0].amount,
            crate::dhke::sign_message(&mint_key, &outputs[0].blinded_secret).unwrap(),
            outputs[0].keyset_id,
            &outputs[0].blinded_secret,
            &mint_key,
        )
        .unwrap();
        mock_client._set_restore_response(Ok(crate::nuts::RestoreResponse {
            outputs,
            signatures: vec![sig],
        }));
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: input_y,
                state: State::Spent,
                witness: None,
                input_digest: None,
            }],
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert!(mock_client.captured_swap_requests().is_empty());
        assert!(db.get_proofs_by_ys(vec![input_y]).await.unwrap().is_empty());
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    /// Child swaps whose inputs are still unspent at the mint compensate
    /// without replaying `post_swap`, leaving the parent's reservation intact.
    #[tokio::test]
    async fn test_recover_child_swap_compensates_without_replaying_when_unspent() {
        let parent = uuid::Uuid::new_v4();
        let (db, mock_client, wallet, saga_id, input_y) =
            swap_with_input_held_by(parent, parent).await;
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: input_y,
                state: State::Unspent,
                witness: None,
                input_digest: None,
            }],
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.compensated, 1);
        assert_eq!(report.recovered, 0);
        assert!(mock_client.captured_swap_requests().is_empty());
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let input = db.get_proofs_by_ys(vec![input_y]).await.unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0].state, State::Reserved);
        assert_eq!(input[0].used_by_operation, Some(parent));
    }

    /// An input another operation reserved after it was released is not
    /// replayed: the mint reports it unspent, so the swap never happened and
    /// the saga is compensated without touching that reservation.
    #[tokio::test]
    async fn test_recover_swap_does_not_replay_inputs_held_by_another_operation() {
        let parent = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        let (db, mock_client, wallet, saga_id, input_y) =
            swap_with_input_held_by(parent, other).await;
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: input_y,
                state: State::Unspent,
                witness: None,
                input_digest: None,
            }],
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.compensated, 1);
        assert_eq!(report.recovered, 0);
        assert!(mock_client.captured_swap_requests().is_empty());

        let input = db.get_proofs_by_ys(vec![input_y]).await.unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0].state, State::Reserved);
        assert_eq!(input[0].used_by_operation, Some(other));
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    /// When the mint reports swap inputs as `Pending` (swap in flight), recovery
    /// MUST skip and retain both the child swap saga and its parent send saga
    /// rather than compensating them prematurely.
    #[tokio::test]
    async fn test_recover_swap_skips_when_inputs_are_pending_and_retains_parent_send() {
        use cdk_common::wallet::{SendOperationData, SendSagaState, WalletSagaState};

        let parent = uuid::Uuid::new_v4();
        let (db, mock_client, wallet, saga_id, input_y) =
            swap_with_input_held_by(parent, parent).await;

        // Add parent Send saga in ProofsReserved state.
        let parent_saga = WalletSaga::new(
            parent,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            cdk_common::Amount::from(100),
            test_mint_url(),
            cdk_common::nuts::CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: cdk_common::Amount::from(100),
                ..Default::default()
            }),
        );
        db.add_saga(parent_saga).await.unwrap();

        // Replay fails (e.g. mint still processing) and check_state reports PENDING.
        mock_client.set_post_swap_response(Err(crate::Error::Custom("swap in flight".to_owned())));
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: input_y,
                state: State::Pending,
                witness: None,
                input_digest: None,
            }],
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.compensated, 0);
        assert_eq!(report.failed, 0);
        assert_eq!(report.skipped, 2);

        // Both child swap saga and parent send saga remain intact for retry.
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
        assert!(db.get_saga(&parent).await.unwrap().is_some());
    }

    /// When a standalone swap's replay fails with an ambiguous transport/timeout
    /// error and the mint still reports inputs `UNSPENT` (for example while the
    /// mint's detached swap task is still verifying before committing `PENDING`),
    /// recovery MUST skip and preserve the swap saga so a later pass can recover
    /// once the mint finishes.
    #[tokio::test]
    async fn test_recover_swap_skips_on_ambiguous_replay_failure_even_if_unspent() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        let input = test_proof_info(test_keyset_id(), 4, mint_url.clone());
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        db.reserve_proofs(vec![input_y], &saga_id).await.unwrap();

        let mut premint_secrets =
            PreMintSecrets::restore_batch(keyset_id, &wallet.seed, 0, 1).unwrap();
        for premint in premint_secrets.secrets.iter_mut() {
            premint.amount = Amount::from(4);
            premint.blinded_message.amount = Amount::from(4);
        }

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(4),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                parent_operation_id: None,
                input_amount: Amount::from(4),
                output_amount: Amount::from(4),
                counter_start: Some(0),
                counter_end: Some(1),
                blinded_messages: Some(premint_secrets.blinded_messages()),
                pending_outputs: None,
                input_ys: vec![input_y],
            }),
        );
        db.add_saga(saga).await.unwrap();

        // Ambiguous timeout on replay while mint still snapshots UNSPENT.
        mock_client.set_post_swap_response(Err(crate::Error::HttpError(
            None,
            "request timed out".to_owned(),
        )));
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: input_y,
                state: State::Unspent,
                witness: None,
                input_digest: None,
            }],
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.compensated, 0);
        assert_eq!(report.failed, 0);
        assert_eq!(report.skipped, 1);

        // Saga and input reservation remain intact.
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());

        // Contrast: a definitive mint rejection + UNSPENT DOES compensate.
        mock_client.set_post_swap_response(Err(crate::Error::InactiveKeyset));
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: input_y,
                state: State::Unspent,
                witness: None,
                input_digest: None,
            }],
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.compensated, 1);
        assert_eq!(report.skipped, 0);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    /// Regression test: when a locked send's initial `post_swap` failed before
    /// reaching the mint (`Send(ProofsReserved)` + `Swap(SwapRequested)`),
    /// recovery MUST NOT replay `post_swap` (which would spend the inputs and,
    /// for pre-v3 P2PK sends without `pending_outputs`, strand the locked
    /// output). Instead it checks the mint, compensates both sagas, and
    /// releases the input proofs back to `Unspent`.
    #[tokio::test]
    async fn test_recover_abandoned_locked_send_compensates_without_replaying_child_swap() {
        use cdk_common::wallet::{SendOperationData, SendSagaState, WalletSagaState};

        let parent = uuid::Uuid::new_v4();
        let (db, mock_client, wallet, saga_id, input_y) =
            swap_with_input_held_by(parent, parent).await;

        let parent_saga = WalletSaga::new(
            parent,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            cdk_common::Amount::from(4),
            test_mint_url(),
            cdk_common::nuts::CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: cdk_common::Amount::from(4),
                ..Default::default()
            }),
        );
        db.add_saga(parent_saga).await.unwrap();

        // Mint reports inputs still UNSPENT (original post_swap never arrived),
        // even though the mock would accept a new post_swap if called.
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: input_y,
                state: State::Unspent,
                witness: None,
                input_digest: None,
            }],
        }));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.compensated, 2);
        assert_eq!(report.recovered, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.failed, 0);
        assert!(
            mock_client.captured_swap_requests().is_empty(),
            "child swap recovery must not replay post_swap for an abandoned send"
        );
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        assert!(db.get_saga(&parent).await.unwrap().is_none());

        let proofs = db.get_proofs_by_ys(vec![input_y]).await.unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].state, State::Unspent);
        assert_eq!(proofs[0].used_by_operation, None);
    }
}
