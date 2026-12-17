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

use cdk_common::nut00::KnownMethod;
use cdk_common::nuts::MintQuoteState;
use cdk_common::wallet::{
    IssueRefusalState, IssueSagaState, MintOperationData, MintQuote, OperationData, ProofInfo,
    Transaction, TransactionDirection, TransactionId, TransactionStatus, WalletSaga,
};
use cdk_common::{Amount, PaymentMethod};
use tracing::instrument;

use crate::dhke::hash_to_curve;
use crate::nuts::{BatchMintRequest, MintRequest, PreMint, PreMintSecrets, State};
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
    Refused(IssueRefusalState),
    /// Replay did not decide the outcome; fall back to `/restore`.
    FallbackToRestore,
}

/// How settling a mint request the mint refused ended.
#[derive(Debug)]
pub(crate) enum RefusedIssue {
    /// The mint had issued every output; these are their proofs.
    Recovered(Vec<ProofInfo>),
    /// The mint issued nothing and the saga was compensated.
    NothingIssued,
    /// The outcome could not be decided; the saga is kept for recovery.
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
                self.complete_issue_from_restore(&saga.id, data).await
            }
        }
    }

    /// Resolve the premint secrets needed to unblind outputs for an issue saga.
    ///
    /// Uses stored recovery secrets for non-deterministic outputs (such as
    /// spending conditions) and re-derives deterministic outputs from the
    /// wallet seed and counter range otherwise.
    fn resolve_issue_premint_secrets(
        &self,
        data: &MintOperationData,
    ) -> Result<Option<PreMintSecrets>, Error> {
        if let Some(stored) = data.recovery_secrets.as_deref().filter(|s| !s.is_empty()) {
            let keyset_id = stored[0].blinded_message.keyset_id;
            let secrets = stored
                .iter()
                .map(|item| PreMint {
                    blinded_message: item.blinded_message.clone(),
                    secret: item.secret.clone(),
                    r: item.r.clone(),
                    amount: item.amount,
                    derivation_index: None,
                })
                .collect();
            return Ok(Some(PreMintSecrets { secrets, keyset_id }));
        }

        let (Some(messages), Some(start), Some(end)) = (
            data.blinded_messages.as_deref().filter(|m| !m.is_empty()),
            data.counter_start,
            data.counter_end,
        ) else {
            return Ok(None);
        };

        Ok(Some(PreMintSecrets::restore_batch(
            messages[0].keyset_id,
            &self.seed,
            start,
            end,
        )?))
    }

    async fn update_mint_saga_data<F>(
        &self,
        saga_id: &uuid::Uuid,
        context: &str,
        mutate: F,
    ) -> Result<(), Error>
    where
        F: FnOnce(&mut MintOperationData) -> bool,
    {
        let Some(mut saga) = self.localstore.get_saga(saga_id).await? else {
            return Ok(());
        };
        let needs_update = match &mut saga.data {
            OperationData::Mint(data) => mutate(data),
            _ => false,
        };
        if needs_update {
            saga.update_state(saga.state);
            if !self.localstore.update_saga(saga).await? {
                tracing::warn!(
                    "Concurrent update while {} on issue saga {}",
                    context,
                    saga_id
                );
            }
        }
        Ok(())
    }

    /// Persist the refusal state on the saga so later recovery rounds settle
    /// via `/restore` and never discard the saga on replay limit errors.
    ///
    /// Upgrades `None -> Refused -> OutputsAlreadySigned` and never downgrades
    /// `OutputsAlreadySigned` back to `Refused`.
    pub(super) async fn mark_saga_issue_refusal(
        &self,
        saga_id: &uuid::Uuid,
        refusal: IssueRefusalState,
    ) {
        if let Err(err) = self
            .update_mint_saga_data(saga_id, "recording refusal state", |data| {
                match (data.pending_refusal, refusal) {
                    (Some(IssueRefusalState::OutputsAlreadySigned), _) => false,
                    (Some(current), next) if current == next => false,
                    (_, next) => {
                        data.pending_refusal = Some(next);
                        true
                    }
                }
            })
            .await
        {
            tracing::warn!(
                "Failed to record refusal state on issue saga {}: {}",
                saga_id,
                escape_log_value(&err)
            );
        }
    }

    /// Read previously stored legacy NUT-20 retry signature(s) for an issue saga.
    pub(super) async fn stored_legacy_request_signatures(
        &self,
        saga_id: &uuid::Uuid,
    ) -> Option<Vec<Option<String>>> {
        match self.localstore.get_saga(saga_id).await {
            Ok(Some(saga)) => match saga.data {
                OperationData::Mint(data) => data.legacy_request_signatures,
                _ => None,
            },
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(
                    "Failed to load issue saga {} for legacy signatures: {}",
                    saga_id,
                    escape_log_value(&err)
                );
                None
            }
        }
    }

    /// Persist legacy NUT-20 retry signature(s) on the saga before sending the
    /// fallback request so crash recovery replays the exact same payload and
    /// can hit a warm NUT-19 cache.
    pub(super) async fn persist_legacy_request_signatures(
        &self,
        saga_id: &uuid::Uuid,
        signatures: Vec<Option<String>>,
    ) {
        if let Err(err) = self
            .update_mint_saga_data(saga_id, "persisting legacy signatures", |data| {
                data.legacy_request_signatures = Some(signatures);
                true
            })
            .await
        {
            tracing::warn!(
                "Failed to persist legacy signatures on issue saga {}: {}",
                saga_id,
                escape_log_value(&err)
            );
        }
    }

    async fn settle_refused_issue_recovery(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
        refusal_state: IssueRefusalState,
    ) -> Result<RecoveryAction, Error> {
        let Some(secrets) = self.resolve_issue_premint_secrets(data)? else {
            return Ok(RecoveryAction::Skipped);
        };
        match self
            .settle_refused_issue(saga_id, data, &secrets, refusal_state)
            .await?
        {
            RefusedIssue::Recovered(_) => Ok(RecoveryAction::Recovered),
            RefusedIssue::NothingIssued => Ok(RecoveryAction::Compensated),
            RefusedIssue::Pending => Ok(RecoveryAction::Skipped),
        }
    }

    /// Complete an issue by first trying replay, then falling back to restore.
    /// Replay leverages NUT-19 caching.
    async fn complete_issue_from_restore(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
    ) -> Result<RecoveryAction, Error> {
        // If an earlier attempt already persisted the proofs and marked every
        // transaction Completed, finish local cleanup (releasing any staged
        // proofs, releasing the quote reservation, and deleting the saga)
        // without contacting the mint again.
        if self
            .saga_transactions_already_completed(saga_id, data)
            .await?
        {
            self.localstore.release_proofs(saga_id).await?;
            self.release_quote_and_delete_saga(saga_id).await?;
            return Ok(RecoveryAction::Recovered);
        }

        self.ensure_pending_issue_transaction(saga_id, data).await?;

        // Once the mint has refused a sent request (`IssuedQuote`,
        // `TransactionUnbalanced`, or `BlindedMessageAlreadySigned`), settle
        // directly via `/restore` so a later mint limit change on replay cannot
        // discard an unresolved issuance or its recovery material.
        if let Some(refusal_state) = data.pending_refusal {
            return self
                .settle_refused_issue_recovery(saga_id, data, refusal_state)
                .await;
        }

        // Try replay first
        match self.try_replay_mint(saga_id, data).await {
            Err(e) if is_mint_limit_error(&e) => {
                if data.recovery_secrets.is_some() {
                    // Deleting a saga with non-deterministic recovery secrets
                    // would permanently destroy the only unblinding material if
                    // the mint lowered its output limit after signing. Check
                    // `/restore` before deciding whether to compensate.
                    return match self
                        .settle_refused_issue_recovery(saga_id, data, IssueRefusalState::Refused)
                        .await?
                    {
                        RecoveryAction::Compensated => Err(e),
                        action => Ok(action),
                    };
                }
                self.mark_transaction_failed(*saga_id).await?;
                self.compensate_issue(saga_id).await?;
                return Err(e);
            }
            Err(e) => return Err(e),
            Ok(ReplayMintResult::Recovered(proofs)) => {
                self.finalize_recovered_issue(saga_id, data, &proofs, None)
                    .await?;
                return Ok(RecoveryAction::Recovered);
            }
            Ok(ReplayMintResult::Refused(refusal_state)) => {
                self.mark_saga_issue_refusal(saga_id, refusal_state).await;
                return self
                    .settle_refused_issue_recovery(saga_id, data, refusal_state)
                    .await;
            }
            Ok(ReplayMintResult::FallbackToRestore) => {}
        }

        // Replay failed, fall back to /restore
        let recovery_result = match (
            data.blinded_messages.as_deref().filter(|m| !m.is_empty()),
            self.resolve_issue_premint_secrets(data)?,
        ) {
            (Some(blinded_messages), Some(secrets)) => {
                self.restore_outputs_with_premint_secrets(
                    saga_id,
                    "Issue",
                    blinded_messages,
                    &secrets,
                    OutputRecoveryMode::Complete,
                )
                .await?
            }
            _ => OutputRecoveryResult::Unavailable,
        };

        match recovery_result {
            OutputRecoveryResult::Restored(proofs) => {
                let Some(verified_quotes) = self
                    .verify_refused_issue_attribution(saga_id, data, &proofs)
                    .await?
                else {
                    return Ok(RecoveryAction::Skipped);
                };
                self.finalize_recovered_issue(saga_id, data, &proofs, Some(&verified_quotes))
                    .await?;
                Ok(RecoveryAction::Recovered)
            }
            OutputRecoveryResult::EmptyResponse => {
                // The mint definitively has no signatures for these outputs.
                tracing::warn!(
                    "Issue saga {} - mint returned no restorable outputs",
                    saga_id
                );
                self.fail_and_compensate_issue(saga_id).await?;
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

    /// Returns true when every persisted transaction for this issue saga is
    /// already `Completed`, meaning proofs and transactions were persisted on
    /// an earlier attempt and only quote release / saga deletion remained.
    async fn saga_transactions_already_completed(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
    ) -> Result<bool, Error> {
        let quote_ids = data.quote_ids();
        let output_counts = data.batch_output_counts.as_deref();
        let is_batch = quote_ids.len() > 1
            && output_counts.is_some_and(|counts| counts.len() == quote_ids.len());

        if is_batch {
            let mut found_any = false;
            for quote_id in &quote_ids {
                if self.localstore.get_mint_quote(quote_id).await?.is_none() {
                    continue;
                }
                let tx_id = TransactionId::from_batch_quote(*saga_id, quote_id);
                match self.localstore.get_transaction(tx_id).await? {
                    Some(tx) if tx.status == TransactionStatus::Completed => {
                        found_any = true;
                    }
                    _ => return Ok(false),
                }
            }
            Ok(found_any)
        } else {
            let tx_id = TransactionId::from_saga_id(*saga_id);
            Ok(matches!(
                self.localstore.get_transaction(tx_id).await?,
                Some(tx) if tx.status == TransactionStatus::Completed
            ))
        }
    }

    /// Stage newly minted/recovered proofs as `Reserved` owned by `operation_id`
    /// until the `Completed` transaction marker is durable so a failure before
    /// transaction completion cannot expose proofs that could be spent, deleted,
    /// and later reinserted on retry.
    pub(super) async fn stage_issued_proofs(
        &self,
        operation_id: &uuid::Uuid,
        mut proofs: Vec<ProofInfo>,
    ) -> Result<(), Error> {
        for proof in &mut proofs {
            proof.state = State::Reserved;
            proof.used_by_operation = Some(*operation_id);
        }
        self.localstore.insert_proofs_if_absent(proofs).await?;
        Ok(())
    }

    /// Persist recovered proofs, record completed transactions, release the
    /// staged proofs and quote reservation, and delete the saga.
    async fn finalize_recovered_issue(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
        proofs: &[ProofInfo],
        verified_quotes: Option<&HashMap<String, MintQuote>>,
    ) -> Result<(), Error> {
        if !self
            .saga_transactions_already_completed(saga_id, data)
            .await?
        {
            self.stage_issued_proofs(saga_id, proofs.to_vec()).await?;
            self.record_recovered_issue_transaction(saga_id, data, proofs, verified_quotes)
                .await?;
            self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Completed)
                .await?;
        }
        self.localstore.release_proofs(saga_id).await?;
        self.release_quote_and_delete_saga(saga_id).await
    }

    /// Mark pending transaction(s) failed and compensate the saga.
    async fn fail_and_compensate_issue(&self, saga_id: &uuid::Uuid) -> Result<(), Error> {
        self.update_transaction_status_by_saga_id(*saga_id, TransactionStatus::Failed)
            .await?;
        self.compensate_issue(saga_id).await
    }

    /// Settle a mint request that the mint refused after it was sent.
    ///
    /// Asks `/restore` whether the mint already signed these outputs:
    /// - If every requested output is restored, finalizes the saga and returns
    ///   the proofs.
    /// - If `/restore` returns no outputs and `refusal_state` is
    ///   [`IssueRefusalState::Refused`] (e.g. `IssuedQuote` or
    ///   `TransactionUnbalanced`), compensates the saga.
    /// - Otherwise (`OutputsAlreadySigned` with empty `/restore`, a partial
    ///   subset, or `/restore` unavailable), keeps the saga pending for later
    ///   recovery.
    pub(crate) async fn settle_refused_issue(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
        premint_secrets: &PreMintSecrets,
        refusal_state: IssueRefusalState,
    ) -> Result<RefusedIssue, Error> {
        let Some(blinded_messages) = data.blinded_messages.as_deref().filter(|m| !m.is_empty())
        else {
            return Ok(RefusedIssue::Pending);
        };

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
            OutputRecoveryResult::Restored(proofs) if proofs.len() == blinded_messages.len() => {
                let Some(verified_quotes) = self
                    .verify_refused_issue_attribution(saga_id, data, &proofs)
                    .await?
                else {
                    return Ok(RefusedIssue::Pending);
                };
                self.finalize_recovered_issue(saga_id, data, &proofs, Some(&verified_quotes))
                    .await?;
                Ok(RefusedIssue::Recovered(proofs))
            }
            OutputRecoveryResult::Restored(proofs) => {
                tracing::warn!(
                    "Issue saga {} - /restore returned {}/{} outputs after refusal, keeping saga pending",
                    saga_id,
                    proofs.len(),
                    blinded_messages.len()
                );
                Ok(RefusedIssue::Pending)
            }
            OutputRecoveryResult::EmptyResponse if refusal_state == IssueRefusalState::Refused => {
                self.fail_and_compensate_issue(saga_id).await?;
                Ok(RefusedIssue::NothingIssued)
            }
            OutputRecoveryResult::EmptyResponse => {
                tracing::warn!(
                    "Issue saga {} - mint reported outputs already signed but /restore returned none, keeping saga pending",
                    saga_id
                );
                Ok(RefusedIssue::Pending)
            }
            OutputRecoveryResult::Unavailable => Ok(RefusedIssue::Pending),
        }
    }

    /// Verify that restored outputs can be attributed to this saga's quote(s)
    /// rather than an earlier issuance whose outputs were reused (e.g. from a
    /// stale keyset counter).
    ///
    /// Returns the refreshed quote snapshots on success so finalization can
    /// persist them without issuing a second quote-status RPC per quote.
    async fn verify_refused_issue_attribution(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
        proofs: &[ProofInfo],
    ) -> Result<Option<HashMap<String, MintQuote>>, Error> {
        let proof_ys: HashSet<_> = proofs.iter().map(|proof| proof.y).collect();

        let existing_txs = self
            .localstore
            .list_transactions(
                Some(self.mint_url.clone()),
                Some(TransactionDirection::Incoming),
                Some(self.unit.clone()),
            )
            .await?;
        for tx in existing_txs {
            if tx.status != TransactionStatus::Completed {
                continue;
            }
            if tx.saga_id != Some(*saga_id) && tx.ys.iter().any(|y| proof_ys.contains(y)) {
                tracing::warn!(
                    "Issue saga {} - restored outputs already belong to an earlier completed transaction; refusing to attribute them to this saga",
                    saga_id
                );
                return Ok(None);
            }
        }

        let quote_ids = data.quote_ids();
        let quote_amounts = data
            .batch_quote_amounts
            .clone()
            .unwrap_or_else(|| vec![data.amount]);
        let mut verified_quotes = HashMap::with_capacity(quote_ids.len());
        for (index, quote_id) in quote_ids.iter().enumerate() {
            let Some(mut quote) = self.localstore.get_mint_quote(quote_id).await? else {
                // Quote already pruned locally; no quote transaction will be recorded.
                continue;
            };
            let baseline_issued = data
                .quote_amount_issued_before
                .as_ref()
                .and_then(|amounts| amounts.get(index))
                .copied()
                .unwrap_or(Amount::ZERO);
            let requested_amount = quote_amounts.get(index).copied().unwrap_or(data.amount);
            let expected_issued = baseline_issued
                .checked_add(requested_amount)
                .ok_or(Error::AmountOverflow)?;

            if let Err(err) = self.check_state(&mut quote).await {
                tracing::warn!(
                    "Issue saga {} - could not verify quote {} status before attributing restored outputs: {}",
                    saga_id,
                    quote_id,
                    escape_log_value(&err)
                );
                return Ok(None);
            }

            let confirmed = match quote.payment_method {
                PaymentMethod::Known(KnownMethod::Bolt11) => {
                    quote.state == MintQuoteState::Issued || quote.amount_issued >= expected_issued
                }
                _ => quote.amount_issued >= expected_issued,
            };
            if !confirmed {
                if let Err(err) = self.localstore.add_mint_quote(quote.clone()).await {
                    tracing::warn!(
                        "Failed to save refreshed quote state: {}",
                        escape_log_value(&err)
                    );
                }
                tracing::warn!(
                    "Issue saga {} - quote {} issuance ({}, state {}) does not cover expected {}, refusing to attribute restored outputs",
                    saga_id,
                    quote_id,
                    quote.amount_issued,
                    quote.state,
                    expected_issued
                );
                return Ok(None);
            }

            verified_quotes.insert(quote_id.clone(), quote);
        }

        Ok(Some(verified_quotes))
    }

    /// Recreate a pending issue transaction if a crash happened after the saga
    /// write-ahead update but before the transaction was stored.
    async fn ensure_pending_issue_transaction(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
    ) -> Result<(), Error> {
        let Some(premint_secrets) = self.resolve_issue_premint_secrets(data)? else {
            return Ok(());
        };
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

    /// Record transaction(s) for recovered issue proofs.
    ///
    /// Skipped if quote not found (recovery still succeeds).
    async fn record_recovered_issue_transaction(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
        proofs: &[ProofInfo],
        verified_quotes: Option<&HashMap<String, MintQuote>>,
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

            let quote = match verified_quotes.and_then(|quotes| quotes.get(quote_id)) {
                Some(quote) => quote.clone(),
                None => {
                    let Some(mut quote) = self.localstore.get_mint_quote(quote_id).await? else {
                        continue;
                    };
                    if let Err(e) = self.check_state(&mut quote).await {
                        tracing::warn!(
                            "Failed to check quote state for transaction recording: {}",
                            escape_log_value(&e)
                        );
                    }
                    quote
                }
            };
            if let Err(e) = self.localstore.add_mint_quote(quote.clone()).await {
                tracing::warn!(
                    "Failed to save updated quote state: {}",
                    escape_log_value(&e)
                );
            }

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

    /// Attempt to replay the original mint request.
    ///
    /// This leverages NUT-19 caching: if the mint has a cached response for this
    /// exact request, it will return the signatures immediately.
    ///
    /// For batch operations, uses post_batch_mint instead of post_mint.
    async fn try_replay_mint(
        &self,
        saga_id: &uuid::Uuid,
        data: &MintOperationData,
    ) -> Result<ReplayMintResult, Error> {
        let Some(blinded_messages) = data.blinded_messages.as_deref().filter(|m| !m.is_empty())
        else {
            tracing::debug!(
                "Issue saga {} - no blinded messages stored, cannot replay",
                saga_id
            );
            return Ok(ReplayMintResult::FallbackToRestore);
        };

        let Some(secrets) = self.resolve_issue_premint_secrets(data)? else {
            tracing::debug!(
                "Issue saga {} - no recovery secrets or counter range stored, cannot replay",
                saga_id
            );
            return Ok(ReplayMintResult::FallbackToRestore);
        };

        let (payment_method, mint_request) = if data.is_batch() {
            let quote_ids = data.quote_ids();
            let mut quote_infos = Vec::with_capacity(quote_ids.len());
            let mut payment_method: Option<PaymentMethod> = None;

            for quote_id in &quote_ids {
                let Some(quote) = self.localstore.get_mint_quote(quote_id).await? else {
                    tracing::debug!(
                        "Issue saga {} - mint quote {} not found, cannot replay",
                        saga_id,
                        quote_id
                    );
                    return Ok(ReplayMintResult::FallbackToRestore);
                };
                payment_method = Some(quote.payment_method.clone());
                quote_infos.push(quote);
            }

            let payment_method = payment_method.ok_or(Error::UnknownQuote)?;
            let quote_amounts = data.batch_quote_amounts.clone().unwrap_or_else(|| {
                quote_infos
                    .iter()
                    .map(|quote| quote.amount_mintable())
                    .collect()
            });

            let mut batch_request = BatchMintRequest {
                quotes: quote_ids.clone(),
                quote_amounts: Some(quote_amounts),
                outputs: blinded_messages.to_vec(),
                signatures: None,
            };

            if let Some(stored_legacy_signatures) = data
                .legacy_request_signatures
                .as_ref()
                .filter(|sigs| sigs.len() == quote_infos.len())
            {
                if stored_legacy_signatures.iter().any(Option::is_some) {
                    batch_request.signatures = Some(stored_legacy_signatures.clone());
                }
            } else if let Some(stored_signatures) = data
                .request_signatures
                .as_ref()
                .filter(|sigs| sigs.len() == quote_infos.len())
            {
                if stored_signatures.iter().any(Option::is_some) {
                    batch_request.signatures = Some(stored_signatures.clone());
                }
            } else {
                let mut signatures: Vec<Option<String>> = Vec::with_capacity(quote_infos.len());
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
                if signatures.iter().any(Option::is_some) {
                    batch_request.signatures = Some(signatures);
                }
            }

            tracing::info!(
                "Issue saga {} - attempting replay of post_batch_mint request",
                saga_id
            );

            (
                payment_method,
                PreparedMintRequest::Batch {
                    quote_ids,
                    quote_infos,
                    output_counts: data
                        .batch_output_counts
                        .clone()
                        .unwrap_or_else(|| vec![blinded_messages.len()]),
                    request: batch_request,
                },
            )
        } else {
            let Some(quote) = self
                .localstore
                .get_mint_quote(data.primary_quote_id())
                .await?
            else {
                tracing::debug!(
                    "Issue saga {} - mint quote not found, cannot replay",
                    saga_id
                );
                return Ok(ReplayMintResult::FallbackToRestore);
            };

            let mut request: MintRequest<String> = MintRequest {
                quote: data.primary_quote_id().to_string(),
                outputs: blinded_messages.to_vec(),
                signature: None,
            };

            if let Some(stored_fallback_signatures) = data.legacy_request_signatures.as_ref() {
                request.signature = stored_fallback_signatures.first().cloned().flatten();
            } else if let Some(stored_signature) = data
                .request_signatures
                .as_ref()
                .and_then(|sigs| sigs.first())
                .and_then(|sig| sig.clone())
            {
                request.signature = Some(stored_signature);
            } else if let Some(secret_key) = self.mint_quote_signing_key(&quote).await? {
                if let Err(e) = request.sign(&secret_key) {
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

            (
                quote.payment_method.clone(),
                PreparedMintRequest::Single {
                    quote_id: data.primary_quote_id().to_string(),
                    quote_info: quote,
                    request,
                },
            )
        };

        let mint_response = match super::post_mint_request_with_legacy_fallback(
            self,
            saga_id,
            &payment_method,
            &mint_request,
        )
        .await
        {
            Ok(response) => response,
            Err(e) if is_mint_limit_error(&e) => {
                tracing::warn!(
                    "Issue saga {} - replay failed with mint limit: {}",
                    saga_id,
                    escape_log_value(&e)
                );
                return Err(e);
            }
            Err(e) => {
                if let Some(refusal_state) = super::issue_refusal_state(&e) {
                    tracing::info!(
                        "Issue saga {} - replay refused ({}), settling via restore",
                        saga_id,
                        escape_log_value(&e)
                    );
                    return Ok(ReplayMintResult::Refused(refusal_state));
                }
                tracing::info!(
                    "Issue saga {} - replay failed ({}), falling back to restore",
                    saga_id,
                    escape_log_value(&e)
                );
                return Ok(ReplayMintResult::FallbackToRestore);
            }
        };

        tracing::info!(
            "Issue saga {} - replay succeeded, got {} signatures",
            saga_id,
            mint_response.signatures.len()
        );

        match self
            .construct_replayed_proofs(
                saga_id,
                "Issue",
                mint_response.signatures,
                blinded_messages,
                &secrets,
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
    /// recovered or not, so the quote can be minted again. Propagates release
    /// failures before deleting the saga so a later retry can finish cleanup.
    async fn release_quote_and_delete_saga(&self, saga_id: &uuid::Uuid) -> Result<(), Error> {
        ReleaseMintQuote {
            localstore: self.localstore.clone(),
            operation_id: *saga_id,
        }
        .execute()
        .await?;

        self.localstore.delete_saga(saga_id).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cdk_common::amount::{FeeAndAmounts, SplitTarget};
    use cdk_common::nuts::{CurrencyUnit, MintQuoteState, RestoreResponse, State};
    use cdk_common::wallet::{
        IssueSagaState, MintOperationData, OperationData, ProofInfo, TransactionId,
        TransactionStatus, WalletSaga, WalletSagaState,
    };
    use cdk_common::Amount;

    use crate::nuts::PreMintSecrets;
    use crate::wallet::issue::saga::tests::{
        assert_quote_unreserved, bolt11_quote_status_response, mock_sign_output, restore_empty,
        restore_signed, setup_signing_wallet, TestDb,
    };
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
            .record_recovered_issue_transaction(&saga_id, &data, &proof_infos, None)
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
            .record_recovered_issue_transaction(&saga_id, &data, &proof_infos, None)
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

        let mut mint_quote = test_mint_quote(mint_url.clone());
        mint_quote.used_by_operation = Some(saga_id.to_string());
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.unwrap();
        mock_client.set_mint_quote_status_response(
            &quote_id,
            bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
        );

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
        mock_client.set_mint_quote_status_response(
            &quote_id,
            bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
        );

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

    async fn setup_refused_issue_wallet(
        split: Vec<Amount>,
    ) -> (
        TestDb,
        Arc<MockMintConnector>,
        crate::Wallet,
        PreMintSecrets,
    ) {
        let (db, mock_client, wallet) = setup_signing_wallet().await;
        let premint_secrets = derive_test_premints(&wallet, split).await;
        (db, mock_client, wallet, premint_secrets)
    }

    async fn derive_test_premints(wallet: &crate::Wallet, split: Vec<Amount>) -> PreMintSecrets {
        let keyset_id = wallet.active_keyset().await.unwrap().id;
        let total = split
            .iter()
            .copied()
            .fold(Amount::ZERO, |acc, amt| acc + amt);
        let fee_and_amounts = FeeAndAmounts::from((0, vec![1, 2, 4, 8]));
        PreMintSecrets::from_seed(
            keyset_id,
            0,
            &wallet.seed,
            total,
            &SplitTarget::Values(split),
            &fee_and_amounts,
        )
        .unwrap()
    }

    async fn add_reserved_quote(db: &TestDb, saga_id: uuid::Uuid) -> String {
        let mut mint_quote = test_mint_quote(test_mint_url());
        mint_quote.used_by_operation = Some(saga_id.to_string());
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.unwrap();
        quote_id
    }

    async fn add_mint_requested_saga(
        db: &TestDb,
        saga_id: uuid::Uuid,
        amount: Amount,
        data: MintOperationData,
    ) -> WalletSaga {
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Issue(IssueSagaState::MintRequested),
            amount,
            test_mint_url(),
            CurrencyUnit::Sat,
            OperationData::Mint(data),
        );
        db.add_saga(saga.clone()).await.unwrap();
        saga
    }

    struct SqliteRefusedSagaFixture {
        path: std::path::PathBuf,
        db: TestDb,
        mock_client: Arc<MockMintConnector>,
        wallet: crate::Wallet,
        saga_id: uuid::Uuid,
        quote_id: String,
        outputs: Vec<crate::nuts::BlindedMessage>,
    }

    async fn setup_sqlite_refused_issue_saga(prefix: &str) -> SqliteRefusedSagaFixture {
        let path = std::env::temp_dir().join(format!("{prefix}-{}.sqlite", uuid::Uuid::new_v4()));
        let db: TestDb = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(&path).await.unwrap());
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let premint_secrets = derive_test_premints(&wallet, vec![Amount::from(8)]).await;
        let saga_id = uuid::Uuid::new_v4();
        let outputs = premint_secrets.blinded_messages();
        let quote_id = add_reserved_quote(&db, saga_id).await;

        mock_client.set_mint_quote_status_response(
            &quote_id,
            bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
        );
        mock_client.push_post_mint_response(Err(crate::Error::IssuedQuote));
        mock_client._set_restore_response(restore_signed(outputs.clone()));

        add_mint_requested_saga(
            &db,
            saga_id,
            Amount::from(8),
            MintOperationData::new_single(
                quote_id.clone(),
                Amount::from(8),
                Some(0),
                Some(1),
                Some(outputs.clone()),
            ),
        )
        .await;

        SqliteRefusedSagaFixture {
            path,
            db,
            mock_client,
            wallet,
            saga_id,
            quote_id,
            outputs,
        }
    }

    /// Crash recovery when replay is refused settles via `/restore`:
    /// - full `/restore` recovers proofs without clobbering already-persisted proof state;
    /// - empty `/restore` compensates on `IssuedQuote`/`TransactionUnbalanced` and stays pending
    ///   on `BlindedMessageAlreadySigned`.
    #[tokio::test]
    async fn test_recover_issue_replay_refusal_settles_via_restore() {
        // Case 1: full restore recovers and preserves existing Spent proof state
        for refusal_err in [
            crate::Error::IssuedQuote,
            crate::Error::TransactionUnbalanced(4, 8, 0),
            crate::Error::BlindedMessageAlreadySigned,
        ] {
            let (db, mock_client, wallet, premint_secrets) =
                setup_refused_issue_wallet(vec![Amount::from(4), Amount::from(4)]).await;
            let saga_id = uuid::Uuid::new_v4();
            let outputs = premint_secrets.blinded_messages();
            let quote_id = add_reserved_quote(&db, saga_id).await;

            // Pre-persist the first proof as Spent to verify idempotent recovery preserves it.
            let keys = wallet.keyset(outputs[0].keyset_id).await.unwrap().keys;
            let pre_persisted_proof = crate::dhke::construct_proofs(
                vec![mock_sign_output(&outputs[0])],
                vec![premint_secrets.secrets[0].r.clone()],
                vec![premint_secrets.secrets[0].secret.clone()],
                &keys,
            )
            .unwrap()
            .remove(0);
            let pre_persisted_info = ProofInfo::new(
                pre_persisted_proof,
                test_mint_url(),
                State::Spent,
                CurrencyUnit::Sat,
            )
            .unwrap();
            let spent_y = pre_persisted_info.y;
            db.update_proofs(vec![pre_persisted_info], vec![])
                .await
                .unwrap();

            mock_client.set_mint_quote_status_response(
                &quote_id,
                bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
            );
            mock_client.push_post_mint_response(Err(refusal_err));
            mock_client._set_restore_response(restore_signed(outputs.clone()));

            add_mint_requested_saga(
                &db,
                saga_id,
                Amount::from(8),
                MintOperationData::new_single(
                    quote_id.clone(),
                    Amount::from(8),
                    Some(0),
                    Some(2),
                    Some(outputs),
                ),
            )
            .await;

            let report = wallet.recover_incomplete_sagas().await.unwrap();

            assert_eq!(report.recovered, 1);
            assert_eq!(report.failed, 0);
            assert!(db.get_saga(&saga_id).await.unwrap().is_none());
            assert_quote_unreserved(&db, &quote_id).await;
            let stored = db.get_proofs_by_ys(vec![spent_y]).await.unwrap();
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].state, State::Spent);
            assert_eq!(
                db.get_proofs(None, None, None, None).await.unwrap().len(),
                2
            );
        }

        // Case 2: empty restore compensates on IssuedQuote/TransactionUnbalanced,
        // skips on BlindedMessageAlreadySigned.
        for (refusal_err, expect_compensated) in [
            (crate::Error::IssuedQuote, true),
            (crate::Error::TransactionUnbalanced(4, 8, 0), true),
            (crate::Error::BlindedMessageAlreadySigned, false),
        ] {
            let (db, mock_client, wallet, premint_secrets) =
                setup_refused_issue_wallet(vec![Amount::from(8)]).await;
            let saga_id = uuid::Uuid::new_v4();
            let outputs = premint_secrets.blinded_messages();
            let quote_id = add_reserved_quote(&db, saga_id).await;

            mock_client.set_mint_quote_status_response(
                &quote_id,
                bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
            );
            mock_client.push_post_mint_response(Err(refusal_err));
            mock_client._set_restore_response(restore_empty());

            add_mint_requested_saga(
                &db,
                saga_id,
                Amount::from(8),
                MintOperationData::new_single(
                    quote_id.clone(),
                    Amount::from(8),
                    Some(0),
                    Some(1),
                    Some(outputs),
                ),
            )
            .await;

            let report = wallet.recover_incomplete_sagas().await.unwrap();

            if expect_compensated {
                assert_eq!(report.compensated, 1);
                assert!(db.get_saga(&saga_id).await.unwrap().is_none());
                assert_quote_unreserved(&db, &quote_id).await;
            } else {
                assert_eq!(report.skipped, 1);
                assert!(db.get_saga(&saga_id).await.unwrap().is_some());
            }
        }
    }

    /// A full `/restore` response returned out of order for a refused batch
    /// saga must still attribute each quote's transaction to that quote's own
    /// proofs.
    #[tokio::test]
    async fn test_recover_refused_full_batch_issue_attributes_out_of_order_restore_by_quote() {
        let (db, mock_client, wallet, premint_secrets) =
            setup_refused_issue_wallet(vec![Amount::from(4), Amount::from(8)]).await;
        let saga_id = uuid::Uuid::new_v4();
        let outputs = premint_secrets.blinded_messages();
        let y_a = crate::dhke::hash_to_curve(premint_secrets.secrets[0].secret.as_bytes()).unwrap();
        let y_b = crate::dhke::hash_to_curve(premint_secrets.secrets[1].secret.as_bytes()).unwrap();
        let quote_a_id = add_reserved_quote(&db, saga_id).await;
        let quote_b_id = add_reserved_quote(&db, saga_id).await;

        mock_client.set_mint_quote_status_response(
            &quote_a_id,
            bolt11_quote_status_response(&quote_a_id, Amount::from(4), MintQuoteState::Issued),
        );
        mock_client.set_mint_quote_status_response(
            &quote_b_id,
            bolt11_quote_status_response(&quote_b_id, Amount::from(8), MintQuoteState::Issued),
        );
        mock_client.push_post_batch_mint_response(Err(crate::Error::IssuedQuote));
        // Return outputs/signatures in reversed order from the mint.
        mock_client
            ._set_restore_response(restore_signed(vec![outputs[1].clone(), outputs[0].clone()]));

        add_mint_requested_saga(
            &db,
            saga_id,
            Amount::from(12),
            MintOperationData::new_partitioned_batch(
                vec![quote_a_id.clone(), quote_b_id.clone()],
                Amount::from(12),
                Some(0),
                Some(2),
                Some(outputs),
                vec![1, 1],
                vec![Amount::from(4), Amount::from(8)],
            ),
        )
        .await;

        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 1);
        assert_eq!(report.failed, 0);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        for (quote_id, expected_amount, expected_y) in [
            (&quote_a_id, Amount::from(4), y_a),
            (&quote_b_id, Amount::from(8), y_b),
        ] {
            let tx = db
                .get_transaction(TransactionId::from_batch_quote(saga_id, quote_id))
                .await
                .unwrap()
                .expect("quote transaction exists");
            assert_eq!(tx.status, TransactionStatus::Completed);
            assert_eq!(tx.amount, expected_amount);
            assert_eq!(tx.ys, vec![expected_y]);
        }
    }

    /// Concurrent recovery and proof reservation must never overwrite a proof's
    /// `Reserved` state or `used_by_operation` back to `Unspent`.
    #[tokio::test]
    async fn test_concurrent_recovery_does_not_clobber_reserved_proof() {
        use tokio::sync::Barrier;

        let (db, _mock_client, wallet, premint_secrets) =
            setup_refused_issue_wallet(vec![Amount::from(4), Amount::from(4)]).await;
        let outputs = premint_secrets.blinded_messages();
        let signatures: Vec<_> = outputs.iter().map(mock_sign_output).collect();
        let keys = wallet.keyset(outputs[0].keyset_id).await.unwrap().keys;
        let constructed = crate::dhke::construct_proofs(
            signatures,
            premint_secrets.rs(),
            premint_secrets.secrets(),
            &keys,
        )
        .unwrap();
        let proof_infos: Vec<ProofInfo> = constructed
            .into_iter()
            .map(|proof| {
                ProofInfo::new(proof, test_mint_url(), State::Unspent, CurrencyUnit::Sat).unwrap()
            })
            .collect();
        let reserved_y = proof_infos[0].y;
        let spender_op = uuid::Uuid::new_v4();

        // First recovery inserts the proof; a wallet operation reserves it; a
        // concurrent recovery concurrently calls `insert_proofs_if_absent`.
        db.insert_proofs_if_absent(vec![proof_infos[0].clone()])
            .await
            .unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let db_for_reserve = db.clone();
        let barrier_reserve = barrier.clone();
        let reserve_task = tokio::spawn(async move {
            db_for_reserve
                .reserve_proofs(vec![reserved_y], &spender_op)
                .await
                .unwrap();
            barrier_reserve.wait().await;
        });

        let proofs_for_recover = proof_infos.clone();
        let barrier_recover = barrier.clone();
        let recover_task = tokio::spawn(async move {
            barrier_recover.wait().await;
            wallet
                .localstore
                .insert_proofs_if_absent(proofs_for_recover)
                .await
                .unwrap();
        });

        let (r1, r2) = tokio::join!(reserve_task, recover_task);
        r1.unwrap();
        r2.unwrap();

        let stored = db.get_proofs_by_ys(vec![reserved_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(stored[0].used_by_operation, Some(spender_op));
        assert_eq!(
            db.get_proofs(None, None, None, None).await.unwrap().len(),
            2
        );
    }

    /// If releasing the quote reservation fails during settlement, the saga is
    /// preserved so retrying settlement releases the quote and cleans up
    /// without duplicating proofs or transactions.
    #[tokio::test]
    async fn test_settlement_preserves_saga_when_quote_release_fails_and_retry_is_idempotent() {
        let SqliteRefusedSagaFixture {
            path,
            db,
            wallet,
            saga_id,
            quote_id,
            ..
        } = setup_sqlite_refused_issue_saga("cdk-issue-release-fail").await;

        // Inject a failure when releasing the mint quote reservation.
        let conn = sqlite_thin::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_quote_release BEFORE UPDATE OF used_by_operation ON mint_quote
             WHEN NEW.used_by_operation IS NULL
             BEGIN
                 SELECT RAISE(ABORT, 'injected quote release failure');
             END;",
        )
        .unwrap();

        let first = wallet
            .resume_issue_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await;
        assert!(
            matches!(first, Err(crate::Error::Database(_))),
            "expected database error on quote release failure, got: {first:?}"
        );
        // Saga and reservation must still be present for retry.
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
        assert_eq!(
            db.get_mint_quote(&quote_id)
                .await
                .unwrap()
                .unwrap()
                .used_by_operation,
            Some(saga_id.to_string())
        );

        // Simulate spending the proof and `check_proofs_spent` removing its row
        // before retrying settlement cleanup.
        let inserted = db.get_proofs(None, None, None, None).await.unwrap();
        assert_eq!(inserted.len(), 1);
        let spent_y = inserted[0].y;
        db.update_proofs(vec![], vec![spent_y]).await.unwrap();
        assert!(db
            .get_proofs(None, None, None, None)
            .await
            .unwrap()
            .is_empty());

        // Clear the injected failure and retry cleanup with the mint completely
        // unavailable (fresh mock with no mint/restore responses configured).
        conn.execute_batch("DROP TRIGGER fail_quote_release;")
            .unwrap();
        let offline_mock_client = Arc::new(MockMintConnector::new());
        let offline_wallet =
            create_test_wallet_with_mock(db.clone(), offline_mock_client.clone()).await;

        let retry = offline_wallet
            .resume_issue_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();
        assert_eq!(retry, RecoveryAction::Recovered);
        assert!(offline_mock_client.post_mint_requests().is_empty());
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        assert_quote_unreserved(&db, &quote_id).await;
        // The spent proof whose row was removed must NOT be reinserted as Unspent.
        assert!(db
            .get_proofs(None, None, None, None)
            .await
            .unwrap()
            .is_empty());
        let txs = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(txs.len(), 1);
        assert_eq!(txs[0].status, TransactionStatus::Completed);

        drop(offline_wallet);
        drop(wallet);
        drop(db);
        drop(conn);
        std::fs::remove_file(path).unwrap();
    }

    /// If recording the Completed transaction fails during recovery, staged
    /// proofs stay `Reserved` (not spendable) so they cannot be spent, deleted,
    /// and later recredited; retrying once the DB recovers completes the
    /// transaction and releases the proofs to `Unspent`.
    #[tokio::test]
    async fn test_completed_transaction_failure_keeps_staged_proofs_unspendable_until_retry() {
        let SqliteRefusedSagaFixture {
            path,
            db,
            mock_client,
            wallet,
            saga_id,
            outputs,
            ..
        } = setup_sqlite_refused_issue_saga("cdk-issue-tx-fail").await;

        // Fail writes that try to mark a transaction Completed.
        let completed_status = TransactionStatus::Completed.to_string();
        let conn = sqlite_thin::Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "CREATE TRIGGER fail_completed_tx_insert BEFORE INSERT ON transactions
             WHEN NEW.status = '{completed_status}'
             BEGIN
                 SELECT RAISE(ABORT, 'injected completed tx insert failure');
             END;
             CREATE TRIGGER fail_completed_tx_update BEFORE UPDATE OF status ON transactions
             WHEN NEW.status = '{completed_status}'
             BEGIN
                 SELECT RAISE(ABORT, 'injected completed tx update failure');
             END;"
        ))
        .unwrap();

        let first = wallet
            .resume_issue_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await;
        assert!(
            matches!(first, Err(crate::Error::Database(_))),
            "expected database error on completed tx write, got: {first:?}"
        );

        // Staged proof is present in Reserved state owned by `saga_id`, so it
        // is NOT spendable and contributes zero to the unspent balance.
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);
        let stored = db.get_proofs(None, None, None, None).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(stored[0].used_by_operation, Some(saga_id));

        // Clear the injected failure and retry recovery.
        conn.execute_batch(
            "DROP TRIGGER fail_completed_tx_insert;
             DROP TRIGGER fail_completed_tx_update;",
        )
        .unwrap();
        mock_client._set_restore_response(restore_signed(outputs));

        let retry = wallet
            .resume_issue_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();
        assert_eq!(retry, RecoveryAction::Recovered);
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(8));
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        let stored_after = db.get_proofs(None, None, None, None).await.unwrap();
        assert_eq!(stored_after.len(), 1);
        assert_eq!(stored_after[0].state, State::Unspent);
        assert!(stored_after[0].used_by_operation.is_none());

        drop(wallet);
        drop(db);
        drop(conn);
        std::fs::remove_file(path).unwrap();
    }

    /// A wire-level `11015` (`MaxOutputsExceeded`) response whose detail text
    /// omits a numeric limit decodes with `max == 0`. `/restore` must still
    /// halve its chunk size and recover all outputs.
    #[tokio::test]
    async fn test_wire_decoded_11015_without_limit_chunks_restore_and_recovers() {
        use cdk_common::error::{ErrorCode, ErrorResponse};

        let make_wire_11015 = || {
            crate::Error::from(ErrorResponse::new(
                ErrorCode::MaxOutputsExceeded,
                "too many outputs".to_string(),
            ))
        };
        assert!(matches!(
            make_wire_11015(),
            crate::Error::MaxOutputsExceeded { actual: 0, max: 0 }
        ));

        let (db, mock_client, wallet, premint_secrets) =
            setup_refused_issue_wallet(vec![Amount::from(4), Amount::from(2), Amount::from(2)])
                .await;
        let saga_id = uuid::Uuid::new_v4();
        let outputs = premint_secrets.blinded_messages();
        let quote_id = add_reserved_quote(&db, saga_id).await;

        mock_client.set_mint_quote_status_response(
            &quote_id,
            bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
        );
        // Replay fails with wire-level 11015 (`max == 0`).
        mock_client.push_post_mint_response(Err(make_wire_11015()));
        // Restore attempt 1 (3 outputs) fails with wire-level 11015 (`max == 0`);
        // wallet halves chunk size to 1 (`3 / 2 == 1`) and recovers each output.
        mock_client.push_restore_response(Err(make_wire_11015()));
        for output in &outputs {
            mock_client.push_restore_response(restore_signed(vec![output.clone()]));
        }

        let mut data =
            MintOperationData::new_single(quote_id, Amount::from(8), None, None, Some(outputs));
        data.recovery_secrets = Some(super::super::recovery_secrets_from_premints(
            &premint_secrets,
        ));
        let saga = add_mint_requested_saga(&db, saga_id, Amount::from(8), data).await;

        let action = wallet.resume_issue_saga(&saga).await.unwrap();
        assert_eq!(action, RecoveryAction::Recovered);
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(8));
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    /// When an older client deserializes a Supabase row whose spending-condition
    /// `recovery_secrets` and `blinded_messages` were packed into
    /// `encrypted_recovery_payload`, it sees `blinded_messages: None` and no
    /// counter bounds. Recovery must skip the saga without calling the mint or
    /// deleting the row.
    #[tokio::test]
    async fn test_older_client_view_without_blinded_messages_skips_instead_of_deleting_saga() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let saga_id = uuid::Uuid::new_v4();
        let quote_id = add_reserved_quote(&db, saga_id).await;
        let saga = add_mint_requested_saga(
            &db,
            saga_id,
            Amount::from(8),
            MintOperationData::new_single(quote_id, Amount::from(8), None, None, None),
        )
        .await;

        let action = wallet.resume_issue_saga(&saga).await.unwrap();
        assert_eq!(action, RecoveryAction::Skipped);
        assert!(mock_client.post_mint_requests().is_empty());
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
    }
}
