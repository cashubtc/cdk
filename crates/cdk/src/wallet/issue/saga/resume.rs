//! Resume logic for issue (mint) sagas after crash recovery.
//!
//! This module handles resuming incomplete issue sagas that were interrupted
//! by a crash. It attempts to recover outputs using stored blinded messages.
//!
//! # Recovery Strategy
//!
//! For `MintRequested` state, we use a replay-first strategy:
//! 1. **Replay**: Attempt to replay the original `post_mint` request.
//!    If the mint cached the response (NUT-19), we get signatures immediately.
//! 2. **Fallback**: If replay fails, use `/restore` to recover outputs.

use std::collections::{HashMap, HashSet};

use cdk_common::wallet::{
    IssueRefusal, IssueSagaState, MintOperationData, OperationData, ProofInfo, Transaction,
    TransactionDirection, TransactionId, TransactionStatus, WalletSaga,
};
use cdk_common::{Amount, BlindedMessage, PaymentMethod};
use tracing::instrument;

use crate::dhke::hash_to_curve;
use crate::nuts::{MintRequest, PreMintSecrets};
use crate::util::unix_time;
use crate::wallet::issue::saga::compensation::ReleaseMintQuote;
use crate::wallet::issue::saga::state::PreparedMintRequest;
use crate::wallet::recovery::{OutputRecoveryMode, OutputRecoveryResult, RecoveryAction};
use crate::wallet::saga::CompensatingAction;
use crate::wallet::util::escape_log_value;
use crate::{Error, Wallet};

fn is_mint_limit_error(error: &Error) -> bool {
    matches!(
        error,
        Error::MaxInputsExceeded { .. } | Error::MaxOutputsExceeded { .. }
    )
}

/// Outcome of replaying an interrupted mint request.
enum ReplayMintResult {
    /// Replay returned signatures and we reconstructed the proofs.
    Recovered(Vec<ProofInfo>),
    /// The mint refused the replayed request with an error that leaves open
    /// whether outputs were already signed.
    Refused(IssueRefusal),
    /// Replay did not decide the outcome; fall back to `/restore`.
    FallbackToRestore,
}

/// How settling a mint request the mint refused ended
#[derive(Debug)]
pub(crate) enum RefusedIssue {
    /// The mint had issued the outputs; these are their proofs
    Recovered(Vec<ProofInfo>),
    /// The mint had issued only a subset of the outputs; those proofs were
    /// persisted and the saga was released
    PartiallyRecovered,
    /// The mint issued nothing and the saga was compensated
    NothingIssued,
    /// The outcome could not be decided; the saga is kept
    Pending,
}

impl Wallet {
    /// Resume an incomplete issue saga after crash recovery.
    ///
    /// Recovery depends on state:
    /// - SecretsPrepared: No mint request sent, safe to compensate.
    /// - MintRequested: Mint request sent, attempt to recover outputs.
    #[instrument(skip(self, saga))]
    pub(crate) async fn resume_issue_saga(
        &self,
        saga: &WalletSaga,
    ) -> Result<RecoveryAction, Error> {
        let state = match &saga.state {
            cdk_common::wallet::WalletSagaState::Issue(s) => s,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid saga state type for issue saga {}",
                    saga.id
                )))
            }
        };

        let data = match &saga.data {
            OperationData::Mint(d) => d,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid operation data type for issue saga {}",
                    saga.id
                )))
            }
        };

        match state {
            IssueSagaState::SecretsPrepared => {
                // No mint request was sent - safe to delete saga
                // Counter increments are not reversed (by design)
                tracing::info!(
                    "Issue saga {} in SecretsPrepared state - cleaning up",
                    saga.id
                );
                self.mark_transaction_failed(saga.id).await?;
                self.compensate_issue(&saga.id).await?;
                Ok(RecoveryAction::Compensated)
            }
            IssueSagaState::MintRequested => {
                // Mint request was sent - try to recover outputs
                tracing::info!(
                    "Issue saga {} in MintRequested state - attempting recovery",
                    saga.id
                );
                // Return the result directly (RecoveryAction)
                self.complete_issue_from_restore(saga, data).await
            }
        }
    }

    /// Complete an issue by first trying replay, then falling back to restore.
    /// Replay leverages NUT-19 caching.
    async fn complete_issue_from_restore(
        &self,
        saga: &WalletSaga,
        data: &MintOperationData,
    ) -> Result<RecoveryAction, Error> {
        let saga_id = &saga.id;
        self.ensure_pending_issue_transaction(saga_id, data).await?;

        // If the mint already refused this request, do not replay `post_mint`
        // (replaying against a released reusable quote could mint a later
        // payment). Ensure the quote reservation is released and settle via
        // `/restore` with partial semantics.
        if let Some(refusal) = data.refusal {
            self.release_refused_quote(saga_id).await;
            return self
                .settle_refused_issue_from_counters(saga_id, data, refusal)
                .await;
        }

        // Try replay first
        let replay_result = self.try_replay_mint(saga_id, data).await;
        if let Err(e) = &replay_result {
            if is_mint_limit_error(e) {
                self.mark_transaction_failed(*saga_id).await?;
                self.compensate_issue(saga_id).await?;
            }
        }

        match replay_result? {
            ReplayMintResult::Recovered(proofs) => {
                // Replay succeeded - save proofs and clean up
                self.persist_recovered_proofs(&proofs).await?;

                self.record_recovered_issue_transaction(saga_id, data, &proofs)
                    .await?;
                self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
                    .await?;

                self.release_quote_and_delete_saga(saga_id).await?;
                return Ok(RecoveryAction::Recovered);
            }
            ReplayMintResult::Refused(refusal) => {
                self.mark_issue_saga_refused_and_release_quote(saga, refusal)
                    .await?;
                return self
                    .settle_refused_issue_from_counters(saga_id, data, refusal)
                    .await;
            }
            ReplayMintResult::FallbackToRestore => {}
        }

        // Replay failed, fall back to /restore
        let recovery_result = self
            .restore_outputs_with_result(
                saga_id,
                "Issue",
                data.blinded_messages.as_deref(),
                data.counter_start,
                data.counter_end,
                OutputRecoveryMode::Complete,
            )
            .await?;

        match recovery_result {
            OutputRecoveryResult::Restored(proofs) => {
                // Issue has no input proofs to remove - just add the recovered proofs
                self.persist_recovered_proofs(&proofs).await?;

                self.record_recovered_issue_transaction(saga_id, data, &proofs)
                    .await?;
                self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
                    .await?;

                self.release_quote_and_delete_saga(saga_id).await?;
                Ok(RecoveryAction::Recovered)
            }
            OutputRecoveryResult::EmptyResponse => {
                // The mint definitively has no signatures for these outputs.
                tracing::warn!(
                    "Issue saga {} - mint returned no restorable outputs",
                    saga_id
                );
                self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Failed)
                    .await?;
                self.compensate_issue(saga_id).await?;
                Ok(RecoveryAction::Compensated)
            }
            OutputRecoveryResult::Unavailable => {
                tracing::warn!(
                    "Issue saga {} - output recovery is unavailable, keeping it pending",
                    saga_id
                );
                Ok(RecoveryAction::Skipped)
            }
        }
    }

    /// Settle a mint request that the mint refused after it was sent.
    ///
    /// The refusal shows the mint is done with the request, so we record the
    /// refusal on the saga and release the quote reservation (unblocking
    /// reusable BOLT12/onchain quotes) before consulting `/restore`:
    /// - A signature for every output means the mint had issued the request.
    /// - A strict subset is also terminal (the mint will not sign the remaining
    ///   outputs for a refused request), so the restored proofs are persisted
    ///   and the saga is deleted. Recording the refusal before settlement makes
    ///   this crash-safe: restart recovery finishes with the same partial
    ///   semantics without replaying `post_mint`.
    /// - An empty restore only proves nothing was issued when the mint refused
    ///   with `IssueRefusal::IssuedQuote`; on `BlindedMessageAlreadySigned`, or
    ///   when `/restore` is unavailable/fails, the saga stays pending for
    ///   later `/restore` recovery while the quote reservation remains free.
    pub(crate) async fn settle_refused_issue(
        &self,
        saga: &WalletSaga,
        premint_secrets: &PreMintSecrets,
        refusal: IssueRefusal,
    ) -> Result<RefusedIssue, Error> {
        self.mark_issue_saga_refused_and_release_quote(saga, refusal)
            .await?;
        let data = match &saga.data {
            OperationData::Mint(data) => data,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid operation data type for issue saga {}",
                    saga.id
                )))
            }
        };

        self.settle_refused_issue_with_secrets(&saga.id, data, premint_secrets, refusal)
            .await
    }

    /// Settle a refused issue saga during crash recovery using its stored
    /// counter range.
    async fn settle_refused_issue_from_counters(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
        refusal: IssueRefusal,
    ) -> Result<RecoveryAction, Error> {
        let blinded_messages = match data.blinded_messages.as_deref() {
            Some(messages) if !messages.is_empty() => messages,
            _ => {
                tracing::warn!(
                    "Issue saga {} - no blinded messages stored, keeping refused saga pending",
                    saga_id
                );
                return Ok(RecoveryAction::Skipped);
            }
        };
        let (counter_start, counter_end) = match (data.counter_start, data.counter_end) {
            (Some(start), Some(end)) => (start, end),
            _ => {
                tracing::warn!(
                    "Issue saga {} - no counter range stored, keeping refused saga pending",
                    saga_id
                );
                return Ok(RecoveryAction::Skipped);
            }
        };

        let premint_secrets = PreMintSecrets::restore_batch(
            blinded_messages[0].keyset_id,
            &self.seed,
            counter_start,
            counter_end,
        )?;

        match self
            .settle_refused_issue_with_secrets(saga_id, data, &premint_secrets, refusal)
            .await?
        {
            RefusedIssue::Recovered(_) | RefusedIssue::PartiallyRecovered => {
                Ok(RecoveryAction::Recovered)
            }
            RefusedIssue::NothingIssued => Ok(RecoveryAction::Compensated),
            RefusedIssue::Pending => Ok(RecoveryAction::Skipped),
        }
    }

    /// Persist the refusal on the saga and release its quote reservation.
    ///
    /// Once `data.refusal` is durable, recovery will never replay `post_mint`
    /// for this saga, so releasing the quote reservation cannot race with a
    /// future mint on a reusable BOLT12/onchain quote.
    async fn mark_issue_saga_refused_and_release_quote(
        &self,
        saga: &WalletSaga,
        refusal: IssueRefusal,
    ) -> Result<(), Error> {
        let already_recorded = match &saga.data {
            OperationData::Mint(data) => data.refusal == Some(refusal),
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid operation data type for issue saga {}",
                    saga.id
                )))
            }
        };

        if !already_recorded {
            let mut updated_saga = saga.clone();
            if let OperationData::Mint(ref mut data) = updated_saga.data {
                data.refusal = Some(refusal);
            }
            updated_saga.update_state(saga.state);
            if !self.localstore.update_saga(updated_saga).await? {
                return Err(Error::ConcurrentUpdate);
            }
        }

        self.release_refused_quote(&saga.id).await;
        Ok(())
    }

    /// Best-effort release of the mint quote reservation for a refused saga.
    async fn release_refused_quote(&self, saga_id: &uuid::Uuid) {
        if let Err(e) = (ReleaseMintQuote {
            localstore: self.localstore.clone(),
            operation_id: *saga_id,
        }
        .execute()
        .await)
        {
            tracing::warn!(
                "Failed to release mint quote for refused saga {}: {}. Continuing with settlement.",
                saga_id,
                escape_log_value(&e)
            );
        }
    }

    /// Persist recovered proofs idempotently without overwriting proofs that
    /// are already stored (preserving any later state such as `Spent`).
    async fn persist_recovered_proofs(&self, proofs: &[ProofInfo]) -> Result<(), Error> {
        if proofs.is_empty() {
            return Ok(());
        }

        let existing_ys: HashSet<_> = self
            .localstore
            .get_proofs_by_ys(proofs.iter().map(|proof| proof.y).collect())
            .await?
            .into_iter()
            .map(|proof| proof.y)
            .collect();
        let new_proofs: Vec<ProofInfo> = proofs
            .iter()
            .filter(|proof| !existing_ys.contains(&proof.y))
            .cloned()
            .collect();
        if !new_proofs.is_empty() {
            self.localstore.update_proofs(new_proofs, vec![]).await?;
        }

        Ok(())
    }

    /// Run `/restore` with partial-output semantics and settle a refused saga.
    async fn settle_refused_issue_with_secrets(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
        premint_secrets: &PreMintSecrets,
        refusal: IssueRefusal,
    ) -> Result<RefusedIssue, Error> {
        let blinded_messages = match data.blinded_messages.as_deref() {
            Some(messages) if !messages.is_empty() => messages,
            _ => return Ok(RefusedIssue::Pending),
        };
        let output_count = blinded_messages.len();

        let recovery_result = self
            .restore_outputs_with_premint_secrets(
                saga_id,
                "Issue",
                blinded_messages,
                premint_secrets,
                OutputRecoveryMode::Partial,
            )
            .await?;

        match recovery_result {
            OutputRecoveryResult::Restored(proofs) if proofs.len() == output_count => {
                self.persist_recovered_proofs(&proofs).await?;

                self.record_recovered_issue_transaction(saga_id, data, &proofs)
                    .await?;
                self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
                    .await?;

                self.release_quote_and_delete_saga(saga_id).await?;
                Ok(RefusedIssue::Recovered(proofs))
            }
            OutputRecoveryResult::Restored(proofs) => {
                tracing::warn!(
                    "Issue saga {} - mint restored {} of {} outputs after refusal '{}'; persisting recovered proofs and releasing saga",
                    saga_id,
                    proofs.len(),
                    output_count,
                    refusal
                );
                self.persist_recovered_proofs(&proofs).await?;

                self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Failed)
                    .await?;
                self.record_partially_recovered_issue_transaction(
                    saga_id,
                    data,
                    premint_secrets,
                    &proofs,
                )
                .await?;

                self.release_quote_and_delete_saga(saga_id).await?;
                Ok(RefusedIssue::PartiallyRecovered)
            }
            OutputRecoveryResult::EmptyResponse if refusal == IssueRefusal::IssuedQuote => {
                self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Failed)
                    .await?;
                self.compensate_issue(saga_id).await?;
                Ok(RefusedIssue::NothingIssued)
            }
            OutputRecoveryResult::EmptyResponse => {
                tracing::warn!(
                    "Issue saga {} - mint refused with '{}' but /restore returned no outputs, keeping it pending",
                    saga_id,
                    refusal
                );
                Ok(RefusedIssue::Pending)
            }
            OutputRecoveryResult::Unavailable => Ok(RefusedIssue::Pending),
        }
    }

    /// Recreate a pending issue transaction if a crash happened after the saga
    /// write-ahead update but before the transaction was stored.
    async fn ensure_pending_issue_transaction(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
    ) -> Result<(), Error> {
        let blinded_messages = match data.blinded_messages.as_deref() {
            Some(messages) if !messages.is_empty() => messages,
            _ => return Ok(()),
        };
        let (counter_start, counter_end) = match (data.counter_start, data.counter_end) {
            (Some(start), Some(end)) => (start, end),
            _ => return Ok(()),
        };

        let premint_secrets = PreMintSecrets::restore_batch(
            blinded_messages[0].keyset_id,
            &self.seed,
            counter_start,
            counter_end,
        )?;
        let ys = premint_secrets
            .secrets
            .iter()
            .map(|pre_mint| hash_to_curve(pre_mint.secret.as_bytes()))
            .collect::<Result<Vec<_>, _>>()?;

        let quote_ids = data.quote_ids();
        let output_counts = data
            .batch_output_counts
            .clone()
            .unwrap_or_else(|| vec![ys.len()]);
        let quote_amounts = data
            .batch_quote_amounts
            .clone()
            .unwrap_or_else(|| vec![data.amount]);
        let is_batch = quote_ids.len() > 1 && output_counts.len() == quote_ids.len();
        let mut offset: usize = 0;

        for (index, quote_id) in quote_ids.iter().enumerate() {
            if !is_batch && index > 0 {
                break;
            }
            let transaction_id = if is_batch {
                TransactionId::from_batch_quote(*saga_id, quote_id)
            } else {
                TransactionId::from_saga_id(*saga_id)
            };
            if self
                .localstore
                .get_transaction(transaction_id)
                .await?
                .is_some()
            {
                offset += output_counts.get(index).copied().unwrap_or_default();
                continue;
            }

            let count = output_counts.get(index).copied().unwrap_or(ys.len());
            let end = offset.checked_add(count).ok_or(Error::AmountOverflow)?;
            let transaction_ys = ys.get(offset..end).ok_or(Error::AmountUndefined)?.to_vec();
            offset = end;
            let quote = self.localstore.get_mint_quote(quote_id).await?;
            let mut metadata = HashMap::new();
            if is_batch {
                metadata.insert("batch_quote_id".to_string(), quote_id.clone());
            }

            self.upsert_transaction(Transaction {
                mint_url: self.mint_url.clone(),
                direction: TransactionDirection::Incoming,
                amount: quote_amounts.get(index).copied().unwrap_or(data.amount),
                fee: Amount::ZERO,
                unit: self.unit.clone(),
                ys: transaction_ys,
                timestamp: unix_time(),
                memo: None,
                metadata,
                quote_id: Some(quote_id.clone()),
                payment_request: quote.as_ref().map(|quote| quote.request.clone()),
                payment_proof: None,
                payment_method: quote.map(|quote| quote.payment_method),
                saga_id: Some(*saga_id),
                status: TransactionStatus::Pending,
            })
            .await?;
        }

        Ok(())
    }

    /// Record a transaction for recovered issue proofs.
    /// Skipped if quote not found (recovery still succeeds).
    async fn record_recovered_issue_transaction(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
        proofs: &[ProofInfo],
    ) -> Result<(), Error> {
        let quote_ids = data.quote_ids();
        let output_counts = data
            .batch_output_counts
            .clone()
            .unwrap_or_else(|| vec![proofs.len()]);
        let quote_amounts = data
            .batch_quote_amounts
            .clone()
            .unwrap_or_else(|| vec![data.amount]);
        let is_batch = quote_ids.len() > 1 && output_counts.len() == quote_ids.len();
        let mut offset: usize = 0;

        for (index, quote_id) in quote_ids.iter().enumerate() {
            if !is_batch && index > 0 {
                break;
            }
            // Consume this quote's output segment before the quote lookup so a
            // missing quote still advances the slice offset for later quotes.
            let count = output_counts.get(index).copied().unwrap_or(proofs.len());
            let end = offset.checked_add(count).ok_or(Error::AmountOverflow)?;
            let quote_proofs = proofs.get(offset..end).ok_or(Error::AmountUndefined)?;
            offset = end;
            let quote = match self.localstore.get_mint_quote(quote_id).await? {
                Some(mut quote) => {
                    // Update state from mint
                    if let Err(e) = self.check_state(&mut quote).await {
                        tracing::warn!(
                            "Failed to check quote state for transaction recording: {}",
                            escape_log_value(&e)
                        );
                    }
                    if let Err(e) = self.localstore.add_mint_quote(quote.clone()).await {
                        tracing::warn!(
                            "Failed to save updated quote state: {}",
                            escape_log_value(&e)
                        );
                    }
                    quote
                }
                None => continue,
            };
            let amount = match quote_amounts.get(index).copied() {
                Some(amount) => amount,
                None => quote_proofs.iter().try_fold(Amount::ZERO, |sum, proof| {
                    sum.checked_add(proof.proof.amount)
                        .ok_or(Error::AmountOverflow)
                })?,
            };
            let mut metadata = HashMap::new();
            if is_batch {
                metadata.insert("batch_quote_id".to_string(), quote_id.clone());
            }

            self.upsert_transaction(Transaction {
                mint_url: self.mint_url.clone(),
                direction: TransactionDirection::Incoming,
                amount,
                fee: Amount::ZERO,
                unit: self.unit.clone(),
                ys: quote_proofs.iter().map(|proof| proof.y).collect(),
                timestamp: unix_time(),
                memo: None,
                metadata,
                quote_id: Some(quote_id.clone()),
                payment_request: Some(quote.request.clone()),
                payment_proof: None,
                payment_method: Some(quote.payment_method.clone()),
                saga_id: Some(*saga_id),
                status: TransactionStatus::Completed,
            })
            .await?;
        }

        Ok(())
    }

    /// Record transaction(s) for a strict subset of recovered issue proofs.
    ///
    /// Unlike full recovery, each quote's transaction amount and `ys` reflect
    /// only the proofs actually restored for that quote. Quotes with no
    /// restored proofs are left untouched (already marked `Failed`).
    async fn record_partially_recovered_issue_transaction(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
        premint_secrets: &PreMintSecrets,
        proofs: &[ProofInfo],
    ) -> Result<(), Error> {
        let quote_ids = data.quote_ids();
        let blinded_messages = data.blinded_messages.as_deref();
        let total_outputs = blinded_messages
            .map(<[BlindedMessage]>::len)
            .unwrap_or(premint_secrets.secrets.len());
        let output_counts = data
            .batch_output_counts
            .clone()
            .unwrap_or_else(|| vec![total_outputs]);
        let is_batch = quote_ids.len() > 1 && output_counts.len() == quote_ids.len();
        let proof_by_y: HashMap<_, _> = proofs.iter().map(|proof| (proof.y, proof)).collect();
        let y_by_blinded_secret: HashMap<_, _> = premint_secrets
            .secrets
            .iter()
            .map(|premint| {
                Ok::<_, Error>((
                    premint.blinded_message.blinded_secret,
                    hash_to_curve(premint.secret.as_bytes())?,
                ))
            })
            .collect::<Result<_, _>>()?;
        let mut offset: usize = 0;

        for (index, quote_id) in quote_ids.iter().enumerate() {
            if !is_batch && index > 0 {
                break;
            }

            let quote_proofs: Vec<&ProofInfo> = if is_batch {
                let count = output_counts.get(index).copied().unwrap_or_default();
                let end = offset.checked_add(count).ok_or(Error::AmountOverflow)?;
                let mut matched = Vec::new();
                match blinded_messages {
                    Some(messages) => {
                        let slice = messages.get(offset..end).ok_or(Error::AmountUndefined)?;
                        for message in slice {
                            if let Some(y) = y_by_blinded_secret.get(&message.blinded_secret) {
                                if let Some(proof) = proof_by_y.get(y) {
                                    matched.push(*proof);
                                }
                            }
                        }
                    }
                    None => {
                        let slice = premint_secrets
                            .secrets
                            .get(offset..end)
                            .ok_or(Error::AmountUndefined)?;
                        for premint in slice {
                            let y = hash_to_curve(premint.secret.as_bytes())?;
                            if let Some(proof) = proof_by_y.get(&y) {
                                matched.push(*proof);
                            }
                        }
                    }
                }
                offset = end;
                matched
            } else {
                proofs.iter().collect()
            };

            if quote_proofs.is_empty() {
                continue;
            }

            let quote = match self.localstore.get_mint_quote(quote_id).await? {
                Some(mut quote) => {
                    if let Err(e) = self.check_state(&mut quote).await {
                        tracing::warn!(
                            "Failed to check quote state for transaction recording: {}",
                            escape_log_value(&e)
                        );
                    }
                    if let Err(e) = self.localstore.add_mint_quote(quote.clone()).await {
                        tracing::warn!(
                            "Failed to save updated quote state: {}",
                            escape_log_value(&e)
                        );
                    }
                    quote
                }
                None => continue,
            };

            let amount = quote_proofs.iter().try_fold(Amount::ZERO, |sum, proof| {
                sum.checked_add(proof.proof.amount)
                    .ok_or(Error::AmountOverflow)
            })?;
            let mut metadata = HashMap::new();
            if is_batch {
                metadata.insert("batch_quote_id".to_string(), quote_id.clone());
            }

            self.upsert_transaction(Transaction {
                mint_url: self.mint_url.clone(),
                direction: TransactionDirection::Incoming,
                amount,
                fee: Amount::ZERO,
                unit: self.unit.clone(),
                ys: quote_proofs.iter().map(|proof| proof.y).collect(),
                timestamp: unix_time(),
                memo: None,
                metadata,
                quote_id: Some(quote_id.clone()),
                payment_request: Some(quote.request.clone()),
                payment_proof: None,
                payment_method: Some(quote.payment_method.clone()),
                saga_id: Some(*saga_id),
                status: TransactionStatus::Completed,
            })
            .await?;
        }

        Ok(())
    }

    /// Attempt to replay the original mint request.
    ///
    /// This leverages NUT-19 caching: if the mint has a cached response for this
    /// exact request, it will return the signatures immediately.
    ///
    /// For batch operations, uses post_batch_mint instead of post_mint.
    ///
    /// Returns:
    /// - `Ok(ReplayMintResult::Recovered(proofs))` if replay succeeded and we got signatures
    /// - `Ok(ReplayMintResult::Refused(refusal))` if the mint refused with `IssuedQuote`
    ///   or `BlindedMessageAlreadySigned`
    /// - `Ok(ReplayMintResult::FallbackToRestore)` if replay failed ambiguously
    /// - `Err` only for unrecoverable errors
    async fn try_replay_mint(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
    ) -> Result<ReplayMintResult, Error> {
        use crate::nuts::BatchMintRequest;

        // We need blinded messages to reconstruct the request
        let blinded_messages = match &data.blinded_messages {
            Some(bm) if !bm.is_empty() => bm,
            _ => {
                tracing::debug!(
                    "Issue saga {} - no blinded messages stored, cannot replay",
                    saga_id
                );
                return Ok(ReplayMintResult::FallbackToRestore);
            }
        };

        let quote_ids = data.quote_ids();
        let is_batch = data.is_batch();

        if is_batch {
            // Batch replay: need to get all quotes and construct BatchMintRequest
            let mut quote_infos: Vec<cdk_common::wallet::MintQuote> = Vec::new();
            let mut payment_method: Option<PaymentMethod> = None;

            for quote_id in &quote_ids {
                let quote = match self.localstore.get_mint_quote(quote_id).await? {
                    Some(q) => q,
                    None => {
                        tracing::debug!(
                            "Issue saga {} - mint quote {} not found, cannot replay",
                            saga_id,
                            quote_id
                        );
                        return Ok(ReplayMintResult::FallbackToRestore);
                    }
                };
                payment_method = Some(quote.payment_method.clone());
                quote_infos.push(quote);
            }

            let payment_method = payment_method.ok_or(Error::UnknownQuote)?;

            // Build quote amounts
            let quote_amounts = data.batch_quote_amounts.clone().unwrap_or_else(|| {
                quote_infos
                    .iter()
                    .map(|quote| quote.amount_mintable())
                    .collect()
            });

            // Construct batch mint request
            let mut batch_request = BatchMintRequest {
                quotes: quote_ids.clone(),
                quote_amounts: Some(quote_amounts),
                outputs: blinded_messages.clone(),
                signatures: None,
            };

            // Build signatures for locked quotes (NUT-20)
            let mut signatures: Vec<Option<String>> = Vec::new();
            for quote in &quote_infos {
                if let Some(secret_key) = self.mint_quote_signing_key(quote).await? {
                    let sig = batch_request
                        .sign_quote(&quote.id, &secret_key)
                        .map_err(|e| Error::Custom(format!("NUT-20 signing failed: {}", e)))?;
                    signatures.push(Some(sig));
                } else {
                    signatures.push(None);
                }
            }

            let has_locked = signatures.iter().any(Option::is_some);
            let signatures_to_send = if has_locked { Some(signatures) } else { None };
            batch_request.signatures = signatures_to_send;

            tracing::info!(
                "Issue saga {} - attempting replay of post_batch_mint request",
                saga_id
            );

            let mint_request = PreparedMintRequest::Batch {
                quote_ids: quote_ids.clone(),
                quote_infos: quote_infos.clone(),
                output_counts: data
                    .batch_output_counts
                    .clone()
                    .unwrap_or_else(|| vec![blinded_messages.len()]),
                request: batch_request,
            };

            // Attempt batch replay
            let mint_response = match super::post_mint_request_with_legacy_fallback(
                self,
                &payment_method,
                &mint_request,
            )
            .await
            {
                Ok(response) => response,
                Err(e) => {
                    if is_mint_limit_error(&e) {
                        tracing::warn!(
                            "Issue saga {} - batch replay failed with mint limit: {}",
                            saga_id,
                            escape_log_value(&e)
                        );
                        return Err(e);
                    }

                    if let Some(refusal) = super::issue_refusal(&e) {
                        tracing::info!(
                            "Issue saga {} - batch replay refused ({}), settling via restore",
                            saga_id,
                            escape_log_value(&e)
                        );
                        return Ok(ReplayMintResult::Refused(refusal));
                    }

                    tracing::info!(
                        "Issue saga {} - batch replay failed ({}), falling back to restore",
                        saga_id,
                        escape_log_value(&e)
                    );
                    return Ok(ReplayMintResult::FallbackToRestore);
                }
            };

            // Continue with proof construction (same as single)
            let (counter_start, counter_end) = match (data.counter_start, data.counter_end) {
                (Some(start), Some(end)) => (start, end),
                _ => {
                    tracing::warn!(
                        "Issue saga {} - no counter range stored, cannot construct proofs",
                        saga_id
                    );
                    return Ok(ReplayMintResult::FallbackToRestore);
                }
            };

            return match self
                .construct_replayed_proofs(
                    saga_id,
                    "Issue",
                    mint_response.signatures,
                    blinded_messages,
                    counter_start,
                    counter_end,
                )
                .await?
            {
                Some(proofs) => Ok(ReplayMintResult::Recovered(proofs)),
                None => Ok(ReplayMintResult::FallbackToRestore),
            };
        }

        // Single quote replay (existing logic)
        // Get the mint quote to retrieve payment method and potentially sign the request
        let quote = match self
            .localstore
            .get_mint_quote(data.primary_quote_id())
            .await?
        {
            Some(q) => q,
            None => {
                tracing::debug!(
                    "Issue saga {} - mint quote not found, cannot replay",
                    saga_id
                );
                return Ok(ReplayMintResult::FallbackToRestore);
            }
        };

        // Construct the mint request
        let mut mint_request: MintRequest<String> = MintRequest {
            quote: data.primary_quote_id().to_string(),
            outputs: blinded_messages.clone(),
            signature: None,
        };

        // Sign the request if the quote has a signing key (required for bolt12)
        if let Some(secret_key) = self.mint_quote_signing_key(&quote).await? {
            if let Err(e) = mint_request.sign(&secret_key) {
                tracing::warn!(
                    "Issue saga {} - failed to sign mint request: {}, cannot replay",
                    saga_id,
                    escape_log_value(&e)
                );
                return Ok(ReplayMintResult::FallbackToRestore);
            }
        }

        tracing::info!(
            "Issue saga {} - attempting replay of post_mint request",
            saga_id
        );

        let mint_request = PreparedMintRequest::Single {
            quote_id: data.primary_quote_id().to_string(),
            quote_info: quote.clone(),
            request: mint_request,
        };

        // Attempt the replay
        let mint_response = match super::post_mint_request_with_legacy_fallback(
            self,
            &quote.payment_method,
            &mint_request,
        )
        .await
        {
            Ok(response) => response,
            Err(e) => {
                if is_mint_limit_error(&e) {
                    tracing::warn!(
                        "Issue saga {} - replay failed with mint limit: {}",
                        saga_id,
                        escape_log_value(&e)
                    );
                    return Err(e);
                }

                if let Some(refusal) = super::issue_refusal(&e) {
                    tracing::info!(
                        "Issue saga {} - replay refused ({}), settling via restore",
                        saga_id,
                        escape_log_value(&e)
                    );
                    return Ok(ReplayMintResult::Refused(refusal));
                }

                tracing::info!(
                    "Issue saga {} - replay failed ({}), falling back to restore",
                    saga_id,
                    escape_log_value(&e)
                );
                return Ok(ReplayMintResult::FallbackToRestore);
            }
        };

        // Replay succeeded - construct proofs from signatures
        tracing::info!(
            "Issue saga {} - replay succeeded, got {} signatures",
            saga_id,
            mint_response.signatures.len()
        );

        // We need to re-derive the secrets to unblind the signatures
        let (counter_start, counter_end) = match (data.counter_start, data.counter_end) {
            (Some(start), Some(end)) => (start, end),
            _ => {
                tracing::warn!(
                    "Issue saga {} - no counter range stored, cannot construct proofs",
                    saga_id
                );
                return Ok(ReplayMintResult::FallbackToRestore);
            }
        };

        match self
            .construct_replayed_proofs(
                saga_id,
                "Issue",
                mint_response.signatures,
                blinded_messages,
                counter_start,
                counter_end,
            )
            .await?
        {
            Some(proofs) => Ok(ReplayMintResult::Recovered(proofs)),
            None => Ok(ReplayMintResult::FallbackToRestore),
        }
    }

    /// Compensate an issue saga by releasing the quote and deleting the saga.
    async fn compensate_issue(&self, saga_id: &uuid::Uuid) -> Result<(), Error> {
        self.release_quote_and_delete_saga(saga_id).await
    }

    /// Release the saga's mint quote reservation and delete the saga.
    ///
    /// Used whenever recovery ends an issue saga, whether its outputs were
    /// recovered or not, so the quote can be minted again.
    async fn release_quote_and_delete_saga(&self, saga_id: &uuid::Uuid) -> Result<(), Error> {
        // Release the mint quote reservation (best-effort, continue on error)
        if let Err(e) = (ReleaseMintQuote {
            localstore: self.localstore.clone(),
            operation_id: *saga_id,
        }
        .execute()
        .await)
        {
            tracing::warn!(
                "Failed to release mint quote for saga {}: {}. Continuing with saga cleanup.",
                saga_id,
                escape_log_value(&e)
            );
        }

        self.localstore.delete_saga(saga_id).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cdk_common::amount::{FeeAndAmounts, SplitTarget};
    use cdk_common::nuts::{CurrencyUnit, RestoreResponse, State};
    use cdk_common::wallet::{
        IssueSagaState, MintOperationData, OperationData, ProofInfo, TransactionId,
        TransactionStatus, WalletSaga, WalletSagaState,
    };
    use cdk_common::Amount;

    use crate::nuts::PreMintSecrets;
    use crate::wallet::recovery::RecoveryAction;
    use crate::wallet::saga::test_utils::{create_test_db, test_mint_url};
    use crate::wallet::test_utils::{
        create_test_wallet_with_mock, test_keyset_id, test_mint_quote, MockMintConnector,
    };

    #[test]
    fn test_only_mint_limit_errors_abort_replay_recovery() {
        assert!(super::is_mint_limit_error(
            &crate::Error::MaxOutputsExceeded { actual: 2, max: 1 }
        ));
        assert!(super::is_mint_limit_error(
            &crate::Error::MaxInputsExceeded { actual: 2, max: 1 }
        ));
        assert!(!super::is_mint_limit_error(&crate::Error::IssuedQuote));
        assert!(!super::is_mint_limit_error(&crate::Error::HttpError(
            Some(429),
            "Too Many Requests".to_string()
        )));
    }

    #[tokio::test]
    async fn test_recovered_batch_transaction_missing_mid_quote_keeps_offset() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        // Three-quote batch where the middle quote is missing from the store
        let quote_a = test_mint_quote(mint_url.clone());
        let quote_b = test_mint_quote(mint_url.clone());
        let quote_c = test_mint_quote(mint_url.clone());
        db.add_mint_quote(quote_a.clone()).await.unwrap();
        db.add_mint_quote(quote_c.clone()).await.unwrap();
        // quote_b deliberately NOT stored

        let proof_infos: Vec<ProofInfo> = (1..=3)
            .map(|i| {
                crate::wallet::test_utils::test_proof_info(
                    test_keyset_id(),
                    i * 100,
                    mint_url.clone(),
                )
            })
            .collect();
        let expected_ys: Vec<_> = proof_infos.iter().map(|p| p.y).collect();

        let data = MintOperationData::new_partitioned_batch(
            vec![quote_a.id.clone(), quote_b.id.clone(), quote_c.id.clone()],
            Amount::from(600),
            None,
            None,
            None,
            vec![1, 1, 1],
            vec![Amount::from(100), Amount::from(200), Amount::from(300)],
        );

        let wallet =
            create_test_wallet_with_mock(db.clone(), Arc::new(MockMintConnector::new())).await;
        wallet
            .record_recovered_issue_transaction(&saga_id, &data, &proof_infos)
            .await
            .unwrap();

        // Quote A must record its own proof (index 0)
        let tx_a = db
            .get_transaction(TransactionId::from_batch_quote(saga_id, &quote_a.id))
            .await
            .unwrap()
            .expect("transaction for quote A");
        assert_eq!(tx_a.ys, vec![expected_ys[0]]);

        // Missing middle quote records nothing
        assert!(db
            .get_transaction(TransactionId::from_batch_quote(saga_id, &quote_b.id))
            .await
            .unwrap()
            .is_none());

        // Quote C must record its own proof (index 2), not the missing quote's (index 1)
        let tx_c = db
            .get_transaction(TransactionId::from_batch_quote(saga_id, &quote_c.id))
            .await
            .unwrap()
            .expect("transaction for quote C");
        assert_eq!(tx_c.ys, vec![expected_ys[2]]);
    }

    #[tokio::test]
    async fn test_recovered_batch_transaction_rejects_proof_amount_overflow() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();
        let quote_a = test_mint_quote(mint_url.clone());
        let quote_b = test_mint_quote(mint_url.clone());
        db.add_mint_quote(quote_a.clone()).await.unwrap();
        db.add_mint_quote(quote_b.clone()).await.unwrap();

        let proof_infos = vec![
            crate::wallet::test_utils::test_proof_info(
                test_keyset_id(),
                u64::MAX,
                mint_url.clone(),
            ),
            crate::wallet::test_utils::test_proof_info(test_keyset_id(), 1, mint_url),
        ];
        let mut data = MintOperationData::new_batch(
            vec![quote_a.id, quote_b.id],
            Amount::ZERO,
            None,
            None,
            None,
        );
        data.batch_output_counts = Some(vec![0, 2]);

        let wallet = create_test_wallet_with_mock(db, Arc::new(MockMintConnector::new())).await;
        let result = wallet
            .record_recovered_issue_transaction(&saga_id, &data, &proof_infos)
            .await;

        assert!(
            matches!(result, Err(crate::Error::AmountOverflow)),
            "expected amount overflow, got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_recover_issue_secrets_prepared() {
        // Compensate: quote released
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_mint_quote_{}", uuid::Uuid::new_v4());

        // Store mint quote before reserving it
        let mut mint_quote = test_mint_quote(mint_url.clone());
        mint_quote.id = quote_id.clone(); // Use our specific quote ID
        db.add_mint_quote(mint_quote).await.unwrap();

        // Reserve mint quote
        db.reserve_mint_quote(&quote_id, &saga_id).await.unwrap();

        // Create saga in SecretsPrepared state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Issue(IssueSagaState::SecretsPrepared),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Mint(MintOperationData::new_single(
                quote_id.clone(),
                Amount::from(1000),
                None,
                None,
                None,
            )),
        );
        db.add_saga(saga).await.unwrap();

        // Create wallet and recover
        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_issue_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await;

        // Verify compensation
        assert!(result.is_ok());
        let recovery_action = result.unwrap();
        assert_eq!(recovery_action, RecoveryAction::Compensated);

        // Saga should be deleted
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_issue_mint_requested_without_recovery_data_stays_pending() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_mint_quote_{}", uuid::Uuid::new_v4());

        // Create saga in MintRequested state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Issue(IssueSagaState::MintRequested),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Mint(MintOperationData::new_single(
                quote_id.clone(),
                Amount::from(1000),
                Some(0),
                Some(10),
                Some(vec![]), // Empty for simplicity
            )),
        );
        db.add_saga(saga).await.unwrap();

        // Store mint quote
        let mint_quote = test_mint_quote(mint_url.clone());
        db.add_mint_quote(mint_quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_post_mint_response(Ok(crate::nuts::MintResponse { signatures: vec![] }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_issue_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await;

        assert!(result.is_ok());
        let recovery_action = result.unwrap();

        // Without stable output data, recovery cannot make a terminal decision.
        assert_eq!(recovery_action, RecoveryAction::Skipped);
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());

        // No proofs created
        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert!(proofs.is_empty());

        // No transaction can be reconstructed without stable output identifiers.
        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert!(transactions.is_empty());
    }

    #[tokio::test]
    async fn test_recover_issue_empty_restore_keeps_transaction_pending() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_mint_quote_{}", uuid::Uuid::new_v4());

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_post_mint_response(Err(crate::Error::Custom("Mint failed".to_string())));
        mock_client._set_restore_response(Ok(RestoreResponse {
            signatures: vec![],
            outputs: vec![],
        }));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let fee_and_amounts = FeeAndAmounts::from((0, vec![1]));
        let premint_secrets = PreMintSecrets::from_seed(
            test_keyset_id(),
            0,
            &wallet.seed,
            Amount::from(1),
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Issue(IssueSagaState::MintRequested),
            Amount::from(1),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Mint(MintOperationData::new_single(
                quote_id.clone(),
                Amount::from(1),
                Some(0),
                Some(1),
                Some(premint_secrets.blinded_messages()),
            )),
        );
        db.add_saga(saga).await.unwrap();

        let mut mint_quote = test_mint_quote(mint_url);
        mint_quote.id = quote_id;
        mint_quote.used_by_operation = Some(saga_id.to_string());
        db.add_mint_quote(mint_quote).await.unwrap();

        let result = wallet
            .resume_issue_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await;

        assert!(matches!(result, Err(crate::Error::InvalidMintResponse(_))));
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());

        // No proofs
        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert!(proofs.is_empty());

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Pending);
    }

    #[tokio::test]
    async fn test_recover_issue_mint_requested_max_outputs_does_not_restore() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_mint_quote_{}", uuid::Uuid::new_v4());

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client
            .set_post_mint_response(Err(crate::Error::MaxOutputsExceeded { actual: 2, max: 1 }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let fee_and_amounts = FeeAndAmounts::from((0, vec![1]));
        let premint_secrets = PreMintSecrets::from_seed(
            test_keyset_id(),
            0,
            &wallet.seed,
            Amount::from(1),
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Issue(IssueSagaState::MintRequested),
            Amount::from(1),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Mint(MintOperationData::new_single(
                quote_id.clone(),
                Amount::from(1),
                Some(0),
                Some(1),
                Some(premint_secrets.blinded_messages()),
            )),
        );
        db.add_saga(saga).await.unwrap();

        let mut mint_quote = test_mint_quote(mint_url);
        mint_quote.id = quote_id.clone();
        mint_quote.used_by_operation = Some(saga_id.to_string());
        db.add_mint_quote(mint_quote).await.unwrap();

        let result = wallet
            .resume_issue_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await;

        assert!(matches!(
            result,
            Err(crate::Error::MaxOutputsExceeded { actual: 2, max: 1 })
        ));
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let mint_quote = db.get_mint_quote(&quote_id).await.unwrap().unwrap();
        assert!(mint_quote.used_by_operation.is_none());
        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Failed);
    }

    /// A mint with spending conditions uses random secrets, so the recorded
    /// counter range belongs to earlier proofs. Replaying it must not unblind
    /// the signatures with those secrets and overwrite the stored proofs.
    #[tokio::test]
    async fn test_recover_issue_replay_does_not_overwrite_proofs_of_other_counters() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs: vec![],
            signatures: vec![],
        }));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;

        // An earlier, spent proof derived at counter 0
        let earlier = cdk_common::Proof {
            amount: Amount::from(2),
            keyset_id,
            secret: crate::secret::Secret::from_seed(&wallet.seed, keyset_id, 0).unwrap(),
            c: crate::nuts::SecretKey::generate().public_key(),
            witness: None,
            dleq: None,
            p2pk_e: None,
        };
        let earlier =
            ProofInfo::new(earlier, mint_url.clone(), State::Spent, CurrencyUnit::Sat).unwrap();
        let earlier_y = earlier.y;
        let earlier_c = earlier.proof.c;
        db.update_proofs(vec![earlier], vec![]).await.unwrap();

        // The mint's output uses a random secret, as with spending conditions,
        // while counters 0..1 are what the saga recorded
        let (blinded_secret, _r) =
            crate::dhke::blind_message(&crate::secret::Secret::generate().to_bytes(), None)
                .unwrap();
        let output = cdk_common::BlindedMessage::new(Amount::from(2), keyset_id, blinded_secret);

        let quote = test_mint_quote(mint_url.clone());
        db.add_mint_quote(quote.clone()).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Issue(IssueSagaState::MintRequested),
            Amount::from(2),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Mint(MintOperationData::new_single(
                quote.id,
                Amount::from(2),
                Some(0),
                Some(1),
                Some(vec![output]),
            )),
        );
        db.add_saga(saga).await.unwrap();

        wallet.recover_incomplete_sagas().await.unwrap();

        let stored = db.get_proofs_by_ys(vec![earlier_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Spent);
        assert_eq!(stored[0].proof.c, earlier_c);
    }

    /// Recovering an interrupted mint must hand the quote back, like a
    /// normal finalize does, so a reusable quote can be minted again.
    #[tokio::test]
    async fn test_recover_issue_replay_releases_mint_quote() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;
        let fee_and_amounts = FeeAndAmounts::from((0, vec![1, 2, 4, 8]));
        let premint_secrets = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            Amount::from(8),
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();

        let mut mint_quote = test_mint_quote(mint_url.clone());
        mint_quote.used_by_operation = Some(saga_id.to_string());
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Issue(IssueSagaState::MintRequested),
            Amount::from(8),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Mint(MintOperationData::new_single(
                quote_id.clone(),
                Amount::from(8),
                Some(0),
                Some(1),
                Some(premint_secrets.blinded_messages()),
            )),
        );
        db.add_saga(saga).await.unwrap();

        let action = wallet
            .resume_issue_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        assert_eq!(action, RecoveryAction::Recovered);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert_eq!(proofs.len(), 1);

        let mint_quote = db.get_mint_quote(&quote_id).await.unwrap().unwrap();
        assert!(mint_quote.used_by_operation.is_none());
    }

    /// Same as above when the outputs come back through `/restore`.
    #[tokio::test]
    async fn test_recover_issue_restore_releases_mint_quote() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.push_post_mint_response(Err(crate::Error::Custom("Mint failed".to_string())));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;
        let fee_and_amounts = FeeAndAmounts::from((0, vec![1, 2, 4, 8]));
        let premint_secrets = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            Amount::from(8),
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();
        let outputs = premint_secrets.blinded_messages();

        // The mock mint signs amount 2^n with the key [n + 1; 32]
        let key = crate::nuts::SecretKey::from_slice(&[4; 32]).unwrap();
        let signature = cdk_common::BlindSignature {
            amount: Amount::from(8),
            keyset_id,
            c: crate::dhke::sign_message(&key, &outputs[0].blinded_secret).unwrap(),
            dleq: None,
        };
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs: outputs.clone(),
            signatures: vec![signature],
        }));

        let mut mint_quote = test_mint_quote(mint_url.clone());
        mint_quote.used_by_operation = Some(saga_id.to_string());
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Issue(IssueSagaState::MintRequested),
            Amount::from(8),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Mint(MintOperationData::new_single(
                quote_id.clone(),
                Amount::from(8),
                Some(0),
                Some(1),
                Some(outputs),
            )),
        );
        db.add_saga(saga).await.unwrap();

        let action = wallet
            .resume_issue_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        assert_eq!(action, RecoveryAction::Recovered);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert_eq!(proofs.len(), 1);

        let mint_quote = db.get_mint_quote(&quote_id).await.unwrap().unwrap();
        assert!(mint_quote.used_by_operation.is_none());
    }

    /// Simulates a crash mid-way through partial refusal settlement (after
    /// persisting the recovered proof, before finishing the transaction update
    /// and deleting the saga). Recovery must finish idempotently without
    /// replaying `post_mint` or overwriting already-persisted proof state.
    #[tokio::test]
    async fn test_recover_refused_partial_issue_after_crash_mid_settlement() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;
        let fee_and_amounts = FeeAndAmounts::from((0, vec![1, 2, 4, 8]));
        let premint_secrets = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            Amount::from(8),
            &SplitTarget::Values(vec![Amount::from(4), Amount::from(4)]),
            &fee_and_amounts,
        )
        .unwrap();
        let outputs = premint_secrets.blinded_messages();
        assert_eq!(outputs.len(), 2);

        // The mock mint signs amount 2^n with key [n + 1; 32] (4 = 2^2 -> [3; 32])
        let key = crate::nuts::SecretKey::from_slice(&[3; 32]).unwrap();
        let signature = cdk_common::BlindSignature {
            amount: Amount::from(4),
            keyset_id,
            c: crate::dhke::sign_message(&key, &outputs[0].blinded_secret).unwrap(),
            dleq: None,
        };
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs: vec![outputs[0].clone()],
            signatures: vec![signature.clone()],
        }));

        // Pre-persist the recovered proof as already Spent to verify recovery
        // does not clobber existing proof state when retrying idempotently.
        let keys = wallet.keyset(keyset_id).await.unwrap().keys;
        let pre_persisted_proof = crate::dhke::construct_proofs(
            vec![signature],
            vec![premint_secrets.secrets[0].r.clone()],
            vec![premint_secrets.secrets[0].secret.clone()],
            &keys,
        )
        .unwrap()
        .remove(0);
        let pre_persisted_info = ProofInfo::new(
            pre_persisted_proof,
            mint_url.clone(),
            State::Spent,
            CurrencyUnit::Sat,
        )
        .unwrap();
        let recovered_y = pre_persisted_info.y;
        db.update_proofs(vec![pre_persisted_info], vec![])
            .await
            .unwrap();

        let mut mint_quote = test_mint_quote(mint_url.clone());
        mint_quote.used_by_operation = Some(saga_id.to_string());
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.unwrap();

        let mut data = MintOperationData::new_single(
            quote_id.clone(),
            Amount::from(8),
            Some(0),
            Some(2),
            Some(outputs),
        );
        data.refusal = Some(cdk_common::wallet::IssueRefusal::IssuedQuote);
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Issue(IssueSagaState::MintRequested),
            Amount::from(8),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Mint(data),
        );
        db.add_saga(saga).await.unwrap();

        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 1);
        assert_eq!(report.failed, 0);
        assert!(mock_client.post_mint_requests().is_empty());
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let mint_quote = db.get_mint_quote(&quote_id).await.unwrap().unwrap();
        assert!(mint_quote.used_by_operation.is_none());

        let stored = db.get_proofs_by_ys(vec![recovered_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Spent);

        let tx = db
            .get_transaction(TransactionId::from_saga_id(saga_id))
            .await
            .unwrap()
            .expect("transaction exists");
        assert_eq!(tx.status, TransactionStatus::Completed);
        assert_eq!(tx.amount, Amount::from(4));
        assert_eq!(tx.ys, vec![recovered_y]);
    }

    /// Partial crash recovery on a refused batch saga must finalize only the
    /// quotes whose outputs were restored and leave unrecovered quotes Failed.
    #[tokio::test]
    async fn test_recover_refused_partial_batch_issue_records_per_quote_transactions() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let keyset_id = wallet.active_keyset().await.unwrap().id;
        let fee_and_amounts = FeeAndAmounts::from((0, vec![1, 2, 4, 8]));
        let premint_secrets = PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            Amount::from(8),
            &SplitTarget::Values(vec![Amount::from(4), Amount::from(4)]),
            &fee_and_amounts,
        )
        .unwrap();
        let outputs = premint_secrets.blinded_messages();
        assert_eq!(outputs.len(), 2);

        let mut quote_a = test_mint_quote(mint_url.clone());
        quote_a.used_by_operation = Some(saga_id.to_string());
        let quote_a_id = quote_a.id.clone();
        db.add_mint_quote(quote_a).await.unwrap();

        let mut quote_b = test_mint_quote(mint_url.clone());
        quote_b.used_by_operation = Some(saga_id.to_string());
        let quote_b_id = quote_b.id.clone();
        db.add_mint_quote(quote_b).await.unwrap();

        // Only quote A's output (outputs[0]) is returned by `/restore`.
        let key = crate::nuts::SecretKey::from_slice(&[3; 32]).unwrap();
        let signature = cdk_common::BlindSignature {
            amount: Amount::from(4),
            keyset_id,
            c: crate::dhke::sign_message(&key, &outputs[0].blinded_secret).unwrap(),
            dleq: None,
        };
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs: vec![outputs[0].clone()],
            signatures: vec![signature],
        }));

        let mut data = MintOperationData::new_partitioned_batch(
            vec![quote_a_id.clone(), quote_b_id.clone()],
            Amount::from(8),
            Some(0),
            Some(2),
            Some(outputs),
            vec![1, 1],
            vec![Amount::from(4), Amount::from(4)],
        );
        data.refusal = Some(cdk_common::wallet::IssueRefusal::BlindedMessageAlreadySigned);
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Issue(IssueSagaState::MintRequested),
            Amount::from(8),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Mint(data),
        );
        db.add_saga(saga).await.unwrap();

        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 1);
        assert_eq!(report.failed, 0);
        assert!(mock_client.post_mint_requests().is_empty());
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let stored = db.get_proofs(None, None, None, None).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].proof.amount, Amount::from(4));

        assert!(db
            .get_mint_quote(&quote_a_id)
            .await
            .unwrap()
            .unwrap()
            .used_by_operation
            .is_none());
        assert!(db
            .get_mint_quote(&quote_b_id)
            .await
            .unwrap()
            .unwrap()
            .used_by_operation
            .is_none());

        let tx_a = db
            .get_transaction(TransactionId::from_batch_quote(saga_id, &quote_a_id))
            .await
            .unwrap()
            .expect("quote A transaction exists");
        assert_eq!(tx_a.status, TransactionStatus::Completed);
        assert_eq!(tx_a.amount, Amount::from(4));
        assert_eq!(tx_a.ys, vec![stored[0].y]);

        let tx_b = db
            .get_transaction(TransactionId::from_batch_quote(saga_id, &quote_b_id))
            .await
            .unwrap()
            .expect("quote B transaction exists");
        assert_eq!(tx_b.status, TransactionStatus::Failed);
    }

    /// If a wallet crashed before recording a refusal, replay during recovery
    /// receives `IssuedQuote` / `BlindedMessageAlreadySigned` and must settle
    /// a strict subset from `/restore` instead of failing with
    /// `InvalidMintResponse`.
    #[tokio::test]
    async fn test_recover_issue_replay_refusal_settles_partial_restore() {
        for refusal_err in [
            crate::Error::IssuedQuote,
            crate::Error::BlindedMessageAlreadySigned,
        ] {
            let db = create_test_db().await;
            let mint_url = test_mint_url();
            let saga_id = uuid::Uuid::new_v4();

            let mock_client = Arc::new(MockMintConnector::new());
            mock_client.enable_mint_signing();
            mock_client.push_post_mint_response(Err(refusal_err));
            let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
            let keyset_id = wallet.active_keyset().await.unwrap().id;
            let fee_and_amounts = FeeAndAmounts::from((0, vec![1, 2, 4, 8]));
            let premint_secrets = PreMintSecrets::from_seed(
                keyset_id,
                0,
                &wallet.seed,
                Amount::from(8),
                &SplitTarget::Values(vec![Amount::from(4), Amount::from(4)]),
                &fee_and_amounts,
            )
            .unwrap();
            let outputs = premint_secrets.blinded_messages();
            assert_eq!(outputs.len(), 2);

            let key = crate::nuts::SecretKey::from_slice(&[3; 32]).unwrap();
            let signature = cdk_common::BlindSignature {
                amount: Amount::from(4),
                keyset_id,
                c: crate::dhke::sign_message(&key, &outputs[0].blinded_secret).unwrap(),
                dleq: None,
            };
            mock_client._set_restore_response(Ok(RestoreResponse {
                outputs: vec![outputs[0].clone()],
                signatures: vec![signature],
            }));

            let mut mint_quote = test_mint_quote(mint_url.clone());
            mint_quote.used_by_operation = Some(saga_id.to_string());
            let quote_id = mint_quote.id.clone();
            db.add_mint_quote(mint_quote).await.unwrap();

            let saga = WalletSaga::new(
                saga_id,
                WalletSagaState::Issue(IssueSagaState::MintRequested),
                Amount::from(8),
                mint_url,
                CurrencyUnit::Sat,
                OperationData::Mint(MintOperationData::new_single(
                    quote_id.clone(),
                    Amount::from(8),
                    Some(0),
                    Some(2),
                    Some(outputs),
                )),
            );
            db.add_saga(saga).await.unwrap();

            let report = wallet.recover_incomplete_sagas().await.unwrap();

            assert_eq!(report.recovered, 1);
            assert_eq!(report.failed, 0);
            assert!(db.get_saga(&saga_id).await.unwrap().is_none());
            let stored = db.get_proofs(None, None, None, None).await.unwrap();
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof.amount, Amount::from(4));
            let mint_quote = db.get_mint_quote(&quote_id).await.unwrap().unwrap();
            assert!(mint_quote.used_by_operation.is_none());
            let tx = db
                .get_transaction(TransactionId::from_saga_id(saga_id))
                .await
                .unwrap()
                .expect("transaction exists");
            assert_eq!(tx.status, TransactionStatus::Completed);
            assert_eq!(tx.amount, Amount::from(4));
            assert_eq!(tx.ys, vec![stored[0].y]);
        }
    }
}
