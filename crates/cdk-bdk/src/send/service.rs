use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use bdk_wallet::bitcoin::{Address, OutPoint, Transaction, Txid};
use bdk_wallet::chain::ChainPosition;
use bdk_wallet::coin_selection::LargestFirstCoinSelection;
use bdk_wallet::{KeychainKind, Wallet};
use cdk_common::payment::{Event, MakePaymentResponse, PaymentIdentifier};
use cdk_common::{Amount, CurrencyUnit, MeltQuoteState, QuoteId};
use tokio::time::interval;
use uuid::Uuid;

use crate::chain::{BroadcastErrorKind, BroadcastFailure, BroadcastOutcome};
use crate::error::Error;
use crate::fee::fee_rate_from_sat_per_vb;
use crate::send::batch_transaction::record::{
    BatchOutputAssignment, SendBatchRecord, SendBatchState,
};
use crate::send::batch_transaction::{allocate_batch_fee, state as batch_state, SendBatch};
use crate::send::payment_intent::{self, state as intent_state, SendIntent, SendIntentAny};
use crate::send::{within_ancestor_limit, Selection, TrustedUtxoIndex};
use crate::types::PaymentTier;
use crate::CdkBdk;

fn build_batch_psbt(
    reserved_inputs: &HashSet<OutPoint>,
    wallet: &mut bdk_wallet::Wallet,
    recipients: &[(Address, u64)],
    fee_rate: bdk_wallet::bitcoin::FeeRate,
    intents: &[SendIntent<intent_state::Pending>],
) -> Result<(bdk_wallet::bitcoin::Psbt, u64, Vec<u64>), Error> {
    let mut index = TrustedUtxoIndex::from_wallet(wallet);
    let mut excluded = Vec::new();
    let mut pending = HashMap::new();
    for utxo in wallet.list_unspent() {
        if reserved_inputs.contains(&utxo.outpoint) {
            excluded.push(utxo.outpoint);
        } else if utxo.chain_position.is_confirmed() {
            if !index.is_trusted_spendable(wallet, &utxo) {
                excluded.push(utxo.outpoint);
            }
        } else if let Some(ancestors) = index.pending_ancestors(wallet, &utxo) {
            pending.insert(utxo.outpoint, ancestors.clone());
        } else {
            excluded.push(utxo.outpoint);
        }
    }

    let max_fees: Vec<u64> = intents.iter().map(|i| i.max_fee_amount).collect();
    let intent_ids: Vec<Uuid> = intents.iter().map(|i| i.intent_id).collect();
    // BDK reserves the first unused internal index (or the next unrevealed
    // one) only when a successful build creates change. Reuse it on retry.
    let internal = KeychainKind::Internal;
    let change_index = wallet
        .spk_index()
        .unused_keychain_spks(internal)
        .next()
        .map(|(index, _)| index)
        .or_else(|| {
            wallet
                .spk_index()
                .next_index(internal)
                .map(|(index, _)| index)
        });

    let mut rejection = None;
    for selection in Selection::ATTEMPTS {
        if selection == Selection::ConfirmedOnly && pending.is_empty() {
            break;
        }
        let mut builder = wallet.build_tx();
        builder.unspendable(excluded.clone()).fee_rate(fee_rate);
        for (address, amount) in recipients {
            builder.add_recipient(
                address.clone(),
                bdk_wallet::bitcoin::Amount::from_sat(*amount),
            );
        }
        if selection == Selection::ConfirmedOnly {
            builder.exclude_unconfirmed();
        }
        let result = match selection {
            Selection::Default => builder.finish(),
            _ => builder.coin_selection(LargestFirstCoinSelection).finish(),
        };
        let psbt = match result {
            Ok(psbt) => psbt,
            Err(err) => return Err(rejection.unwrap_or_else(|| Error::Wallet(err.to_string()))),
        };
        let inputs = psbt
            .unsigned_tx
            .input
            .iter()
            .map(|input| input.previous_output);
        if within_ancestor_limit(&pending, inputs) {
            let allocation = psbt
                .fee()
                .map_err(|err| Error::Wallet(err.to_string()))
                .and_then(|fee| {
                    let sats = fee.to_sat();
                    allocate_batch_fee(sats, &max_fees, &intent_ids).map(|shares| (sats, shares))
                });
            match allocation {
                Ok((fee, allocations)) => return Ok((psbt, fee, allocations)),
                Err(err) => rejection = Some(err),
            }
        } else {
            rejection.get_or_insert_with(|| {
                Error::Wallet("selected unconfirmed change exceeds ancestor limit".to_string())
            });
        }
        if let Some(index) = change_index {
            wallet.unmark_used(internal, index);
        }
    }
    Err(rejection.unwrap_or(Error::NoSpendableUtxos))
}

impl CdkBdk {
    async fn fail_send_intents(&self, intents: &[SendIntent<intent_state::Pending>], reason: &str) {
        for intent in intents {
            match intent.clone().fail(&self.storage, reason.to_string()).await {
                Ok(_) => {
                    if let Ok(quote_id) = QuoteId::from_str(&intent.quote_id) {
                        self.emit_payment_failed(quote_id, reason.to_string());
                    }
                }
                Err(err) => {
                    tracing::error!(
                        "Failed to mark send intent {} failed after terminal batch failure: {}",
                        intent.intent_id,
                        err
                    );
                }
            }
        }
    }

    pub(crate) async fn finalize_send_intent_and_emit(
        &self,
        intent: SendIntent<intent_state::AwaitingConfirmation>,
    ) -> Result<(), Error> {
        let intent_id = intent.intent_id;
        let quote_id = intent.quote_id.clone();
        let amount = intent.amount;
        let fee = intent.state.fee_contribution_sat;
        let outpoint = intent.state.outpoint.clone();

        intent.finalize(&self.storage).await.map_err(|e| {
            tracing::error!("Failed to finalize send intent {}: {}", intent_id, e);
            e
        })?;

        if let Ok(quote_id) = QuoteId::from_str(&quote_id) {
            let details = MakePaymentResponse {
                payment_lookup_id: PaymentIdentifier::QuoteId(quote_id.clone()),
                payment_proof: Some(outpoint),
                status: MeltQuoteState::Paid,
                total_spent: Amount::new(amount + fee, CurrencyUnit::Sat),
            };

            if let Err(err) = self
                .payment_sender
                .send(Event::PaymentSuccessful { quote_id, details })
            {
                tracing::error!(
                    "Could not send payment successful event for intent {}: {}",
                    intent_id,
                    err
                );
            }
        }

        Ok(())
    }

    /// Finalize an orphan `AwaitingConfirmation` intent if its persisted
    /// txid has reached the required confirmation depth; otherwise warn and
    /// leave it for the confirmation sync loop.
    pub(crate) async fn try_finalize_orphan_awaiting_intent(
        &self,
        intent: SendIntent<intent_state::AwaitingConfirmation>,
        batch_id: Uuid,
        orphan_reason: &'static str,
    ) {
        let intent_id = intent.intent_id;
        let txid = intent.state.txid.clone();

        let has_confs = {
            let wallet_with_db = self.wallet_with_db.lock().await;
            self.txid_has_required_confirmations(
                &wallet_with_db.wallet,
                &txid,
                "send_intent_recovery",
                &intent_id.to_string(),
            )
        };

        if has_confs {
            tracing::warn!(
                batch_id = %batch_id,
                intent_id = %intent_id,
                txid = %txid,
                orphan_reason,
                "Orphan AwaitingConfirmation intent has reached required \
                 confirmations during recovery; finalizing"
            );
            if let Err(err) = self.finalize_send_intent_and_emit(intent).await {
                tracing::error!(
                    batch_id = %batch_id,
                    intent_id = %intent_id,
                    error = %err,
                    "Failed to finalize orphan AwaitingConfirmation intent during recovery"
                );
            }
        } else {
            tracing::warn!(
                batch_id = %batch_id,
                intent_id = %intent_id,
                txid = %txid,
                orphan_reason,
                "Orphan AwaitingConfirmation intent not yet confirmed; \
                 the confirmation sync loop will finalize it once the tx \
                 reaches the required depth"
            );
        }
    }

    pub(crate) fn fee_reserve_for_estimate(&self, estimated_sat: u64) -> u64 {
        let percent_padded =
            (estimated_sat as f64 * (1.0 + self.fee_reserve.percent_fee_reserve as f64)) as u64;
        let min_reserve = self.fee_reserve.min_fee_reserve.into();
        std::cmp::max(percent_padded, min_reserve)
    }

    /// Derive the `intent_id -> vout` mapping for a freshly built batch
    /// transaction.
    ///
    /// Walks the transaction outputs once, with the full intent list, claiming
    /// each output to at most one intent. The resulting assignments are
    /// persisted in the batch's Signed state and reused verbatim through
    /// Broadcast and recovery, which prevents vout aliasing when two intents
    /// in the same batch target identical address+amount pairs.
    ///
    /// `fee_allocations` must be positionally aligned with `intents` (i.e.
    /// `fee_allocations[i]` is the fee for `intents[i]`). This is the natural
    /// output of [`allocate_batch_fee`].
    pub(crate) fn derive_pending_vout_assignments(
        &self,
        tx: &Transaction,
        intents: &[SendIntent<intent_state::Pending>],
        fee_allocations: &[u64],
    ) -> Result<Vec<BatchOutputAssignment>, Error> {
        let intent_outputs: Vec<_> = intents
            .iter()
            .map(|intent| IntentOutput {
                intent_id: intent.intent_id,
                address: intent.address.as_str(),
                amount: intent.amount,
            })
            .collect();
        derive_vout_assignments_inner(self.network, tx, &intent_outputs, fee_allocations)
    }

    pub(crate) async fn broadcast_transaction_with_guard(
        &self,
        tx: Transaction,
        guard: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<BroadcastOutcome, BroadcastFailure> {
        self.chain_source
            .broadcast_with_options(
                tx,
                None,
                None,
                #[cfg(feature = "electrum")]
                Some(std::sync::Arc::clone(&self.electrum_broadcast_client)),
                Some(crate::chain::BroadcastGuards {
                    _batch: guard,
                    _permit: None,
                }),
            )
            .await
    }

    pub(crate) async fn defer_rejected_broadcast(
        &self,
        batch_id: Uuid,
        failure: &BroadcastFailure,
    ) {
        // Rejections include temporary policy failures such as a high mempool minimum.
        if failure.kind == BroadcastErrorKind::Rejected {
            let retry_at = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
            self.rebroadcast_after
                .lock()
                .await
                .insert(batch_id, retry_at);
        }
    }

    async fn broadcast_transaction_with_budget(
        &self,
        tx: Transaction,
        deadline: std::time::Instant,
        cancel_token: tokio_util::sync::CancellationToken,
        guards: crate::chain::BroadcastGuards,
    ) -> Result<BroadcastOutcome, BroadcastFailure> {
        self.chain_source
            .broadcast_with_options(
                tx,
                Some(deadline),
                Some(cancel_token),
                #[cfg(feature = "electrum")]
                Some(std::sync::Arc::clone(&self.electrum_broadcast_client)),
                Some(guards),
            )
            .await
    }

    pub(crate) fn log_broadcast_failure(
        &self,
        context: &str,
        batch_id: Uuid,
        txid: &str,
        failure: &BroadcastFailure,
    ) {
        match failure.kind {
            BroadcastErrorKind::Rejected => {
                tracing::error!(
                    %batch_id,
                    %txid,
                    error = %failure.message,
                    "{context}: backend rejected signed transaction; keeping batch for operator review/retry"
                );
            }
            BroadcastErrorKind::Transient => {
                tracing::warn!(
                    %batch_id,
                    %txid,
                    error = %failure.message,
                    "{context}: transient broadcast failure; will retry"
                );
            }
            BroadcastErrorKind::Unknown => {
                tracing::warn!(
                    %batch_id,
                    %txid,
                    error = %failure.message,
                    "{context}: ambiguous broadcast failure; will retry conservatively"
                );
            }
        }
    }

    pub(crate) async fn run_batch_processor(
        &self,
        cancel_token: tokio_util::sync::CancellationToken,
    ) -> Result<(), Error> {
        let poll_interval = self.batch_config.poll_interval;
        let mut tick = interval(poll_interval);

        tracing::info!("Starting send saga batch processor");

        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => {
                    tracing::info!("Batch processor cancelled");
                    break;
                }
                _ = tick.tick() => {
                    if let Err(e) = self.process_ready_intents().await {
                        tracing::error!("Batch processor cycle failed: {}", e);
                    }
                }
                _ = self.batch_notify.notified() => {
                    if let Err(e) = self.process_ready_intents().await {
                        tracing::error!("Batch processor (notify) cycle failed: {}", e);
                    }
                }
            }
        }

        Ok(())
    }

    pub(crate) async fn process_ready_intents(&self) -> Result<(), Error> {
        let pending = self.storage.get_pending_send_intents().await?;
        if pending.is_empty() {
            return Ok(());
        }

        let now = crate::util::unix_now();

        let mut immediate = Vec::new();
        let mut standard = Vec::new();
        let mut economy = Vec::new();
        let mut has_ready_standard = false;
        let mut has_ready_economy = false;

        for intent in &pending {
            let created_at = match &intent.state {
                crate::send::payment_intent::record::SendIntentState::Pending { created_at } => {
                    *created_at
                }
                _ => continue,
            };
            let age_secs = now.saturating_sub(created_at);

            // Check for expiry before tier sorting
            if let Some(max_age) = self.batch_config.max_intent_age {
                if age_secs > max_age.as_secs() {
                    tracing::warn!(
                        "Expiring stale intent {} (age: {}s, max: {}s)",
                        intent.intent_id,
                        age_secs,
                        max_age.as_secs()
                    );
                    let reason = format!(
                        "Intent expired after {}s (max: {}s)",
                        age_secs,
                        max_age.as_secs()
                    );
                    let intent_id = intent.intent_id;
                    let quote_id_str = intent.quote_id.clone();
                    match self
                        .storage
                        .fail_send_intent(&intent_id, None, reason.clone(), now)
                        .await
                    {
                        Ok(true) => {
                            if let Ok(quote_id) = QuoteId::from_str(&quote_id_str) {
                                self.emit_payment_failed(quote_id, reason);
                            }
                        }
                        Ok(false) => {}
                        Err(e) => {
                            tracing::error!(
                                "Failed to mark expired intent {} failed: {}",
                                intent_id,
                                e
                            );
                        }
                    }
                    continue;
                }
            }

            match intent.tier {
                PaymentTier::Immediate => immediate.push(intent),
                PaymentTier::Standard => {
                    if age_secs >= self.batch_config.standard_deadline.as_secs() {
                        has_ready_standard = true;
                    }
                    standard.push(intent);
                }
                PaymentTier::Economy => {
                    if age_secs >= self.batch_config.economy_deadline.as_secs() {
                        has_ready_economy = true;
                    }
                    economy.push(intent);
                }
            }
        }

        let batch_intents = select_batch_intents(
            immediate,
            standard,
            has_ready_standard,
            economy,
            has_ready_economy,
            self.batch_config.max_batch_size,
        );

        if batch_intents.is_empty() {
            return Ok(());
        }

        tracing::info!("Processing batch of {} intents", batch_intents.len());

        // Reconstruct typed SendIntent<Pending> from persisted state
        let mut pending_intents: Vec<SendIntent<intent_state::Pending>> = Vec::new();
        for pi in &batch_intents {
            match payment_intent::from_record(pi) {
                SendIntentAny::Pending(intent) => pending_intents.push(intent),
                _ => continue,
            }
        }

        self.build_sign_broadcast_batch(pending_intents).await
    }

    pub(crate) async fn build_sign_broadcast_batch(
        &self,
        intents: Vec<SendIntent<intent_state::Pending>>,
    ) -> Result<(), Error> {
        let batch_id = Uuid::new_v4();

        let mut highest_tier = PaymentTier::Economy;
        let mut recipients = Vec::with_capacity(intents.len());
        for intent in &intents {
            if intent.tier == PaymentTier::Immediate {
                highest_tier = PaymentTier::Immediate;
            } else if intent.tier == PaymentTier::Standard && highest_tier != PaymentTier::Immediate
            {
                highest_tier = PaymentTier::Standard;
            }

            let address = match Address::from_str(&intent.address)
                .map_err(|e| Error::Wallet(e.to_string()))
                .and_then(|address| {
                    address
                        .require_network(self.network)
                        .map_err(|e| Error::Wallet(e.to_string()))
                }) {
                Ok(address) => address,
                Err(e) => {
                    let reason = e.to_string();
                    self.fail_send_intents(&intents, &reason).await;
                    return Err(e);
                }
            };
            recipients.push((address, intent.amount));
        }

        let sat_per_vb = self
            .estimate_fee_rate_sat_per_vb(highest_tier)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(
                    tier = ?highest_tier,
                    error = %e,
                    "Batch fee-rate estimation failed, using configured fallback"
                );
                self.batch_config.fee_estimation.fallback_sat_per_vb
            });

        let fee_rate = match fee_rate_from_sat_per_vb(sat_per_vb) {
            Ok(fee_rate) => fee_rate,
            Err(e) => {
                let reason = e.to_string();
                self.fail_send_intents(&intents, &reason).await;
                return Err(e);
            }
        };

        // Exclude inputs belonging to any outstanding Signed or Broadcast
        // batch so Esplora/Electrum evictions cannot re-expose them for coin
        // selection before those batches are resolved.
        let reserved_inputs = self.reserved_batch_inputs().await?;

        // 1. Build the PSBT
        let mut wallet_with_db = self.wallet_with_db.lock().await;
        let (mut psbt, actual_fee, fee_allocations) = match build_batch_psbt(
            &reserved_inputs,
            &mut wallet_with_db.wallet,
            &recipients,
            fee_rate,
            &intents,
        ) {
            Ok(batch) => batch,
            Err(err) => {
                drop(wallet_with_db);
                self.fail_send_intents(&intents, &err.to_string()).await;
                return Err(err);
            }
        };

        // Persist wallet state after build
        if let Err(e) = wallet_with_db.persist() {
            let err = Error::Database(e);
            let reason = err.to_string();
            drop(wallet_with_db);
            self.fail_send_intents(&intents, &reason).await;
            return Err(err);
        }

        // 2. Sign
        let signed = match self.sign_psbt(&wallet_with_db.wallet, &mut psbt) {
            Ok(signed) => signed,
            Err(e) => {
                let err = Error::Wallet(e.to_string());
                let reason = err.to_string();
                drop(wallet_with_db);
                self.fail_send_intents(&intents, &reason).await;
                return Err(err);
            }
        };
        if !signed {
            let reason = Error::CouldNotSign.to_string();
            drop(wallet_with_db);
            self.fail_send_intents(&intents, &reason).await;
            return Err(Error::CouldNotSign);
        }

        if let Err(e) = wallet_with_db.persist() {
            tracing::warn!(
                "Could not persist BDK wallet after signing batch {}; continuing with persisted send batch recovery path: {}",
                batch_id,
                e
            );
        }

        // Extract final transaction
        let tx = psbt
            .extract_tx()
            .map_err(|e| Error::Wallet(e.to_string()))?;
        let tx_bytes = bdk_wallet::bitcoin::consensus::serialize(&tx);
        let txid = tx.compute_txid();

        // Apply the freshly built tx to BDK's tx graph so the next batch
        // cycle's coin selection treats its inputs as spent. Without this,
        // concurrent melts each call `finish()` against the same UTXO view
        // and pick the same input, causing double-spends rejected by bitcoind.
        let apply_time = crate::util::unix_now();
        wallet_with_db
            .wallet
            .apply_unconfirmed_txs([(tx.clone(), apply_time)]);
        if let Err(e) = wallet_with_db.persist() {
            tracing::warn!(
                batch_id = %batch_id,
                "Could not persist BDK wallet after applying unconfirmed tx: {}",
                e
            );
        }

        // Drop wallet lock before broadcasting
        drop(wallet_with_db);

        // 3. Record per-intent vout + fee mapping once, at the only place we have
        // ground truth: the freshly built transaction plus the fee allocation
        // in memory. Persist this Signed batch before moving any intent out
        // of Pending; this makes every post-sign crash/failure recoverable
        // from the signed transaction bytes instead of reverting into a new
        // batch.
        let assignments = self.derive_pending_vout_assignments(&tx, &intents, &fee_allocations)?;
        let intent_count = assignments.len();

        if let Err(e) = self
            .storage
            .store_send_batch(&SendBatchRecord {
                batch_id,
                state: SendBatchState::Signed {
                    tx_bytes: tx_bytes.clone(),
                    assignments: assignments.clone(),
                    fee_sat: actual_fee,
                },
            })
            .await
        {
            // Persisting Signed failed after the wallet's tx graph was
            // advanced. Revert the apply so the UTXOs aren't stranded in
            // an orphaned unconfirmed tx. Downstream failures all leave a
            // durable Signed/Broadcast record that recovery can replay.
            let evict_time = apply_time.saturating_add(1);
            let mut wallet_with_db = self.wallet_with_db.lock().await;
            wallet_with_db
                .wallet
                .apply_evicted_txs([(txid, evict_time)]);
            if let Err(persist_err) = wallet_with_db.persist() {
                tracing::warn!(
                    batch_id = %batch_id,
                    "Could not persist BDK wallet after evicting unconfirmed tx on store_send_batch failure: {}",
                    persist_err
                );
            }
            drop(wallet_with_db);
            return Err(e);
        }

        // 4. Transition intents to Batched after the signed transaction is durable.
        let mut batched_intents = Vec::new();
        for intent in intents {
            let batched = intent.assign_to_batch(&self.storage, batch_id).await?;
            batched_intents.push(batched);
        }
        let signed_batch =
            SendBatch::<batch_state::Signed>::reconstruct(batch_id, batched_intents.clone());

        // 5. Persist Broadcast state BEFORE actually broadcasting (crash safety).
        //    Hold the per-batch lifecycle lock across Broadcast persistence,
        //    intent transitions, and the live network broadcast (moving the
        //    owned guard into blocking workers) so conflict retirement cannot
        //    retire the batch while this submission is still in flight, even if
        //    shutdown drops the async caller future.
        let batch_lock = self.batch_lifecycle_lock(batch_id).await;
        let batch_guard = batch_lock.lock_owned().await;

        let broadcast_result = match signed_batch
            .mark_broadcast(
                &self.storage,
                txid.to_string(),
                tx_bytes,
                assignments.clone(),
                actual_fee,
            )
            .await
        {
            Ok(result) => result,
            Err(e) => {
                tracing::error!(
                    "Failed to persist Broadcast state for batch {}: {}",
                    batch_id,
                    e
                );
                drop(batch_guard);
                self.release_batch_lifecycle_lock_entry(batch_id).await;
                // The Signed batch is already durable. Recovery will promote
                // it to Broadcast and retry the network send.
                return Err(e);
            }
        };

        // 6. Transition intents to AwaitingConfirmation before network send.
        //    Pair each intent with its assignment via intent_id rather than
        //    positional index, so any future reordering of either list is safe.
        let assignment_by_intent: std::collections::HashMap<Uuid, &BatchOutputAssignment> =
            assignments.iter().map(|a| (a.intent_id, a)).collect();
        let txid_string = txid.to_string();

        for intent in broadcast_result.intents {
            let assignment = match assignment_by_intent.get(&intent.intent_id) {
                Some(assignment) => assignment,
                None => {
                    drop(batch_guard);
                    self.release_batch_lifecycle_lock_entry(batch_id).await;
                    return Err(Error::BatchAssignmentMissing {
                        batch_id,
                        intent_id: intent.intent_id,
                    });
                }
            };
            let outpoint = OutPoint::new(txid, assignment.vout).to_string();
            if let Err(err) = intent
                .mark_broadcast(
                    &self.storage,
                    txid_string.clone(),
                    outpoint,
                    assignment.fee_contribution_sat,
                )
                .await
            {
                drop(batch_guard);
                self.release_batch_lifecycle_lock_entry(batch_id).await;
                return Err(err);
            }
        }

        // 7. Broadcast (transfers `batch_guard` into the transport / blocking worker)
        let send_result = self
            .broadcast_transaction_with_guard(tx.clone(), batch_guard)
            .await;
        self.release_batch_lifecycle_lock_entry(batch_id).await;

        match send_result {
            Ok(BroadcastOutcome::Accepted) => {}
            Ok(BroadcastOutcome::AlreadyKnown) => {
                tracing::info!(
                    "Batch {} txid {} was already known to backend",
                    batch_id,
                    txid
                );
            }
            Err(failure) => {
                self.defer_rejected_broadcast(batch_id, &failure).await;
                self.log_broadcast_failure(
                    "Initial broadcast failed",
                    batch_id,
                    &txid_string,
                    &failure,
                );
                // Post-Broadcast-persist failure: the batch record and intents are
                // already marked for reconciliation. Recovery will attempt rebroadcast.
                return Err(Error::Wallet(format!(
                    "Broadcast failed after signed batch persistence: {}",
                    failure.message
                )));
            }
        }

        tracing::info!(
            "Batch {} broadcast as txid {} with {} intents",
            batch_id,
            txid,
            intent_count
        );

        Ok(())
    }

    pub(crate) async fn check_send_saga_confirmations(&self) -> Result<(), Error> {
        let all_persisted = self.storage.get_all_send_intents().await?;

        // Reconstruct typed intents and filter for AwaitingConfirmation
        let awaiting: Vec<_> = all_persisted
            .iter()
            .filter_map(|pi| match payment_intent::from_record(pi) {
                SendIntentAny::AwaitingConfirmation(intent) => Some(intent),
                _ => None,
            })
            .collect();

        let wallet_with_db = self.wallet_with_db.lock().await;

        let mut to_finalize = Vec::new();

        for intent in awaiting {
            if self.txid_has_required_confirmations(
                &wallet_with_db.wallet,
                &intent.state.txid,
                "send_intent",
                &intent.intent_id.to_string(),
            ) {
                to_finalize.push(intent);
            }
        }

        drop(wallet_with_db);

        for intent in to_finalize {
            self.finalize_send_intent_and_emit(intent).await?;
        }

        self.cleanup_completed_batches().await
    }

    pub(crate) fn find_confirmed_conflict_with_min_confs(
        &self,
        wallet: &Wallet,
        tx: &Transaction,
        min_confs: u32,
    ) -> Option<Txid> {
        if tx.input.is_empty() {
            return None;
        }

        let txid = tx.compute_txid();
        if wallet
            .get_tx(txid)
            .is_some_and(|wallet_tx| wallet_tx.chain_position.is_confirmed())
        {
            return None;
        }

        // Collect all outpoints spent by `tx` AND by any unconfirmed ancestor
        // transactions in the wallet graph (including evicted/noncanonical
        // ancestors whose full transaction remains in `tx_graph`), stopping at
        // confirmed ancestors. This detects both direct conflicts and
        // transitive conflicts where a parent batch's change was invalidated.
        let mut ancestor_outpoints: HashSet<OutPoint> = HashSet::new();
        let mut visited: HashSet<Txid> = HashSet::from([txid]);
        let mut queue: std::collections::VecDeque<Txid> = std::collections::VecDeque::new();

        for input in &tx.input {
            ancestor_outpoints.insert(input.previous_output);
            let parent_txid = input.previous_output.txid;
            if visited.insert(parent_txid) {
                queue.push_back(parent_txid);
            }
        }

        while let Some(parent_txid) = queue.pop_front() {
            if wallet
                .get_tx(parent_txid)
                .is_some_and(|wallet_tx| wallet_tx.chain_position.is_confirmed())
            {
                continue;
            }
            let Some(parent_tx) = wallet.tx_graph().get_tx(parent_txid) else {
                continue;
            };
            for input in &parent_tx.input {
                ancestor_outpoints.insert(input.previous_output);
                let grandparent = input.previous_output.txid;
                if visited.insert(grandparent) {
                    queue.push_back(grandparent);
                }
            }
        }

        let tip = wallet.latest_checkpoint().block_id();
        let tip_height = tip.height;
        let required_confs = min_confs.max(1);

        // Iterate `tx_graph().list_canonical_txs(...)` rather than
        // `wallet.transactions()` so confirmed replacement transactions without
        // wallet-owned inputs or outputs (stored by BDK's Bitcoin Core block
        // apply because they conflicted with an indexed wallet transaction) are
        // still detected.
        for candidate in wallet.tx_graph().list_canonical_txs(
            wallet.local_chain(),
            tip,
            bdk_wallet::chain::CanonicalizationParams::default(),
        ) {
            if visited.contains(&candidate.tx_node.txid) {
                continue;
            }

            let ChainPosition::Confirmed { anchor, .. } = candidate.chain_position else {
                continue;
            };

            if tip_height < anchor.block_id.height
                || tip_height - anchor.block_id.height + 1 < required_confs
            {
                continue;
            }

            if candidate
                .tx_node
                .tx
                .input
                .iter()
                .any(|input| ancestor_outpoints.contains(&input.previous_output))
            {
                return Some(candidate.tx_node.txid);
            }
        }

        None
    }

    /// Detect a confirmed conflicting spend meeting the terminal failure
    /// confirmation threshold (`num_confs.max(1)`).
    pub(crate) fn find_confirmed_conflict(
        &self,
        wallet: &Wallet,
        tx: &Transaction,
    ) -> Option<Txid> {
        self.find_confirmed_conflict_with_min_confs(wallet, tx, self.num_confs.max(1))
    }

    /// Detect any confirmed conflicting spend (1+ confirmations), used during
    /// startup recovery to defer broadcast even when the conflict is below
    /// `num_confs`.
    pub(crate) fn find_any_confirmed_conflict(
        &self,
        wallet: &Wallet,
        tx: &Transaction,
    ) -> Option<Txid> {
        self.find_confirmed_conflict_with_min_confs(wallet, tx, 1)
    }

    pub(crate) async fn fail_conflicted_batch(
        &self,
        batch_id: Uuid,
        txid: Txid,
        conflicting_txid: Txid,
        assignments: &[BatchOutputAssignment],
    ) -> Result<(), Error> {
        let batch_lock = self.batch_lifecycle_lock(batch_id).await;
        let _batch_guard = batch_lock.lock().await;

        if !matches!(
            self.storage.get_send_batch(&batch_id).await?,
            Some(SendBatchRecord {
                state: SendBatchState::Broadcast { .. },
                ..
            })
        ) {
            return Ok(());
        }

        let reason = format!(
            "Batch transaction {txid} conflicted with confirmed transaction {conflicting_txid}"
        );

        tracing::warn!(
            %batch_id,
            %txid,
            %conflicting_txid,
            "Broadcast batch conflicted with a confirmed transaction; failing intents and evicting tx"
        );

        {
            let mut wallet_with_db = self.wallet_with_db.lock().await;
            let last_seen = wallet_with_db
                .wallet
                .tx_graph()
                .get_tx_node(txid)
                .and_then(|node| node.last_seen)
                .unwrap_or(0);
            let evict_time = crate::util::unix_now().max(last_seen.saturating_add(1));
            let mut tx_update = bdk_wallet::chain::TxUpdate::default();
            tx_update.evicted_ats.insert((txid, evict_time));
            wallet_with_db
                .wallet
                .apply_update(bdk_wallet::Update {
                    tx_update,
                    ..Default::default()
                })
                .map_err(|err| Error::Wallet(err.to_string()))?;
            wallet_with_db.persist()?;
        }

        // Atomically transition all member intents to `Failed`, clean up send
        // outpoint indexes, write attempt tombstones, and delete the batch
        // record in one KV transaction BEFORE emitting any `PaymentFailed`
        // events. An interrupted retirement rolls back cleanly so a batch is
        // never both exposed as failed and left eligible for rebroadcast.
        let intent_ids: Vec<Uuid> = assignments.iter().map(|a| a.intent_id).collect();
        let failed_quote_ids = self
            .storage
            .retire_conflicted_batch(
                batch_id,
                &intent_ids,
                reason.clone(),
                crate::util::unix_now(),
            )
            .await?;

        // Enqueue all `PaymentFailed` events synchronously immediately after
        // the atomic KV commit (before any further `.await`) so task
        // cancellation cannot open a post-commit gap before notification.
        for quote_id_str in failed_quote_ids {
            if let Ok(quote_id) = QuoteId::from_str(&quote_id_str) {
                self.emit_payment_failed(quote_id, reason.clone());
            }
        }

        self.rebroadcast_after.lock().await.remove(&batch_id);

        drop(_batch_guard);
        drop(batch_lock);
        self.release_batch_lifecycle_lock_entry(batch_id).await;

        Ok(())
    }

    /// Detect `Broadcast` batches whose inputs have been spent by a confirmed
    /// conflicting transaction, fail their pending intents, emit
    /// `PaymentFailed`, and evict the dead transaction from the wallet graph.
    #[tracing::instrument(skip_all)]
    pub(crate) async fn reconcile_conflicted_batches(&self) -> Result<(), Error> {
        let batches = self.storage.get_all_send_batches().await?;

        let conflicted: Vec<(Uuid, Txid, Txid, Vec<BatchOutputAssignment>)> =
            {
                let wallet_with_db = self.wallet_with_db.lock().await;
                batches
                .into_iter()
                .filter_map(|rec| {
                    let SendBatchState::Broadcast {
                        txid,
                        tx_bytes,
                        assignments,
                        ..
                    } = rec.state
                    else {
                        return None;
                    };

                    let tx = match bdk_wallet::bitcoin::consensus::deserialize::<Transaction>(
                        &tx_bytes,
                    ) {
                        Ok(tx) => tx,
                        Err(err) => {
                            tracing::warn!(
                                batch_id = %rec.batch_id,
                                txid = %txid,
                                "Skipping conflict check: failed to deserialize persisted tx: {err}"
                            );
                            return None;
                        }
                    };

                    let conflicting_txid =
                        self.find_confirmed_conflict(&wallet_with_db.wallet, &tx)?;
                    Some((rec.batch_id, tx.compute_txid(), conflicting_txid, assignments))
                })
                .collect()
            };

        let mut first_err = None;
        for (batch_id, txid, conflicting_txid, assignments) in conflicted {
            if let Err(err) = self
                .fail_conflicted_batch(batch_id, txid, conflicting_txid, &assignments)
                .await
            {
                tracing::error!(
                    %batch_id,
                    %txid,
                    %conflicting_txid,
                    "Failed to retire conflicted batch: {err}"
                );
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    pub(crate) async fn cleanup_completed_batches(&self) -> Result<(), Error> {
        let batches = self.storage.get_all_send_batches().await?;
        let all_active_intents = self.storage.get_all_send_intents().await?;

        for batch in batches {
            let assignments = match &batch.state {
                crate::send::batch_transaction::record::SendBatchState::Broadcast {
                    assignments,
                    ..
                } => assignments,
                _ => continue, // Only clean up broadcast batches
            };

            let has_active = assignments.iter().any(|a| {
                all_active_intents
                    .iter()
                    .any(|i| i.intent_id == a.intent_id)
            });

            if !has_active {
                tracing::info!("Cleaning up completed batch {}", batch.batch_id);
                self.storage.delete_send_batch(&batch.batch_id).await?;
                self.rebroadcast_after.lock().await.remove(&batch.batch_id);
                self.release_batch_lifecycle_lock_entry(batch.batch_id)
                    .await;
            }
        }
        Ok(())
    }

    async fn repair_broadcast_batch_intents(
        &self,
        batch_id: Uuid,
        tx: &Transaction,
        assignments: &[BatchOutputAssignment],
    ) -> bool {
        let computed_txid = tx.compute_txid();
        let computed_txid_str = computed_txid.to_string();

        for assignment in assignments {
            let record = match self.storage.get_send_intent(&assignment.intent_id).await {
                Ok(Some(record)) => record,
                Ok(None) => continue,
                Err(err) => {
                    tracing::warn!(
                        %batch_id,
                        intent_id = %assignment.intent_id,
                        error = %err,
                        "Skipping rebroadcast: failed to load batch member intent"
                    );
                    return false;
                }
            };

            if let SendIntentAny::Batched(intent) = payment_intent::from_record(&record) {
                if intent.state.batch_id != batch_id {
                    tracing::warn!(
                        %batch_id,
                        intent_id = %intent.intent_id,
                        intent_batch_id = %intent.state.batch_id,
                        "Skipping rebroadcast: batched intent references a different batch"
                    );
                    return false;
                }

                let outpoint = OutPoint::new(computed_txid, assignment.vout).to_string();
                if let Err(err) = intent
                    .mark_broadcast(
                        &self.storage,
                        computed_txid_str.clone(),
                        outpoint,
                        assignment.fee_contribution_sat,
                    )
                    .await
                {
                    tracing::warn!(
                        %batch_id,
                        intent_id = %assignment.intent_id,
                        error = %err,
                        "Skipping rebroadcast: failed to repair Batched intent to AwaitingConfirmation"
                    );
                    return false;
                }
            }
        }

        true
    }

    /// Re-broadcast any `Broadcast`-state batch whose transaction is not yet
    /// confirmed in the BDK wallet.
    ///
    /// `Broadcast` state is persisted and applied to the local BDK wallet graph
    /// before the network send (see `build_sign_broadcast_batch` and
    /// `recover_send_saga`), so a transient broadcast failure can leave a batch
    /// durably in `Broadcast` while already present locally as an unconfirmed
    /// transaction. Retrying unconfirmed `Broadcast` batches on reconciliation
    /// ticks closes this gap across all chain backends (Bitcoin Core returns
    /// success for transactions already in its mempool, while Esplora and
    /// Electrum may return backend-dependent already-known errors mapped to
    /// [`BroadcastOutcome::AlreadyKnown`]).
    ///
    /// Work per tick is bounded by count and wall-clock budget, rotates across
    /// locally tracked candidates to avoid starvation, and respects
    /// `cancel_token` during network I/O so stalled endpoints cannot delay sync
    /// or shutdown. Per-batch failures are logged and swallowed; the next
    /// reconciliation tick retries naturally.
    #[tracing::instrument(skip_all)]
    pub(crate) async fn rebroadcast_stuck_batches(
        &self,
        cancel_token: &tokio_util::sync::CancellationToken,
    ) -> Result<(), Error> {
        const MAX_REBROADCASTS_PER_TICK: usize = 4;
        const MAX_REBROADCAST_DURATION_PER_TICK: std::time::Duration =
            std::time::Duration::from_secs(15);

        self.rebroadcast_stuck_batches_with_budget(
            cancel_token,
            MAX_REBROADCASTS_PER_TICK,
            MAX_REBROADCAST_DURATION_PER_TICK,
        )
        .await
    }

    /// Repair any persisted `Broadcast` batches whose transaction is already
    /// confirmed in BDK's wallet but still have `Batched` member intents (for
    /// example after a transient intent-repair error during startup recovery).
    ///
    /// Runs before confirmation finalization so confirmed batches transition
    /// their intents to `AwaitingConfirmation` and finalize without being
    /// submitted to the network again.
    pub(crate) async fn repair_confirmed_broadcast_batches(
        &self,
        cancel_token: &tokio_util::sync::CancellationToken,
    ) -> Result<(), Error> {
        const MAX_CONFIRMED_REPAIR_DURATION: std::time::Duration =
            std::time::Duration::from_secs(5);
        if cancel_token.is_cancelled() {
            return Ok(());
        }

        let deadline = tokio::time::Instant::now() + MAX_CONFIRMED_REPAIR_DURATION;
        let batches = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Ok(()),
            res = tokio::time::timeout_at(deadline, self.storage.get_all_send_batches()) => {
                match res {
                    Ok(batches) => batches?,
                    Err(_) => return Ok(()),
                }
            }
        };

        let confirmed = {
            let wallet_with_db = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => return Ok(()),
                guard = tokio::time::timeout_at(deadline, self.wallet_with_db.lock()) => {
                    match guard {
                        Ok(guard) => guard,
                        Err(_) => return Ok(()),
                    }
                }
            };
            let tx_confirmed: std::collections::HashMap<bdk_wallet::bitcoin::Txid, bool> =
                wallet_with_db
                    .wallet
                    .transactions()
                    .map(|tx| (tx.tx_node.txid, tx.chain_position.is_confirmed()))
                    .collect();

            let mut confirmed = Vec::new();
            for rec in batches {
                let crate::send::batch_transaction::record::SendBatchState::Broadcast {
                    txid,
                    tx_bytes,
                    assignments,
                    ..
                } = rec.state
                else {
                    continue;
                };
                let Ok(parsed_txid) = bdk_wallet::bitcoin::Txid::from_str(&txid) else {
                    continue;
                };
                if !tx_confirmed.get(&parsed_txid).copied().unwrap_or(false) {
                    continue;
                }
                let Ok(tx) = bdk_wallet::bitcoin::consensus::deserialize::<Transaction>(&tx_bytes)
                else {
                    continue;
                };
                confirmed.push((rec.batch_id, tx, assignments));
            }
            confirmed
        };

        self.repair_confirmed_batches_until(confirmed, cancel_token, deadline)
            .await;

        Ok(())
    }

    async fn repair_confirmed_batches_until(
        &self,
        confirmed: Vec<(Uuid, Transaction, Vec<BatchOutputAssignment>)>,
        cancel_token: &tokio_util::sync::CancellationToken,
        deadline: tokio::time::Instant,
    ) {
        for (batch_id, tx, assignments) in confirmed {
            if cancel_token.is_cancelled() || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                biased;
                _ = cancel_token.cancelled() => break,
                res = tokio::time::timeout_at(
                    deadline,
                    self.repair_broadcast_batch_intents(batch_id, &tx, &assignments),
                ) => {
                    if res.is_err() {
                        tracing::debug!(%batch_id, "Stopping confirmed-batch repair due to tick budget");
                        break;
                    }
                }
            }
        }
    }

    pub(crate) async fn rebroadcast_stuck_batches_with_budget(
        &self,
        cancel_token: &tokio_util::sync::CancellationToken,
        max_per_tick: usize,
        max_duration: std::time::Duration,
    ) -> Result<(), Error> {
        use std::sync::atomic::Ordering;

        if cancel_token.is_cancelled() || max_per_tick == 0 || max_duration.is_zero() {
            return Ok(());
        }

        // Start the shared absolute deadline at the very beginning of the pass
        // so storage reads, wallet-lock waits, intent repair, and broadcast I/O
        // are all bounded by `max_duration`.
        let deadline = tokio::time::Instant::now() + max_duration;
        let std_deadline = std::time::Instant::now() + max_duration;

        let batches = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Ok(()),
            res = tokio::time::timeout_at(deadline, self.storage.get_all_send_batches()) => {
                match res {
                    Ok(batches) => batches?,
                    Err(_) => {
                        tracing::debug!("Stopping rebroadcast pass: batch scan exceeded tick budget");
                        return Ok(());
                    }
                }
            }
        };

        // Partition Broadcast batches into confirmed (repair intents only,
        // never submit) and unconfirmed candidates while holding the wallet
        // lock, bounded by the shared deadline.
        let (confirmed_to_repair, mut candidates) = {
            let wallet_with_db = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => return Ok(()),
                guard = tokio::time::timeout_at(deadline, self.wallet_with_db.lock()) => {
                    match guard {
                        Ok(guard) => guard,
                        Err(_) => {
                            tracing::debug!("Stopping rebroadcast pass: wallet lock wait exceeded tick budget");
                            return Ok(());
                        }
                    }
                }
            };
            let tx_positions: std::collections::HashMap<bdk_wallet::bitcoin::Txid, bool> =
                wallet_with_db
                    .wallet
                    .transactions()
                    .map(|tx| (tx.tx_node.txid, tx.chain_position.is_confirmed()))
                    .collect();
            let mut confirmed_to_repair = Vec::new();
            let mut candidates = Vec::new();

            for rec in batches {
                let crate::send::batch_transaction::record::SendBatchState::Broadcast {
                    txid,
                    tx_bytes,
                    assignments,
                    ..
                } = rec.state
                else {
                    continue;
                };

                let parsed_txid = match bdk_wallet::bitcoin::Txid::from_str(&txid) {
                    Ok(t) => t,
                    Err(e) => {
                        tracing::warn!(
                            batch_id = %rec.batch_id,
                            txid = %txid,
                            "Skipping rebroadcast: failed to parse persisted txid: {e}"
                        );
                        continue;
                    }
                };

                let wallet_pos = tx_positions.get(&parsed_txid).copied();
                let tx = match bdk_wallet::bitcoin::consensus::deserialize::<Transaction>(&tx_bytes)
                {
                    Ok(tx) => tx,
                    Err(e) => {
                        tracing::warn!(
                            batch_id = %rec.batch_id,
                            txid = %txid,
                            "Skipping rebroadcast: failed to deserialize persisted tx: {e}"
                        );
                        continue;
                    }
                };

                if wallet_pos == Some(true) {
                    confirmed_to_repair.push((rec.batch_id, tx, assignments));
                    continue;
                }

                let tracked_locally = wallet_pos.is_some();
                candidates.push((rec.batch_id, txid, tx, assignments, tracked_locally));
            }

            (confirmed_to_repair, candidates)
        };

        // Repair confirmed batches without broadcasting them so any member
        // intents left in `Batched` after a transient recovery error can be
        // finalized by `check_send_saga_confirmations`.
        self.repair_confirmed_batches_until(confirmed_to_repair, cancel_token, deadline)
            .await;

        if candidates.is_empty() {
            return Ok(());
        }

        // Order untracked batches ahead of locally tracked batches by default,
        // and rotate across the combined list by the exact number of candidates
        // reached on previous ticks so neither group starves under sustained
        // backlog or partial tick budgets.
        candidates
            .sort_by_key(|(batch_id, _, _, _, tracked_locally)| (*tracked_locally, *batch_id));
        let start = self.rebroadcast_cursor.load(Ordering::Relaxed) % candidates.len();
        candidates.rotate_left(start);

        let mut reached = 0usize;

        for (batch_id, txid, tx, assignments, tracked_locally) in
            candidates.into_iter().take(max_per_tick)
        {
            if cancel_token.is_cancelled() {
                tracing::debug!(%batch_id, %txid, "Stopping rebroadcast pass due to cancellation");
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::debug!(%batch_id, %txid, "Stopping rebroadcast pass due to tick budget");
                break;
            }

            // Ensure no earlier timed-out/cancelled blocking broadcast worker
            // is still running before starting a new submission.
            let Ok(permit) = std::sync::Arc::clone(&self.rebroadcast_in_flight).try_acquire_owned()
            else {
                tracing::debug!(
                    %batch_id,
                    %txid,
                    "Skipping rebroadcast tick while previous broadcast worker is still draining"
                );
                break;
            };

            // A scan can outlive the batch. Recheck durable state and the chain
            // under the same lock used by retirement before repairing or submitting.
            let prepare = async {
                let lock = self.batch_lifecycle_lock(batch_id).await;
                let Ok(guard) = lock.try_lock_owned() else {
                    return Ok::<_, Error>(None);
                };
                if self
                    .rebroadcast_after
                    .lock()
                    .await
                    .get(&batch_id)
                    .is_some_and(|at| *at > tokio::time::Instant::now())
                {
                    return Ok(None);
                }
                if !matches!(
                    self.storage.get_send_batch(&batch_id).await?,
                    Some(SendBatchRecord {
                        state: SendBatchState::Broadcast { .. },
                        ..
                    })
                ) {
                    return Ok(None);
                }
                let wallet = self.wallet_with_db.lock().await;
                if self
                    .find_any_confirmed_conflict(&wallet.wallet, &tx)
                    .is_some()
                {
                    return Ok(None);
                }
                Ok(Some(guard))
            };
            let batch_guard = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => break,
                result = tokio::time::timeout_at(deadline, prepare) => match result {
                    Ok(Ok(Some(guard))) => guard,
                    other => {
                        if let Ok(Err(err)) = other {
                            tracing::warn!(%batch_id, "Cannot recheck broadcast batch: {err}");
                        }
                        reached += 1;
                        continue;
                    }
                }
            };

            let repair_ok = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    tracing::debug!(%batch_id, %txid, "Stopping rebroadcast pass during repair due to cancellation");
                    drop(permit);
                    break;
                }
                res = tokio::time::timeout_at(
                    deadline,
                    self.repair_broadcast_batch_intents(batch_id, &tx, &assignments),
                ) => {
                    match res {
                        Ok(ok) => ok,
                        Err(_) => {
                            // Advance past this slow-repair candidate so later
                            // candidates are not starved on subsequent ticks.
                            reached += 1;
                            tracing::debug!(%batch_id, %txid, "Stopping rebroadcast pass: intent repair exceeded tick budget");
                            drop(permit);
                            break;
                        }
                    }
                }
            };
            if !repair_ok {
                reached += 1;
                drop(permit);
                continue;
            }

            if cancel_token.is_cancelled() {
                tracing::debug!(%batch_id, %txid, "Stopping rebroadcast pass due to cancellation");
                drop(permit);
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                // Advance past the candidate whose repair consumed the tick
                // budget so later candidates still get turns on future ticks.
                reached += 1;
                tracing::debug!(%batch_id, %txid, "Stopping rebroadcast pass due to tick budget");
                drop(permit);
                break;
            }

            reached += 1;
            tracing::debug!(%batch_id, %txid, "Rebroadcasting unconfirmed batch");
            let broadcast_result = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    tracing::debug!(%batch_id, %txid, "Rebroadcast cancelled during shutdown");
                    break;
                }
                timed = tokio::time::timeout_at(
                    deadline,
                    self.broadcast_transaction_with_budget(
                        tx.clone(),
                        std_deadline,
                        cancel_token.clone(),
                        crate::chain::BroadcastGuards { _batch: batch_guard, _permit: Some(permit) },
                    ),
                ) => {
                    match timed {
                        Ok(result) => result,
                        Err(_) => {
                            tracing::debug!(
                                %batch_id,
                                %txid,
                                "Rebroadcast exceeded per-tick budget; deferring remaining retries"
                            );
                            break;
                        }
                    }
                }
            };

            match broadcast_result {
                Ok(outcome) => {
                    match outcome {
                        BroadcastOutcome::Accepted if !tracked_locally => {
                            tracing::info!(%batch_id, %txid, "Rebroadcast accepted");
                        }
                        BroadcastOutcome::Accepted => {
                            tracing::debug!(%batch_id, %txid, "Rebroadcast accepted");
                        }
                        BroadcastOutcome::AlreadyKnown => {
                            tracing::debug!(%batch_id, %txid, "Rebroadcast tx already known");
                        }
                    }
                    // Re-apply the broadcast tx to BDK's tx graph so wallet
                    // tracking and change outputs stay up to date without
                    // overrunning the tick budget on a contended wallet lock.
                    // Coin selection independently excludes inputs of
                    // outstanding Signed/Broadcast batches via
                    // `reserved_batch_inputs`.
                    let parsed_txid = tx.compute_txid();
                    let apply_time = crate::util::unix_now();
                    let maybe_wallet = tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => None,
                        guard = tokio::time::timeout_at(deadline, self.wallet_with_db.lock()) => {
                            guard.ok()
                        }
                    };
                    let Some(mut wallet_with_db) = maybe_wallet else {
                        break;
                    };
                    if wallet_with_db.wallet.get_tx(parsed_txid).is_none() {
                        wallet_with_db
                            .wallet
                            .apply_unconfirmed_txs([(tx, apply_time)]);
                        if let Err(e) = wallet_with_db.persist() {
                            tracing::warn!(
                                %batch_id,
                                "Could not persist BDK wallet after applying rebroadcast tx: {}",
                                e
                            );
                        }
                    }
                    drop(wallet_with_db);
                }
                Err(failure) => {
                    self.defer_rejected_broadcast(batch_id, &failure).await;
                    self.log_broadcast_failure("Rebroadcast failed", batch_id, &txid, &failure);
                    // Swallow: next reconciliation tick will retry transient/unknown failures.
                }
            }
        }

        if reached > 0 {
            self.rebroadcast_cursor
                .fetch_add(reached, Ordering::Relaxed);
        }

        Ok(())
    }

    /// Collect all input outpoints committed to outstanding `Signed` or
    /// `Broadcast` send batches.
    ///
    /// Esplora and Electrum syncs can evict locally applied unconfirmed batch
    /// transactions that are absent from the backend mempool, causing their
    /// inputs to reappear in `wallet.list_unspent()` before rebroadcast
    /// re-applies them. Excluding these outpoints independently prevents
    /// subsequent batches and fee estimates from reusing inputs that belong to
    /// unresolved batches.
    pub(crate) async fn reserved_batch_inputs(&self) -> Result<HashSet<OutPoint>, Error> {
        let batches = self.storage.get_all_send_batches().await?;
        collect_reserved_batch_inputs(&batches)
    }
}

fn collect_reserved_batch_inputs(batches: &[SendBatchRecord]) -> Result<HashSet<OutPoint>, Error> {
    let mut reserved = HashSet::new();

    for batch in batches {
        let tx_bytes = match &batch.state {
            SendBatchState::Built { .. } => continue,
            SendBatchState::Signed { tx_bytes, .. }
            | SendBatchState::Broadcast { tx_bytes, .. } => tx_bytes,
        };

        let tx = bdk_wallet::bitcoin::consensus::deserialize::<Transaction>(tx_bytes).map_err(
            |err| {
                tracing::error!(
                    batch_id = %batch.batch_id,
                    error = %err,
                    "Failed to deserialize outstanding send batch transaction while collecting reserved inputs"
                );
                Error::Wallet(format!(
                    "Failed to deserialize outstanding send batch {} transaction: {}",
                    batch.batch_id, err
                ))
            },
        )?;

        for input in &tx.input {
            reserved.insert(input.previous_output);
        }
    }

    Ok(reserved)
}

fn select_batch_intents<T>(
    immediate: Vec<T>,
    standard: Vec<T>,
    has_ready_standard: bool,
    economy: Vec<T>,
    has_ready_economy: bool,
    max_batch_size: usize,
) -> Vec<T> {
    if immediate.is_empty() && !has_ready_standard && !has_ready_economy {
        return Vec::new();
    }

    let mut batch_intents = immediate;
    batch_intents.extend(standard);
    batch_intents.extend(economy);
    batch_intents.truncate(max_batch_size);
    batch_intents
}

/// Pure helper that does the vout-derivation work for
/// [`CdkBdk::derive_vout_assignments`].
///
/// Kept separate so it can be unit-tested without constructing a full
/// `CdkBdk` instance.
struct IntentOutput<'a> {
    intent_id: Uuid,
    address: &'a str,
    amount: u64,
}

fn derive_vout_assignments_inner(
    network: bdk_wallet::bitcoin::Network,
    tx: &Transaction,
    intents: &[IntentOutput<'_>],
    fee_allocations: &[u64],
) -> Result<Vec<BatchOutputAssignment>, Error> {
    if intents.len() != fee_allocations.len() {
        return Err(Error::Wallet(format!(
            "intent count ({}) does not match fee allocation count ({})",
            intents.len(),
            fee_allocations.len()
        )));
    }

    let mut claimed_vouts = std::collections::HashSet::new();
    let mut assignments = Vec::with_capacity(intents.len());

    for (idx, intent) in intents.iter().enumerate() {
        let address = Address::from_str(intent.address)
            .map_err(|e| Error::Wallet(e.to_string()))?
            .require_network(network)
            .map_err(|e| Error::Wallet(e.to_string()))?;
        let vout = tx
            .output
            .iter()
            .enumerate()
            .find_map(|(vout_idx, output)| {
                if claimed_vouts.contains(&vout_idx) {
                    return None;
                }
                Address::from_script(output.script_pubkey.as_script(), network)
                    .ok()
                    .filter(|candidate| *candidate == address)
                    .filter(|_| output.value.to_sat() == intent.amount)
                    .map(|_| vout_idx)
            })
            .ok_or(Error::VoutNotFound)?;
        claimed_vouts.insert(vout);

        assignments.push(BatchOutputAssignment {
            intent_id: intent.intent_id,
            vout: vout as u32,
            fee_contribution_sat: fee_allocations[idx],
        });
    }

    Ok(assignments)
}

#[cfg(test)]
mod tests {
    use bdk_wallet::bitcoin::absolute::LockTime;
    use bdk_wallet::bitcoin::transaction::Version;
    use bdk_wallet::bitcoin::{Amount as BtcAmount, Network, ScriptBuf, TxOut};
    use uuid::Uuid;

    use super::*;
    use crate::send::payment_intent::state::Batched as IntentBatched;
    use crate::send::payment_intent::SendIntent;
    use crate::types::{PaymentMetadata, PaymentTier};

    const ADDR_A: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
    const ADDR_B: &str = "bcrt1q6rhpng9evdsfnn833a4f4vej0asu6dk5srld6x";

    fn make_batched_intent(
        intent_id: Uuid,
        address: &str,
        amount: u64,
    ) -> SendIntent<IntentBatched> {
        SendIntent {
            intent_id,
            quote_id: format!("q-{}", intent_id),
            address: address.to_string(),
            amount,
            max_fee_amount: 1_000,
            tier: PaymentTier::Immediate,
            metadata: PaymentMetadata::default(),
            created_at: 1_700_000_000,
            state: IntentBatched {
                batch_id: Uuid::new_v4(),
            },
        }
    }

    fn intent_output(intent: &SendIntent<IntentBatched>) -> IntentOutput<'_> {
        IntentOutput {
            intent_id: intent.intent_id,
            address: intent.address.as_str(),
            amount: intent.amount,
        }
    }

    fn tx_with_outputs(outputs: Vec<TxOut>) -> Transaction {
        Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: Vec::new(),
            output: outputs,
        }
    }

    fn script_for(address: &str) -> ScriptBuf {
        Address::from_str(address)
            .unwrap()
            .require_network(Network::Regtest)
            .unwrap()
            .script_pubkey()
    }

    #[test]
    fn select_batch_intents_piggybacks_waiting_lower_tiers_on_immediate() {
        let selected = select_batch_intents(
            vec!["immediate"],
            vec!["standard-a", "standard-b"],
            false,
            vec!["economy-a", "economy-b"],
            false,
            5,
        );

        assert_eq!(
            selected,
            vec![
                "immediate",
                "standard-a",
                "standard-b",
                "economy-a",
                "economy-b"
            ]
        );
    }

    #[test]
    fn select_batch_intents_prioritizes_immediate_when_truncated() {
        let selected = select_batch_intents(
            vec!["immediate-a", "immediate-b"],
            vec!["standard"],
            true,
            vec!["economy-a", "economy-b"],
            true,
            3,
        );

        assert_eq!(selected, vec!["immediate-a", "immediate-b", "standard"]);
    }

    #[test]
    fn select_batch_intents_deadline_trigger_includes_all_pending_tiers() {
        let selected = select_batch_intents(
            Vec::<&str>::new(),
            vec!["standard-waiting-a", "standard-ready", "standard-waiting-b"],
            true,
            vec!["economy-waiting"],
            false,
            10,
        );

        assert_eq!(
            selected,
            vec![
                "standard-waiting-a",
                "standard-ready",
                "standard-waiting-b",
                "economy-waiting"
            ]
        );
    }

    #[test]
    fn select_batch_intents_economy_deadline_trigger_includes_all_pending_tiers() {
        let selected = select_batch_intents(
            Vec::<&str>::new(),
            vec!["standard-waiting"],
            false,
            vec!["economy-ready", "economy-waiting"],
            true,
            10,
        );

        assert_eq!(
            selected,
            vec!["standard-waiting", "economy-ready", "economy-waiting"]
        );
    }

    #[test]
    fn select_batch_intents_waits_for_deadline_without_immediate() {
        let selected = select_batch_intents(
            Vec::<&str>::new(),
            vec!["waiting-standard"],
            false,
            vec!["waiting-economy"],
            false,
            10,
        );

        assert!(selected.is_empty());
    }

    /// Two intents pay the same address for the same amount within one batch.
    /// The derivation must produce distinct vouts — one for each output —
    /// rather than aliasing both intents onto the same vout.
    #[test]
    fn derive_vout_assignments_disambiguates_same_address_same_amount() {
        let intent_a = make_batched_intent(Uuid::new_v4(), ADDR_A, 10_000);
        let intent_b = make_batched_intent(Uuid::new_v4(), ADDR_A, 10_000);

        let script = script_for(ADDR_A);
        let tx = tx_with_outputs(vec![
            TxOut {
                value: BtcAmount::from_sat(10_000),
                script_pubkey: script.clone(),
            },
            TxOut {
                value: BtcAmount::from_sat(10_000),
                script_pubkey: script,
            },
        ]);

        let assignments = derive_vout_assignments_inner(
            Network::Regtest,
            &tx,
            &[intent_output(&intent_a), intent_output(&intent_b)],
            &[50, 50],
        )
        .expect("derive");

        assert_eq!(assignments.len(), 2);
        assert_eq!(assignments[0].intent_id, intent_a.intent_id);
        assert_eq!(assignments[0].vout, 0);
        assert_eq!(assignments[0].fee_contribution_sat, 50);
        assert_eq!(assignments[1].intent_id, intent_b.intent_id);
        assert_eq!(assignments[1].vout, 1);
        assert_eq!(assignments[1].fee_contribution_sat, 50);

        // The two intents must never alias onto the same vout — this is the
        // core invariant that eliminates recovery-time ambiguity.
        assert_ne!(assignments[0].vout, assignments[1].vout);
    }

    /// Intents target distinct addresses; assignment should find each by
    /// address regardless of output order.
    #[test]
    fn derive_vout_assignments_handles_distinct_addresses() {
        let intent_a = make_batched_intent(Uuid::new_v4(), ADDR_A, 10_000);
        let intent_b = make_batched_intent(Uuid::new_v4(), ADDR_B, 20_000);

        // Outputs intentionally in B, A order so we also exercise the fact
        // that positional order doesn't drive assignment.
        let tx = tx_with_outputs(vec![
            TxOut {
                value: BtcAmount::from_sat(20_000),
                script_pubkey: script_for(ADDR_B),
            },
            TxOut {
                value: BtcAmount::from_sat(10_000),
                script_pubkey: script_for(ADDR_A),
            },
        ]);

        let assignments = derive_vout_assignments_inner(
            Network::Regtest,
            &tx,
            &[intent_output(&intent_a), intent_output(&intent_b)],
            &[10, 20],
        )
        .expect("derive");

        assert_eq!(assignments[0].intent_id, intent_a.intent_id);
        assert_eq!(assignments[0].vout, 1);
        assert_eq!(assignments[1].intent_id, intent_b.intent_id);
        assert_eq!(assignments[1].vout, 0);
    }

    /// If no output matches an intent's (address, amount), derivation must
    /// fail rather than silently misattribute.
    #[test]
    fn derive_vout_assignments_errors_when_output_missing() {
        let intent = make_batched_intent(Uuid::new_v4(), ADDR_A, 99_999);

        let tx = tx_with_outputs(vec![TxOut {
            value: BtcAmount::from_sat(10_000),
            script_pubkey: script_for(ADDR_A),
        }]);

        let result =
            derive_vout_assignments_inner(Network::Regtest, &tx, &[intent_output(&intent)], &[10]);
        assert!(matches!(result, Err(Error::VoutNotFound)));
    }

    /// Misaligned intents and fee_allocations must be caught.
    #[test]
    fn derive_vout_assignments_errors_on_length_mismatch() {
        let intent = make_batched_intent(Uuid::new_v4(), ADDR_A, 10_000);
        let tx = tx_with_outputs(vec![TxOut {
            value: BtcAmount::from_sat(10_000),
            script_pubkey: script_for(ADDR_A),
        }]);
        let result = derive_vout_assignments_inner(
            Network::Regtest,
            &tx,
            &[intent_output(&intent)],
            &[10, 20],
        );
        assert!(matches!(result, Err(Error::Wallet(_))));
    }

    // ── rebroadcast_stuck_batches ────────────────────────────────────

    mod rebroadcast {
        use std::str::FromStr;
        use std::sync::Arc;
        use std::time::Duration;

        use bdk_wallet::bitcoin::consensus;
        use bdk_wallet::chain::ChainPosition;
        use bdk_wallet::keys::bip39::Mnemonic;
        use cdk_common::common::FeeReserve;
        use cdk_common::{Amount, CurrencyUnit, QuoteId};
        use tokio::sync::Mutex as TokioMutex;
        use tokio_util::sync::CancellationToken;
        use uuid::Uuid;

        use super::{BtcAmount, LockTime, Network, ScriptBuf, TxOut, Version};
        use crate::send::batch_transaction::record::{
            BatchOutputAssignment, SendBatchRecord, SendBatchState,
        };
        use crate::send::payment_intent::record::{SendIntentRecord, SendIntentState};
        use crate::send::payment_intent::SendIntent;
        use crate::types::{PaymentMetadata, PaymentTier};
        use crate::{CdkBdk, ChainSource, EsploraConfig};

        const TEST_TXID: &str = "0000000000000000000000000000000000000000000000000000000000000001";

        async fn build_test_instance_with_source_and_kv(
            chain_source: ChainSource,
            kv: Arc<
                dyn cdk_common::database::KVStore<Err = cdk_common::database::Error> + Send + Sync,
            >,
        ) -> (CdkBdk, tempfile::TempDir) {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mnemonic = Mnemonic::from_str(
                "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
            )
            .expect("mnemonic");

            let fee_reserve = FeeReserve {
                min_fee_reserve: Amount::new(1, CurrencyUnit::Sat).into(),
                percent_fee_reserve: 0.02,
            };

            let backend = CdkBdk::new(
                mnemonic,
                Network::Regtest,
                chain_source,
                tmp.path().to_string_lossy().into_owned(),
                fee_reserve,
                kv,
                None,
                1,
                0,
                546,
                60,
                Some(5),
                None,
            )
            .expect("build CdkBdk test instance");

            (backend, tmp)
        }

        async fn build_test_instance_with_esplora(url: String) -> (CdkBdk, tempfile::TempDir) {
            let kv = cdk_sqlite::mint::memory::empty()
                .await
                .expect("in-memory kv store");
            let chain_source = ChainSource::Esplora(EsploraConfig {
                url,
                parallel_requests: 1,
            });
            build_test_instance_with_source_and_kv(chain_source, Arc::new(kv)).await
        }

        /// Build a `CdkBdk` test instance with an unreachable Esplora URL.
        async fn build_test_instance() -> (CdkBdk, tempfile::TempDir) {
            build_test_instance_with_esplora("http://127.0.0.1:1".to_string()).await
        }

        /// Serialize a minimal valid transaction so `consensus::deserialize`
        /// can round-trip it during rebroadcast.
        fn valid_tx_bytes() -> Vec<u8> {
            let tx = super::Transaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: Vec::new(),
                output: vec![TxOut {
                    value: BtcAmount::from_sat(10_000),
                    script_pubkey: ScriptBuf::new(),
                }],
            };
            consensus::serialize(&tx)
        }

        async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<(String, String)> {
            use tokio::io::AsyncReadExt;

            let mut raw = Vec::new();
            let mut chunk = [0u8; 1024];
            let header_end = loop {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => {
                        raw.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    }
                }
            };
            let header_str = String::from_utf8_lossy(&raw[..header_end]).into_owned();
            let request_line = header_str.lines().next().unwrap_or_default().to_string();
            let content_length: usize = header_str
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while raw.len() < header_end + content_length {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => raw.extend_from_slice(&chunk[..n]),
                }
            }
            let body =
                String::from_utf8_lossy(&raw[header_end..header_end + content_length]).into_owned();
            Some((request_line, body))
        }

        async fn spawn_mock_esplora_server(
            status_line: &'static str,
            response_body: String,
            response_delay: Option<Duration>,
        ) -> (
            String,
            Arc<TokioMutex<Vec<(String, String)>>>,
            tokio::task::JoinHandle<()>,
        ) {
            use tokio::io::AsyncWriteExt;
            use tokio::net::TcpListener;

            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock esplora listener");
            let addr = listener.local_addr().expect("listener local addr");
            let recorded: Arc<TokioMutex<Vec<(String, String)>>> =
                Arc::new(TokioMutex::new(Vec::new()));
            let recorded_clone = Arc::clone(&recorded);

            let handle = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let rec = Arc::clone(&recorded_clone);
                    let body_resp = response_body.clone();
                    tokio::spawn(async move {
                        let Some((request_line, body)) = read_http_request(&mut stream).await
                        else {
                            return;
                        };
                        rec.lock().await.push((request_line, body));
                        if let Some(delay) = response_delay {
                            tokio::time::sleep(delay).await;
                        }
                        let response = format!(
                            "HTTP/1.1 {status_line}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body_resp.len(),
                            body_resp
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });

            (format!("http://{addr}"), recorded, handle)
        }

        async fn spawn_mock_esplora_broadcast_server(
            status_line: &'static str,
            response_body: String,
        ) -> (
            String,
            Arc<TokioMutex<Vec<(String, String)>>>,
            tokio::task::JoinHandle<()>,
        ) {
            spawn_mock_esplora_server(status_line, response_body, None).await
        }

        #[cfg(feature = "electrum")]
        async fn spawn_mock_electrum_server(
            responder: impl Fn(usize, serde_json::Value) -> serde_json::Value + Send + Sync + 'static,
        ) -> (
            std::net::SocketAddr,
            Arc<std::sync::atomic::AtomicUsize>,
            Arc<std::sync::atomic::AtomicUsize>,
            tokio::task::JoinHandle<()>,
        ) {
            use std::sync::atomic::{AtomicUsize, Ordering};

            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            use tokio::net::TcpListener;

            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock electrum");
            let addr = listener.local_addr().expect("electrum addr");
            let connections = Arc::new(AtomicUsize::new(0));
            let broadcasts = Arc::new(AtomicUsize::new(0));
            let connections_clone = Arc::clone(&connections);
            let broadcasts_clone = Arc::clone(&broadcasts);
            let responder = Arc::new(responder);

            let server = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    connections_clone.fetch_add(1, Ordering::SeqCst);
                    let broadcasts_inner = Arc::clone(&broadcasts_clone);
                    let responder_inner = Arc::clone(&responder);
                    tokio::spawn(async move {
                        let (reader, mut writer) = stream.into_split();
                        let mut lines = BufReader::new(reader).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let Ok(req) = serde_json::from_str::<serde_json::Value>(&line) else {
                                break;
                            };
                            let id = req.get("id").cloned().unwrap_or(serde_json::json!(0));
                            let method = req
                                .get("method")
                                .and_then(|m| m.as_str())
                                .unwrap_or_default();
                            let resp = match method {
                                "server.version" => serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": ["mock-electrum", "1.4"]
                                }),
                                "blockchain.transaction.broadcast" => {
                                    let count = broadcasts_inner.fetch_add(1, Ordering::SeqCst);
                                    responder_inner(count, id)
                                }
                                _ => serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": null
                                }),
                            };
                            let mut payload = serde_json::to_string(&resp).expect("serialize resp");
                            payload.push('\n');
                            if writer.write_all(payload.as_bytes()).await.is_err() {
                                break;
                            }
                        }
                    });
                }
            });

            (addr, connections, broadcasts, server)
        }

        async fn store_broadcast_batch(
            backend: &CdkBdk,
            batch_id: Uuid,
            tx: &super::Transaction,
            intent_id: Option<Uuid>,
        ) {
            let assignments = intent_id
                .map(|id| {
                    vec![BatchOutputAssignment {
                        intent_id: id,
                        vout: 0,
                        fee_contribution_sat: 500,
                    }]
                })
                .unwrap_or_default();
            backend
                .storage
                .store_send_batch(&SendBatchRecord {
                    batch_id,
                    state: SendBatchState::Broadcast {
                        txid: tx.compute_txid().to_string(),
                        tx_bytes: consensus::serialize(tx),
                        assignments,
                        fee_sat: 500,
                    },
                })
                .await
                .expect("store broadcast batch");
        }

        async fn track_unconfirmed_tx(backend: &CdkBdk, tx: &super::Transaction, seen_at: u64) {
            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            wallet_with_db
                .wallet
                .apply_unconfirmed_txs([(tx.clone(), seen_at)]);
            wallet_with_db.persist().expect("persist unconfirmed tx");
        }

        async fn confirm_tx_in_wallet(backend: &CdkBdk, tx: &super::Transaction) {
            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            let tip = wallet_with_db.wallet.latest_checkpoint().block_id();
            let next_height = tip.height + 1;
            let mut block = bdk_wallet::bitcoin::constants::genesis_block(Network::Regtest);
            block.header.prev_blockhash = tip.hash;
            block.header.nonce = next_height;
            block.txdata = vec![tx.clone()];
            block.header.merkle_root = block.compute_merkle_root().expect("merkle root");
            wallet_with_db
                .wallet
                .apply_block_connected_to(&block, next_height, tip)
                .expect("confirm batch tx");
            wallet_with_db.persist().expect("persist confirmed batch");
        }

        /// No persisted batches → nothing to do; must return Ok.
        #[tokio::test]
        async fn rebroadcast_noop_when_storage_empty() {
            let (backend, _tmp) = build_test_instance().await;
            let cancel = CancellationToken::new();
            tokio::time::timeout(
                Duration::from_secs(5),
                backend.rebroadcast_stuck_batches(&cancel),
            )
            .await
            .expect("rebroadcast timed out")
            .expect("rebroadcast should not error");
        }

        /// A `Broadcast`-state batch whose tx the wallet does not know
        /// about is a stuck batch. The method must attempt to rebroadcast,
        /// fail (unreachable URL), log, and still return Ok while keeping
        /// the batch in `Broadcast` state for the next retry.
        #[tokio::test]
        async fn rebroadcast_stuck_batch_survives_transport_failure() {
            let (backend, _tmp) = build_test_instance().await;
            let batch_id = Uuid::new_v4();
            let tx: super::Transaction = consensus::deserialize(&valid_tx_bytes()).expect("tx");
            store_broadcast_batch(&backend, batch_id, &tx, Some(Uuid::new_v4())).await;

            let cancel = CancellationToken::new();
            tokio::time::timeout(
                Duration::from_secs(10),
                backend.rebroadcast_stuck_batches(&cancel),
            )
            .await
            .expect("rebroadcast timed out")
            .expect("rebroadcast should swallow transport errors");

            let after = backend
                .storage
                .get_send_batch(&batch_id)
                .await
                .expect("fetch batch")
                .expect("batch still present");
            assert!(
                matches!(after.state, SendBatchState::Broadcast { .. }),
                "batch must remain in Broadcast state after failed rebroadcast; got {:?}",
                after.state
            );
        }

        /// `Built` and `Signed` batches are ignored, and a `Broadcast` batch
        /// with an unparsable txid is skipped without aborting the pass.
        #[tokio::test]
        async fn rebroadcast_ignores_non_broadcast_and_malformed_batches() {
            let (backend, _tmp) = build_test_instance().await;
            let built_id = Uuid::new_v4();
            let signed_id = Uuid::new_v4();
            let malformed_id = Uuid::new_v4();

            backend
                .storage
                .store_send_batch(&SendBatchRecord {
                    batch_id: built_id,
                    state: SendBatchState::Built {
                        psbt_bytes: vec![0xff],
                        intent_ids: vec![Uuid::new_v4()],
                    },
                })
                .await
                .expect("store built batch");
            backend
                .storage
                .store_send_batch(&SendBatchRecord {
                    batch_id: signed_id,
                    state: SendBatchState::Signed {
                        tx_bytes: vec![0xff],
                        assignments: vec![BatchOutputAssignment {
                            intent_id: Uuid::new_v4(),
                            vout: 0,
                            fee_contribution_sat: 500,
                        }],
                        fee_sat: 500,
                    },
                })
                .await
                .expect("store signed batch");
            backend
                .storage
                .store_send_batch(&SendBatchRecord {
                    batch_id: malformed_id,
                    state: SendBatchState::Broadcast {
                        txid: "not-a-valid-txid".to_string(),
                        tx_bytes: valid_tx_bytes(),
                        assignments: vec![BatchOutputAssignment {
                            intent_id: Uuid::new_v4(),
                            vout: 0,
                            fee_contribution_sat: 500,
                        }],
                        fee_sat: 500,
                    },
                })
                .await
                .expect("store malformed batch");

            let cancel = CancellationToken::new();
            tokio::time::timeout(
                Duration::from_secs(5),
                backend.rebroadcast_stuck_batches(&cancel),
            )
            .await
            .expect("rebroadcast timed out")
            .expect("rebroadcast should ignore non-broadcast and malformed batches");

            let built = backend
                .storage
                .get_send_batch(&built_id)
                .await
                .expect("fetch built")
                .expect("built still present");
            assert!(matches!(built.state, SendBatchState::Built { .. }));
            let signed = backend
                .storage
                .get_send_batch(&signed_id)
                .await
                .expect("fetch signed")
                .expect("signed still present");
            assert!(matches!(signed.state, SendBatchState::Signed { .. }));
        }

        async fn build_wallet_relevant_send_tx(backend: &CdkBdk) -> super::Transaction {
            use bdk_wallet::bitcoin::hashes::Hash as _;
            use bdk_wallet::bitcoin::{OutPoint, Sequence, TxIn, Txid, Witness};
            use bdk_wallet::KeychainKind;

            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            let funding_script = wallet_with_db
                .wallet
                .reveal_next_address(KeychainKind::External)
                .address
                .script_pubkey();
            let tip = wallet_with_db.wallet.latest_checkpoint().block_id();
            let next_height = tip.height + 1;
            let funding_tx = super::Transaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: vec![TxIn {
                    previous_output: OutPoint::new(Txid::all_zeros(), next_height),
                    script_sig: Default::default(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::new(),
                }],
                output: vec![TxOut {
                    value: BtcAmount::from_sat(30_000),
                    script_pubkey: funding_script,
                }],
            };
            let funding_outpoint = OutPoint::new(funding_tx.compute_txid(), 0);
            let mut funding_block = bdk_wallet::bitcoin::constants::genesis_block(Network::Regtest);
            funding_block.header.prev_blockhash = tip.hash;
            funding_block.header.nonce = next_height;
            funding_block.txdata = vec![funding_tx];
            funding_block.header.merkle_root = funding_block
                .compute_merkle_root()
                .expect("funding merkle root");
            wallet_with_db
                .wallet
                .apply_block_connected_to(&funding_block, next_height, tip)
                .expect("apply funding block");
            wallet_with_db.persist().expect("persist funding block");

            super::Transaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: vec![TxIn {
                    previous_output: funding_outpoint,
                    script_sig: Default::default(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::new(),
                }],
                output: vec![TxOut {
                    value: BtcAmount::from_sat(25_000),
                    script_pubkey: ScriptBuf::new(),
                }],
            }
        }

        /// A `Broadcast` batch that was already applied locally as unconfirmed
        /// (e.g. after a failed initial broadcast) must still be rebroadcast on
        /// reconciliation ticks until confirmed.
        #[tokio::test]
        async fn rebroadcast_retries_locally_applied_unconfirmed_batch() {
            let (url, recorded, server) =
                spawn_mock_esplora_broadcast_server("200 OK", TEST_TXID.to_string()).await;
            let (backend, _tmp) = build_test_instance_with_esplora(url).await;
            let tx = build_wallet_relevant_send_tx(&backend).await;
            let txid = tx.compute_txid();
            let expected_hex = consensus::encode::serialize_hex(&tx);

            track_unconfirmed_tx(&backend, &tx, crate::util::unix_now()).await;
            {
                let wallet_with_db = backend.wallet_with_db.lock().await;
                let wallet_tx = wallet_with_db
                    .wallet
                    .get_tx(txid)
                    .expect("tx present in wallet");
                assert!(matches!(
                    wallet_tx.chain_position,
                    ChainPosition::Unconfirmed { .. }
                ));
            }
            store_broadcast_batch(&backend, Uuid::new_v4(), &tx, Some(Uuid::new_v4())).await;

            let cancel = CancellationToken::new();
            tokio::time::timeout(
                Duration::from_secs(5),
                backend.rebroadcast_stuck_batches(&cancel),
            )
            .await
            .expect("rebroadcast timed out")
            .expect("rebroadcast should succeed");

            let requests = recorded.lock().await;
            assert_eq!(requests.len(), 1);
            assert!(
                requests[0].0.starts_with("POST /tx "),
                "expected POST /tx, got {}",
                requests[0].0
            );
            assert_eq!(requests[0].1, expected_hex);
            server.abort();
        }

        /// When the backend reports a batch tx as already known while it is
        /// missing from the local BDK wallet graph, rebroadcast must apply it
        /// locally so its inputs stay reserved.
        #[tokio::test]
        async fn rebroadcast_already_known_repairs_missing_wallet_tx() {
            let (url, recorded, server) = spawn_mock_esplora_broadcast_server(
                "400 Bad Request",
                "sendrawtransaction RPC error: Transaction already in mempool".to_string(),
            )
            .await;
            let (backend, _tmp) = build_test_instance_with_esplora(url).await;
            let tx = build_wallet_relevant_send_tx(&backend).await;
            let txid = tx.compute_txid();
            let expected_hex = consensus::encode::serialize_hex(&tx);

            store_broadcast_batch(&backend, Uuid::new_v4(), &tx, Some(Uuid::new_v4())).await;

            let cancel = CancellationToken::new();
            tokio::time::timeout(
                Duration::from_secs(5),
                backend.rebroadcast_stuck_batches(&cancel),
            )
            .await
            .expect("rebroadcast timed out")
            .expect("rebroadcast should succeed");

            let requests = recorded.lock().await;
            assert_eq!(requests.len(), 1);
            assert!(requests[0].0.starts_with("POST /tx "));
            assert_eq!(requests[0].1, expected_hex);
            drop(requests);

            let wallet_with_db = backend.wallet_with_db.lock().await;
            assert!(
                wallet_with_db.wallet.get_tx(txid).is_some(),
                "already-known rebroadcast must apply missing tx to BDK wallet"
            );
            server.abort();
        }

        /// Rebroadcast repairs matching `Batched` member intents to
        /// `AwaitingConfirmation` before submitting, and skips submission when
        /// repair fails (e.g., intent references a different batch).
        #[tokio::test]
        async fn rebroadcast_repairs_matching_batched_intent_and_skips_mismatched() {
            let (url, recorded, server) =
                spawn_mock_esplora_broadcast_server("200 OK", TEST_TXID.to_string()).await;
            let (backend, _tmp) = build_test_instance_with_esplora(url).await;

            let ok_tx = build_wallet_relevant_send_tx(&backend).await;
            let ok_txid = ok_tx.compute_txid();
            let ok_batch_id = Uuid::new_v4();
            let ok_intent_id = Uuid::new_v4();

            let bad_tx = build_wallet_relevant_send_tx(&backend).await;
            let bad_batch_id = Uuid::new_v4();
            let bad_intent_id = Uuid::new_v4();

            for (intent_id, quote_id, stored_batch_id) in [
                (ok_intent_id, "quote-batched-repair", ok_batch_id),
                (bad_intent_id, "quote-mismatched-batch", Uuid::new_v4()),
            ] {
                backend
                    .storage
                    .create_send_intent_if_absent(&SendIntentRecord {
                        intent_id,
                        quote_id: quote_id.to_string(),
                        address: "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080".to_string(),
                        amount_sat: 25_000,
                        max_fee_amount_sat: 1_000,
                        tier: PaymentTier::Immediate,
                        metadata: PaymentMetadata::default(),
                        state: SendIntentState::Batched {
                            batch_id: stored_batch_id,
                            created_at: 1_700_000_000,
                        },
                    })
                    .await
                    .expect("store batched intent");
            }
            store_broadcast_batch(&backend, ok_batch_id, &ok_tx, Some(ok_intent_id)).await;
            store_broadcast_batch(&backend, bad_batch_id, &bad_tx, Some(bad_intent_id)).await;

            let cancel = CancellationToken::new();
            backend
                .rebroadcast_stuck_batches(&cancel)
                .await
                .expect("rebroadcast should repair valid batch and skip mismatched batch");

            let repaired = backend
                .storage
                .get_send_intent(&ok_intent_id)
                .await
                .expect("load intent")
                .expect("intent exists");
            assert!(matches!(
                repaired.state,
                SendIntentState::AwaitingConfirmation {
                    batch_id: stored_batch_id,
                    txid: ref stored_txid,
                    outpoint: ref stored_outpoint,
                    ..
                } if stored_batch_id == ok_batch_id
                    && stored_txid == &ok_txid.to_string()
                    && stored_outpoint == &format!("{ok_txid}:0")
            ));

            let requests = recorded.lock().await;
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].1, consensus::encode::serialize_hex(&ok_tx));
            server.abort();
        }

        /// Rebroadcast must return promptly on cancellation, enforce the
        /// per-tick budget without cancellation, and respect the deadline when
        /// the wallet lock is contended.
        #[tokio::test]
        async fn rebroadcast_respects_cancellation_and_tick_deadline() {
            use tokio::net::TcpListener;

            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind stalled listener");
            let addr = listener.local_addr().expect("listener addr");
            let (received_tx, received_rx) = tokio::sync::oneshot::channel::<String>();
            let received_tx = Arc::new(TokioMutex::new(Some(received_tx)));
            let server = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let tx_slot = Arc::clone(&received_tx);
                    tokio::spawn(async move {
                        if let Some((request_line, _)) = read_http_request(&mut stream).await {
                            if let Some(tx) = tx_slot.lock().await.take() {
                                let _ = tx.send(request_line);
                            }
                        }
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    });
                }
            });

            let (backend, _tmp) = build_test_instance_with_esplora(format!("http://{addr}")).await;
            let tx = build_wallet_relevant_send_tx(&backend).await;
            store_broadcast_batch(&backend, Uuid::new_v4(), &tx, Some(Uuid::new_v4())).await;

            // 1. Cancellation aborts a stalled broadcast promptly after request receipt.
            let cancel = CancellationToken::new();
            let cancel_trigger = cancel.clone();
            let waiter = tokio::spawn(async move {
                let request_line = received_rx.await.expect("server must receive full request");
                assert!(request_line.starts_with("POST /tx "));
                cancel_trigger.cancel();
            });
            tokio::time::timeout(
                Duration::from_secs(2),
                backend.rebroadcast_stuck_batches(&cancel),
            )
            .await
            .expect("rebroadcast must exit promptly on cancellation")
            .expect("cancelled rebroadcast should return Ok");
            waiter.await.expect("request signal task");

            // 2. Without cancellation, the per-tick budget bounds a stalled broadcast.
            let active = CancellationToken::new();
            tokio::time::timeout(
                Duration::from_secs(2),
                backend.rebroadcast_stuck_batches_with_budget(
                    &active,
                    4,
                    Duration::from_millis(150),
                ),
            )
            .await
            .expect("tick budget must bound stalled broadcast without cancellation")
            .expect("budget-bounded rebroadcast should return Ok");

            // 3. A contended wallet lock is also bounded by the tick deadline.
            let _held_wallet_lock = backend.wallet_with_db.lock().await;
            let start = std::time::Instant::now();
            backend
                .rebroadcast_stuck_batches_with_budget(&active, 4, Duration::from_millis(60))
                .await
                .expect("contended wallet lock must return Ok at deadline");
            assert!(
                start.elapsed() < Duration::from_millis(300),
                "rebroadcast pass must return by deadline while wallet lock is held (took {:?})",
                start.elapsed()
            );
            server.abort();
        }

        /// Cursor rotation must reach both untracked and locally-tracked
        /// batches without starvation even when partial tick budgets cut ticks
        /// short of `max_per_tick`.
        #[tokio::test]
        async fn rebroadcast_rotates_without_starvation_under_budget() {
            use std::collections::HashSet;

            // 75ms per response under a 170ms tick budget fits ~2 of 4 slots per tick.
            let (url, recorded, server) = spawn_mock_esplora_server(
                "500 Internal Server Error",
                "down".to_string(),
                Some(Duration::from_millis(75)),
            )
            .await;
            let (backend, _tmp) = build_test_instance_with_esplora(url).await;

            let mut expected = HashSet::new();
            for _ in 0..4 {
                let tx = build_wallet_relevant_send_tx(&backend).await;
                expected.insert(consensus::encode::serialize_hex(&tx));
                store_broadcast_batch(&backend, Uuid::new_v4(), &tx, Some(Uuid::new_v4())).await;
            }
            for idx in 0..2_u64 {
                let tx = build_wallet_relevant_send_tx(&backend).await;
                expected.insert(consensus::encode::serialize_hex(&tx));
                track_unconfirmed_tx(&backend, &tx, crate::util::unix_now() + idx).await;
                store_broadcast_batch(&backend, Uuid::new_v4(), &tx, Some(Uuid::new_v4())).await;
            }

            let cancel = CancellationToken::new();
            for _ in 0..8 {
                backend
                    .rebroadcast_stuck_batches_with_budget(&cancel, 4, Duration::from_millis(170))
                    .await
                    .expect("budget-bounded tick");
                let seen: HashSet<String> = recorded
                    .lock()
                    .await
                    .iter()
                    .map(|(_, body)| body.clone())
                    .collect();
                if seen == expected {
                    break;
                }
            }

            let seen: HashSet<String> = recorded
                .lock()
                .await
                .iter()
                .map(|(_, body)| body.clone())
                .collect();
            assert_eq!(
                seen, expected,
                "all untracked and tracked batches must be reached across partial-budget ticks"
            );
            server.abort();
        }

        /// Expire the async waiter while the socket is still open. The blocking
        /// worker must prevent retirement until it actually finishes.
        #[cfg(feature = "electrum")]
        #[tokio::test]
        async fn timed_out_rebroadcast_keeps_batch_locked_until_worker_exits() {
            use tokio::io::AsyncReadExt;

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (backend, _tmp) = build_test_instance_with_source_and_kv(
                ChainSource::Electrum(crate::ElectrumConfig {
                    url: format!("tcp://{}", listener.local_addr().unwrap()),
                    batch_size: 10,
                }),
                Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()),
            )
            .await;
            let tx = build_wallet_relevant_send_tx(&backend).await;
            let batch_id = Uuid::new_v4();
            store_broadcast_batch(&backend, batch_id, &tx, None).await;
            let lock = backend.batch_lifecycle_lock(batch_id).await;
            let retry = tokio::spawn(async move {
                backend
                    .rebroadcast_stuck_batches(&CancellationToken::new())
                    .await
            });
            let socket = tokio::time::timeout(Duration::from_secs(5), async {
                let (mut socket, _) = listener.accept().await.unwrap();
                socket.read_u8().await.unwrap();
                socket
            })
            .await
            .expect("worker submitted the transaction");

            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(16)).await;
            retry.await.unwrap().unwrap();
            tokio::time::resume();
            assert!(lock.try_lock().is_err());
            drop(socket);
            let _guard = tokio::time::timeout(Duration::from_secs(2), lock.lock())
                .await
                .expect("worker released batch lock");
        }

        /// Blocking Electrum and Bitcoin RPC broadcast workers must enforce the
        /// tick deadline in the transport itself without internal retries.
        #[cfg(all(feature = "electrum", feature = "bitcoin-rpc"))]
        #[tokio::test]
        async fn blocking_broadcast_workers_enforce_tick_deadline_without_retry() {
            use std::sync::atomic::{AtomicUsize, Ordering};

            use tokio::net::TcpListener;

            // 1. Electrum stalled server
            let electrum_listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind stalled electrum");
            let electrum_addr = electrum_listener.local_addr().expect("electrum addr");
            let electrum_accepts = Arc::new(AtomicUsize::new(0));
            let electrum_accepts_clone = Arc::clone(&electrum_accepts);
            let electrum_server = tokio::spawn(async move {
                loop {
                    let Ok((_stream, _)) = electrum_listener.accept().await else {
                        break;
                    };
                    electrum_accepts_clone.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
            });

            let kv_electrum = cdk_sqlite::mint::memory::empty()
                .await
                .expect("in-memory kv");
            let (electrum_backend, _tmp_e) = build_test_instance_with_source_and_kv(
                ChainSource::Electrum(crate::ElectrumConfig {
                    url: format!("tcp://{electrum_addr}"),
                    batch_size: 10,
                }),
                Arc::new(kv_electrum),
            )
            .await;
            let tx_e = build_wallet_relevant_send_tx(&electrum_backend).await;
            store_broadcast_batch(
                &electrum_backend,
                Uuid::new_v4(),
                &tx_e,
                Some(Uuid::new_v4()),
            )
            .await;

            let cancel = CancellationToken::new();
            tokio::time::timeout(
                Duration::from_secs(2),
                electrum_backend.rebroadcast_stuck_batches_with_budget(
                    &cancel,
                    4,
                    Duration::from_millis(200),
                ),
            )
            .await
            .expect("electrum rebroadcast waiter must exit at deadline")
            .expect("electrum rebroadcast returns Ok");

            let permit = tokio::time::timeout(
                Duration::from_secs(2),
                Arc::clone(&electrum_backend.rebroadcast_in_flight).acquire_owned(),
            )
            .await
            .expect("electrum blocking worker must exit at deadline and release permit")
            .expect("semaphore open");
            drop(permit);
            assert_eq!(
                electrum_accepts.load(Ordering::SeqCst),
                1,
                "zero-retry electrum broadcast client must not reconnect or retry after timeout"
            );
            electrum_server.abort();

            // 2. Bitcoin RPC stalled server (direct transport timeout + expired deadline check)
            let rpc_listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind stalled rpc");
            let rpc_addr = rpc_listener.local_addr().expect("rpc addr");
            let rpc_accepts = Arc::new(AtomicUsize::new(0));
            let rpc_accepts_clone = Arc::clone(&rpc_accepts);
            let rpc_server = tokio::spawn(async move {
                loop {
                    let Ok((_stream, _)) = rpc_listener.accept().await else {
                        break;
                    };
                    rpc_accepts_clone.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
            });

            let rpc_config = crate::BitcoinRpcConfig {
                host: rpc_addr.ip().to_string(),
                port: rpc_addr.port(),
                user: "user".to_string(),
                password: "pass".to_string(),
                wallet_rescan_from_height: None,
            };
            let rpc_start = std::time::Instant::now();
            let err = crate::chain::bitcoin_rpc::broadcast_bitcoin_rpc_with_options(
                &rpc_config,
                tx_e.clone(),
                Some(rpc_start + Duration::from_secs(1)),
                None,
                None,
            )
            .await
            .expect_err("stalled RPC broadcast must fail at deadline");
            assert_eq!(err.kind, crate::chain::BroadcastErrorKind::Transient);
            assert!(
                rpc_start.elapsed() < Duration::from_secs(3),
                "single-attempt RPC worker must exit promptly at deadline (took {:?})",
                rpc_start.elapsed()
            );
            assert_eq!(
                rpc_accepts.load(Ordering::SeqCst),
                1,
                "single-attempt RPC transport must never reconnect or retry after timeout"
            );

            // Expired deadline must not connect at all.
            let expired_err = crate::chain::bitcoin_rpc::broadcast_bitcoin_rpc_with_options(
                &rpc_config,
                tx_e,
                Some(std::time::Instant::now() - Duration::from_millis(10)),
                None,
                None,
            )
            .await
            .expect_err("expired deadline must fail without submitting");
            assert_eq!(
                expired_err.kind,
                crate::chain::BroadcastErrorKind::Transient
            );
            assert_eq!(rpc_accepts.load(Ordering::SeqCst), 1);
            rpc_server.abort();
        }

        /// Healthy Electrum connections returning either accepted responses or
        /// protocol rejections (e.g. `mempool min fee` or unrecognized JSON-RPC
        /// errors) must be cached and reused across ticks without reconnecting.
        #[cfg(feature = "electrum")]
        #[tokio::test]
        async fn electrum_retries_reuse_connection_across_success_and_protocol_rejections() {
            use std::sync::atomic::Ordering;

            for return_rejections in [false, true] {
                let (addr, connections, broadcasts, server) =
                    spawn_mock_electrum_server(move |count, id| {
                        if return_rejections {
                            let msg = if count < 2 {
                                "mempool min fee not met"
                            } else {
                                "unrecognized server policy message"
                            };
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": 1, "message": msg }
                            })
                        } else {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": TEST_TXID
                            })
                        }
                    })
                    .await;

                let kv = cdk_sqlite::mint::memory::empty()
                    .await
                    .expect("in-memory kv");
                let (backend, _tmp) = build_test_instance_with_source_and_kv(
                    ChainSource::Electrum(crate::ElectrumConfig {
                        url: format!("tcp://{addr}"),
                        batch_size: 10,
                    }),
                    Arc::new(kv),
                )
                .await;

                let tx = build_wallet_relevant_send_tx(&backend).await;
                track_unconfirmed_tx(&backend, &tx, crate::util::unix_now()).await;
                store_broadcast_batch(&backend, Uuid::new_v4(), &tx, Some(Uuid::new_v4())).await;

                let cancel = CancellationToken::new();
                // A short-budget tick (< max_timeout) must NOT cache a
                // short-timeout Electrum client that would poison later ticks.
                backend
                    .rebroadcast_stuck_batches_with_budget(&cancel, 4, Duration::from_millis(500))
                    .await
                    .expect("short-budget electrum tick");
                assert!(
                    backend
                        .electrum_broadcast_client
                        .lock()
                        .expect("cache lock")
                        .is_none(),
                    "short-budget Electrum client must not be cached for later full-budget ticks"
                );
                let connections_after_short = connections.load(Ordering::SeqCst);

                for _ in 0..3 {
                    // Exercise connection reuse once the rejection delay expires.
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(301)).await;
                    tokio::time::resume();
                    backend
                        .rebroadcast_stuck_batches(&cancel)
                        .await
                        .expect("electrum rebroadcast tick");
                }

                assert_eq!(broadcasts.load(Ordering::SeqCst), 4);
                assert_eq!(
                    connections.load(Ordering::SeqCst),
                    connections_after_short + 1,
                    "full-budget Electrum retries (return_rejections={return_rejections}) must reuse one cached connection"
                );
                server.abort();
            }
        }

        /// If startup recovery failed to repair a `Batched` intent and the
        /// transaction confirms before the next reconciliation, reconciliation
        /// must repair and finalize the intent without rebroadcasting the
        /// confirmed transaction.
        #[tokio::test]
        async fn reconciliation_repairs_and_finalizes_confirmed_batch_without_rebroadcasting() {
            let (url, recorded, server) =
                spawn_mock_esplora_broadcast_server("200 OK", TEST_TXID.to_string()).await;
            let (backend, _tmp) = build_test_instance_with_esplora(url).await;
            let tx = build_wallet_relevant_send_tx(&backend).await;
            let batch_id = Uuid::new_v4();
            let quote_id = QuoteId::UUID(Uuid::new_v4());

            let pending = SendIntent::new(
                &backend.storage,
                quote_id.to_string(),
                "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080".to_string(),
                10_000,
                1_000,
                PaymentTier::Immediate,
                PaymentMetadata::default(),
            )
            .await
            .expect("create intent");
            let batched = pending
                .assign_to_batch(&backend.storage, batch_id)
                .await
                .expect("assign intent to batch");
            let intent_id = batched.intent_id;

            store_broadcast_batch(&backend, batch_id, &tx, Some(intent_id)).await;
            confirm_tx_in_wallet(&backend, &tx).await;

            let mut events = backend.payment_sender.subscribe();
            let cancel = CancellationToken::new();
            backend.run_reconciliation(&cancel).await;

            assert!(
                backend
                    .storage
                    .get_send_intent(&intent_id)
                    .await
                    .expect("load active intent")
                    .is_none(),
                "confirmed batch intent must be repaired and finalized"
            );
            assert!(
                backend
                    .storage
                    .get_finalized_intent(&intent_id)
                    .await
                    .expect("load finalized tombstone")
                    .is_some(),
                "finalized tombstone must be written after confirmed-batch repair"
            );
            let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .expect("settled event emitted")
                .expect("event channel open");
            assert!(matches!(
                event,
                cdk_common::payment::Event::PaymentSuccessful { quote_id: qid, .. } if qid == quote_id
            ));
            assert!(
                recorded.lock().await.is_empty(),
                "confirmed batch must not be rebroadcast after repair"
            );
            server.abort();
        }

        type KvMap =
            Arc<std::sync::Mutex<std::collections::HashMap<(String, String, String), Vec<u8>>>>;

        type PauseHook = (
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        );

        /// In-memory read-committed KVStore that can pause a single
        /// `SEND_INTENT_NAMESPACE` read inside a transaction to test CAS races.
        struct PausingKvStore {
            data: KvMap,
            pause_once: Arc<std::sync::Mutex<Option<PauseHook>>>,
        }

        impl PausingKvStore {
            fn new() -> Self {
                Self {
                    data: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
                    pause_once: Arc::new(std::sync::Mutex::new(None)),
                }
            }

            fn arm_pause(
                &self,
            ) -> (
                tokio::sync::oneshot::Receiver<()>,
                tokio::sync::oneshot::Sender<()>,
            ) {
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
                *self.pause_once.lock().expect("lock pause hook") = Some((entered_tx, resume_rx));
                (entered_rx, resume_tx)
            }
        }

        enum KvOp {
            Put((String, String, String), Vec<u8>),
            PutIfAbsent((String, String, String), Vec<u8>),
            Cas((String, String, String), Vec<u8>, Vec<u8>),
            Remove((String, String, String)),
        }

        struct PausingKvTx {
            store: KvMap,
            pause_once: Arc<std::sync::Mutex<Option<PauseHook>>>,
            ops: Vec<KvOp>,
        }

        #[async_trait::async_trait]
        impl cdk_common::database::DbTransactionFinalizer for PausingKvTx {
            type Err = cdk_common::database::Error;
            async fn commit(self: Box<Self>) -> Result<(), Self::Err> {
                let mut data = self.store.lock().expect("lock kv");
                for op in self.ops {
                    match op {
                        KvOp::Put(k, v) => {
                            data.insert(k, v);
                        }
                        KvOp::PutIfAbsent(k, v) => {
                            data.entry(k).or_insert(v);
                        }
                        KvOp::Cas(k, expected, replacement) => {
                            if data.get(&k).map(Vec::as_slice) == Some(expected.as_slice()) {
                                data.insert(k, replacement);
                            }
                        }
                        KvOp::Remove(k) => {
                            data.remove(&k);
                        }
                    }
                }
                Ok(())
            }
            async fn rollback(self: Box<Self>) -> Result<(), Self::Err> {
                Ok(())
            }
        }

        #[async_trait::async_trait]
        impl cdk_common::database::KVStoreTransaction<cdk_common::database::Error> for PausingKvTx {
            async fn kv_read(
                &mut self,
                p: &str,
                s: &str,
                k: &str,
            ) -> Result<Option<Vec<u8>>, cdk_common::database::Error> {
                let val = self
                    .store
                    .lock()
                    .expect("lock kv")
                    .get(&(p.to_string(), s.to_string(), k.to_string()))
                    .cloned();
                if val.is_some() && s == crate::storage::SEND_INTENT_NAMESPACE {
                    let hook = self.pause_once.lock().expect("lock pause hook").take();
                    if let Some((entered_tx, resume_rx)) = hook {
                        let _ = entered_tx.send(());
                        let _ = resume_rx.await;
                    }
                }
                Ok(val)
            }
            async fn kv_write(
                &mut self,
                p: &str,
                s: &str,
                k: &str,
                v: &[u8],
            ) -> Result<(), cdk_common::database::Error> {
                self.ops.push(KvOp::Put(
                    (p.to_string(), s.to_string(), k.to_string()),
                    v.to_vec(),
                ));
                Ok(())
            }
            async fn kv_write_if_absent(
                &mut self,
                p: &str,
                s: &str,
                k: &str,
                v: &[u8],
            ) -> Result<bool, cdk_common::database::Error> {
                let key = (p.to_string(), s.to_string(), k.to_string());
                let absent = !self.store.lock().expect("lock kv").contains_key(&key);
                if absent {
                    self.ops.push(KvOp::PutIfAbsent(key, v.to_vec()));
                }
                Ok(absent)
            }
            async fn kv_remove(
                &mut self,
                p: &str,
                s: &str,
                k: &str,
            ) -> Result<(), cdk_common::database::Error> {
                self.ops
                    .push(KvOp::Remove((p.to_string(), s.to_string(), k.to_string())));
                Ok(())
            }
            async fn kv_write_if_equals(
                &mut self,
                p: &str,
                s: &str,
                k: &str,
                expected: &[u8],
                replacement: &[u8],
            ) -> Result<bool, cdk_common::database::Error> {
                let key = (p.to_string(), s.to_string(), k.to_string());
                let matches = self
                    .store
                    .lock()
                    .expect("lock kv")
                    .get(&key)
                    .map(Vec::as_slice)
                    == Some(expected);
                if matches {
                    self.ops
                        .push(KvOp::Cas(key, expected.to_vec(), replacement.to_vec()));
                }
                Ok(matches)
            }
            async fn kv_list(
                &mut self,
                p: &str,
                s: &str,
            ) -> Result<Vec<String>, cdk_common::database::Error> {
                Ok(self
                    .store
                    .lock()
                    .expect("lock kv")
                    .keys()
                    .filter(|(kp, ks, _)| kp == p && ks == s)
                    .map(|(_, _, k)| k.clone())
                    .collect())
            }
        }

        #[async_trait::async_trait]
        impl cdk_common::database::KVStoreDatabase for PausingKvStore {
            type Err = cdk_common::database::Error;
            async fn kv_read(
                &self,
                p: &str,
                s: &str,
                k: &str,
            ) -> Result<Option<Vec<u8>>, Self::Err> {
                Ok(self
                    .data
                    .lock()
                    .expect("lock kv")
                    .get(&(p.to_string(), s.to_string(), k.to_string()))
                    .cloned())
            }
            async fn kv_list(&self, p: &str, s: &str) -> Result<Vec<String>, Self::Err> {
                Ok(self
                    .data
                    .lock()
                    .expect("lock kv")
                    .keys()
                    .filter(|(kp, ks, _)| kp == p && ks == s)
                    .map(|(_, _, k)| k.clone())
                    .collect())
            }
        }

        #[async_trait::async_trait]
        impl cdk_common::database::KVStore for PausingKvStore {
            async fn begin_transaction(
                &self,
            ) -> Result<
                Box<dyn cdk_common::database::KVStoreTransaction<Self::Err> + Send + Sync>,
                cdk_common::database::Error,
            > {
                Ok(Box::new(PausingKvTx {
                    store: Arc::clone(&self.data),
                    pause_once: Arc::clone(&self.pause_once),
                    ops: Vec::new(),
                }))
            }
        }

        /// True concurrent interleaving: CAS rejects a stale `mark_broadcast`
        /// after concurrent finalization without recreating the active row or
        /// outpoint index, while matching concurrent/sequential repair succeeds
        /// idempotently.
        #[tokio::test]
        async fn mark_broadcast_does_not_recreate_finalized_intent_after_concurrent_repair() {
            let kv = Arc::new(PausingKvStore::new());
            let storage = Arc::new(crate::storage::BdkStorage::new(Arc::clone(&kv)
                as Arc<
                    dyn cdk_common::database::KVStore<Err = cdk_common::database::Error>
                        + Send
                        + Sync,
                >));
            let batch_id = Uuid::new_v4();
            let repaired_outpoint = format!("{TEST_TXID}:0");
            let stale_outpoint = format!("{TEST_TXID}:1");

            let new_batched = |quote: &str| {
                let storage = Arc::clone(&storage);
                let quote = quote.to_string();
                async move {
                    SendIntent::new(
                        &storage,
                        quote,
                        "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080".to_string(),
                        25_000,
                        1_000,
                        PaymentTier::Immediate,
                        PaymentMetadata::default(),
                    )
                    .await
                    .expect("create pending intent")
                    .assign_to_batch(&storage, batch_id)
                    .await
                    .expect("assign to batch")
                }
            };

            // 1. Stale writer paused mid-transaction must fail after concurrent finalization.
            let initial_batched = new_batched("quote-concurrent-repair").await;
            let intent_id = initial_batched.intent_id;
            let (paused_rx, resume_tx) = kv.arm_pause();

            let stale_storage = Arc::clone(&storage);
            let stale_batched = initial_batched.clone();
            let stale_outpoint_arg = stale_outpoint.clone();
            let stale_writer = tokio::spawn(async move {
                stale_batched
                    .mark_broadcast(
                        &stale_storage,
                        TEST_TXID.to_string(),
                        stale_outpoint_arg,
                        500,
                    )
                    .await
            });

            paused_rx.await.expect("stale writer paused");
            let repaired = initial_batched
                .mark_broadcast(
                    &storage,
                    TEST_TXID.to_string(),
                    repaired_outpoint.clone(),
                    500,
                )
                .await
                .expect("reconciliation repair");
            repaired.finalize(&storage).await.expect("finalize");

            let _ = resume_tx.send(());
            let err = stale_writer
                .await
                .expect("stale writer task")
                .expect_err("stale mark_broadcast CAS must reject after concurrent finalization");
            assert!(matches!(err, crate::error::Error::Wallet(_)));
            assert!(storage.get_send_intent(&intent_id).await.unwrap().is_none());
            assert!(storage
                .get_quote_id_by_send_outpoint(&stale_outpoint)
                .await
                .unwrap()
                .is_none());
            assert_eq!(
                storage
                    .get_quote_id_by_send_outpoint(&repaired_outpoint)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("quote-concurrent-repair")
            );
            assert!(storage
                .get_finalized_intent(&intent_id)
                .await
                .unwrap()
                .is_some());

            // 2. Concurrent & sequential matching repairs succeed idempotently.
            let batched_idem = new_batched("quote-idempotent-repair").await;
            let (paused_idem_rx, resume_idem_tx) = kv.arm_pause();
            let idem_storage = Arc::clone(&storage);
            let idem_batched = batched_idem.clone();
            let idem_outpoint = repaired_outpoint.clone();
            let hot_path_writer = tokio::spawn(async move {
                idem_batched
                    .mark_broadcast(&idem_storage, TEST_TXID.to_string(), idem_outpoint, 500)
                    .await
            });

            paused_idem_rx.await.expect("hot-path writer paused");
            batched_idem
                .clone()
                .mark_broadcast(
                    &storage,
                    TEST_TXID.to_string(),
                    repaired_outpoint.clone(),
                    500,
                )
                .await
                .expect("reconciliation repair");
            let _ = resume_idem_tx.send(());
            let awaiting = hot_path_writer
                .await
                .expect("hot-path writer task")
                .expect("matching concurrent repair must succeed idempotently");
            assert_eq!(awaiting.state.outpoint, repaired_outpoint);

            batched_idem
                .mark_broadcast(&storage, TEST_TXID.to_string(), repaired_outpoint, 500)
                .await
                .expect("sequential mark_broadcast with matching fields must be idempotent");
        }

        const TEST_RECIPIENT_ADDR: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";

        async fn build_test_instance_full(
            chain_source: ChainSource,
            kv: Arc<
                dyn cdk_common::database::KVStore<Err = cdk_common::database::Error> + Send + Sync,
            >,
            num_confs: u32,
        ) -> (CdkBdk, tempfile::TempDir) {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mnemonic = Mnemonic::from_str(
                "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
            )
            .expect("mnemonic");

            let fee_reserve = FeeReserve {
                min_fee_reserve: Amount::new(1, CurrencyUnit::Sat).into(),
                percent_fee_reserve: 0.02,
            };

            let backend = CdkBdk::new(
                mnemonic,
                Network::Regtest,
                chain_source,
                tmp.path().to_string_lossy().into_owned(),
                fee_reserve,
                kv,
                None,
                num_confs,
                0,
                546,
                60,
                Some(5),
                None,
            )
            .expect("build CdkBdk test instance");

            (backend, tmp)
        }

        async fn build_conflict_instance_with_esplora(
            url: String,
            num_confs: u32,
        ) -> (CdkBdk, tempfile::TempDir) {
            let kv = cdk_sqlite::mint::memory::empty()
                .await
                .expect("in-memory kv store");
            build_test_instance_full(
                ChainSource::Esplora(EsploraConfig {
                    url,
                    parallel_requests: 1,
                }),
                Arc::new(kv),
                num_confs,
            )
            .await
        }

        async fn build_test_instance_with_confs(num_confs: u32) -> (CdkBdk, tempfile::TempDir) {
            build_conflict_instance_with_esplora("http://127.0.0.1:1".to_string(), num_confs).await
        }

        #[derive(Clone)]
        struct FaultInjectingKv {
            inner: Arc<cdk_sqlite::mint::MintSqliteDatabase>,
            fail_remove: Option<(&'static str, Arc<std::sync::atomic::AtomicBool>)>,
        }

        struct FaultInjectingTx {
            inner: Box<
                dyn cdk_common::database::KVStoreTransaction<cdk_common::database::Error>
                    + Send
                    + Sync,
            >,
            fail_remove: Option<(&'static str, Arc<std::sync::atomic::AtomicBool>)>,
        }

        #[async_trait::async_trait]
        impl cdk_common::database::DbTransactionFinalizer for FaultInjectingTx {
            type Err = cdk_common::database::Error;
            async fn commit(self: Box<Self>) -> Result<(), Self::Err> {
                self.inner.commit().await
            }
            async fn rollback(self: Box<Self>) -> Result<(), Self::Err> {
                self.inner.rollback().await
            }
        }

        #[async_trait::async_trait]
        impl cdk_common::database::KVStoreTransaction<cdk_common::database::Error> for FaultInjectingTx {
            async fn kv_read(
                &mut self,
                p: &str,
                s: &str,
                k: &str,
            ) -> Result<Option<Vec<u8>>, cdk_common::database::Error> {
                self.inner.kv_read(p, s, k).await
            }
            async fn kv_write(
                &mut self,
                p: &str,
                s: &str,
                k: &str,
                v: &[u8],
            ) -> Result<(), cdk_common::database::Error> {
                self.inner.kv_write(p, s, k, v).await
            }
            async fn kv_write_if_absent(
                &mut self,
                p: &str,
                s: &str,
                k: &str,
                v: &[u8],
            ) -> Result<bool, cdk_common::database::Error> {
                self.inner.kv_write_if_absent(p, s, k, v).await
            }
            async fn kv_write_if_equals(
                &mut self,
                p: &str,
                s: &str,
                k: &str,
                e: &[u8],
                r: &[u8],
            ) -> Result<bool, cdk_common::database::Error> {
                self.inner.kv_write_if_equals(p, s, k, e, r).await
            }
            async fn kv_remove(
                &mut self,
                p: &str,
                s: &str,
                k: &str,
            ) -> Result<(), cdk_common::database::Error> {
                if let Some((ns, flag)) = &self.fail_remove {
                    if s == *ns && flag.load(std::sync::atomic::Ordering::SeqCst) {
                        return Err(cdk_common::database::Error::Database(
                            std::io::Error::other("injected kv_remove failure").into(),
                        ));
                    }
                }
                self.inner.kv_remove(p, s, k).await
            }
            async fn kv_list(
                &mut self,
                p: &str,
                s: &str,
            ) -> Result<Vec<String>, cdk_common::database::Error> {
                self.inner.kv_list(p, s).await
            }
        }

        #[async_trait::async_trait]
        impl cdk_common::database::KVStoreDatabase for FaultInjectingKv {
            type Err = cdk_common::database::Error;
            async fn kv_read(
                &self,
                p: &str,
                s: &str,
                k: &str,
            ) -> Result<Option<Vec<u8>>, Self::Err> {
                self.inner.kv_read(p, s, k).await
            }
            async fn kv_list(&self, p: &str, s: &str) -> Result<Vec<String>, Self::Err> {
                self.inner.kv_list(p, s).await
            }
        }

        #[async_trait::async_trait]
        impl cdk_common::database::KVStore for FaultInjectingKv {
            async fn begin_transaction(
                &self,
            ) -> Result<
                Box<dyn cdk_common::database::KVStoreTransaction<Self::Err> + Send + Sync>,
                cdk_common::database::Error,
            > {
                Ok(Box::new(FaultInjectingTx {
                    inner: self.inner.begin_transaction().await?,
                    fail_remove: self.fail_remove.clone(),
                }))
            }
        }

        fn make_tx(
            inputs: &[bdk_wallet::bitcoin::OutPoint],
            outputs: &[(u64, ScriptBuf)],
        ) -> super::Transaction {
            use bdk_wallet::bitcoin::{Sequence, TxIn, Witness};

            super::Transaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: inputs
                    .iter()
                    .copied()
                    .map(|previous_output| TxIn {
                        previous_output,
                        script_sig: Default::default(),
                        sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                        witness: Witness::new(),
                    })
                    .collect(),
                output: outputs
                    .iter()
                    .map(|(sat, script_pubkey)| TxOut {
                        value: BtcAmount::from_sat(*sat),
                        script_pubkey: script_pubkey.clone(),
                    })
                    .collect(),
            }
        }

        fn apply_next_block(
            wallet: &mut bdk_wallet::PersistedWallet<bdk_wallet::rusqlite::Connection>,
            txs: Vec<super::Transaction>,
        ) {
            let tip = wallet.latest_checkpoint().block_id();
            let next_height = tip.height + 1;
            let mut block = bdk_wallet::bitcoin::constants::genesis_block(Network::Regtest);
            block.header.prev_blockhash = tip.hash;
            block.header.nonce = next_height;
            block.txdata = txs;
            if let Some(merkle_root) = block.compute_merkle_root() {
                block.header.merkle_root = merkle_root;
            }
            wallet
                .apply_block_connected_to(&block, next_height, tip)
                .expect("apply block");
        }

        async fn apply_reorg_empty_block(
            backend: &CdkBdk,
            parent_tip: bdk_wallet::chain::BlockId,
            nonce: u32,
        ) {
            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            let mut reorg_block = bdk_wallet::bitcoin::constants::genesis_block(Network::Regtest);
            reorg_block.header.prev_blockhash = parent_tip.hash;
            reorg_block.header.nonce = nonce;
            reorg_block.txdata = Vec::new();
            wallet_with_db
                .wallet
                .apply_block_connected_to(&reorg_block, parent_tip.height + 1, parent_tip)
                .expect("apply reorg block");
            wallet_with_db.persist().expect("persist reorg");
        }

        async fn fund_confirmed_utxos(
            backend: &CdkBdk,
            amounts: &[u64],
        ) -> (
            Vec<bdk_wallet::bitcoin::OutPoint>,
            bdk_wallet::chain::BlockId,
        ) {
            use bdk_wallet::bitcoin::hashes::Hash as _;
            use bdk_wallet::bitcoin::{OutPoint, Txid};
            use bdk_wallet::KeychainKind;

            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            let script = wallet_with_db
                .wallet
                .reveal_next_address(KeychainKind::External)
                .address
                .script_pubkey();
            let mut txs = Vec::with_capacity(amounts.len());
            let mut ops = Vec::with_capacity(amounts.len());
            for (i, &amount) in amounts.iter().enumerate() {
                let tx = make_tx(
                    &[OutPoint::new(Txid::all_zeros(), i as u32)],
                    &[(amount, script.clone())],
                );
                ops.push(OutPoint::new(tx.compute_txid(), 0));
                txs.push(tx);
            }
            apply_next_block(&mut wallet_with_db.wallet, txs);
            let tip = wallet_with_db.wallet.latest_checkpoint().block_id();
            wallet_with_db.persist().expect("persist funding block");
            (ops, tip)
        }

        async fn setup_single_input_conflict(
            backend: &CdkBdk,
            apply_batch_unconfirmed: bool,
            confirm_conflict: bool,
        ) -> (
            super::Transaction,
            super::Transaction,
            bdk_wallet::bitcoin::OutPoint,
            bdk_wallet::chain::BlockId,
            u64,
        ) {
            let (ops, pre_conflict_tip) = fund_confirmed_utxos(backend, &[30_000]).await;
            let op = ops[0];
            let batch_tx = make_tx(&[op], &[(25_000, ScriptBuf::new())]);
            let conflicting_tx = make_tx(&[op], &[(24_000, ScriptBuf::new())]);
            let seen_at = crate::util::unix_now();

            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            if apply_batch_unconfirmed {
                wallet_with_db
                    .wallet
                    .apply_unconfirmed_txs([(batch_tx.clone(), seen_at)]);
            }
            if confirm_conflict {
                apply_next_block(&mut wallet_with_db.wallet, vec![conflicting_tx.clone()]);
            } else {
                wallet_with_db
                    .wallet
                    .apply_unconfirmed_txs([(conflicting_tx.clone(), seen_at)]);
            }
            wallet_with_db.persist().expect("persist conflict setup");
            (batch_tx, conflicting_tx, op, pre_conflict_tip, seen_at)
        }

        #[allow(clippy::too_many_arguments)]
        async fn store_awaiting_intent(
            backend: &CdkBdk,
            batch_id: Uuid,
            intent_id: Uuid,
            quote_id: &cdk_common::QuoteId,
            txid: bdk_wallet::bitcoin::Txid,
            vout: u32,
            amount_sat: u64,
            fee_sat: u64,
        ) {
            use crate::send::payment_intent::record::{SendIntentRecord, SendIntentState};
            use crate::types::{PaymentMetadata, PaymentTier};

            backend
                .storage
                .create_send_intent_if_absent(&SendIntentRecord {
                    intent_id,
                    quote_id: quote_id.to_string(),
                    address: TEST_RECIPIENT_ADDR.to_string(),
                    amount_sat,
                    max_fee_amount_sat: 5_000,
                    tier: PaymentTier::Immediate,
                    metadata: PaymentMetadata::default(),
                    state: SendIntentState::AwaitingConfirmation {
                        batch_id,
                        txid: txid.to_string(),
                        outpoint: format!("{txid}:{vout}"),
                        fee_contribution_sat: fee_sat,
                        created_at: 1_700_000_000,
                    },
                })
                .await
                .expect("store awaiting intent");
        }

        async fn store_conflict_batch(
            backend: &CdkBdk,
            batch_id: Uuid,
            tx: &super::Transaction,
            assignments: Vec<BatchOutputAssignment>,
            fee_sat: u64,
        ) {
            backend
                .storage
                .store_send_batch(&SendBatchRecord {
                    batch_id,
                    state: SendBatchState::Broadcast {
                        txid: tx.compute_txid().to_string(),
                        tx_bytes: consensus::serialize(tx),
                        assignments,
                        fee_sat,
                    },
                })
                .await
                .expect("store broadcast batch");
        }

        async fn store_single_intent_batch(
            backend: &CdkBdk,
            tx: &super::Transaction,
            amount_sat: u64,
            fee_sat: u64,
        ) -> (Uuid, Uuid, cdk_common::QuoteId) {
            let batch_id = Uuid::new_v4();
            let intent_id = Uuid::new_v4();
            let quote_id = cdk_common::QuoteId::new();
            store_awaiting_intent(
                backend,
                batch_id,
                intent_id,
                &quote_id,
                tx.compute_txid(),
                0,
                amount_sat,
                fee_sat,
            )
            .await;
            store_conflict_batch(
                backend,
                batch_id,
                tx,
                vec![BatchOutputAssignment {
                    intent_id,
                    vout: 0,
                    fee_contribution_sat: fee_sat,
                }],
                fee_sat,
            )
            .await;
            (batch_id, intent_id, quote_id)
        }

        async fn spawn_esplora_response_server(
            status_line: &'static str,
            response_body: &'static str,
        ) -> (
            String,
            Arc<tokio::sync::Mutex<Vec<String>>>,
            tokio::task::JoinHandle<()>,
        ) {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::TcpListener;

            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock esplora");
            let addr = listener.local_addr().expect("addr");
            let broadcasts = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
            let broadcasts_clone = Arc::clone(&broadcasts);
            let server = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let rec = Arc::clone(&broadcasts_clone);
                    tokio::spawn(async move {
                        let mut raw = Vec::new();
                        let mut chunk = [0u8; 2048];
                        let header_end = loop {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => {
                                    raw.extend_from_slice(&chunk[..n]);
                                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        break pos + 4;
                                    }
                                }
                            }
                        };
                        let header_str = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                        let content_length: usize = header_str
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        while raw.len() < header_end + content_length {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => raw.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let body =
                            String::from_utf8_lossy(&raw[header_end..header_end + content_length])
                                .into_owned();
                        rec.lock().await.push(body);
                        let resp = format!(
                            "HTTP/1.1 {status_line}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            response_body.len(),
                            response_body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    });
                }
            });
            (format!("http://{addr}"), broadcasts, server)
        }

        async fn spawn_recording_esplora_server() -> (
            String,
            Arc<tokio::sync::Mutex<Vec<String>>>,
            tokio::task::JoinHandle<()>,
        ) {
            spawn_esplora_response_server("200 OK", TEST_TXID).await
        }

        async fn next_payment_failed<S>(events: &mut S) -> (cdk_common::QuoteId, String)
        where
            S: futures::Stream<Item = cdk_common::payment::Event> + Unpin,
        {
            use futures::StreamExt;

            let ev = tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .expect("PaymentFailed event arrived")
                .expect("stream open");
            let cdk_common::payment::Event::PaymentFailed { quote_id, reason } = ev else {
                panic!("expected PaymentFailed, got {ev:?}");
            };
            (quote_id, reason)
        }

        #[tokio::test]
        async fn reconcile_conflicted_batches_fails_intents_and_frees_co_spent_utxos() {
            use cdk_common::payment::{MintPayment, PaymentIdentifier};
            use cdk_common::MeltQuoteState;

            let (backend, tmp) = build_test_instance_with_confs(1).await;
            let batch_seen_at = crate::util::unix_now();
            let (ops, _) = fund_confirmed_utxos(&backend, &[30_000, 40_000]).await;
            let (outpoint_1, outpoint_2) = (ops[0], ops[1]);
            let batch_tx = make_tx(&[outpoint_1, outpoint_2], &[(65_000, ScriptBuf::new())]);
            let conflicting_tx = make_tx(&[outpoint_1], &[(28_000, ScriptBuf::new())]);
            {
                let mut wallet_with_db = backend.wallet_with_db.lock().await;
                wallet_with_db
                    .wallet
                    .apply_unconfirmed_txs([(batch_tx.clone(), batch_seen_at)]);
                apply_next_block(&mut wallet_with_db.wallet, vec![conflicting_tx]);
                wallet_with_db.persist().expect("persist wallet");
            }

            let batch_txid = batch_tx.compute_txid();
            let (batch_id, _, quote_id) =
                store_single_intent_batch(&backend, &batch_tx, 65_000, 5_000).await;

            let mut events = backend
                .wait_payment_event()
                .await
                .expect("subscribe to payment events");
            backend
                .reconcile_conflicted_batches()
                .await
                .expect("reconcile conflicted batches");

            let status = backend
                .check_outgoing_payment(&PaymentIdentifier::QuoteId(quote_id.clone()))
                .await
                .expect("check outgoing payment");
            assert_eq!(status.status, MeltQuoteState::Failed);
            assert!(backend
                .storage
                .get_send_batch(&batch_id)
                .await
                .unwrap()
                .is_none());
            assert!(backend
                .storage
                .get_quote_id_by_send_outpoint(&format!("{batch_txid}:0"))
                .await
                .unwrap()
                .is_none());
            assert_eq!(
                backend
                    .storage
                    .get_failed_send_attempts_by_quote_id(&quote_id.to_string())
                    .await
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(next_payment_failed(&mut events).await.0, quote_id);

            {
                let wallet_with_db = backend.wallet_with_db.lock().await;
                let unspent: Vec<_> = wallet_with_db
                    .wallet
                    .list_unspent()
                    .map(|utxo| utxo.outpoint)
                    .collect();
                assert!(!unspent.contains(&outpoint_1));
                assert!(
                    unspent.contains(&outpoint_2),
                    "co-spent UTXO must become unspent again once dead batch is evicted"
                );
            }

            // Reopen SQLite wallet and verify the eviction marker was persisted.
            drop(backend);
            let mut db = bdk_wallet::rusqlite::Connection::open(
                tmp.path().join("bdk_wallet/bdk_wallet.sqlite"),
            )
            .expect("reopen bdk sqlite");
            let reloaded = bdk_wallet::Wallet::load()
                .load_wallet(&mut db)
                .expect("reload bdk wallet")
                .expect("wallet exists");
            assert!(
                reloaded
                    .tx_graph()
                    .get_last_evicted(batch_txid)
                    .is_some_and(|evicted_at| evicted_at > batch_seen_at),
                "eviction timestamp must be persisted for conflicted batch tx"
            );
        }

        #[tokio::test]
        async fn reconcile_conflicted_batches_waits_for_required_conflict_confirmations() {
            use crate::send::payment_intent::record::SendIntentState;

            let (url, broadcasts, server) = spawn_recording_esplora_server().await;
            let (backend, _tmp) = build_conflict_instance_with_esplora(url, 2).await;
            let (batch_tx, conflicting_tx, _, _, _) =
                setup_single_input_conflict(&backend, false, false).await;
            let (batch_id, intent_id, _) =
                store_single_intent_batch(&backend, &batch_tx, 25_000, 500).await;

            // 0 confirmations -> must NOT fail batch.
            backend.reconcile_conflicted_batches().await.unwrap();
            assert!(matches!(
                backend
                    .storage
                    .get_send_intent(&intent_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                SendIntentState::AwaitingConfirmation { .. }
            ));

            // 1 confirmation (< num_confs = 2) -> must not fail AND must not rebroadcast.
            {
                let mut wallet_with_db = backend.wallet_with_db.lock().await;
                apply_next_block(&mut wallet_with_db.wallet, vec![conflicting_tx]);
                wallet_with_db.persist().expect("persist block");
            }
            backend.reconcile_conflicted_batches().await.unwrap();
            backend
                .rebroadcast_stuck_batches(&CancellationToken::new())
                .await
                .unwrap();
            assert!(broadcasts.lock().await.is_empty());
            assert!(matches!(
                backend
                    .storage
                    .get_send_intent(&intent_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                SendIntentState::AwaitingConfirmation { .. }
            ));

            // 2 confirmations (== num_confs = 2) -> must now fail and delete batch.
            {
                let mut wallet_with_db = backend.wallet_with_db.lock().await;
                apply_next_block(&mut wallet_with_db.wallet, Vec::new());
                wallet_with_db.persist().expect("persist second block");
            }
            backend.reconcile_conflicted_batches().await.unwrap();
            assert!(matches!(
                backend
                    .storage
                    .get_send_intent(&intent_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                SendIntentState::Failed { .. }
            ));
            assert!(backend
                .storage
                .get_send_batch(&batch_id)
                .await
                .unwrap()
                .is_none());
            server.abort();
        }

        /// If conflict reconciliation fails a `Batched` intent concurrently
        /// before `mark_broadcast`, `mark_broadcast` must refuse to overwrite
        /// `Failed` back to `AwaitingConfirmation` or restore the outpoint index.
        #[tokio::test]
        async fn mark_broadcast_does_not_overwrite_concurrent_conflict_failure() {
            use cdk_common::QuoteId;

            use crate::send::payment_intent::record::SendIntentState;
            use crate::send::payment_intent::SendIntent;
            use crate::types::{PaymentMetadata, PaymentTier};

            let (backend, _tmp) = build_test_instance_with_confs(1).await;
            let (batch_tx, _, _, _, _) = setup_single_input_conflict(&backend, false, true).await;

            let batch_id = Uuid::new_v4();
            let batch_txid = batch_tx.compute_txid();
            let outpoint = format!("{batch_txid}:0");

            let batched = SendIntent::new(
                &backend.storage,
                QuoteId::new().to_string(),
                TEST_RECIPIENT_ADDR.to_string(),
                25_000,
                5_000,
                PaymentTier::Immediate,
                PaymentMetadata::default(),
            )
            .await
            .unwrap()
            .assign_to_batch(&backend.storage, batch_id)
            .await
            .unwrap();
            let intent_id = batched.intent_id;

            store_conflict_batch(
                &backend,
                batch_id,
                &batch_tx,
                vec![BatchOutputAssignment {
                    intent_id,
                    vout: 0,
                    fee_contribution_sat: 500,
                }],
                500,
            )
            .await;

            backend.reconcile_conflicted_batches().await.unwrap();

            let err = batched
                .mark_broadcast(
                    &backend.storage,
                    batch_txid.to_string(),
                    outpoint.clone(),
                    500,
                )
                .await
                .expect_err("stale mark_broadcast must not overwrite Failed intent");
            assert!(matches!(err, crate::error::Error::Wallet(_)));
            assert!(matches!(
                backend
                    .storage
                    .get_send_intent(&intent_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                SendIntentState::Failed { .. }
            ));
            assert!(backend
                .storage
                .get_quote_id_by_send_outpoint(&outpoint)
                .await
                .unwrap()
                .is_none());
        }

        /// Conflict retirement must be atomic across both KV storage failures
        /// and BDK wallet persist failures (rolling back all intents and
        /// emitting zero events on failure), and once retired a reorg or
        /// restart must never rebroadcast the dead batch.
        #[tokio::test]
        async fn fail_conflicted_batch_is_atomic_across_storage_and_wallet_failures() {
            use std::sync::atomic::{AtomicBool, Ordering};

            use cdk_common::payment::MintPayment;
            use cdk_common::QuoteId;
            use futures::StreamExt;

            use crate::send::payment_intent::record::SendIntentState;
            use crate::storage::SEND_BATCH_NAMESPACE;

            let (url, broadcasts, server) = spawn_recording_esplora_server().await;
            let fail_remove = Arc::new(AtomicBool::new(true));
            let kv = Arc::new(FaultInjectingKv {
                inner: Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()),
                fail_remove: Some((SEND_BATCH_NAMESPACE, Arc::clone(&fail_remove))),
            });
            let (backend, tmp) = build_test_instance_full(
                ChainSource::Esplora(EsploraConfig {
                    url,
                    parallel_requests: 1,
                }),
                kv,
                1,
            )
            .await;

            let (ops, pre_conflict_tip) = fund_confirmed_utxos(&backend, &[60_000]).await;
            let op = ops[0];
            let seen_at = crate::util::unix_now();
            let batch_tx = make_tx(
                &[op],
                &[(25_000, ScriptBuf::new()), (25_000, ScriptBuf::new())],
            );
            let conflicting_tx = make_tx(&[op], &[(55_000, ScriptBuf::new())]);
            {
                let mut wallet_with_db = backend.wallet_with_db.lock().await;
                wallet_with_db
                    .wallet
                    .apply_unconfirmed_txs([(batch_tx.clone(), seen_at)]);
                apply_next_block(&mut wallet_with_db.wallet, vec![conflicting_tx]);
                wallet_with_db.persist().expect("persist wallet");
            }

            let batch_id = Uuid::new_v4();
            let batch_txid = batch_tx.compute_txid();
            let (intent_1, intent_2) = (Uuid::new_v4(), Uuid::new_v4());
            let (quote_1, quote_2) = (QuoteId::new(), QuoteId::new());
            for (intent_id, quote_id, vout) in
                [(intent_1, &quote_1, 0_u32), (intent_2, &quote_2, 1_u32)]
            {
                store_awaiting_intent(
                    &backend, batch_id, intent_id, quote_id, batch_txid, vout, 25_000, 500,
                )
                .await;
            }
            store_conflict_batch(
                &backend,
                batch_id,
                &batch_tx,
                vec![
                    BatchOutputAssignment {
                        intent_id: intent_1,
                        vout: 0,
                        fee_contribution_sat: 500,
                    },
                    BatchOutputAssignment {
                        intent_id: intent_2,
                        vout: 1,
                        fee_contribution_sat: 500,
                    },
                ],
                1_000,
            )
            .await;

            let mut events = backend.wait_payment_event().await.unwrap();

            // 1. Wallet persist failure preserves batch & intents and emits nothing.
            backend
                .wallet_with_db
                .lock()
                .await
                .db
                .execute_batch("PRAGMA query_only = ON;")
                .unwrap();
            assert!(backend.reconcile_conflicted_batches().await.is_err());
            assert!(
                tokio::time::timeout(Duration::from_millis(40), events.next())
                    .await
                    .is_err()
            );
            assert!(backend
                .storage
                .get_send_batch(&batch_id)
                .await
                .unwrap()
                .is_some());
            backend
                .wallet_with_db
                .lock()
                .await
                .db
                .execute_batch("PRAGMA query_only = OFF;")
                .unwrap();

            // 2. KV batch-delete failure rolls back BOTH intents and emits nothing.
            assert!(backend.reconcile_conflicted_batches().await.is_err());
            assert!(
                tokio::time::timeout(Duration::from_millis(40), events.next())
                    .await
                    .is_err()
            );
            for intent_id in [intent_1, intent_2] {
                assert!(matches!(
                    backend
                        .storage
                        .get_send_intent(&intent_id)
                        .await
                        .unwrap()
                        .unwrap()
                        .state,
                    SendIntentState::AwaitingConfirmation { .. }
                ));
            }
            assert!(backend
                .storage
                .get_send_batch(&batch_id)
                .await
                .unwrap()
                .is_some());

            // 3. Clearing the fault retires atomically, persists eviction, and emits both events.
            fail_remove.store(false, Ordering::SeqCst);
            backend.reconcile_conflicted_batches().await.unwrap();
            assert!(backend
                .storage
                .get_send_batch(&batch_id)
                .await
                .unwrap()
                .is_none());
            let emitted = std::collections::HashSet::from([
                next_payment_failed(&mut events).await.0,
                next_payment_failed(&mut events).await.0,
            ]);
            assert_eq!(emitted, std::collections::HashSet::from([quote_1, quote_2]));

            // 4. Subsequent reorg/recovery must never rebroadcast the retired batch.
            apply_reorg_empty_block(&backend, pre_conflict_tip, 9999).await;
            backend
                .rebroadcast_stuck_batches(&CancellationToken::new())
                .await
                .unwrap();
            backend.recover_send_saga().await.unwrap();
            assert!(broadcasts.lock().await.is_empty());

            drop(backend);
            let mut db = bdk_wallet::rusqlite::Connection::open(
                tmp.path().join("bdk_wallet/bdk_wallet.sqlite"),
            )
            .unwrap();
            let reloaded = bdk_wallet::Wallet::load()
                .load_wallet(&mut db)
                .unwrap()
                .unwrap();
            assert!(reloaded
                .tx_graph()
                .get_last_evicted(batch_txid)
                .is_some_and(|evicted_at| evicted_at > seen_at));
            server.abort();
        }

        /// Startup recovery must defer cached confirmed conflicts (for both
        /// `Broadcast` and `Signed` batches) without terminally failing or
        /// broadcasting, and post-reorg rebroadcast submits the deferred batch.
        #[tokio::test]
        async fn recover_send_saga_defers_cached_conflicts_and_rebroadcasts_after_reorg() {
            use crate::send::payment_intent::record::{SendIntentRecord, SendIntentState};
            use crate::types::{PaymentMetadata, PaymentTier};

            for (is_signed, nonce) in [(false, 8888_u32), (true, 7777)] {
                let (url, broadcasts, server) = spawn_recording_esplora_server().await;
                let (backend, _tmp) = build_conflict_instance_with_esplora(url, 2).await;
                let (batch_tx, _, _, pre_conflict_tip, _) =
                    setup_single_input_conflict(&backend, true, true).await;

                let batch_id = Uuid::new_v4();
                let intent_id = Uuid::new_v4();
                if is_signed {
                    backend
                        .storage
                        .create_send_intent_if_absent(&SendIntentRecord {
                            intent_id,
                            quote_id: cdk_common::QuoteId::new().to_string(),
                            address: TEST_RECIPIENT_ADDR.to_string(),
                            amount_sat: 25_000,
                            max_fee_amount_sat: 5_000,
                            tier: PaymentTier::Immediate,
                            metadata: PaymentMetadata::default(),
                            state: SendIntentState::Batched {
                                batch_id,
                                created_at: 1_700_000_000,
                            },
                        })
                        .await
                        .unwrap();
                    backend
                        .storage
                        .store_send_batch(&SendBatchRecord {
                            batch_id,
                            state: SendBatchState::Signed {
                                tx_bytes: consensus::serialize(&batch_tx),
                                assignments: vec![BatchOutputAssignment {
                                    intent_id,
                                    vout: 0,
                                    fee_contribution_sat: 500,
                                }],
                                fee_sat: 500,
                            },
                        })
                        .await
                        .unwrap();
                } else {
                    store_conflict_batch(
                        &backend,
                        batch_id,
                        &batch_tx,
                        vec![BatchOutputAssignment {
                            intent_id,
                            vout: 0,
                            fee_contribution_sat: 500,
                        }],
                        500,
                    )
                    .await;
                }

                // Startup recovery defers cached conflict without broadcasting.
                backend.recover_send_saga().await.unwrap();
                assert!(broadcasts.lock().await.is_empty());

                // Below num_confs, reconcile + rebroadcast stay silent while conflict stands.
                backend.reconcile_conflicted_batches().await.unwrap();
                backend
                    .rebroadcast_stuck_batches(&CancellationToken::new())
                    .await
                    .unwrap();
                assert!(broadcasts.lock().await.is_empty());

                // Reorg clears the conflict; post-reorg rebroadcast submits the deferred batch.
                apply_reorg_empty_block(&backend, pre_conflict_tip, nonce).await;
                backend.reconcile_conflicted_batches().await.unwrap();
                backend
                    .rebroadcast_stuck_batches(&CancellationToken::new())
                    .await
                    .unwrap();

                let recorded = broadcasts.lock().await;
                assert_eq!(recorded.len(), 1);
                assert_eq!(recorded[0], consensus::encode::serialize_hex(&batch_tx));
                server.abort();
            }
        }

        /// A deterministically rejected recovery or deferred rebroadcast must
        /// back off between attempts.
        #[tokio::test]
        async fn rejected_recovery_and_rebroadcast_back_off() {
            let (url, broadcasts, server) = spawn_esplora_response_server(
                "400 Bad Request",
                "sendrawtransaction RPC error: dust",
            )
            .await;
            let (backend, _tmp) = build_conflict_instance_with_esplora(url, 1).await;
            let (ops, _) = fund_confirmed_utxos(&backend, &[30_000]).await;
            let batch_tx = make_tx(&[ops[0]], &[(25_000, ScriptBuf::new())]);
            let (batch_id, _, _) =
                store_single_intent_batch(&backend, &batch_tx, 25_000, 500).await;

            // 1. Recovery rejection suppresses immediate retries.
            backend.recover_send_saga().await.unwrap();
            assert_eq!(broadcasts.lock().await.len(), 1);
            assert!(backend
                .rebroadcast_after
                .lock()
                .await
                .contains_key(&batch_id));
            backend
                .rebroadcast_stuck_batches(&CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(broadcasts.lock().await.len(), 1);

            // 2. After expiry a second rejection renews the delay.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(301)).await;
            tokio::time::resume();
            backend
                .rebroadcast_stuck_batches(&CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(broadcasts.lock().await.len(), 2);
            assert!(backend
                .rebroadcast_after
                .lock()
                .await
                .contains_key(&batch_id));
            backend
                .rebroadcast_stuck_batches(&CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(broadcasts.lock().await.len(), 2);
            server.abort();
        }

        /// Conflict retirement must serialize against an in-flight live
        /// `build_sign_broadcast_batch` broadcast via the per-batch lifecycle
        /// lock, never exposing `PaymentFailed` while the live broadcast is
        /// still in progress.
        #[tokio::test]
        async fn live_broadcast_and_conflict_retirement_are_serialized_by_batch_lock() {
            use cdk_common::payment::MintPayment;
            use cdk_common::QuoteId;
            use futures::StreamExt;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::TcpListener;

            use crate::send::payment_intent::SendIntent;
            use crate::types::{PaymentMetadata, PaymentTier};

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let server = tokio::spawn(async move {
                let (mut entered_tx, mut release_rx) = (Some(entered_tx), Some(release_rx));
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /fee-estimates") {
                        let body = r#"{"1":2.0}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if req.starts_with("POST /tx") {
                        if let Some(tx) = entered_tx.take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release_rx.take() {
                            let _ = rx.await;
                        }
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                            )
                            .await;
                        break;
                    }
                }
            });

            let (backend, _tmp) =
                build_conflict_instance_with_esplora(format!("http://{addr}"), 1).await;
            let backend = Arc::new(backend);
            let (ops, _) = fund_confirmed_utxos(&backend, &[100_000]).await;
            let quote_id = QuoteId::new();
            let pending = SendIntent::new(
                &backend.storage,
                quote_id.to_string(),
                TEST_RECIPIENT_ADDR.to_string(),
                25_000,
                10_000,
                PaymentTier::Immediate,
                PaymentMetadata::default(),
            )
            .await
            .unwrap();

            let mut events = backend.wait_payment_event().await.unwrap();
            let live_backend = Arc::clone(&backend);
            let live_handle = tokio::spawn(async move {
                live_backend.build_sign_broadcast_batch(vec![pending]).await
            });
            entered_rx.await.unwrap();

            {
                let mut wallet_with_db = backend.wallet_with_db.lock().await;
                let conflicting = make_tx(&[ops[0]], &[(95_000, ScriptBuf::new())]);
                apply_next_block(&mut wallet_with_db.wallet, vec![conflicting]);
                wallet_with_db.persist().unwrap();
            }

            let recon_backend = Arc::clone(&backend);
            let recon_handle =
                tokio::spawn(async move { recon_backend.reconcile_conflicted_batches().await });

            assert!(
                tokio::time::timeout(Duration::from_millis(120), events.next())
                    .await
                    .is_err()
            );
            assert!(!recon_handle.is_finished());

            let _ = release_tx.send(());
            live_handle.await.unwrap().unwrap();
            recon_handle.await.unwrap().unwrap();
            assert_eq!(next_payment_failed(&mut events).await.0, quote_id);
            server.abort();
        }

        /// Both descendant batches spending conflicted unconfirmed change AND
        /// non-wallet-relevant confirmed replacements (excluded by
        /// `Wallet::transactions()`) must be detected via `tx_graph()` and
        /// retired.
        #[tokio::test]
        async fn reconcile_conflicted_batches_detects_descendant_and_non_wallet_relevant_conflicts()
        {
            use bdk_wallet::bitcoin::hashes::Hash as _;
            use bdk_wallet::bitcoin::{OutPoint, Txid};
            use bdk_wallet::KeychainKind;
            use cdk_common::payment::MintPayment;

            use crate::send::payment_intent::record::SendIntentState;

            // 1. Descendant batch spending unconfirmed change from a conflicted parent.
            {
                let (backend, _tmp) = build_test_instance_with_confs(1).await;
                let (ops, _) = fund_confirmed_utxos(&backend, &[100_000]).await;
                let (parent_tx, child_tx) = {
                    let mut wallet_with_db = backend.wallet_with_db.lock().await;
                    let change_script = wallet_with_db
                        .wallet
                        .reveal_next_address(KeychainKind::Internal)
                        .address
                        .script_pubkey();
                    let parent_tx = make_tx(
                        &[ops[0]],
                        &[(25_000, ScriptBuf::new()), (70_000, change_script)],
                    );
                    let child_tx = make_tx(
                        &[OutPoint::new(parent_tx.compute_txid(), 1)],
                        &[(65_000, ScriptBuf::new())],
                    );
                    let conflicting = make_tx(&[ops[0]], &[(95_000, ScriptBuf::new())]);
                    let now = crate::util::unix_now();
                    wallet_with_db.wallet.apply_unconfirmed_txs([
                        (parent_tx.clone(), now),
                        (child_tx.clone(), now + 1),
                    ]);
                    apply_next_block(&mut wallet_with_db.wallet, vec![conflicting]);
                    wallet_with_db.persist().unwrap();
                    (parent_tx, child_tx)
                };

                let (parent_batch_id, parent_intent_id, parent_quote) =
                    store_single_intent_batch(&backend, &parent_tx, 25_000, 500).await;
                let (child_batch_id, child_intent_id, child_quote) =
                    store_single_intent_batch(&backend, &child_tx, 25_000, 500).await;

                let mut events = backend.wait_payment_event().await.unwrap();
                backend.reconcile_conflicted_batches().await.unwrap();

                for (batch_id, intent_id) in [
                    (parent_batch_id, parent_intent_id),
                    (child_batch_id, child_intent_id),
                ] {
                    assert!(backend
                        .storage
                        .get_send_batch(&batch_id)
                        .await
                        .unwrap()
                        .is_none());
                    assert!(matches!(
                        backend
                            .storage
                            .get_send_intent(&intent_id)
                            .await
                            .unwrap()
                            .unwrap()
                            .state,
                        SendIntentState::Failed { .. }
                    ));
                }
                let emitted = std::collections::HashSet::from([
                    next_payment_failed(&mut events).await.0,
                    next_payment_failed(&mut events).await.0,
                ]);
                assert_eq!(
                    emitted,
                    std::collections::HashSet::from([parent_quote, child_quote])
                );
            }

            // 2. Non-wallet-relevant confirmed replacement excluded by Wallet::transactions().
            {
                let (backend, _tmp) = build_test_instance_with_confs(1).await;
                let (batch_tx, replacement_txid) = {
                    let mut wallet_with_db = backend.wallet_with_db.lock().await;
                    let wallet_script = wallet_with_db
                        .wallet
                        .reveal_next_address(KeychainKind::External)
                        .address
                        .script_pubkey();
                    let external_op = OutPoint::new(Txid::from_slice(&[0x77; 32]).unwrap(), 0);
                    let unconfirmed_parent = make_tx(&[external_op], &[(50_000, wallet_script)]);
                    let batch_tx = make_tx(
                        &[OutPoint::new(unconfirmed_parent.compute_txid(), 0)],
                        &[(45_000, ScriptBuf::new())],
                    );
                    let replacement = make_tx(
                        &[external_op],
                        &[(49_000, ScriptBuf::from_bytes(vec![0x6a, 0x04, 1, 2, 3, 4]))],
                    );
                    let replacement_txid = replacement.compute_txid();
                    let now = crate::util::unix_now();
                    wallet_with_db.wallet.apply_unconfirmed_txs([
                        (unconfirmed_parent, now),
                        (batch_tx.clone(), now + 1),
                    ]);

                    let tip = wallet_with_db.wallet.latest_checkpoint().block_id();
                    let next_height = tip.height + 1;
                    let mut block = bdk_wallet::bitcoin::constants::genesis_block(Network::Regtest);
                    block.header.prev_blockhash = tip.hash;
                    block.header.nonce = tip.height + 555;
                    block.txdata = vec![replacement.clone()];
                    if let Some(merkle_root) = block.compute_merkle_root() {
                        block.header.merkle_root = merkle_root;
                    }
                    let anchor = bdk_wallet::chain::ConfirmationBlockTime {
                        block_id: bdk_wallet::chain::BlockId {
                            height: next_height,
                            hash: block.block_hash(),
                        },
                        confirmation_time: now + 600,
                    };
                    let mut tx_update = bdk_wallet::chain::TxUpdate::default();
                    tx_update.txs.push(Arc::new(replacement));
                    tx_update.anchors.insert((anchor, replacement_txid));
                    wallet_with_db
                        .wallet
                        .apply_block(&block, next_height)
                        .unwrap();
                    wallet_with_db
                        .wallet
                        .apply_update(bdk_wallet::Update {
                            tx_update,
                            ..Default::default()
                        })
                        .unwrap();
                    wallet_with_db.persist().unwrap();

                    assert!(!wallet_with_db
                        .wallet
                        .transactions()
                        .any(|t| t.tx_node.txid == replacement_txid));
                    (batch_tx, replacement_txid)
                };

                let (batch_id, _, quote_id) =
                    store_single_intent_batch(&backend, &batch_tx, 45_000, 500).await;
                let mut events = backend.wait_payment_event().await.unwrap();
                backend.reconcile_conflicted_batches().await.unwrap();

                assert!(backend
                    .storage
                    .get_send_batch(&batch_id)
                    .await
                    .unwrap()
                    .is_none());
                let (emitted, reason) = next_payment_failed(&mut events).await;
                assert_eq!(emitted, quote_id);
                assert!(reason.contains(&replacement_txid.to_string()));
            }
        }

        /// `PaymentFailed` events emitted before subscriber attachment (including
        /// expired intents and >1,024 startup backlogs) must survive cancel +
        /// resubscribe and bursts without loss, and `cleanup_completed_batches`
        /// must prune completed batch lifecycle locks.
        #[tokio::test]
        async fn payment_failed_buffering_resubscribe_and_lock_pruning() {
            use cdk_common::payment::MintPayment;
            use cdk_common::QuoteId;
            use futures::StreamExt;

            use crate::send::payment_intent::record::{SendIntentRecord, SendIntentState};
            use crate::types::{PaymentMetadata, PaymentTier};

            let (backend, _tmp) = build_test_instance_with_confs(1).await;

            // 1. Expired pending intent commits Failed and buffers before subscribe.
            let expired_intent_id = Uuid::new_v4();
            let expired_quote = QuoteId::new();
            backend
                .storage
                .create_send_intent_if_absent(&SendIntentRecord {
                    intent_id: expired_intent_id,
                    quote_id: expired_quote.to_string(),
                    address: TEST_RECIPIENT_ADDR.to_string(),
                    amount_sat: 25_000,
                    max_fee_amount_sat: 5_000,
                    tier: PaymentTier::Immediate,
                    metadata: PaymentMetadata::default(),
                    state: SendIntentState::Pending { created_at: 1 },
                })
                .await
                .unwrap();
            backend.process_ready_intents().await.unwrap();
            assert!(matches!(
                backend
                    .storage
                    .get_send_intent(&expired_intent_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                SendIntentState::Failed { .. }
            ));

            // 2. >1,024 pre-subscribe backlog + cancel/resubscribe + burst.
            let pre_quotes: Vec<QuoteId> = (0..1_100).map(|_| QuoteId::new()).collect();
            let burst_quotes: Vec<QuoteId> = (0..500).map(|_| QuoteId::new()).collect();
            for q in &pre_quotes {
                backend.emit_payment_failed(q.clone(), "startup backlog".to_string());
            }

            let mut expected = vec![expired_quote];
            expected.extend(pre_quotes);
            expected.extend(burst_quotes.clone());

            let mut delivered = Vec::with_capacity(expected.len());
            let mut sub1 = backend.wait_payment_event().await.unwrap();
            for _ in 0..50 {
                delivered.push(next_payment_failed(&mut sub1).await.0);
            }
            backend.cancel_payment_event_stream();
            assert!(tokio::time::timeout(Duration::from_secs(1), sub1.next())
                .await
                .unwrap()
                .is_none());
            drop(sub1);

            for q in &burst_quotes[..250] {
                backend.emit_payment_failed(q.clone(), "burst before sub2".to_string());
            }
            let mut sub2 = backend.wait_payment_event().await.unwrap();
            for q in &burst_quotes[250..] {
                backend.emit_payment_failed(q.clone(), "burst after sub2".to_string());
            }
            for _ in 50..expected.len() {
                delivered.push(next_payment_failed(&mut sub2).await.0);
            }
            assert_eq!(delivered, expected);

            // 3. Completed batch cleanup prunes its lifecycle lock entry.
            let completed_batch_id = Uuid::new_v4();
            let _ = backend.batch_lifecycle_lock(completed_batch_id).await;
            assert!(backend
                .batch_lifecycle_locks
                .lock()
                .await
                .contains_key(&completed_batch_id));
            backend
                .storage
                .store_send_batch(&SendBatchRecord {
                    batch_id: completed_batch_id,
                    state: SendBatchState::Broadcast {
                        txid: TEST_TXID.to_string(),
                        tx_bytes: valid_tx_bytes(),
                        assignments: vec![BatchOutputAssignment {
                            intent_id: Uuid::new_v4(),
                            vout: 0,
                            fee_contribution_sat: 500,
                        }],
                        fee_sat: 500,
                    },
                })
                .await
                .unwrap();
            backend.cleanup_completed_batches().await.unwrap();
            assert!(!backend
                .batch_lifecycle_locks
                .lock()
                .await
                .contains_key(&completed_batch_id));
        }
    }

    // ── reserved_batch_inputs ────────────────────────────────────────

    mod reserved_inputs {
        use std::str::FromStr;
        use std::sync::Arc;

        use bdk_wallet::bitcoin::hashes::Hash as _;
        use bdk_wallet::bitcoin::{
            consensus, OutPoint, Sequence, Transaction, TxIn, TxOut, Txid, Witness,
        };
        use bdk_wallet::keys::bip39::Mnemonic;
        use bdk_wallet::KeychainKind;
        use cdk_common::common::FeeReserve;
        use cdk_common::{Amount, CurrencyUnit};
        use uuid::Uuid;

        use super::{
            collect_reserved_batch_inputs, BtcAmount, LockTime, Network, ScriptBuf, Version, ADDR_A,
        };
        use crate::error::Error;
        use crate::send::batch_transaction::record::{
            BatchOutputAssignment, SendBatchRecord, SendBatchState,
        };
        use crate::send::payment_intent::record::SendIntentState;
        use crate::send::payment_intent::SendIntent;
        use crate::types::{BatchConfig, FeeEstimationConfig, PaymentMetadata, PaymentTier};
        use crate::{CdkBdk, ChainSource, EsploraConfig};

        async fn build_test_backend(quote_max_input_count: usize) -> (CdkBdk, tempfile::TempDir) {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mnemonic = Mnemonic::from_str(
                "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
            )
            .expect("mnemonic");
            let kv = cdk_sqlite::mint::memory::empty()
                .await
                .expect("in-memory kv store");
            let chain_source = ChainSource::Esplora(EsploraConfig {
                url: "http://127.0.0.1:1".to_string(),
                parallel_requests: 1,
            });
            let fee_reserve = FeeReserve {
                min_fee_reserve: Amount::new(1, CurrencyUnit::Sat).into(),
                percent_fee_reserve: 0.02,
            };
            let batch_config = BatchConfig {
                fee_estimation: FeeEstimationConfig {
                    quote_max_input_count,
                    ..FeeEstimationConfig::default()
                },
                ..BatchConfig::default()
            };

            let backend = CdkBdk::new(
                mnemonic,
                Network::Regtest,
                chain_source,
                tmp.path().to_string_lossy().into_owned(),
                fee_reserve,
                Arc::new(kv),
                Some(batch_config),
                1,
                0,
                546,
                60,
                Some(5),
                None,
            )
            .expect("build CdkBdk test instance");

            (backend, tmp)
        }

        async fn fund_wallet_utxo(backend: &CdkBdk, amount_sat: u64, nonce: u32) -> OutPoint {
            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            let script = wallet_with_db
                .wallet
                .reveal_next_address(KeychainKind::External)
                .address
                .script_pubkey();
            let tx = Transaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: vec![TxIn {
                    previous_output: OutPoint::new(Txid::all_zeros(), nonce),
                    script_sig: Default::default(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::new(),
                }],
                output: vec![TxOut {
                    value: BtcAmount::from_sat(amount_sat),
                    script_pubkey: script,
                }],
            };
            let outpoint = OutPoint::new(tx.compute_txid(), 0);
            let tip = wallet_with_db.wallet.latest_checkpoint().block_id();
            let mut block = bdk_wallet::bitcoin::constants::genesis_block(Network::Regtest);
            block.header.prev_blockhash = tip.hash;
            block.txdata = vec![tx];
            block.header.merkle_root = block.compute_merkle_root().expect("merkle root");
            wallet_with_db
                .wallet
                .apply_block_connected_to(&block, tip.height + 1, tip)
                .expect("apply confirmed funding block");
            wallet_with_db.persist().expect("persist funding tx");
            outpoint
        }

        fn spending_tx(inputs: &[OutPoint], output_sat: u64) -> Transaction {
            Transaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: inputs
                    .iter()
                    .copied()
                    .map(|previous_output| TxIn {
                        previous_output,
                        script_sig: Default::default(),
                        sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                        witness: Witness::new(),
                    })
                    .collect(),
                output: vec![TxOut {
                    value: BtcAmount::from_sat(output_sat),
                    script_pubkey: ScriptBuf::new(),
                }],
            }
        }

        #[test]
        fn collect_reserved_batch_inputs_includes_signed_and_broadcast_only() {
            let out_signed = OutPoint::new(Txid::from_byte_array([1; 32]), 0);
            let out_broadcast = OutPoint::new(Txid::from_byte_array([2; 32]), 1);

            let signed_tx = spending_tx(&[out_signed], 10_000);
            let broadcast_tx = spending_tx(&[out_broadcast], 20_000);

            let batches = vec![
                SendBatchRecord {
                    batch_id: Uuid::new_v4(),
                    state: SendBatchState::Built {
                        psbt_bytes: vec![0xff],
                        intent_ids: vec![Uuid::new_v4()],
                    },
                },
                SendBatchRecord {
                    batch_id: Uuid::new_v4(),
                    state: SendBatchState::Signed {
                        tx_bytes: consensus::serialize(&signed_tx),
                        assignments: vec![BatchOutputAssignment {
                            intent_id: Uuid::new_v4(),
                            vout: 0,
                            fee_contribution_sat: 500,
                        }],
                        fee_sat: 500,
                    },
                },
                SendBatchRecord {
                    batch_id: Uuid::new_v4(),
                    state: SendBatchState::Broadcast {
                        txid: broadcast_tx.compute_txid().to_string(),
                        tx_bytes: consensus::serialize(&broadcast_tx),
                        assignments: vec![BatchOutputAssignment {
                            intent_id: Uuid::new_v4(),
                            vout: 0,
                            fee_contribution_sat: 500,
                        }],
                        fee_sat: 500,
                    },
                },
            ];

            let reserved = collect_reserved_batch_inputs(&batches).expect("collect reserved");
            assert_eq!(reserved.len(), 2);
            assert!(reserved.contains(&out_signed));
            assert!(reserved.contains(&out_broadcast));
        }

        #[test]
        fn collect_reserved_batch_inputs_fails_closed_on_corrupted_tx_bytes() {
            let batches = vec![SendBatchRecord {
                batch_id: Uuid::new_v4(),
                state: SendBatchState::Broadcast {
                    txid: Txid::from_byte_array([3; 32]).to_string(),
                    tx_bytes: vec![0xff, 0x00],
                    assignments: vec![],
                    fee_sat: 500,
                },
            }];

            let err = collect_reserved_batch_inputs(&batches)
                .expect_err("corrupted tx_bytes must fail closed");
            assert!(matches!(err, Error::Wallet(_)));
        }

        #[tokio::test]
        async fn build_sign_broadcast_batch_excludes_evicted_broadcast_batch_inputs() {
            let (backend, _tmp) = build_test_backend(5).await;
            let utxo_a = fund_wallet_utxo(&backend, 50_000, 0).await;
            let utxo_b = fund_wallet_utxo(&backend, 50_000, 1).await;

            // Simulate a broadcast batch that spent `utxo_a`, was applied
            // locally, and was then evicted by Esplora/Electrum sync so
            // `utxo_a` reappears in `wallet.list_unspent()`.
            let evicted_tx = spending_tx(&[utxo_a], 40_000);
            let evicted_txid = evicted_tx.compute_txid();
            {
                let mut wallet_with_db = backend.wallet_with_db.lock().await;
                let now = crate::util::unix_now();
                wallet_with_db
                    .wallet
                    .apply_unconfirmed_txs([(evicted_tx.clone(), now)]);
                wallet_with_db
                    .wallet
                    .apply_evicted_txs([(evicted_txid, now.saturating_add(1))]);
                wallet_with_db.persist().expect("persist eviction");

                let unspent: Vec<OutPoint> = wallet_with_db
                    .wallet
                    .list_unspent()
                    .map(|u| u.outpoint)
                    .collect();
                assert!(
                    unspent.contains(&utxo_a),
                    "evicted batch input should be visible in BDK list_unspent"
                );
                assert!(unspent.contains(&utxo_b));
            }

            let existing_batch_id = Uuid::new_v4();
            backend
                .storage
                .store_send_batch(&SendBatchRecord {
                    batch_id: existing_batch_id,
                    state: SendBatchState::Broadcast {
                        txid: evicted_txid.to_string(),
                        tx_bytes: consensus::serialize(&evicted_tx),
                        assignments: vec![BatchOutputAssignment {
                            intent_id: Uuid::new_v4(),
                            vout: 0,
                            fee_contribution_sat: 500,
                        }],
                        fee_sat: 500,
                    },
                })
                .await
                .expect("store existing broadcast batch");

            let intent = SendIntent::new(
                &backend.storage,
                format!("quote-{}", Uuid::new_v4()),
                ADDR_A.to_string(),
                20_000,
                5_000,
                PaymentTier::Immediate,
                PaymentMetadata::default(),
            )
            .await
            .expect("create pending intent");

            // Broadcast itself fails because the test Esplora URL is unreachable,
            // but the batch is built, signed, and persisted in Broadcast state
            // before network send.
            let _ = backend.build_sign_broadcast_batch(vec![intent]).await;

            let batches = backend
                .storage
                .get_all_send_batches()
                .await
                .expect("list batches");
            assert_eq!(batches.len(), 2, "new batch should have been persisted");

            let new_batch = batches
                .iter()
                .find(|b| b.batch_id != existing_batch_id)
                .expect("new batch present");
            let SendBatchState::Broadcast { tx_bytes, .. } = &new_batch.state else {
                panic!("expected Broadcast state, got {:?}", new_batch.state);
            };
            let new_tx: Transaction = consensus::deserialize(tx_bytes).expect("deserialize new tx");
            let selected_inputs: Vec<OutPoint> =
                new_tx.input.iter().map(|i| i.previous_output).collect();

            assert!(
                !selected_inputs.contains(&utxo_a),
                "new batch must not reselect input reserved by evicted Broadcast batch"
            );
            assert_eq!(
                selected_inputs,
                vec![utxo_b],
                "new batch should select the unreserved UTXO"
            );
        }

        #[tokio::test]
        async fn build_sign_broadcast_batch_blocks_evicted_signed_batch_input_until_resolved() {
            let (backend, _tmp) = build_test_backend(5).await;
            let utxo_a = fund_wallet_utxo(&backend, 50_000, 0).await;

            // Store a Signed batch spending `utxo_a` without applying it to
            // BDK's tx graph (equivalent to eviction before rebroadcast).
            let signed_tx = spending_tx(&[utxo_a], 40_000);
            let signed_batch_id = Uuid::new_v4();
            backend
                .storage
                .store_send_batch(&SendBatchRecord {
                    batch_id: signed_batch_id,
                    state: SendBatchState::Signed {
                        tx_bytes: consensus::serialize(&signed_tx),
                        assignments: vec![BatchOutputAssignment {
                            intent_id: Uuid::new_v4(),
                            vout: 0,
                            fee_contribution_sat: 500,
                        }],
                        fee_sat: 500,
                    },
                })
                .await
                .expect("store signed batch");

            let intent1 = SendIntent::new(
                &backend.storage,
                format!("quote-{}", Uuid::new_v4()),
                ADDR_A.to_string(),
                20_000,
                5_000,
                PaymentTier::Immediate,
                PaymentMetadata::default(),
            )
            .await
            .expect("create pending intent");

            let err = backend
                .build_sign_broadcast_batch(vec![intent1])
                .await
                .expect_err("sole UTXO reserved by Signed batch must not be reselected");
            assert!(matches!(err, Error::Wallet(_)));

            let batches = backend
                .storage
                .get_all_send_batches()
                .await
                .expect("list batches");
            assert_eq!(
                batches.len(),
                1,
                "no conflicting second batch may be created"
            );

            // Once the outstanding batch is resolved and removed, the UTXO
            // becomes selectable again.
            backend
                .storage
                .delete_send_batch(&signed_batch_id)
                .await
                .expect("delete resolved batch");

            let intent2 = SendIntent::new(
                &backend.storage,
                format!("quote-{}", Uuid::new_v4()),
                ADDR_A.to_string(),
                20_000,
                5_000,
                PaymentTier::Immediate,
                PaymentMetadata::default(),
            )
            .await
            .expect("create second pending intent");

            let _ = backend.build_sign_broadcast_batch(vec![intent2]).await;

            let batches_after = backend
                .storage
                .get_all_send_batches()
                .await
                .expect("list batches after cleanup");
            assert_eq!(batches_after.len(), 1);
            let SendBatchState::Broadcast { tx_bytes, .. } = &batches_after[0].state else {
                panic!("expected new batch to reach Broadcast state");
            };
            let built_tx: Transaction =
                consensus::deserialize(tx_bytes).expect("deserialize built tx");
            assert_eq!(built_tx.input[0].previous_output, utxo_a);
        }

        #[tokio::test]
        async fn build_sign_broadcast_batch_fails_closed_on_corrupted_batch_without_failing_intent()
        {
            let (backend, _tmp) = build_test_backend(5).await;
            let _utxo_a = fund_wallet_utxo(&backend, 50_000, 0).await;

            backend
                .storage
                .store_send_batch(&SendBatchRecord {
                    batch_id: Uuid::new_v4(),
                    state: SendBatchState::Broadcast {
                        txid: Txid::from_byte_array([9; 32]).to_string(),
                        tx_bytes: vec![0xff],
                        assignments: vec![],
                        fee_sat: 500,
                    },
                })
                .await
                .expect("store corrupted batch");

            let intent = SendIntent::new(
                &backend.storage,
                format!("quote-{}", Uuid::new_v4()),
                ADDR_A.to_string(),
                20_000,
                5_000,
                PaymentTier::Immediate,
                PaymentMetadata::default(),
            )
            .await
            .expect("create pending intent");
            let intent_id = intent.intent_id;

            let err = backend
                .build_sign_broadcast_batch(vec![intent])
                .await
                .expect_err("corrupted outstanding batch must fail closed");
            assert!(matches!(err, Error::Wallet(_)));

            let stored = backend
                .storage
                .get_send_intent(&intent_id)
                .await
                .expect("fetch intent")
                .expect("intent still present");
            assert!(
                matches!(stored.state, SendIntentState::Pending { .. }),
                "pending intent should not be permanently failed on batch reservation error"
            );
        }

        #[tokio::test]
        async fn estimate_onchain_fee_reserve_excludes_reserved_batch_inputs() {
            // Reserved UTXOs must not consume the single available sample slot.
            let (backend, _tmp) = build_test_backend(1).await;
            let utxo_a = fund_wallet_utxo(&backend, 50_000, 0).await;

            let evicted_tx = spending_tx(&[utxo_a], 40_000);
            backend
                .storage
                .store_send_batch(&SendBatchRecord {
                    batch_id: Uuid::new_v4(),
                    state: SendBatchState::Broadcast {
                        txid: evicted_tx.compute_txid().to_string(),
                        tx_bytes: consensus::serialize(&evicted_tx),
                        assignments: vec![BatchOutputAssignment {
                            intent_id: Uuid::new_v4(),
                            vout: 0,
                            fee_contribution_sat: 500,
                        }],
                        fee_sat: 500,
                    },
                })
                .await
                .expect("store broadcast batch");

            let err = backend
                .estimate_onchain_fee_reserve(ADDR_A, 10_000, PaymentTier::Immediate)
                .await
                .expect_err("reserved UTXO should not be counted as spendable for fee quotes");
            assert!(matches!(err, Error::NoSpendableUtxos));

            // Adding a second unreserved UTXO allows fee estimation to succeed
            // even with `quote_max_input_count = 1`.
            let _utxo_b = fund_wallet_utxo(&backend, 60_000, 1).await;
            let estimate = backend
                .estimate_onchain_fee_reserve(ADDR_A, 10_000, PaymentTier::Immediate)
                .await
                .expect("fee estimation should skip reserved UTXO and use unreserved UTXO");
            assert_eq!(estimate.sampled_utxo_count, 1);
            assert_eq!(estimate.selected_input_count, 1);
        }
    }
}
