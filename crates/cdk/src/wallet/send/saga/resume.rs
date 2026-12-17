//! Resume logic for send sagas after crash recovery.
//!
//! This module handles resuming incomplete send sagas that were interrupted
//! by a crash. It determines the actual state by querying the mint and
//! either completes the operation or compensates.

use std::collections::{HashMap, HashSet};

use cdk_common::util::unix_time;
use cdk_common::wallet::{
    OperationData, ProofInfo, SendOperationData, SendSagaState, SendSwapPreparation,
    SwapOperationData, SwapSagaState, Transaction, TransactionDirection, TransactionStatus,
    WalletSaga, WalletSagaState,
};
use tracing::instrument;

use crate::nuts::nut00::ProofsMethods;
use crate::nuts::{nut10, PublicKey, State, Token};
use crate::wallet::recovery::{
    DetailedOutputRecoveryResult, MintProofStates, RecoveredOutput, RecoveryAction, RecoveryHelpers,
};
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
            WalletSagaState::Send(s) => s,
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
            SendSagaState::ProofsReserved => match &data.swap_preparation {
                Some(swap_prep) => {
                    tracing::info!(
                        "Send saga {} in ProofsReserved state has linked preparation swap {} - coordinating recovery",
                        saga.id,
                        swap_prep.swap_operation_id
                    );
                    self.recover_send_with_preparation_swap(saga, data, swap_prep)
                        .await
                }
                None => {
                    tracing::info!(
                        "Send saga {} in ProofsReserved state - compensating",
                        saga.id
                    );
                    self.mark_transaction_failed(saga.id).await?;
                    self.compensate_send(&saga.id).await?;
                    Ok(RecoveryAction::Compensated)
                }
            },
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

    /// Coordinate recovery of a `ProofsReserved` send saga that started a child
    /// preparation swap.
    async fn recover_send_with_preparation_swap(
        &self,
        saga: &WalletSaga,
        data: &SendOperationData,
        swap_prep: &SendSwapPreparation,
    ) -> Result<RecoveryAction, Error> {
        let child_saga = self
            .localstore
            .get_saga(&swap_prep.swap_operation_id)
            .await?;

        let child = match child_saga {
            Some(child) => child,
            None => {
                // Child swap saga is absent (for example, it failed definitively
                // and was deleted before the parent cleared swap_preparation).
                // Verify input proof states at the mint before compensating.
                let reserved = self.localstore.get_reserved_proofs(&saga.id).await?;
                if reserved.is_empty() {
                    self.mark_transaction_failed(saga.id).await?;
                    self.compensate_send(&saga.id).await?;
                    return Ok(RecoveryAction::Compensated);
                }
                let ys: Vec<_> = reserved.iter().map(|p| p.y).collect();
                return match self.check_mint_proof_states(&ys).await {
                    Ok(MintProofStates::AllUnspent) => {
                        self.mark_transaction_failed(saga.id).await?;
                        self.compensate_send(&saga.id).await?;
                        Ok(RecoveryAction::Compensated)
                    }
                    Ok(MintProofStates::Ambiguous) => {
                        tracing::warn!(
                            "Send saga {} missing child swap {} and input proof states are ambiguous - skipping",
                            saga.id,
                            swap_prep.swap_operation_id
                        );
                        Ok(RecoveryAction::Skipped)
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Send saga {} missing child swap {} and mint check failed ({}) - skipping",
                            saga.id,
                            swap_prep.swap_operation_id,
                            escape_log_value(&e)
                        );
                        Ok(RecoveryAction::Skipped)
                    }
                    Ok(MintProofStates::AllSpent) => Err(Error::Custom(format!(
                        "Send saga {} inputs are spent at mint but child swap saga {} is missing",
                        saga.id, swap_prep.swap_operation_id
                    ))),
                };
            }
        };

        let child_state = match &child.state {
            WalletSagaState::Swap(s) => s,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid child saga state type for send saga {} child {}",
                    saga.id, child.id
                )))
            }
        };

        let swap_data = match &child.data {
            OperationData::Swap(d) => d,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid child operation data type for send saga {} child {}",
                    saga.id, child.id
                )))
            }
        };

        match child_state {
            SwapSagaState::ProofsReserved => {
                // Child swap was never submitted to the mint; safe to roll back both.
                tracing::info!(
                    "Send saga {} child swap {} still in ProofsReserved - compensating both",
                    saga.id,
                    child.id
                );
                self.localstore.delete_saga(&child.id).await?;
                self.mark_transaction_failed(saga.id).await?;
                self.compensate_send(&saga.id).await?;
                Ok(RecoveryAction::Compensated)
            }
            SwapSagaState::SwapRequested => {
                let swap_input_ys = match &swap_data.input_ys {
                    Some(ys) if !ys.is_empty() => ys.clone(),
                    _ => {
                        let direct_ys: HashSet<PublicKey> =
                            swap_prep.direct_proofs.ys()?.into_iter().collect();
                        self.localstore
                            .get_reserved_proofs(&saga.id)
                            .await?
                            .into_iter()
                            .map(|p| p.y)
                            .filter(|y| !direct_ys.contains(y))
                            .collect()
                    }
                };

                // 1. Fast path: all swap output proofs are already stored in DB.
                if let Some(recovered_outputs) = self.find_existing_swap_outputs(swap_data).await? {
                    tracing::info!(
                        "Send saga {} child swap {} outputs already in DB - finalizing token",
                        saga.id,
                        child.id
                    );
                    return self
                        .finalize_recovered_send_from_swap(
                            saga,
                            data,
                            swap_prep,
                            &child.id,
                            swap_data,
                            &swap_input_ys,
                            recovered_outputs,
                            true,
                        )
                        .await;
                }

                // 2. Check mint state of swap input proofs before any replay or restore.
                // Never replay an uncommitted preparation swap; only recover outputs
                // once the mint confirms the inputs are spent.
                if swap_input_ys.is_empty() {
                    return Err(Error::Custom(format!(
                        "Send saga {} child swap {} has no input proofs recorded",
                        saga.id, child.id
                    )));
                }

                match self.check_mint_proof_states(&swap_input_ys).await {
                    Ok(MintProofStates::AllUnspent) => {
                        tracing::info!(
                            "Send saga {} child swap {} inputs are unspent at mint - compensating both",
                            saga.id,
                            child.id
                        );
                        self.localstore.delete_saga(&child.id).await?;
                        self.mark_transaction_failed(saga.id).await?;
                        self.compensate_send(&saga.id).await?;
                        return Ok(RecoveryAction::Compensated);
                    }
                    Ok(MintProofStates::Ambiguous) => {
                        tracing::warn!(
                            "Send saga {} child swap {} input states are ambiguous (e.g. pending) - skipping",
                            saga.id,
                            child.id
                        );
                        return Ok(RecoveryAction::Skipped);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Send saga {} child swap {} - can't check input states ({}), skipping",
                            saga.id,
                            child.id,
                            escape_log_value(&e)
                        );
                        return Ok(RecoveryAction::Skipped);
                    }
                    Ok(MintProofStates::AllSpent) => {
                        tracing::info!(
                            "Send saga {} child swap {} committed at mint - recovering outputs",
                            saga.id,
                            child.id
                        );
                    }
                }

                // 3. Inputs are confirmed spent: try NUT-19 cached replay first, then
                // fall back to NUT-09 /v1/restore with complete output validation.
                let input_proofs = self
                    .localstore
                    .get_proofs_by_ys(swap_input_ys.clone())
                    .await?;
                let replayed = if !input_proofs.is_empty() {
                    self.try_replay_swap_outputs(&child.id, "Swap", swap_data, &input_proofs)
                        .await?
                } else {
                    None
                };

                let recovered_outputs = match replayed {
                    Some(outputs) => outputs,
                    None => match self
                        .restore_swap_outputs(&child.id, "Swap", swap_data)
                        .await?
                    {
                        DetailedOutputRecoveryResult::Restored(outputs) => outputs,
                        DetailedOutputRecoveryResult::EmptyResponse
                        | DetailedOutputRecoveryResult::Unavailable => {
                            return Err(Error::Custom(format!(
                                "Send saga {} child swap {} committed at mint but outputs could not be restored",
                                saga.id, child.id
                            )));
                        }
                    },
                };

                self.finalize_recovered_send_from_swap(
                    saga,
                    data,
                    swap_prep,
                    &child.id,
                    swap_data,
                    &swap_input_ys,
                    recovered_outputs,
                    false,
                )
                .await
            }
        }
    }

    /// Persist recovered preparation-swap outputs, build the outgoing token and
    /// pending transaction, transition the send saga to `TokenCreated`, delete
    /// the child swap saga, and settle immediately if the recipient already
    /// redeemed the outgoing token.
    ///
    /// When `from_local_db` is `false` (outputs were recovered via NUT-19 replay
    /// or NUT-09 `/v1/restore`), verifies current NUT-07 proof states at the
    /// mint before writing to local storage so spent change outputs are never
    /// resurrected as `Unspent` and already-claimed send outputs are never
    /// inserted as `PendingSpent`.
    #[allow(clippy::too_many_arguments)]
    async fn finalize_recovered_send_from_swap(
        &self,
        saga: &WalletSaga,
        data: &SendOperationData,
        swap_prep: &SendSwapPreparation,
        child_saga_id: &uuid::Uuid,
        swap_data: &SwapOperationData,
        swap_input_ys: &[PublicKey],
        recovered_outputs: Vec<RecoveredOutput>,
        from_local_db: bool,
    ) -> Result<RecoveryAction, Error> {
        let (swapped_send_infos, change_infos) = match &swap_data.send_blinded_secrets {
            Some(send_blinded_secrets) => {
                let send_order: HashMap<PublicKey, usize> = send_blinded_secrets
                    .iter()
                    .enumerate()
                    .map(|(idx, pk)| (*pk, idx))
                    .collect();

                let mut send_with_order: Vec<(usize, ProofInfo)> = Vec::new();
                let mut change_infos = Vec::new();

                for output in recovered_outputs {
                    match send_order.get(&output.blinded_secret) {
                        Some(&order) => send_with_order.push((order, output.proof_info)),
                        None => change_infos.push(output.proof_info),
                    }
                }

                send_with_order.sort_by_key(|(order, _)| *order);
                let send_infos: Vec<ProofInfo> =
                    send_with_order.into_iter().map(|(_, info)| info).collect();
                (send_infos, change_infos)
            }
            None => {
                let mut send_infos = Vec::new();
                let mut change_infos = Vec::new();
                for output in recovered_outputs {
                    if nut10::Secret::try_from(&output.proof_info.proof.secret).is_ok() {
                        send_infos.push(output.proof_info);
                    } else {
                        change_infos.push(output.proof_info);
                    }
                }
                (send_infos, change_infos)
            }
        };

        let mut final_proofs_to_send = swap_prep.direct_proofs.clone();
        final_proofs_to_send.extend(swapped_send_infos.iter().map(|pi| pi.proof.clone()));

        if data.amount > final_proofs_to_send.total_amount()? {
            return Err(Error::InsufficientFunds);
        }

        let sent_ys = final_proofs_to_send.ys()?;

        let existing_change_by_y: HashMap<PublicKey, ProofInfo> = if change_infos.is_empty() {
            HashMap::new()
        } else {
            let change_ys: Vec<PublicKey> = change_infos.iter().map(|pi| pi.y).collect();
            self.localstore
                .get_proofs_by_ys(change_ys)
                .await?
                .into_iter()
                .map(|pi| (pi.y, pi))
                .collect()
        };

        let existing_swapped_send_by_y: HashMap<PublicKey, ProofInfo> =
            if swapped_send_infos.is_empty() {
                HashMap::new()
            } else {
                let swapped_send_ys: Vec<PublicKey> =
                    swapped_send_infos.iter().map(|pi| pi.y).collect();
                self.localstore
                    .get_proofs_by_ys(swapped_send_ys)
                    .await?
                    .into_iter()
                    .map(|pi| (pi.y, pi))
                    .collect()
            };

        let direct_ys = if swap_prep.direct_proofs.is_empty() {
            Vec::new()
        } else {
            swap_prep.direct_proofs.ys()?
        };
        let existing_direct_by_y: HashMap<PublicKey, ProofInfo> = if direct_ys.is_empty() {
            HashMap::new()
        } else {
            self.localstore
                .get_proofs_by_ys(direct_ys.clone())
                .await?
                .into_iter()
                .map(|pi| (pi.y, pi))
                .collect()
        };

        let is_owned_change_reservation = |existing: &ProofInfo| {
            existing.state == State::Reserved
                && (existing.used_by_operation == Some(saga.id)
                    || existing.used_by_operation == Some(*child_saga_id))
        };

        let mut ys_to_check = Vec::with_capacity(change_infos.len() + sent_ys.len());
        for proof_info in &change_infos {
            let needs_check = match existing_change_by_y.get(&proof_info.y) {
                None => true,
                Some(existing) => is_owned_change_reservation(existing),
            };
            if needs_check {
                ys_to_check.push(proof_info.y);
            }
        }
        ys_to_check.extend(sent_ys.iter().copied());

        let mint_states = match self.fetch_mint_proof_states(&ys_to_check).await {
            Ok(states) => Some(states),
            Err(err @ Error::InvalidMintResponse(_)) => return Err(err),
            Err(err) if from_local_db => {
                tracing::debug!(
                    "Send saga {} - offline during DB fast-path finalization ({}), keeping local proof states",
                    saga.id,
                    escape_log_value(&err)
                );
                None
            }
            Err(err) => {
                tracing::warn!(
                    "Send saga {} - can't verify recovered output states ({}), skipping",
                    saga.id,
                    escape_log_value(&err)
                );
                return Ok(RecoveryAction::Skipped);
            }
        };

        let all_sent_spent = !sent_ys.is_empty()
            && match &mint_states {
                Some(states) => sent_ys.iter().all(|y| states.get(y) == Some(&State::Spent)),
                None => sent_ys.iter().all(|y| {
                    existing_swapped_send_by_y
                        .get(y)
                        .or_else(|| existing_direct_by_y.get(y))
                        .is_some_and(|existing| existing.state == State::Spent)
                }),
            };

        // Preserve any already-persisted change proof state (e.g., spent, pending_spent,
        // or reserved by another operation) instead of resetting it to Unspent, and
        // never re-insert change outputs that are already spent at the mint.
        let mut change_updates = Vec::with_capacity(change_infos.len());
        for mut proof_info in change_infos {
            match existing_change_by_y.get(&proof_info.y) {
                Some(existing) if !is_owned_change_reservation(existing) => {}
                Some(_) => {
                    let next_state = match mint_states.as_ref().and_then(|s| s.get(&proof_info.y)) {
                        Some(State::Spent) => State::Spent,
                        Some(State::Pending) => State::Pending,
                        Some(State::Unspent) | None => State::Unspent,
                        _ => continue,
                    };
                    proof_info.state = next_state;
                    proof_info.used_by_operation = None;
                    change_updates.push(proof_info);
                }
                None => match mint_states.as_ref().and_then(|s| s.get(&proof_info.y)) {
                    Some(State::Unspent) => {
                        proof_info.state = State::Unspent;
                        proof_info.used_by_operation = None;
                        change_updates.push(proof_info);
                    }
                    Some(State::Pending) => {
                        proof_info.state = State::Pending;
                        proof_info.used_by_operation = None;
                        change_updates.push(proof_info);
                    }
                    Some(State::Spent) => {
                        tracing::info!(
                                "Send saga {} - recovered change proof {} is already spent at mint, skipping insertion",
                                saga.id,
                                proof_info.y
                            );
                    }
                    _ => {}
                },
            }
        }

        let is_reserved_by_other = |existing: &ProofInfo| {
            existing.state == State::Reserved
                && existing.used_by_operation.is_some()
                && existing.used_by_operation != Some(saga.id)
                && existing.used_by_operation != Some(*child_saga_id)
        };

        let mut all_proof_updates = Vec::with_capacity(
            change_updates.len()
                + swapped_send_infos.len()
                + swap_prep.direct_proofs.len()
                + swap_input_ys.len(),
        );
        all_proof_updates.extend(change_updates);

        for mut proof_info in swapped_send_infos {
            let existing = existing_swapped_send_by_y.get(&proof_info.y);
            if existing.is_some_and(is_reserved_by_other) {
                continue;
            }
            let is_spent = mint_states
                .as_ref()
                .and_then(|s| s.get(&proof_info.y))
                .is_some_and(|state| *state == State::Spent)
                || existing.is_some_and(|ex| ex.state == State::Spent);

            if is_spent {
                if let Some(mut ex) = existing.cloned() {
                    if ex.state != State::Spent || ex.used_by_operation.is_some() {
                        ex.state = State::Spent;
                        ex.used_by_operation = None;
                        all_proof_updates.push(ex);
                    }
                }
            } else {
                proof_info.state = State::PendingSpent;
                proof_info.used_by_operation = Some(saga.id);
                all_proof_updates.push(proof_info);
            }
        }

        for (direct_proof, y) in swap_prep.direct_proofs.iter().zip(direct_ys) {
            let existing = existing_direct_by_y.get(&y);
            if existing.is_some_and(is_reserved_by_other) {
                continue;
            }
            let is_spent = mint_states
                .as_ref()
                .and_then(|s| s.get(&y))
                .is_some_and(|state| *state == State::Spent)
                || existing.is_some_and(|ex| ex.state == State::Spent);

            if is_spent {
                if let Some(mut ex) = existing.cloned() {
                    if ex.state != State::Spent || ex.used_by_operation.is_some() {
                        ex.state = State::Spent;
                        ex.used_by_operation = None;
                        all_proof_updates.push(ex);
                    }
                }
            } else {
                let mut info = match existing {
                    Some(ex) => ex.clone(),
                    None => ProofInfo::new(
                        direct_proof.clone(),
                        self.mint_url.clone(),
                        State::PendingSpent,
                        self.unit.clone(),
                    )?,
                };
                info.state = State::PendingSpent;
                info.used_by_operation = Some(saga.id);
                all_proof_updates.push(info);
            }
        }

        if !swap_input_ys.is_empty() {
            let mut spent_inputs = self
                .localstore
                .get_proofs_by_ys(swap_input_ys.to_vec())
                .await?;
            for input in &mut spent_inputs {
                input.state = State::Spent;
                input.used_by_operation = None;
            }
            all_proof_updates.extend(spent_inputs);
        }

        if !all_proof_updates.is_empty() {
            self.localstore
                .update_proofs(all_proof_updates, vec![])
                .await?;
        }

        if all_sent_spent {
            tracing::info!(
                "Send saga {} - recovered outgoing token proofs are already spent, completing send",
                saga.id
            );
            self.upsert_transaction(Transaction {
                mint_url: self.mint_url.clone(),
                direction: TransactionDirection::Outgoing,
                amount: data.amount,
                fee: swap_prep.fee,
                unit: self.unit.clone(),
                ys: sent_ys,
                timestamp: unix_time(),
                memo: swap_prep.token_memo.clone(),
                metadata: swap_prep.metadata.clone(),
                quote_id: None,
                payment_request: None,
                payment_proof: None,
                payment_method: None,
                saga_id: Some(saga.id),
                status: TransactionStatus::Completed,
            })
            .await?;

            if let Err(e) = self.localstore.delete_saga(child_saga_id).await {
                tracing::warn!(
                    "Failed to delete completed child swap saga {}: {}",
                    child_saga_id,
                    escape_log_value(&e)
                );
            }
            self.localstore.delete_saga(&saga.id).await?;
            return Ok(RecoveryAction::Recovered);
        }

        let token = Token::new(
            self.mint_url.clone(),
            final_proofs_to_send.clone(),
            swap_prep.token_memo.clone(),
            self.unit.clone(),
        );

        self.upsert_transaction(Transaction {
            mint_url: self.mint_url.clone(),
            direction: TransactionDirection::Outgoing,
            amount: data.amount,
            fee: swap_prep.fee,
            unit: self.unit.clone(),
            ys: sent_ys,
            timestamp: unix_time(),
            memo: swap_prep.token_memo.clone(),
            metadata: swap_prep.metadata.clone(),
            quote_id: None,
            payment_request: None,
            payment_proof: None,
            payment_method: None,
            saga_id: Some(saga.id),
            status: TransactionStatus::Pending,
        })
        .await?;

        let mut updated_saga = saga.clone();
        updated_saga.data = OperationData::Send(SendOperationData {
            amount: data.amount,
            memo: data.memo.clone(),
            counter_start: swap_data.counter_start,
            counter_end: swap_data.counter_end,
            token: Some(token.to_string()),
            proofs: Some(final_proofs_to_send),
            swap_preparation: None,
        });
        updated_saga.update_state(WalletSagaState::Send(SendSagaState::TokenCreated));

        if !self.localstore.update_saga(updated_saga).await? {
            return Err(Error::ConcurrentUpdate);
        }

        if let Err(e) = self.localstore.delete_saga(child_saga_id).await {
            tracing::warn!(
                "Failed to delete completed child swap saga {}: {}",
                child_saga_id,
                escape_log_value(&e)
            );
        }

        Ok(RecoveryAction::Recovered)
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
                swap_preparation: None,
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
                swap_preparation: None,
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
                swap_preparation: None,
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
                swap_preparation: None,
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
                swap_preparation: None,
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
                swap_preparation: None,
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
                swap_preparation: None,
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
                swap_preparation: None,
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
    async fn test_recover_send_preparation_swap_pending_inputs_skips_both() {
        use cdk_common::wallet::{SendSwapPreparation, SwapOperationData, SwapSagaState};

        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let parent_id = uuid::Uuid::new_v4();
        let child_id = uuid::Uuid::new_v4();

        let input = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        db.reserve_proofs(vec![input_y], &parent_id).await.unwrap();

        let parent = WalletSaga::new(
            parent_id,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            Amount::from(10),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(10),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: None,
                proofs: None,
                swap_preparation: Some(SendSwapPreparation {
                    swap_operation_id: child_id,
                    fee: Amount::ZERO,
                    token_memo: None,
                    metadata: HashMap::new(),
                    direct_proofs: Vec::new(),
                }),
            }),
        );
        let child = WalletSaga::new(
            child_id,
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
                input_ys: Some(vec![input_y]),
                parent_operation_id: Some(parent_id),
            }),
        );
        db.add_saga(parent).await.unwrap();
        db.add_saga(child).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: input_y,
                state: State::Pending,
                witness: None,
            }],
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.skipped, 1);
        assert_eq!(report.compensated, 0);
        assert_eq!(report.recovered, 0);
        assert_eq!(report.failed, 0);
        assert!(db.get_saga(&parent_id).await.unwrap().is_some());
        assert!(db.get_saga(&child_id).await.unwrap().is_some());
        let stored = db.get_proofs_by_ys(vec![input_y]).await.unwrap();
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(stored[0].used_by_operation, Some(parent_id));
    }

    #[tokio::test]
    async fn test_recover_send_preparation_swap_mint_unreachable_skips_both() {
        use cdk_common::wallet::{SendSwapPreparation, SwapOperationData, SwapSagaState};

        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let parent_id = uuid::Uuid::new_v4();
        let child_id = uuid::Uuid::new_v4();

        let input = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        db.reserve_proofs(vec![input_y], &parent_id).await.unwrap();

        let parent = WalletSaga::new(
            parent_id,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            Amount::from(10),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(10),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: None,
                proofs: None,
                swap_preparation: Some(SendSwapPreparation {
                    swap_operation_id: child_id,
                    fee: Amount::ZERO,
                    token_memo: None,
                    metadata: HashMap::new(),
                    direct_proofs: Vec::new(),
                }),
            }),
        );
        let child = WalletSaga::new(
            child_id,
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
                input_ys: Some(vec![input_y]),
                parent_operation_id: Some(parent_id),
            }),
        );
        db.add_saga(parent).await.unwrap();
        db.add_saga(child).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client
            .set_check_state_response(Err(crate::Error::Custom("mint unreachable".to_string())));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.skipped, 1);
        assert_eq!(report.compensated, 0);
        assert_eq!(report.recovered, 0);
        assert_eq!(report.failed, 0);
        assert!(db.get_saga(&parent_id).await.unwrap().is_some());
        assert!(db.get_saga(&child_id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_recover_send_preparation_swap_handles_child_created_before_parent() {
        use cdk_common::amount::{FeeAndAmounts, SplitTarget};
        use cdk_common::wallet::{
            PersistedPreMint, SendSwapPreparation, SwapOperationData, SwapSagaState,
        };

        use crate::nuts::{
            BlindSignature, PreMintSecrets, RestoreResponse, SecretKey, SpendingConditions,
        };

        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let parent_id = uuid::Uuid::new_v4();
        let child_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        let input = test_proof_info(keyset_id, 16, mint_url.clone(), State::Unspent);
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        db.reserve_proofs(vec![input_y], &parent_id).await.unwrap();

        let receiver_sk = SecretKey::generate();
        let conditions = SpendingConditions::new_p2pk(receiver_sk.public_key(), None);
        let fee_and_amounts = FeeAndAmounts::from((0, vec![1, 2, 4, 8, 16]));

        let mut send_secrets = PreMintSecrets::with_conditions(
            keyset_id,
            Amount::from(8),
            &SplitTarget::default(),
            &conditions,
            &fee_and_amounts,
        )
        .unwrap();
        let change_secrets = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            Amount::from(8),
            &SplitTarget::default(),
            &fee_and_amounts,
        )
        .unwrap();

        let send_blinded_secrets: Vec<_> = send_secrets
            .secrets
            .iter()
            .map(|pm| pm.blinded_message.blinded_secret)
            .collect();
        let persisted_premints: Vec<_> = send_secrets
            .secrets
            .iter()
            .map(|pm| PersistedPreMint {
                pre_mint: pm.clone(),
                p2pk_e: None,
            })
            .collect();
        send_secrets.combine(change_secrets);
        send_secrets.sort_secrets();

        let outputs = send_secrets.blinded_messages();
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
        mock_client.set_proof_state(input_y, State::Spent);
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs: outputs.clone(),
            signatures,
        }));

        // Force child to sort BEFORE parent by created_at in get_incomplete_sagas().
        let mut child = WalletSaga::new(
            child_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(16),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(16),
                output_amount: Amount::from(16),
                counter_start: Some(0),
                counter_end: Some(1),
                blinded_messages: Some(outputs),
                pre_mint_secrets: Some(persisted_premints),
                send_blinded_secrets: Some(send_blinded_secrets),
                input_ys: Some(vec![input_y]),
                parent_operation_id: Some(parent_id),
            }),
        );
        child.created_at = 100;

        let mut parent = WalletSaga::new(
            parent_id,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            Amount::from(8),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(8),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: None,
                proofs: None,
                swap_preparation: Some(SendSwapPreparation {
                    swap_operation_id: child_id,
                    fee: Amount::ZERO,
                    token_memo: Some("ordered".to_string()),
                    metadata: HashMap::new(),
                    direct_proofs: Vec::new(),
                }),
            }),
        );
        parent.created_at = 200;

        db.add_saga(child).await.unwrap();
        db.add_saga(parent).await.unwrap();

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert_eq!(report.compensated, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.failed, 0);

        assert!(db.get_saga(&child_id).await.unwrap().is_none());
        let recovered_parent = db.get_saga(&parent_id).await.unwrap().unwrap();
        assert_eq!(
            recovered_parent.state,
            WalletSagaState::Send(SendSagaState::TokenCreated)
        );
        match recovered_parent.data {
            OperationData::Send(data) => {
                assert!(data.token.is_some());
                assert!(data.swap_preparation.is_none());
                let proofs = data.proofs.expect("recovered send proofs");
                assert_eq!(proofs.len(), 1);
                assert_eq!(proofs[0].amount, Amount::from(8));
            }
            other => panic!("expected Send data, got {other:?}"),
        }

        let unspent = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(unspent.len(), 1);
        assert_eq!(unspent[0].proof.amount, Amount::from(8));
        assert_eq!(unspent[0].used_by_operation, None);

        let pending_spent = db
            .get_proofs(None, None, Some(vec![State::PendingSpent]), None)
            .await
            .unwrap();
        assert_eq!(pending_spent.len(), 1);
        assert_eq!(pending_spent[0].proof.amount, Amount::from(8));
        assert_eq!(pending_spent[0].used_by_operation, Some(parent_id));

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Pending);
        assert_eq!(transactions[0].memo.as_deref(), Some("ordered"));
    }

    #[tokio::test]
    async fn test_recover_send_preparation_swap_db_fast_path_finalizes_token() {
        use cdk_common::amount::{FeeAndAmounts, SplitTarget};
        use cdk_common::wallet::{
            PersistedPreMint, ProofInfo, SendSwapPreparation, SwapOperationData, SwapSagaState,
        };

        use crate::nuts::{PreMintSecrets, Proof, SecretKey, SpendingConditions};

        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let parent_id = uuid::Uuid::new_v4();
        let child_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        let input = test_proof_info(keyset_id, 16, mint_url.clone(), State::Unspent);
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        db.reserve_proofs(vec![input_y], &parent_id).await.unwrap();

        let receiver_sk = SecretKey::generate();
        let conditions = SpendingConditions::new_p2pk(receiver_sk.public_key(), None);
        let fee_and_amounts = FeeAndAmounts::from((0, vec![1, 2, 4, 8, 16]));

        let mut send_secrets = PreMintSecrets::with_conditions(
            keyset_id,
            Amount::from(8),
            &SplitTarget::default(),
            &conditions,
            &fee_and_amounts,
        )
        .unwrap();
        let change_secrets = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            Amount::from(8),
            &SplitTarget::default(),
            &fee_and_amounts,
        )
        .unwrap();

        let send_blinded_secrets: Vec<_> = send_secrets
            .secrets
            .iter()
            .map(|pm| pm.blinded_message.blinded_secret)
            .collect();
        let persisted_premints: Vec<_> = send_secrets
            .secrets
            .iter()
            .map(|pm| PersistedPreMint {
                pre_mint: pm.clone(),
                p2pk_e: None,
            })
            .collect();
        send_secrets.combine(change_secrets);
        send_secrets.sort_secrets();

        // Simulate a crash after the child swap persisted the output proofs in DB
        // and the change proof was already spent before recovery ran.
        let mut stored_outputs = Vec::new();
        let mut change_y = None;
        for pm in &send_secrets.secrets {
            let is_send = send_blinded_secrets.contains(&pm.blinded_message.blinded_secret);
            let proof = Proof::new(
                pm.amount,
                keyset_id,
                pm.secret.clone(),
                SecretKey::generate().public_key(),
            );
            let state = if is_send {
                State::Reserved
            } else {
                State::Spent
            };
            let mut info =
                ProofInfo::new(proof, mint_url.clone(), state, CurrencyUnit::Sat).unwrap();
            if is_send {
                info.used_by_operation = Some(parent_id);
            } else {
                change_y = Some(info.y);
            }
            stored_outputs.push(info);
        }
        let change_y = change_y.unwrap();
        db.update_proofs(stored_outputs, vec![]).await.unwrap();

        let parent = WalletSaga::new(
            parent_id,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            Amount::from(8),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(8),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: None,
                proofs: None,
                swap_preparation: Some(SendSwapPreparation {
                    swap_operation_id: child_id,
                    fee: Amount::ZERO,
                    token_memo: None,
                    metadata: HashMap::new(),
                    direct_proofs: Vec::new(),
                }),
            }),
        );
        let child = WalletSaga::new(
            child_id,
            WalletSagaState::Swap(SwapSagaState::SwapRequested),
            Amount::from(16),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(16),
                output_amount: Amount::from(16),
                counter_start: Some(0),
                counter_end: Some(1),
                blinded_messages: Some(send_secrets.blinded_messages()),
                pre_mint_secrets: Some(persisted_premints),
                send_blinded_secrets: Some(send_blinded_secrets),
                input_ys: Some(vec![input_y]),
                parent_operation_id: Some(parent_id),
            }),
        );
        db.add_saga(parent).await.unwrap();
        db.add_saga(child).await.unwrap();

        // /v1/restore is not mocked (would panic if called) and check_state fails
        // as offline, proving the DB fast path finalizes to TokenCreated without
        // needing network access.
        mock_client.set_check_state_response(Err(crate::Error::Custom("offline".to_string())));
        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert_eq!(report.failed, 0);
        assert!(db.get_saga(&child_id).await.unwrap().is_none());

        let recovered_parent = db.get_saga(&parent_id).await.unwrap().unwrap();
        assert_eq!(
            recovered_parent.state,
            WalletSagaState::Send(SendSagaState::TokenCreated)
        );
        let input_after = db.get_proofs_by_ys(vec![input_y]).await.unwrap();
        assert_eq!(input_after[0].state, State::Spent);
        assert_eq!(input_after[0].used_by_operation, None);
        let change_after = db.get_proofs_by_ys(vec![change_y]).await.unwrap();
        assert_eq!(change_after[0].state, State::Spent);
    }

    #[tokio::test]
    async fn test_recover_send_preparation_swap_preserves_local_state_and_skips_spent_change() {
        use cdk_common::amount::{FeeAndAmounts, SplitTarget};
        use cdk_common::wallet::{
            PersistedPreMint, ProofInfo, SendSwapPreparation, SwapOperationData, SwapSagaState,
        };

        use crate::dhke::{construct_proofs, hash_to_curve};
        use crate::nuts::{
            BlindSignature, PreMintSecrets, RestoreResponse, SecretKey, SpendingConditions,
            SwapResponse,
        };

        for use_replay in [true, false] {
            let db = create_test_db().await;
            let mint_url = test_mint_url();
            let parent_id = uuid::Uuid::new_v4();
            let child_id = uuid::Uuid::new_v4();
            let other_op_id = uuid::Uuid::new_v4();

            let mock_client = Arc::new(MockMintConnector::new());
            mock_client.enable_mint_signing();
            let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
            let keyset_id = wallet.active_keyset().await.unwrap().id;
            let keyset_keys = wallet.keyset(keyset_id).await.unwrap().keys;

            let input = test_proof_info(keyset_id, 16, mint_url.clone(), State::Unspent);
            let input_y = input.y;
            db.update_proofs(vec![input], vec![]).await.unwrap();
            db.reserve_proofs(vec![input_y], &parent_id).await.unwrap();

            let receiver_sk = SecretKey::generate();
            let conditions = SpendingConditions::new_p2pk(receiver_sk.public_key(), None);
            let fee_and_amounts = FeeAndAmounts::from((0, vec![1, 2, 4, 8, 16]));

            // Send 4 sat (conditional), change 11 sat -> 1 + 2 + 8 (deterministic)
            let mut send_secrets = PreMintSecrets::with_conditions(
                keyset_id,
                Amount::from(4),
                &SplitTarget::default(),
                &conditions,
                &fee_and_amounts,
            )
            .unwrap();
            let change_secrets = PreMintSecrets::from_seed(
                keyset_id,
                0,
                &wallet.seed,
                Amount::from(11),
                &SplitTarget::default(),
                &fee_and_amounts,
            )
            .unwrap();

            let send_blinded_secrets: Vec<_> = send_secrets
                .secrets
                .iter()
                .map(|pm| pm.blinded_message.blinded_secret)
                .collect();
            let persisted_premints: Vec<_> = send_secrets
                .secrets
                .iter()
                .map(|pm| PersistedPreMint {
                    pre_mint: pm.clone(),
                    p2pk_e: None,
                })
                .collect();
            let change_counter_end = change_secrets.len() as u32;
            send_secrets.combine(change_secrets);
            send_secrets.sort_secrets();

            let outputs = send_secrets.blinded_messages();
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

            let all_proofs = construct_proofs(
                signatures.clone(),
                send_secrets.rs(),
                send_secrets.secrets(),
                &keyset_keys,
            )
            .unwrap();

            // Simulate post-persist state before crash:
            // - 8-sat change was spent at mint AND deleted from DB (e.g. via check_proofs_spent)
            // - 2-sat change is currently Reserved by another operation
            // - 1-sat change is currently PendingSpent
            // - 4-sat conditional send proof is Unspent at mint
            let mut spent_change_y = None;
            let mut reserved_change_y = None;
            let mut pending_spent_change_y = None;
            let mut send_y = None;
            let mut pre_existing = Vec::new();

            for (proof, pm) in all_proofs.into_iter().zip(send_secrets.secrets.iter()) {
                let y = hash_to_curve(&proof.secret.to_bytes()).unwrap();
                if send_blinded_secrets.contains(&pm.blinded_message.blinded_secret) {
                    send_y = Some(y);
                } else if proof.amount == Amount::from(8) {
                    spent_change_y = Some(y);
                } else if proof.amount == Amount::from(2) {
                    reserved_change_y = Some(y);
                    let mut info =
                        ProofInfo::new(proof, mint_url.clone(), State::Reserved, CurrencyUnit::Sat)
                            .unwrap();
                    info.used_by_operation = Some(other_op_id);
                    pre_existing.push(info);
                } else if proof.amount == Amount::from(1) {
                    pending_spent_change_y = Some(y);
                    let info = ProofInfo::new(
                        proof,
                        mint_url.clone(),
                        State::PendingSpent,
                        CurrencyUnit::Sat,
                    )
                    .unwrap();
                    pre_existing.push(info);
                }
            }
            let spent_change_y = spent_change_y.unwrap();
            let reserved_change_y = reserved_change_y.unwrap();
            let pending_spent_change_y = pending_spent_change_y.unwrap();
            let send_y = send_y.unwrap();

            db.update_proofs(pre_existing, vec![]).await.unwrap();

            mock_client.set_proof_state(input_y, State::Spent);
            mock_client.set_proof_state(spent_change_y, State::Spent);
            if use_replay {
                mock_client.set_post_swap_response(Ok(SwapResponse { signatures }));
            } else {
                mock_client.set_post_swap_response(Err(crate::Error::TokenAlreadySpent));
                mock_client._set_restore_response(Ok(RestoreResponse {
                    outputs: outputs.clone(),
                    signatures,
                }));
            }

            let parent = WalletSaga::new(
                parent_id,
                WalletSagaState::Send(SendSagaState::ProofsReserved),
                Amount::from(4),
                mint_url.clone(),
                CurrencyUnit::Sat,
                OperationData::Send(SendOperationData {
                    amount: Amount::from(4),
                    memo: None,
                    counter_start: None,
                    counter_end: None,
                    token: None,
                    proofs: None,
                    swap_preparation: Some(SendSwapPreparation {
                        swap_operation_id: child_id,
                        fee: Amount::from(1),
                        token_memo: None,
                        metadata: HashMap::new(),
                        direct_proofs: Vec::new(),
                    }),
                }),
            );
            let child = WalletSaga::new(
                child_id,
                WalletSagaState::Swap(SwapSagaState::SwapRequested),
                Amount::from(16),
                mint_url,
                CurrencyUnit::Sat,
                OperationData::Swap(SwapOperationData {
                    input_amount: Amount::from(16),
                    output_amount: Amount::from(15),
                    counter_start: Some(0),
                    counter_end: Some(change_counter_end),
                    blinded_messages: Some(outputs),
                    pre_mint_secrets: Some(persisted_premints),
                    send_blinded_secrets: Some(send_blinded_secrets),
                    input_ys: Some(vec![input_y]),
                    parent_operation_id: Some(parent_id),
                }),
            );
            db.add_saga(parent).await.unwrap();
            db.add_saga(child).await.unwrap();

            let report = wallet.recover_incomplete_sagas().await.unwrap();
            assert_eq!(report.recovered, 1, "use_replay={use_replay}");
            assert_eq!(report.failed, 0, "use_replay={use_replay}");
            assert!(db.get_saga(&child_id).await.unwrap().is_none());

            let recovered_parent = db.get_saga(&parent_id).await.unwrap().unwrap();
            assert_eq!(
                recovered_parent.state,
                WalletSagaState::Send(SendSagaState::TokenCreated)
            );

            // Spent & deleted change proof must NOT be resurrected into local storage.
            assert!(
                db.get_proofs_by_ys(vec![spent_change_y])
                    .await
                    .unwrap()
                    .is_empty(),
                "spent change proof was resurrected (use_replay={use_replay})"
            );
            assert!(
                db.get_proofs(None, None, Some(vec![State::Unspent]), None)
                    .await
                    .unwrap()
                    .is_empty(),
                "unexpected unspent phantom balance (use_replay={use_replay})"
            );

            // Existing reservation and PendingSpent states must not be clobbered.
            let reserved = db.get_proofs_by_ys(vec![reserved_change_y]).await.unwrap();
            assert_eq!(reserved.len(), 1);
            assert_eq!(reserved[0].state, State::Reserved);
            assert_eq!(reserved[0].used_by_operation, Some(other_op_id));

            let pending_change = db
                .get_proofs_by_ys(vec![pending_spent_change_y])
                .await
                .unwrap();
            assert_eq!(pending_change.len(), 1);
            assert_eq!(pending_change[0].state, State::PendingSpent);

            let send_proof = db.get_proofs_by_ys(vec![send_y]).await.unwrap();
            assert_eq!(send_proof.len(), 1);
            assert_eq!(send_proof[0].state, State::PendingSpent);
            assert_eq!(send_proof[0].used_by_operation, Some(parent_id));
        }
    }

    #[tokio::test]
    async fn test_recover_send_preparation_swap_already_claimed_settles_without_pending_spent() {
        use cdk_common::amount::{FeeAndAmounts, SplitTarget};
        use cdk_common::wallet::{
            PersistedPreMint, SendSwapPreparation, SwapOperationData, SwapSagaState,
        };

        use crate::dhke::hash_to_curve;
        use crate::nuts::{
            BlindSignature, PreMintSecrets, RestoreResponse, SecretKey, SpendingConditions,
        };

        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let parent_id = uuid::Uuid::new_v4();
        let child_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        let input = test_proof_info(keyset_id, 16, mint_url.clone(), State::Unspent);
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        db.reserve_proofs(vec![input_y], &parent_id).await.unwrap();

        let receiver_sk = SecretKey::generate();
        let conditions = SpendingConditions::new_p2pk(receiver_sk.public_key(), None);
        let fee_and_amounts = FeeAndAmounts::from((0, vec![1, 2, 4, 8, 16]));

        let mut send_secrets = PreMintSecrets::with_conditions(
            keyset_id,
            Amount::from(8),
            &SplitTarget::default(),
            &conditions,
            &fee_and_amounts,
        )
        .unwrap();
        let send_y = hash_to_curve(&send_secrets.secrets[0].secret.to_bytes()).unwrap();
        let change_secrets = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            Amount::from(8),
            &SplitTarget::default(),
            &fee_and_amounts,
        )
        .unwrap();
        let change_y = hash_to_curve(&change_secrets.secrets[0].secret.to_bytes()).unwrap();

        let send_blinded_secrets: Vec<_> = send_secrets
            .secrets
            .iter()
            .map(|pm| pm.blinded_message.blinded_secret)
            .collect();
        let persisted_premints: Vec<_> = send_secrets
            .secrets
            .iter()
            .map(|pm| PersistedPreMint {
                pre_mint: pm.clone(),
                p2pk_e: None,
            })
            .collect();
        send_secrets.combine(change_secrets);
        send_secrets.sort_secrets();

        let outputs = send_secrets.blinded_messages();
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

        // Recipient already claimed the conditional send proof before recovery runs.
        mock_client.set_post_swap_response(Err(crate::Error::TokenAlreadySpent));
        mock_client.set_proof_state(input_y, State::Spent);
        mock_client.set_proof_state(send_y, State::Spent);
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs: outputs.clone(),
            signatures,
        }));

        let parent = WalletSaga::new(
            parent_id,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            Amount::from(8),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(8),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: None,
                proofs: None,
                swap_preparation: Some(SendSwapPreparation {
                    swap_operation_id: child_id,
                    fee: Amount::ZERO,
                    token_memo: None,
                    metadata: HashMap::new(),
                    direct_proofs: Vec::new(),
                }),
            }),
        );
        let child = WalletSaga::new(
            child_id,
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
                send_blinded_secrets: Some(send_blinded_secrets),
                input_ys: Some(vec![input_y]),
                parent_operation_id: Some(parent_id),
            }),
        );
        db.add_saga(parent).await.unwrap();
        db.add_saga(child).await.unwrap();

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert_eq!(report.failed, 0);

        // Both sagas are settled and deleted, and the outgoing tx is Completed.
        assert!(db.get_saga(&child_id).await.unwrap().is_none());
        assert!(db.get_saga(&parent_id).await.unwrap().is_none());

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Completed);

        // Already-claimed send proof is NOT inserted as PendingSpent.
        assert!(db
            .get_proofs(None, None, Some(vec![State::PendingSpent]), None)
            .await
            .unwrap()
            .is_empty());
        assert!(db.get_proofs_by_ys(vec![send_y]).await.unwrap().is_empty());

        // Unspent change proof is recovered properly.
        let unspent = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(unspent.len(), 1);
        assert_eq!(unspent[0].y, change_y);
    }
}
