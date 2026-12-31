//! Swap Saga - Type State Pattern Implementation
//!
//! This module implements the saga pattern for swap operations using the typestate
//! pattern to enforce valid state transitions at compile-time.
//!
//! # State Flow
//!
//! ```text
//! [saga created] ──► ProofsReserved ──► SwapRequested ──► [completed]
//!                         │                   │
//!                         │                   ├─ replay succeeds ───► [completed]
//!                         │                   ├─ proofs spent ──────► [completed] (via /restore)
//!                         │                   ├─ proofs not spent ──► [compensated]
//!                         │                   └─ mint unreachable ──► [skipped]
//!                         │
//!                         └─ recovery ─────────────────────────────► [compensated]
//! ```
//!
//! # States
//!
//! | State | Description |
//! |-------|-------------|
//! | `ProofsReserved` | Saga persisted and input proofs reserved, ready to execute |
//! | `SwapRequested` | Swap request sent to mint, awaiting signatures for new proofs |
//!
//! # Recovery Outcomes
//!
//! | Outcome | Description |
//! |---------|-------------|
//! | `[completed]` | Swap succeeded, new proofs saved to wallet |
//! | `[compensated]` | Swap rolled back, input proofs released back to wallet |
//! | `[skipped]` | Recovery deferred (mint unreachable), will retry on next recovery |

use std::collections::HashMap;

use cdk_common::nut00::SpendInfo;
use cdk_common::nuts::nut13::derive_v3_secret_key;
use cdk_common::wallet::{
    KeysetLoadPolicy, OperationData, ProofInfo, SwapOperationData, SwapOutput, SwapSagaState,
    WalletSaga, WalletSagaState,
};
use tracing::instrument;

use self::state::{Finalized, Initial, Prepared};
use crate::amount::SplitTarget;
use crate::dhke::construct_proofs;
use crate::nuts::nut00::ProofsMethods;
use crate::nuts::{nut10, Proofs, SpendingConditions, State};
use crate::wallet::blind_signature::{
    validate_mint_response_signatures, SignatureAmountValidation,
};
use crate::wallet::saga::{
    add_compensation, clear_compensations, execute_compensations, new_compensations, Compensations,
    RevertProofReservation as RevertSwapProofReservation,
};
use crate::wallet::swap::ProofReservation;
use crate::{Amount, Error, Wallet};

pub(crate) mod resume;
pub(crate) mod state;

/// Swap saga using typestate pattern for compile-time state transition safety.
pub(crate) struct SwapSaga<'a, S> {
    /// Wallet reference
    wallet: &'a Wallet,
    /// Compensating actions in LIFO order (most recent first)
    compensations: Compensations,
    /// State-specific data
    state_data: S,
}

impl<'a> SwapSaga<'a, Initial> {
    /// Create a new swap saga in the Initial state.
    pub fn new(wallet: &'a Wallet) -> Self {
        let operation_id = uuid::Uuid::now_v7();

        Self {
            wallet,
            compensations: new_compensations(),
            state_data: Initial {
                operation_id,
                keyset_policy: Default::default(),
                parent_operation_id: None,
                v3_spends: Default::default(),
            },
        }
    }

    /// Supply pre-resolved v3 spend keys for non-seed-derived swap inputs
    /// (for example, sweeping a receiver-keyed proof with caller/keyring keys).
    pub(crate) fn with_v3_spends(mut self, v3_spends: crate::wallet::nutroot::V3Spends) -> Self {
        self.state_data.v3_spends = v3_spends;
        self
    }

    /// Record the parent operation that holds the input reservation
    ///
    /// Recovery replays the swap only with inputs held by this saga or by
    /// this parent, so a reservation another operation took later is not
    /// spent by the replay.
    pub(crate) fn with_parent_operation(mut self, parent_operation_id: uuid::Uuid) -> Self {
        self.state_data.parent_operation_id = Some(parent_operation_id);
        self
    }

    /// Prepare the swap operation.
    ///
    /// Gets the active keyset, calculates fees, validates the swap plan without
    /// writing to the database, persists saga state for crash recovery, reserves
    /// the input proofs, and then allocates the counter range and builds the
    /// swap request.
    ///
    /// # Compensation
    ///
    /// On reservation or swap-creation failure, executes compensations to delete
    /// the persisted saga record and release any proofs owned by this operation.
    /// When `proof_reservation` is [`ProofReservation::Skip`], the swap does
    /// not own the proof reservation and skips both the reservation call and
    /// the corresponding compensation registration.
    #[cfg(test)]
    #[instrument(skip_all)]
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare(
        self,
        amount: Option<Amount>,
        amount_split_target: SplitTarget,
        input_proofs: Proofs,
        spending_conditions: Option<SpendingConditions>,
        use_p2bk: bool,
        include_fees: bool,
        proof_reservation: ProofReservation,
    ) -> Result<SwapSaga<'a, Prepared>, Error> {
        self.prepare_with_nutroot(
            amount,
            amount_split_target,
            input_proofs,
            spending_conditions,
            use_p2bk,
            include_fees,
            proof_reservation,
            None,
        )
        .await
    }

    /// Prepare a swap operation, optionally locking the send outputs to a
    /// NUT-18 `nutroot` option instead of NUT-10 spending conditions.
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare_with_nutroot(
        mut self,
        amount: Option<Amount>,
        amount_split_target: SplitTarget,
        input_proofs: Proofs,
        spending_conditions: Option<SpendingConditions>,
        use_p2bk: bool,
        include_fees: bool,
        proof_reservation: ProofReservation,
        nutroot: Option<crate::nuts::nut18::NutrootOption>,
    ) -> Result<SwapSaga<'a, Prepared>, Error> {
        tracing::info!(
            "Preparing swap with operation {}",
            self.state_data.operation_id
        );

        let keyset_policy = self.state_data.keyset_policy;
        let active_keyset_id = self
            .wallet
            .active_keyset_for_lock_with_policy(
                spending_conditions.is_some(),
                nutroot.is_some(),
                keyset_policy,
            )
            .await?
            .id;
        let fee_and_amounts = self
            .wallet
            .get_keyset_fees_and_amounts_by_id_with_policy(active_keyset_id, keyset_policy)
            .await?;

        let fee_breakdown = self.wallet.get_proofs_fee(&input_proofs).await?;
        let input_ys = input_proofs.ys()?;
        let input_amount = input_proofs.total_amount()?;
        let output_amount = input_amount
            .checked_sub(fee_breakdown.total)
            .ok_or(Error::InsufficientFunds)?;

        let plan = self
            .wallet
            .plan_swap(
                active_keyset_id,
                &fee_and_amounts,
                amount,
                amount_split_target,
                &input_proofs,
                spending_conditions.clone(),
                include_fees,
                use_p2bk,
                &fee_breakdown,
                nutroot.as_ref(),
            )
            .await?;
        let send_amount = plan.send_amount;

        let mut saga = WalletSaga::new(
            self.state_data.operation_id,
            WalletSagaState::Swap(SwapSagaState::ProofsReserved),
            input_amount,
            self.wallet.mint_url.clone(),
            self.wallet.unit.clone(),
            OperationData::Swap(SwapOperationData {
                input_amount,
                output_amount,
                counter_start: None,
                counter_end: None,
                blinded_messages: None,
                input_ys: input_ys.clone(),
                parent_operation_id: self.state_data.parent_operation_id,
                pending_outputs: None,
            }),
        );

        // Persist recovery information before a reservation can commit, even if
        // preparation is cancelled before the database acknowledges the write.
        self.wallet.localstore.add_saga(saga.clone()).await?;

        // Only register compensation and reserve proofs if we own the proof
        // reservation. When called from a parent saga (send, melt, receive)
        // with ProofReservation::Skip, the parent is responsible for its own
        // proof lifecycle management.
        if proof_reservation == ProofReservation::Reserve {
            // Registered before reserving so a refused reservation still
            // deletes the saga row. `release_proofs` only touches proofs owned
            // by this operation, so it cannot release proofs reserved elsewhere.
            add_compensation(
                &mut self.compensations,
                Box::new(RevertSwapProofReservation {
                    localstore: self.wallet.localstore.clone(),
                    proof_ys: input_ys.clone(),
                    saga_id: self.state_data.operation_id,
                }),
            )
            .await;

            if let Err(err) = self
                .wallet
                .localstore
                .reserve_proofs(input_ys.clone(), &self.state_data.operation_id)
                .await
            {
                if let Err(e) = execute_compensations(&mut self.compensations).await {
                    tracing::warn!("Failed to compensate swap prepare: {}", e);
                }
                return Err(err.into());
            }
        }

        let (pre_swap, counter_start, counter_end) = match self
            .wallet
            .create_swap(
                active_keyset_id,
                &fee_and_amounts,
                input_proofs,
                plan,
                &fee_breakdown,
            )
            .await
        {
            Ok(created) => created,
            Err(err) => {
                match proof_reservation {
                    ProofReservation::Reserve => {
                        if let Err(e) = execute_compensations(&mut self.compensations).await {
                            tracing::warn!("Failed to compensate swap prepare: {}", e);
                        }
                    }
                    ProofReservation::Skip => {
                        if let Err(e) = self
                            .wallet
                            .localstore
                            .delete_saga(&self.state_data.operation_id)
                            .await
                        {
                            tracing::warn!(
                                "Failed to delete swap saga {}: {}",
                                self.state_data.operation_id,
                                e
                            );
                        }
                    }
                }
                return Err(err);
            }
        };

        if let OperationData::Swap(ref mut data) = saga.data {
            let (counter_start, counter_end) =
                crate::wallet::recovery::counter_range_from_premints(&pre_swap.pre_mint_secrets)
                    .unwrap_or((counter_start, counter_end));
            data.counter_start = Some(counter_start);
            data.counter_end = Some(counter_end);
            data.pending_outputs = (!pre_swap.nutroot_spend_info.is_empty()).then(|| {
                pre_swap
                    .pre_mint_secrets
                    .secrets
                    .iter()
                    .map(|premint| SwapOutput {
                        blinded_message: premint.blinded_message.clone(),
                        secret: premint.secret.clone(),
                        r: premint.r.clone(),
                        derivation_index: premint.derivation_index,
                        spend_info: pre_swap
                            .nutroot_spend_info
                            .iter()
                            .find(|(secret, _)| *secret == premint.secret)
                            .map(|(_, info)| info.clone()),
                    })
                    .collect()
            });
        }

        Ok(SwapSaga {
            wallet: self.wallet,
            compensations: self.compensations,
            state_data: Prepared {
                operation_id: self.state_data.operation_id,
                send_amount,
                input_ys,
                spending_conditions,
                pre_swap,
                proof_reservation,
                v3_spends: self.state_data.v3_spends,
                saga,
            },
        })
    }
}

impl<'a> SwapSaga<'a, Prepared> {
    /// Execute the swap operation.
    ///
    /// Updates saga state for recovery, posts swap to mint, constructs new
    /// proofs from response, updates database, and deletes saga record.
    #[instrument(skip_all)]
    pub async fn execute(mut self) -> Result<SwapSaga<'a, Finalized>, Error> {
        tracing::info!(
            "Executing swap for operation {}",
            self.state_data.operation_id
        );

        let mint_url = &self.wallet.mint_url;
        let unit = &self.wallet.unit;
        let operation_id = self.state_data.operation_id;

        let mut swap_request = self.state_data.pre_swap.swap_request.clone();
        if let Err(err) = self
            .wallet
            .sign_v3_swap(&mut swap_request, &self.state_data.v3_spends)
            .await
        {
            tracing::error!("Failed to sign v3 swap inputs: {}", err);
            execute_compensations(&mut self.compensations).await?;
            return Err(err);
        }

        // Persist signed v3 witnesses before dispatch so crash recovery replays
        // the exact signed request and hits the mint's NUT-19 cache instead of
        // re-signing with fresh Schnorr randomness.
        if swap_request
            .inputs()
            .iter()
            .any(|p| p.keyset_id.get_version().uses_nutroot())
        {
            let mut stored_inputs = self
                .wallet
                .localstore
                .get_proofs_by_ys(self.state_data.input_ys.clone())
                .await?;
            for info in &mut stored_inputs {
                if let Some(signed) = swap_request
                    .inputs()
                    .iter()
                    .find(|p| p.secret == info.proof.secret)
                {
                    info.proof.witness = signed.witness.clone();
                }
            }
            if !stored_inputs.is_empty() {
                self.wallet
                    .localstore
                    .update_proofs(stored_inputs, vec![])
                    .await?;
            }
        }

        let mut saga = self.state_data.saga.clone();
        saga.update_state(WalletSagaState::Swap(SwapSagaState::SwapRequested));
        if let OperationData::Swap(ref mut data) = saga.data {
            data.blinded_messages = Some(self.state_data.pre_swap.swap_request.outputs().clone());
        }

        if !self.wallet.localstore.update_saga(saga).await? {
            return Err(Error::ConcurrentUpdate);
        }

        let swap_response = match self.wallet.client.post_swap(swap_request).await {
            Ok(response) => response,
            Err(err) => {
                if err.is_definitive_failure() {
                    tracing::error!("Failed to post swap request (definitive): {}", err);
                    execute_compensations(&mut self.compensations).await?;
                } else {
                    tracing::warn!("Failed to post swap request (ambiguous): {}.", err,);
                }
                return Err(err);
            }
        };

        let active_keyset_id = self.state_data.pre_swap.pre_mint_secrets.keyset_id;
        let active_keys = self
            .wallet
            .keyset_keys_with_policy(active_keyset_id, KeysetLoadPolicy::default())
            .await?;

        validate_mint_response_signatures(
            self.wallet,
            &swap_response.signatures,
            self.state_data.pre_swap.swap_request.outputs().iter(),
            SignatureAmountValidation::Exact,
        )
        .await?;

        #[cfg(feature = "nut501")]
        let mut issuance = HashMap::new();
        #[cfg(feature = "nut501")]
        if active_keyset_id.get_version() == crate::nuts::KeySetVersion::Version03
            && self.state_data.send_amount.is_some()
            && self.state_data.proof_reservation == ProofReservation::Reserve
        {
            for (output, promise) in self
                .state_data
                .pre_swap
                .pre_mint_secrets
                .secrets
                .iter()
                .zip(&swap_response.signatures)
            {
                issuance.insert(output.secret.clone(), (output.r.clone(), promise.clone()));
            }
        }

        let post_swap_proofs = construct_proofs(
            swap_response.signatures,
            self.state_data.pre_swap.pre_mint_secrets.rs(),
            self.state_data.pre_swap.pre_mint_secrets.secrets(),
            &active_keys,
        )?;

        let mut added_proofs = Vec::new();
        let change_proofs;
        let send_proofs;

        let fee_and_amounts = self
            .wallet
            .get_keyset_fees_and_amounts_by_id(active_keyset_id)
            .await?;

        match self.state_data.send_amount {
            Some(amount) => {
                let nutroot_spend_info = &self.state_data.pre_swap.nutroot_spend_info;
                let is_nutroot = |p: &crate::nuts::Proof| {
                    nutroot_spend_info
                        .iter()
                        .any(|(secret, _)| *secret == p.secret)
                };
                let (proofs_with_condition, proofs_without_condition): (Proofs, Proofs) =
                    post_swap_proofs
                        .into_iter()
                        .partition(|p| nut10::Secret::try_from(&p.secret).is_ok() || is_nutroot(p));

                let (mut proofs_to_send, proofs_to_keep) =
                    match &self.state_data.spending_conditions {
                        Some(_) => (proofs_with_condition, proofs_without_condition),
                        None if !nutroot_spend_info.is_empty() => {
                            // Nutroot-locked outputs carry the spend info the
                            // payee needs (NUT-18).
                            let mut locked = proofs_with_condition;
                            for proof in &mut locked {
                                proof.spend_info = nutroot_spend_info
                                    .iter()
                                    .find(|(secret, _)| *secret == proof.secret)
                                    .map(|(_, info)| info.clone());
                            }
                            (locked, proofs_without_condition)
                        }
                        None => {
                            let mut all_proofs = proofs_without_condition;
                            all_proofs.reverse();

                            let mut proofs_to_send = Proofs::new();
                            let mut proofs_to_keep = Proofs::new();
                            // Match the denominations `create_swap` used for the
                            // send outputs, not the change split target.
                            let mut amount_split =
                                amount.split_targeted(&SplitTarget::default(), &fee_and_amounts)?;

                            for proof in all_proofs {
                                if let Some(idx) =
                                    amount_split.iter().position(|&a| a == proof.amount)
                                {
                                    proofs_to_send.push(proof);
                                    amount_split.remove(idx);
                                } else {
                                    proofs_to_keep.push(proof);
                                }
                            }

                            (proofs_to_send, proofs_to_keep)
                        }
                    };

                if let Some(ephemeral_keys) = &self.state_data.pre_swap.p2bk_secret_keys {
                    for (i, proof) in proofs_to_send.iter_mut().enumerate() {
                        let e_key = if ephemeral_keys.len() == 1 {
                            &ephemeral_keys[0]
                        } else {
                            &ephemeral_keys[i]
                        };
                        proof.p2pk_e = Some(e_key.public_key());
                    }
                }

                let parent_op = match &self.state_data.saga.data {
                    OperationData::Swap(data) => data.parent_operation_id,
                    _ => None,
                };
                let send_proofs_info = proofs_to_send
                    .clone()
                    .into_iter()
                    .map(|proof| {
                        if let Some(parent_id) = parent_op.filter(|_| proof.spend_info.is_some()) {
                            ProofInfo::new_with_operations(
                                proof,
                                mint_url.clone(),
                                State::Reserved,
                                unit.clone(),
                                Some(parent_id),
                                Some(parent_id),
                            )
                        } else {
                            ProofInfo::new(proof, mint_url.clone(), State::Reserved, unit.clone())
                        }
                    })
                    .collect::<Result<Vec<ProofInfo>, _>>()?;
                added_proofs = send_proofs_info;

                // Standalone swaps hand `send_proofs` directly to the caller, so
                // unlocked v3 outputs need their bearer `k` attached (NUT-00),
                // while `localstore` and nested sagas keep `spend_info: None`.
                if self.state_data.proof_reservation == ProofReservation::Reserve
                    && active_keyset_id.get_version().uses_nutroot()
                {
                    for proof in &mut proofs_to_send {
                        if proof.spend_info.is_none() {
                            let index = self
                                .state_data
                                .pre_swap
                                .pre_mint_secrets
                                .secrets
                                .iter()
                                .find(|premint| premint.secret == proof.secret)
                                .and_then(|premint| premint.derivation_index)
                                .ok_or(Error::V3ProofNotSpendable)?;
                            let key =
                                derive_v3_secret_key(&self.wallet.seed, proof.keyset_id, index)?;
                            proof.spend_info = Some(SpendInfo::bearer(key));
                        }
                        proof.witness = None;
                    }
                }

                #[cfg(feature = "nut501")]
                if !issuance.is_empty() && proofs_to_send.len() > 1 {
                    use crate::nuts::nut00::pq::{attach, PqBatchProof};
                    // A cashuB token carries one batch. Extra outputs retain
                    // their individually transferable proofs, as do all local copies.
                    let count = proofs_to_send.len().min(16);
                    let selected = proofs_to_send[..count]
                        .iter()
                        .map(|p| {
                            let (r, sig) = issuance.remove(&p.secret).ok_or(Error::Internal)?;
                            Ok((sig, r, p.secret.clone()))
                        })
                        .collect::<Result<Vec<_>, Error>>()?;
                    let keys = active_keys.clone();
                    let bytes = crate::wallet::receive::proof_work(move || {
                        Ok(keys.prove_hybrid_outputs(
                            selected.iter().map(|(sig, r, secret)| (sig, r, secret)),
                        )?)
                    })
                    .await?;
                    for p in &mut proofs_to_send[..count] {
                        p.c_pq = None;
                    }
                    attach(
                        &mut proofs_to_send,
                        Some(vec![PqBatchProof {
                            indices: (0..count).collect(),
                            proof: bytes,
                        }]),
                    )
                    .map_err(|e| Error::Custom(e.to_owned()))?;
                }

                change_proofs = proofs_to_keep;
                send_proofs = Some(proofs_to_send);
            }
            None => {
                change_proofs = post_swap_proofs;
                send_proofs = None;
            }
        }

        let keep_proofs = change_proofs
            .into_iter()
            .map(|proof| ProofInfo::new(proof, mint_url.clone(), State::Unspent, unit.clone()))
            .collect::<Result<Vec<ProofInfo>, _>>()?;
        added_proofs.extend(keep_proofs);
        let derivation_by_secret: HashMap<&crate::secret::Secret, u32> = self
            .state_data
            .pre_swap
            .pre_mint_secrets
            .secrets
            .iter()
            .filter_map(|premint| {
                premint
                    .derivation_index
                    .map(|index| (&premint.secret, index))
            })
            .collect();
        for proof_info in &mut added_proofs {
            proof_info.derivation_index =
                derivation_by_secret.get(&proof_info.proof.secret).copied();
        }

        // Add new proofs and mark input proofs as Spent (don't delete them)
        self.wallet
            .localstore
            .update_proofs(added_proofs, vec![])
            .await?;
        self.wallet
            .localstore
            .update_proofs_state(self.state_data.input_ys.clone(), State::Spent)
            .await?;

        clear_compensations(&mut self.compensations).await;

        if let Err(e) = self.wallet.localstore.delete_saga(&operation_id).await {
            tracing::warn!(
                "Failed to delete swap saga {}: {}. Will be cleaned up on recovery.",
                operation_id,
                e
            );
        }

        Ok(SwapSaga {
            wallet: self.wallet,
            compensations: self.compensations,
            state_data: Finalized { send_proofs },
        })
    }
}

impl<'a> SwapSaga<'a, Finalized> {
    /// Consume the saga and return the send proofs
    pub fn into_send_proofs(self) -> Option<Proofs> {
        self.state_data.send_proofs
    }
}

impl<S: std::fmt::Debug> std::fmt::Debug for SwapSaga<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwapSaga")
            .field("state_data", &self.state_data)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cdk_common::nuts::State;

    use super::SwapSaga;
    use crate::amount::SplitTarget;
    use crate::nuts::nut00::ProofsMethods;
    use crate::nuts::{BlindSignature, Proofs, SecretKey as Nut01SecretKey, SwapResponse};
    use crate::wallet::swap::ProofReservation;
    use crate::wallet::test_utils::{
        create_test_db, create_test_wallet_with_mock, test_keyset_id, test_mint_url,
        test_proof_info, MockMintConnector,
    };
    use crate::{Amount, Error, Wallet};

    #[tokio::test]
    async fn test_prepare_swap_reserves_proofs_for_operation() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 100, mint_url);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let saga = SwapSaga::new(&wallet);
        let prepared = saga
            .prepare(
                None,
                SplitTarget::default(),
                wallet.get_unspent_proofs().await.unwrap(),
                None,
                false,
                false,
                ProofReservation::Reserve,
            )
            .await
            .unwrap();

        let reserved = db
            .get_reserved_proofs(&prepared.state_data.operation_id)
            .await
            .unwrap();
        assert_eq!(reserved.len(), 1);
        assert_eq!(reserved[0].y, proof_y);
        assert_eq!(reserved[0].state, State::Reserved);

        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(
            stored[0].used_by_operation,
            Some(prepared.state_data.operation_id)
        );
    }

    /// When proofs are already reserved by a parent saga and we call prepare
    /// with `ProofReservation::Reserve` (the default), it should fail with
    /// `ProofNotUnspent` because `reserve_proofs` requires `Unspent` state.
    #[tokio::test]
    async fn test_swap_prepare_fails_on_already_reserved_proofs() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 100, mint_url);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        // Reserve the proof under a "parent" operation
        let parent_op_id = uuid::Uuid::new_v4();
        db.reserve_proofs(vec![proof_y], &parent_op_id)
            .await
            .unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        // Get the (now reserved) proofs directly from DB for the swap input
        let reserved_proofs: Vec<_> = db
            .get_reserved_proofs(&parent_op_id)
            .await
            .unwrap()
            .into_iter()
            .map(|pi| pi.proof)
            .collect();
        assert_eq!(reserved_proofs.len(), 1);

        let saga = SwapSaga::new(&wallet);
        let result = saga
            .prepare(
                None,
                SplitTarget::default(),
                reserved_proofs,
                None,
                false,
                false,
                ProofReservation::Reserve,
            )
            .await;

        // Should fail because the proofs are already Reserved, not Unspent
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("Proof not in unspent state"),
            "Expected ProofNotUnspent error, got: {}",
            err
        );

        // No incomplete saga should remain, the counter must not advance, and
        // the parent's reservation must be untouched.
        assert!(db.get_incomplete_sagas().await.unwrap().is_empty());
        assert_eq!(db.increment_keyset_counter(&keyset_id, 0).await.unwrap(), 0);
        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(stored[0].used_by_operation, Some(parent_op_id));
    }

    /// When proofs are already reserved by a parent saga and we call prepare
    /// with `ProofReservation::Skip`, it should succeed without attempting
    /// to re-reserve the proofs. This is the fix for the double-reservation
    /// bug that caused `ProofNotUnspent` errors in nested swap operations.
    #[tokio::test]
    async fn test_swap_prepare_with_skip_reservation_succeeds_on_reserved_proofs() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 100, mint_url);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        // Reserve the proof under a "parent" operation
        let parent_op_id = uuid::Uuid::new_v4();
        db.reserve_proofs(vec![proof_y], &parent_op_id)
            .await
            .unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        // Get the (now reserved) proofs directly from DB for the swap input
        let reserved_proofs: Vec<_> = db
            .get_reserved_proofs(&parent_op_id)
            .await
            .unwrap()
            .into_iter()
            .map(|pi| pi.proof)
            .collect();
        assert_eq!(reserved_proofs.len(), 1);

        let saga = SwapSaga::new(&wallet);
        let prepared = saga
            .prepare(
                None,
                SplitTarget::default(),
                reserved_proofs,
                None,
                false,
                false,
                ProofReservation::Skip,
            )
            .await
            .unwrap();

        // Proofs should still be reserved under the parent operation, not the swap
        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(
            stored[0].used_by_operation,
            Some(parent_op_id),
            "Proof should still be reserved under the parent operation"
        );

        // The swap saga should NOT have registered any proof reversion
        // compensation (since it doesn't own the reservation)
        assert!(
            prepared.compensations.is_empty(),
            "No compensation should be registered when skipping reservation"
        );
    }

    #[tokio::test]
    async fn test_execute_rejects_signature_with_mismatched_amount() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();

        let proof_info = test_proof_info(keyset_id, 3, mint_url);
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db, mock_client.clone()).await;

        let input_proofs = wallet.get_unspent_proofs().await.unwrap();
        let prepared = SwapSaga::new(&wallet)
            .prepare(
                None,
                SplitTarget::Values(vec![Amount::from(2)]),
                input_proofs,
                None,
                false,
                false,
                ProofReservation::Reserve,
            )
            .await
            .expect("prepare swap saga");

        let outputs = prepared.state_data.pre_swap.swap_request.outputs().clone();
        let bad_signatures = outputs
            .iter()
            .map(|blinded_message| BlindSignature {
                issued_commitment: None,
                c_pq: None,
                amount: Amount::from(1),
                keyset_id: blinded_message.keyset_id,
                c: Nut01SecretKey::generate().public_key().into(),
                dleq: None,
            })
            .collect();

        mock_client.set_post_swap_response(Ok(SwapResponse {
            signatures: bad_signatures,
        }));

        let result = prepared.execute().await;

        assert!(matches!(result, Err(Error::InvalidMintResponse(_))));
    }

    /// A wallet holding a single 16 sat proof from a mock mint that signs the
    /// requested outputs.
    async fn wallet_with_16_sat_proof(input_fee_ppk: u64) -> (Wallet, Arc<MockMintConnector>) {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let mut keyset = mock_client.keysets.lock().unwrap()[0].clone();
        keyset.input_fee_ppk = input_fee_ppk;
        let keyset_id = keyset.id;
        mock_client.set_active_keyset(keyset);

        let proof_info = test_proof_info(keyset_id, 16, test_mint_url());
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        let wallet = create_test_wallet_with_mock(db, mock_client.clone()).await;

        (wallet, mock_client)
    }

    /// Prepare and execute a swap of a single 16 sat proof against a mock mint
    /// that signs the requested outputs, returning the proofs selected to send.
    async fn swap_16_sat_proof(
        amount: u64,
        amount_split_target: SplitTarget,
        input_fee_ppk: u64,
        include_fees: bool,
    ) -> Proofs {
        let (wallet, mock_client) = wallet_with_16_sat_proof(input_fee_ppk).await;

        let input_proofs = wallet.get_unspent_proofs().await.unwrap();
        let prepared = SwapSaga::new(&wallet)
            .prepare(
                Some(Amount::from(amount)),
                amount_split_target,
                input_proofs,
                None,
                false,
                include_fees,
                ProofReservation::Reserve,
            )
            .await
            .expect("prepare swap saga");

        let signatures = {
            let signing_keys = mock_client.mint_signing_keys.lock().unwrap();
            let signing_keys = signing_keys.as_ref().unwrap();
            prepared
                .state_data
                .pre_swap
                .swap_request
                .outputs()
                .iter()
                .map(|output| BlindSignature {
                    issued_commitment: None,
                    c_pq: None,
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
        mock_client.set_post_swap_response(Ok(SwapResponse { signatures }));

        prepared
            .execute()
            .await
            .expect("execute swap saga")
            .into_send_proofs()
            .expect("swap with an amount returns send proofs")
    }

    #[tokio::test]
    async fn test_swap_with_split_target_sends_requested_amount() {
        let send_proofs =
            swap_16_sat_proof(10, SplitTarget::Value(Amount::from(1)), 0, false).await;

        assert_eq!(send_proofs.total_amount().unwrap(), Amount::from(10));
    }

    #[tokio::test]
    async fn test_swap_with_include_fees_sends_redemption_fee() {
        // 1 sat per input: 10 sat splits into [8, 2], so the receiver needs 2 sat
        // on top of the amount to redeem the send proofs.
        let send_proofs = swap_16_sat_proof(10, SplitTarget::default(), 1000, true).await;

        assert_eq!(send_proofs.total_amount().unwrap(), Amount::from(12));
        assert_eq!(send_proofs.len(), 2);
    }

    #[tokio::test]
    async fn test_prepared_swap_request_is_balanced() {
        // 1 sat per input, a single 16 sat input: the outputs must total 15 sat
        // whether or not the send outputs carry the receiver's redemption fee.
        for (amount, include_fees) in [
            (Some(10), false),
            (Some(10), true),
            (None, false),
            (None, true),
        ] {
            let (wallet, _mock_client) = wallet_with_16_sat_proof(1000).await;
            let input_proofs = wallet.get_unspent_proofs().await.unwrap();
            let prepared = SwapSaga::new(&wallet)
                .prepare(
                    amount.map(Amount::from),
                    SplitTarget::default(),
                    input_proofs,
                    None,
                    false,
                    include_fees,
                    ProofReservation::Reserve,
                )
                .await
                .expect("prepare swap saga");

            let swap_request = &prepared.state_data.pre_swap.swap_request;
            assert_eq!(
                swap_request.input_amount().unwrap(),
                swap_request
                    .output_amount()
                    .unwrap()
                    .checked_add(Amount::from(1))
                    .unwrap(),
                "unbalanced swap for amount {amount:?}, include_fees {include_fees}"
            );
        }
    }

    #[tokio::test]
    async fn test_swap_send_amount_without_amount_is_none() {
        let (wallet, _mock_client) = wallet_with_16_sat_proof(1000).await;
        let active_keyset_id = wallet.active_keyset().await.unwrap().id;
        let fee_and_amounts = wallet
            .get_keyset_fees_and_amounts_by_id(active_keyset_id)
            .await
            .unwrap();

        for include_fees in [false, true] {
            assert_eq!(
                wallet
                    .swap_send_amount(&active_keyset_id, &fee_and_amounts, None, include_fees)
                    .await
                    .unwrap(),
                None
            );
        }
    }

    #[tokio::test]
    async fn test_v3_standalone_swap_attaches_bearer_spend_info_without_persisting_keys() {
        use std::collections::BTreeMap;

        use cdk_common::wallet::KeysetLoadPolicy;
        use cdk_common::CurrencyUnit;

        use crate::nuts::{Id, KeySet, Keys, MintSecretKey};
        use crate::wallet::test_utils::test_keyset;

        let mut signing_keys = BTreeMap::new();
        let mut public_keys = BTreeMap::new();
        for power in 0..8u8 {
            let amount = Amount::from(1u64 << power);
            let key = MintSecretKey::generate_bls().expect("OS randomness");
            public_keys.insert(amount, key.public_key());
            signing_keys.insert(amount, key);
        }
        let keys = Keys::new(public_keys);
        let v3_keyset = KeySet {
            id: Id::v3_from_data(&keys, &CurrencyUnit::Sat, 0),
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        let mut legacy_keyset = test_keyset();
        legacy_keyset.active = Some(false);

        for reservation in [ProofReservation::Reserve, ProofReservation::Skip] {
            let db = create_test_db().await;
            let mint_url = test_mint_url();
            db.add_mint(mint_url.clone(), None).await.unwrap();

            let mock_client = Arc::new(MockMintConnector::new());
            mock_client.set_mint_keys_response(Ok(vec![legacy_keyset.clone(), v3_keyset.clone()]));
            let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
            wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

            let input_info = test_proof_info(test_keyset_id(), 16, mint_url);
            let input_y = input_info.y;
            let input_proof = input_info.proof.clone();
            db.update_proofs(vec![input_info], vec![]).await.unwrap();
            if reservation == ProofReservation::Skip {
                let parent_op = uuid::Uuid::new_v4();
                db.reserve_proofs(vec![input_y], &parent_op).await.unwrap();
            }

            let prepared = SwapSaga::new(&wallet)
                .prepare(
                    Some(Amount::from(10)),
                    SplitTarget::default(),
                    vec![input_proof],
                    None,
                    false,
                    false,
                    reservation,
                )
                .await
                .expect("prepare v3 swap");

            let signatures = prepared
                .state_data
                .pre_swap
                .swap_request
                .outputs()
                .iter()
                .map(|output| BlindSignature {
                    issued_commitment: None,
                    c_pq: None,
                    amount: output.amount,
                    keyset_id: output.keyset_id,
                    c: crate::dhke::sign_message(
                        &signing_keys[&output.amount],
                        &output.blinded_secret,
                    )
                    .unwrap(),
                    dleq: None,
                })
                .collect();
            mock_client.set_post_swap_response(Ok(SwapResponse { signatures }));

            let send_proofs = prepared
                .execute()
                .await
                .expect("execute v3 swap")
                .into_send_proofs()
                .expect("send proofs");

            assert_eq!(send_proofs.total_amount().unwrap(), Amount::from(10));
            match reservation {
                ProofReservation::Reserve => {
                    for proof in &send_proofs {
                        let secret_point = proof.secret.v3_point().expect("v3 secret point");
                        let spend_info = proof
                            .spend_info
                            .as_ref()
                            .expect("standalone swap returns bearer spend_info");
                        let reconstructed = spend_info
                            .reconstruct(&secret_point, None)
                            .expect("valid bearer spend_info");
                        assert_eq!(
                            reconstructed.key_path_key.expect("bearer key").public_key(),
                            secret_point
                        );
                        assert!(proof.witness.is_none());
                    }
                }
                ProofReservation::Skip => {
                    assert!(
                        send_proofs.iter().all(|proof| proof.spend_info.is_none()),
                        "nested sagas handle their own spend_info lifecycle"
                    );
                }
            }

            // `localstore` never persists raw bearer private keys on seed-derived proofs.
            let stored = db
                .get_proofs(
                    None,
                    None,
                    Some(vec![State::Reserved, State::Unspent]),
                    None,
                )
                .await
                .unwrap();
            assert!(!stored.is_empty());
            assert!(stored.iter().all(|info| info.proof.spend_info.is_none()));
            assert!(stored.iter().all(|info| info.derivation_index.is_some()));
        }
    }
}
