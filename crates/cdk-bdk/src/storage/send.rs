use std::str::FromStr;

use uuid::Uuid;

use super::{
    outpoint_to_key, BdkStorage, FailedSendAttemptRecord, FinalizedSendIntentRecord, BDK_NAMESPACE,
    FAILED_SEND_ATTEMPT_NAMESPACE, FINALIZED_INTENT_NAMESPACE,
    FINALIZED_SEND_INTENT_QUOTE_ID_NAMESPACE, SEND_BATCH_NAMESPACE, SEND_INTENT_NAMESPACE,
    SEND_INTENT_QUOTE_ID_NAMESPACE, SEND_OUTPOINT_QUOTE_ID_BACKFILL_KEY,
    SEND_OUTPOINT_QUOTE_ID_NAMESPACE, STORAGE_MIGRATION_NAMESPACE,
};
use crate::error::Error;
use crate::send::batch_transaction::record::{SendBatchRecord, SendBatchState};
use crate::send::payment_intent::record::{SendIntentRecord, SendIntentState};

enum FailIntentInTxOutcome {
    Missing,
    Ineligible,
    CasConflict,
    Failed { quote_id: String },
}

async fn fail_intent_in_tx(
    tx: &mut (dyn cdk_common::database::KVStoreTransaction<cdk_common::database::Error>
              + Send
              + Sync),
    intent_id: Uuid,
    expected_batch_id: Option<Uuid>,
    reason: &str,
    failed_at: u64,
) -> Result<FailIntentInTxOutcome, Error> {
    let key = intent_id.to_string();
    let Some(current_bytes) = tx
        .kv_read(BDK_NAMESPACE, SEND_INTENT_NAMESPACE, &key)
        .await
        .map_err(Error::from)?
    else {
        return Ok(FailIntentInTxOutcome::Missing);
    };

    let mut intent: SendIntentRecord = serde_json::from_slice(&current_bytes)?;
    let (created_at, previous_outpoint) = match (&intent.state, expected_batch_id) {
        (SendIntentState::Pending { created_at }, None) => (*created_at, None),
        (
            SendIntentState::Batched {
                batch_id,
                created_at,
            },
            Some(expected),
        ) if *batch_id == expected => (*created_at, None),
        (
            SendIntentState::AwaitingConfirmation {
                batch_id,
                outpoint,
                created_at,
                ..
            },
            Some(expected),
        ) if *batch_id == expected => (*created_at, Some(outpoint.clone())),
        _ => return Ok(FailIntentInTxOutcome::Ineligible),
    };

    intent.state = SendIntentState::Failed {
        reason: reason.to_string(),
        created_at,
        failed_at,
    };
    let serialized_intent = serde_json::to_vec(&intent)?;

    let updated = tx
        .kv_write_if_equals(
            BDK_NAMESPACE,
            SEND_INTENT_NAMESPACE,
            &key,
            &current_bytes,
            &serialized_intent,
        )
        .await
        .map_err(Error::from)?;
    if !updated {
        return Ok(FailIntentInTxOutcome::CasConflict);
    }

    if let Some(outpoint) = previous_outpoint {
        tx.kv_remove(
            BDK_NAMESPACE,
            SEND_OUTPOINT_QUOTE_ID_NAMESPACE,
            &outpoint_to_key(&outpoint),
        )
        .await
        .map_err(Error::from)?;
    }

    let attempt = FailedSendAttemptRecord {
        attempt_id: Uuid::new_v4(),
        intent_id,
        quote_id: intent.quote_id.clone(),
        reason: reason.to_string(),
        failed_at,
    };
    let serialized_attempt = serde_json::to_vec(&attempt)?;
    tx.kv_write(
        BDK_NAMESPACE,
        FAILED_SEND_ATTEMPT_NAMESPACE,
        &attempt.attempt_id.to_string(),
        &serialized_attempt,
    )
    .await
    .map_err(Error::from)?;

    Ok(FailIntentInTxOutcome::Failed {
        quote_id: intent.quote_id,
    })
}

impl BdkStorage {
    // ── Send Intent storage ──────────────────────────────────────────

    /// Store a new send intent and quote-id index atomically.
    pub async fn create_send_intent_if_absent(
        &self,
        intent: &SendIntentRecord,
    ) -> Result<(), Error> {
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;

        let active = tx
            .kv_read(
                BDK_NAMESPACE,
                SEND_INTENT_QUOTE_ID_NAMESPACE,
                &intent.quote_id,
            )
            .await
            .map_err(Error::from)?;

        if active.is_some() {
            tx.rollback().await.map_err(Error::from)?;
            return Err(Error::DuplicateQuoteId(intent.quote_id.clone()));
        }

        let finalized = tx
            .kv_read(
                BDK_NAMESPACE,
                FINALIZED_SEND_INTENT_QUOTE_ID_NAMESPACE,
                &intent.quote_id,
            )
            .await
            .map_err(Error::from)?;

        if finalized.is_some() {
            tx.rollback().await.map_err(Error::from)?;
            return Err(Error::DuplicateQuoteId(intent.quote_id.clone()));
        }

        let serialized = serde_json::to_vec(intent)?;
        tx.kv_write(
            BDK_NAMESPACE,
            SEND_INTENT_NAMESPACE,
            &intent.intent_id.to_string(),
            &serialized,
        )
        .await
        .map_err(Error::from)?;
        // Reserve the quote id atomically with the record write.
        let reserved = tx
            .kv_write_if_absent(
                BDK_NAMESPACE,
                SEND_INTENT_QUOTE_ID_NAMESPACE,
                &intent.quote_id,
                intent.intent_id.to_string().as_bytes(),
            )
            .await
            .map_err(Error::from)?;
        if !reserved {
            tx.rollback().await.map_err(Error::from)?;
            return Err(Error::DuplicateQuoteId(intent.quote_id.clone()));
        }
        if let SendIntentState::AwaitingConfirmation { outpoint, .. } = &intent.state {
            tx.kv_write(
                BDK_NAMESPACE,
                SEND_OUTPOINT_QUOTE_ID_NAMESPACE,
                &outpoint_to_key(outpoint),
                intent.quote_id.as_bytes(),
            )
            .await
            .map_err(Error::from)?;
        }
        tx.commit().await.map_err(Error::from)?;
        Ok(())
    }

    /// Store a new send intent, or re-queue an existing failed intent with
    /// the same quote id.
    pub async fn create_or_retry_failed_send_intent(
        &self,
        intent: &SendIntentRecord,
    ) -> Result<SendIntentRecord, Error> {
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;

        let finalized = tx
            .kv_read(
                BDK_NAMESPACE,
                FINALIZED_SEND_INTENT_QUOTE_ID_NAMESPACE,
                &intent.quote_id,
            )
            .await
            .map_err(Error::from)?;

        if finalized.is_some() {
            tx.rollback().await.map_err(Error::from)?;
            return Err(Error::DuplicateQuoteId(intent.quote_id.clone()));
        }

        let active = tx
            .kv_read(
                BDK_NAMESPACE,
                SEND_INTENT_QUOTE_ID_NAMESPACE,
                &intent.quote_id,
            )
            .await
            .map_err(Error::from)?;

        let record = if let Some(intent_id_bytes) = active {
            let intent_id_str = std::str::from_utf8(&intent_id_bytes)
                .map_err(|e| Error::Wallet(format!("Invalid quote-id index entry: {}", e)))?;
            let intent_id = Uuid::from_str(intent_id_str)
                .map_err(|e| Error::Wallet(format!("Invalid indexed intent id: {}", e)))?;
            let intent_bytes = tx
                .kv_read(BDK_NAMESPACE, SEND_INTENT_NAMESPACE, &intent_id.to_string())
                .await
                .map_err(Error::from)?
                .ok_or(Error::SendIntentNotFound(intent_id))?;
            let existing: SendIntentRecord = serde_json::from_slice(&intent_bytes)?;

            if !matches!(existing.state, SendIntentState::Failed { .. }) {
                tx.rollback().await.map_err(Error::from)?;
                return Err(Error::DuplicateQuoteId(intent.quote_id.clone()));
            }

            SendIntentRecord {
                intent_id,
                quote_id: intent.quote_id.clone(),
                address: intent.address.clone(),
                amount_sat: intent.amount_sat,
                max_fee_amount_sat: intent.max_fee_amount_sat,
                tier: intent.tier,
                metadata: intent.metadata.clone(),
                state: intent.state.clone(),
            }
        } else {
            // Reserve the quote id atomically with the record write.
            let reserved = tx
                .kv_write_if_absent(
                    BDK_NAMESPACE,
                    SEND_INTENT_QUOTE_ID_NAMESPACE,
                    &intent.quote_id,
                    intent.intent_id.to_string().as_bytes(),
                )
                .await
                .map_err(Error::from)?;
            if !reserved {
                tx.rollback().await.map_err(Error::from)?;
                return Err(Error::DuplicateQuoteId(intent.quote_id.clone()));
            }
            intent.clone()
        };

        let serialized = serde_json::to_vec(&record)?;
        tx.kv_write(
            BDK_NAMESPACE,
            SEND_INTENT_NAMESPACE,
            &record.intent_id.to_string(),
            &serialized,
        )
        .await
        .map_err(Error::from)?;
        if let SendIntentState::AwaitingConfirmation { outpoint, .. } = &record.state {
            tx.kv_write(
                BDK_NAMESPACE,
                SEND_OUTPOINT_QUOTE_ID_NAMESPACE,
                &outpoint_to_key(outpoint),
                record.quote_id.as_bytes(),
            )
            .await
            .map_err(Error::from)?;
        }
        tx.commit().await.map_err(Error::from)?;
        Ok(record)
    }

    /// Get a send intent by ID
    pub async fn get_send_intent(
        &self,
        intent_id: &Uuid,
    ) -> Result<Option<SendIntentRecord>, Error> {
        self.get_record::<SendIntentRecord>(&intent_id.to_string())
            .await
    }

    /// Update a send intent's state
    pub async fn update_send_intent(
        &self,
        intent_id: &Uuid,
        new_state: &SendIntentState,
    ) -> Result<(), Error> {
        let Some(mut intent) = self.get_send_intent(intent_id).await? else {
            return Err(Error::SendIntentNotFound(*intent_id));
        };
        let previous_outpoint = match &intent.state {
            SendIntentState::AwaitingConfirmation { outpoint, .. } => Some(outpoint.clone()),
            _ => None,
        };
        let new_outpoint = match new_state {
            SendIntentState::AwaitingConfirmation { outpoint, .. } => Some(outpoint.clone()),
            _ => None,
        };
        intent.state = new_state.clone();

        let serialized = serde_json::to_vec(&intent)?;
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;
        tx.kv_write(
            BDK_NAMESPACE,
            SEND_INTENT_NAMESPACE,
            &intent_id.to_string(),
            &serialized,
        )
        .await
        .map_err(Error::from)?;
        if let Some(outpoint) =
            previous_outpoint.filter(|outpoint| Some(outpoint) != new_outpoint.as_ref())
        {
            tx.kv_remove(
                BDK_NAMESPACE,
                SEND_OUTPOINT_QUOTE_ID_NAMESPACE,
                &outpoint_to_key(&outpoint),
            )
            .await
            .map_err(Error::from)?;
        }
        if let Some(outpoint) = new_outpoint {
            tx.kv_write(
                BDK_NAMESPACE,
                SEND_OUTPOINT_QUOTE_ID_NAMESPACE,
                &outpoint_to_key(&outpoint),
                intent.quote_id.as_bytes(),
            )
            .await
            .map_err(Error::from)?;
        }
        tx.commit().await.map_err(Error::from)
    }

    /// Atomically transition a `Batched` intent belonging to `expected_batch_id`
    /// into `AwaitingConfirmation` and record its send outpoint index.
    ///
    /// Returns `Ok(true)` if the transition was applied or if the stored intent
    /// is already `AwaitingConfirmation` with matching `(expected_batch_id,
    /// txid, outpoint, fee_contribution_sat)` (idempotent concurrent repair).
    /// Returns `Ok(false)` if the stored intent is in a different state or
    /// mismatched, or `Err(Error::SendIntentNotFound)` if the active intent was
    /// already finalized/deleted before the transaction started.
    pub async fn transition_batched_intent_to_awaiting(
        &self,
        intent_id: &Uuid,
        expected_batch_id: Uuid,
        txid: String,
        outpoint: String,
        fee_contribution_sat: u64,
    ) -> Result<bool, Error> {
        let matches_target = |state: &SendIntentState| {
            matches!(
                state,
                SendIntentState::AwaitingConfirmation {
                    batch_id,
                    txid: stored_txid,
                    outpoint: stored_outpoint,
                    fee_contribution_sat: stored_fee,
                    ..
                } if *batch_id == expected_batch_id
                    && *stored_txid == txid
                    && *stored_outpoint == outpoint
                    && *stored_fee == fee_contribution_sat
            )
        };

        let key = intent_id.to_string();
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;

        let Some(current_bytes) = tx
            .kv_read(BDK_NAMESPACE, SEND_INTENT_NAMESPACE, &key)
            .await
            .map_err(Error::from)?
        else {
            tx.rollback().await.map_err(Error::from)?;
            return Err(Error::SendIntentNotFound(*intent_id));
        };

        let mut intent: SendIntentRecord = serde_json::from_slice(&current_bytes)?;
        if matches_target(&intent.state) {
            tx.rollback().await.map_err(Error::from)?;
            return Ok(true);
        }
        let created_at = match intent.state {
            SendIntentState::Batched {
                batch_id,
                created_at,
            } if batch_id == expected_batch_id => created_at,
            _ => {
                tx.rollback().await.map_err(Error::from)?;
                return Ok(false);
            }
        };

        intent.state = SendIntentState::AwaitingConfirmation {
            batch_id: expected_batch_id,
            txid: txid.clone(),
            outpoint: outpoint.clone(),
            fee_contribution_sat,
            created_at,
        };
        let serialized = serde_json::to_vec(&intent)?;

        let updated = tx
            .kv_write_if_equals(
                BDK_NAMESPACE,
                SEND_INTENT_NAMESPACE,
                &key,
                &current_bytes,
                &serialized,
            )
            .await
            .map_err(Error::from)?;
        if !updated {
            tx.rollback().await.map_err(Error::from)?;
            // If a concurrent reconciliation repair already committed the exact
            // same AwaitingConfirmation state, treat this transition as idempotent.
            let idempotent = self
                .get_send_intent(intent_id)
                .await?
                .is_some_and(|current| matches_target(&current.state));
            return Ok(idempotent);
        }

        tx.kv_write(
            BDK_NAMESPACE,
            SEND_OUTPOINT_QUOTE_ID_NAMESPACE,
            &outpoint_to_key(&outpoint),
            intent.quote_id.as_bytes(),
        )
        .await
        .map_err(Error::from)?;
        tx.commit().await.map_err(Error::from)?;
        Ok(true)
    }

    /// Atomically transition an eligible send intent to `Failed`, remove any
    /// active send outpoint index entry, and write a [`FailedSendAttemptRecord`]
    /// in a single KV transaction.
    ///
    /// When `expected_batch_id` is `Some(batch_id)`, the transition succeeds
    /// only if the stored intent is `Batched` or `AwaitingConfirmation` for
    /// that batch. When `None`, the transition succeeds only if the stored
    /// intent is `Pending`. Returns `Ok(false)` without mutating storage if the
    /// intent is not in an eligible state.
    pub async fn fail_send_intent(
        &self,
        intent_id: &Uuid,
        expected_batch_id: Option<Uuid>,
        reason: String,
        failed_at: u64,
    ) -> Result<bool, Error> {
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;

        match fail_intent_in_tx(
            tx.as_mut(),
            *intent_id,
            expected_batch_id,
            &reason,
            failed_at,
        )
        .await?
        {
            FailIntentInTxOutcome::Missing => {
                tx.rollback().await.map_err(Error::from)?;
                Err(Error::SendIntentNotFound(*intent_id))
            }
            FailIntentInTxOutcome::Ineligible | FailIntentInTxOutcome::CasConflict => {
                tx.rollback().await.map_err(Error::from)?;
                Ok(false)
            }
            FailIntentInTxOutcome::Failed { .. } => {
                tx.commit().await.map_err(Error::from)?;
                Ok(true)
            }
        }
    }

    /// Atomically fail all eligible member intents of a conflicted `Broadcast`
    /// batch, remove their active send outpoint index entries, write
    /// [`FailedSendAttemptRecord`] tombstones, and delete the batch record in a
    /// single KV transaction.
    ///
    /// Committing all member failures together with batch retirement guarantees
    /// that a conflicted batch can never remain eligible for rebroadcast after
    /// any terminal intent failure is exposed to the mint.
    ///
    /// Returns the quote IDs of the intents transitioned to `Failed`.
    pub async fn retire_conflicted_batch(
        &self,
        batch_id: Uuid,
        intent_ids: &[Uuid],
        reason: String,
        failed_at: u64,
    ) -> Result<Vec<String>, Error> {
        let batch_key = batch_id.to_string();
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;

        let Some(batch_bytes) = tx
            .kv_read(BDK_NAMESPACE, SEND_BATCH_NAMESPACE, &batch_key)
            .await
            .map_err(Error::from)?
        else {
            tx.rollback().await.map_err(Error::from)?;
            return Ok(Vec::new());
        };
        let batch: SendBatchRecord = serde_json::from_slice(&batch_bytes)?;
        if !matches!(batch.state, SendBatchState::Broadcast { .. }) {
            tx.rollback().await.map_err(Error::from)?;
            return Ok(Vec::new());
        }

        let mut failed_quote_ids = Vec::new();
        for &intent_id in intent_ids {
            match fail_intent_in_tx(tx.as_mut(), intent_id, Some(batch_id), &reason, failed_at)
                .await?
            {
                FailIntentInTxOutcome::Missing | FailIntentInTxOutcome::Ineligible => continue,
                FailIntentInTxOutcome::CasConflict => {
                    tx.rollback().await.map_err(Error::from)?;
                    return Err(Error::Wallet(format!(
                        "Concurrent state change while retiring conflicted batch {batch_id} intent {intent_id}"
                    )));
                }
                FailIntentInTxOutcome::Failed { quote_id } => failed_quote_ids.push(quote_id),
            }
        }

        tx.kv_remove(BDK_NAMESPACE, SEND_BATCH_NAMESPACE, &batch_key)
            .await
            .map_err(Error::from)?;
        tx.commit().await.map_err(Error::from)?;
        Ok(failed_quote_ids)
    }

    /// Delete a send intent
    pub async fn delete_send_intent(&self, intent_id: &Uuid) -> Result<(), Error> {
        let Some(intent) = self.get_send_intent(intent_id).await? else {
            return Ok(());
        };

        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;
        tx.kv_remove(BDK_NAMESPACE, SEND_INTENT_NAMESPACE, &intent_id.to_string())
            .await
            .map_err(Error::from)?;
        tx.kv_remove(
            BDK_NAMESPACE,
            SEND_INTENT_QUOTE_ID_NAMESPACE,
            &intent.quote_id,
        )
        .await
        .map_err(Error::from)?;
        if let SendIntentState::AwaitingConfirmation { outpoint, .. } = intent.state {
            tx.kv_remove(
                BDK_NAMESPACE,
                SEND_OUTPOINT_QUOTE_ID_NAMESPACE,
                &outpoint_to_key(&outpoint),
            )
            .await
            .map_err(Error::from)?;
        }
        tx.commit().await.map_err(Error::from)?;
        Ok(())
    }

    /// Get all send intents
    pub async fn get_all_send_intents(&self) -> Result<Vec<SendIntentRecord>, Error> {
        self.list_records::<SendIntentRecord>().await
    }

    /// Get all pending send intents (filtering by state)
    pub async fn get_pending_send_intents(&self) -> Result<Vec<SendIntentRecord>, Error> {
        let all = self.get_all_send_intents().await?;
        Ok(all
            .into_iter()
            .filter(|i| matches!(i.state, SendIntentState::Pending { .. }))
            .collect())
    }

    /// Store a failed pre-sign send attempt tombstone.
    pub async fn add_failed_send_attempt(
        &self,
        record: &FailedSendAttemptRecord,
    ) -> Result<(), Error> {
        self.put_record(record).await
    }

    /// List failed pre-sign send attempts for a quote id.
    pub async fn get_failed_send_attempts_by_quote_id(
        &self,
        quote_id: &str,
    ) -> Result<Vec<FailedSendAttemptRecord>, Error> {
        let all = self.list_records::<FailedSendAttemptRecord>().await?;
        Ok(all
            .into_iter()
            .filter(|record| record.quote_id == quote_id)
            .collect())
    }

    // ── Send Batch storage ───────────────────────────────────────────

    /// Store a new send batch
    pub async fn store_send_batch(&self, batch: &SendBatchRecord) -> Result<(), Error> {
        self.put_record(batch).await
    }

    /// Get a send batch by ID
    pub async fn get_send_batch(&self, batch_id: &Uuid) -> Result<Option<SendBatchRecord>, Error> {
        self.get_record::<SendBatchRecord>(&batch_id.to_string())
            .await
    }

    /// Update a send batch's state
    pub async fn update_send_batch(
        &self,
        batch_id: &Uuid,
        new_state: &SendBatchState,
    ) -> Result<(), Error> {
        let key = batch_id.to_string();
        if self.get_send_batch(batch_id).await?.is_none() {
            return Err(Error::SendBatchNotFound(*batch_id));
        }

        self.update_record_state::<SendBatchRecord, SendBatchState>(&key, new_state)
            .await
    }

    /// Delete a send batch
    pub async fn delete_send_batch(&self, batch_id: &Uuid) -> Result<(), Error> {
        self.delete_record::<SendBatchRecord>(&batch_id.to_string())
            .await
    }

    /// Get all send batches
    pub async fn get_all_send_batches(&self) -> Result<Vec<SendBatchRecord>, Error> {
        self.list_records::<SendBatchRecord>().await
    }

    // ── Finalized Intent storage (tombstones) ────────────────────────

    /// Look up a finalized intent tombstone by intent ID.
    pub async fn get_finalized_intent(
        &self,
        intent_id: &Uuid,
    ) -> Result<Option<FinalizedSendIntentRecord>, Error> {
        self.get_record::<FinalizedSendIntentRecord>(&intent_id.to_string())
            .await
    }

    /// Get all finalized send intent tombstones.
    pub async fn get_all_finalized_send_intents(
        &self,
    ) -> Result<Vec<FinalizedSendIntentRecord>, Error> {
        self.list_records::<FinalizedSendIntentRecord>().await
    }

    /// Look up a quote ID by the transaction output assigned to a send intent.
    pub async fn get_quote_id_by_send_outpoint(
        &self,
        outpoint: &str,
    ) -> Result<Option<String>, Error> {
        let quote_id_bytes = self
            .kv_store
            .kv_read(
                BDK_NAMESPACE,
                SEND_OUTPOINT_QUOTE_ID_NAMESPACE,
                &outpoint_to_key(outpoint),
            )
            .await
            .map_err(Error::from)?;

        match quote_id_bytes {
            Some(quote_id_bytes) => String::from_utf8(quote_id_bytes)
                .map(Some)
                .map_err(|e| Error::Wallet(format!("Invalid quote-id index entry: {}", e))),
            None => Ok(None),
        }
    }

    /// Populate the send output quote index for records written by older versions.
    pub(crate) async fn ensure_send_outpoint_quote_id_index(&self) -> Result<(), Error> {
        if self
            .kv_store
            .kv_read(
                BDK_NAMESPACE,
                STORAGE_MIGRATION_NAMESPACE,
                SEND_OUTPOINT_QUOTE_ID_BACKFILL_KEY,
            )
            .await
            .map_err(Error::from)?
            .is_some()
        {
            return Ok(());
        }

        let (send_intents, finalized_send_intents) = tokio::try_join!(
            self.get_all_send_intents(),
            self.get_all_finalized_send_intents(),
        )?;
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;

        for intent in send_intents {
            if let SendIntentState::AwaitingConfirmation { outpoint, .. } = intent.state {
                tx.kv_write(
                    BDK_NAMESPACE,
                    SEND_OUTPOINT_QUOTE_ID_NAMESPACE,
                    &outpoint_to_key(&outpoint),
                    intent.quote_id.as_bytes(),
                )
                .await
                .map_err(Error::from)?;
            }
        }
        for intent in finalized_send_intents {
            tx.kv_write(
                BDK_NAMESPACE,
                SEND_OUTPOINT_QUOTE_ID_NAMESPACE,
                &outpoint_to_key(&intent.outpoint),
                intent.quote_id.as_bytes(),
            )
            .await
            .map_err(Error::from)?;
        }
        tx.kv_write(
            BDK_NAMESPACE,
            STORAGE_MIGRATION_NAMESPACE,
            SEND_OUTPOINT_QUOTE_ID_BACKFILL_KEY,
            b"complete",
        )
        .await
        .map_err(Error::from)?;
        tx.commit().await.map_err(Error::from)
    }

    /// Look up a finalized intent tombstone by quote ID.
    pub async fn get_finalized_intent_by_quote_id(
        &self,
        quote_id: &str,
    ) -> Result<Option<FinalizedSendIntentRecord>, Error> {
        let Some(intent_id_bytes) = self
            .kv_store
            .kv_read(
                BDK_NAMESPACE,
                FINALIZED_SEND_INTENT_QUOTE_ID_NAMESPACE,
                quote_id,
            )
            .await
            .map_err(Error::from)?
        else {
            return Ok(None);
        };

        let intent_id_str = std::str::from_utf8(&intent_id_bytes)
            .map_err(|e| Error::Wallet(format!("Invalid intent-id index entry: {}", e)))?;
        let intent_id = Uuid::from_str(intent_id_str)
            .map_err(|e| Error::Wallet(format!("Invalid indexed intent id: {}", e)))?;

        self.get_record::<FinalizedSendIntentRecord>(&intent_id.to_string())
            .await
    }

    /// Look up a send intent by quote ID.
    ///
    /// Scans all active intents and returns the first match.
    pub async fn get_send_intent_by_quote_id(
        &self,
        quote_id: &str,
    ) -> Result<Option<SendIntentRecord>, Error> {
        let Some(intent_id_bytes) = self
            .kv_store
            .kv_read(BDK_NAMESPACE, SEND_INTENT_QUOTE_ID_NAMESPACE, quote_id)
            .await
            .map_err(Error::from)?
        else {
            return Ok(None);
        };

        let intent_id = std::str::from_utf8(&intent_id_bytes)
            .map_err(|e| Error::Wallet(format!("Invalid quote-id index entry: {}", e)))?;
        let intent_id = Uuid::from_str(intent_id)
            .map_err(|e| Error::Wallet(format!("Invalid indexed intent id: {}", e)))?;

        self.get_send_intent(&intent_id).await
    }

    /// Atomically finalize an active send intent and create a tombstone.
    pub async fn finalize_send_intent(
        &self,
        intent_id: &Uuid,
        record: &FinalizedSendIntentRecord,
    ) -> Result<(), Error> {
        let Some(intent) = self.get_send_intent(intent_id).await? else {
            return Err(Error::SendIntentNotFound(*intent_id));
        };

        let serialized = serde_json::to_vec(record)?;
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;
        tx.kv_write(
            BDK_NAMESPACE,
            FINALIZED_INTENT_NAMESPACE,
            &record.intent_id.to_string(),
            &serialized,
        )
        .await
        .map_err(Error::from)?;
        tx.kv_write(
            BDK_NAMESPACE,
            FINALIZED_SEND_INTENT_QUOTE_ID_NAMESPACE,
            &intent.quote_id,
            record.intent_id.to_string().as_bytes(),
        )
        .await
        .map_err(Error::from)?;
        tx.kv_write(
            BDK_NAMESPACE,
            SEND_OUTPOINT_QUOTE_ID_NAMESPACE,
            &outpoint_to_key(&record.outpoint),
            record.quote_id.as_bytes(),
        )
        .await
        .map_err(Error::from)?;
        tx.kv_remove(BDK_NAMESPACE, SEND_INTENT_NAMESPACE, &intent_id.to_string())
            .await
            .map_err(Error::from)?;
        tx.kv_remove(
            BDK_NAMESPACE,
            SEND_INTENT_QUOTE_ID_NAMESPACE,
            &intent.quote_id,
        )
        .await
        .map_err(Error::from)?;
        tx.commit().await.map_err(Error::from)?;
        Ok(())
    }
}
