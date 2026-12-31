use uuid::Uuid;

use super::{
    finalized_receive_intent_by_quote_namespace, outpoint_to_key, BdkStorage,
    FinalizedReceiveIntentRecord, BDK_NAMESPACE, FINALIZED_RECEIVE_INTENT_NAMESPACE,
    FINALIZED_RECEIVE_INTENT_OUTPOINT_NAMESPACE, RECEIVE_ADDRESS_QUOTE_ID_NAMESPACE,
    RECEIVE_ADDRESS_RESERVATION_NAMESPACE, RECEIVE_INTENT_NAMESPACE,
    RECEIVE_INTENT_OUTPOINT_NAMESPACE,
};
use crate::error::Error;
use crate::receive::receive_intent::record::ReceiveIntentRecord;

/// Reservation value for operator deposit addresses.
const OPERATOR_ADDRESS_OWNER: &[u8] = b"operator";

impl BdkStorage {
    // ── Receive address index storage ────────────────────────────────

    /// Track a generated receive address by quote ID.
    ///
    /// Returns `true` when the address was reserved for `quote_id` (or was
    /// already tracked for that same quote). Returns `false` when the
    /// address is already tracked for a different quote or reserved for the
    /// operator; the caller must derive a fresh address and retry.
    pub async fn track_receive_address(
        &self,
        address: &str,
        quote_id: &str,
    ) -> Result<bool, Error> {
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;

        // Reserve the address atomically: an address must never be remapped
        // to a different quote once tracked. Addresses tracked before
        // reservations were recorded are only in the quote index, so both
        // writes must succeed.
        let reserved = tx
            .kv_write_if_absent(
                BDK_NAMESPACE,
                RECEIVE_ADDRESS_RESERVATION_NAMESPACE,
                address,
                quote_id.as_bytes(),
            )
            .await
            .map_err(Error::from)?;

        let reserved = reserved
            && tx
                .kv_write_if_absent(
                    BDK_NAMESPACE,
                    RECEIVE_ADDRESS_QUOTE_ID_NAMESPACE,
                    address,
                    quote_id.as_bytes(),
                )
                .await
                .map_err(Error::from)?;

        if !reserved {
            let existing = tx
                .kv_read(BDK_NAMESPACE, RECEIVE_ADDRESS_QUOTE_ID_NAMESPACE, address)
                .await
                .map_err(Error::from)?;
            let same_quote = existing.as_deref() == Some(quote_id.as_bytes());
            tx.rollback().await.map_err(Error::from)?;
            return Ok(same_quote);
        }

        tx.commit().await.map_err(Error::from)?;
        Ok(true)
    }

    /// Reserve an external address for an operator deposit.
    ///
    /// Returns `false` when the address is already tracked for a quote or
    /// reserved for the operator; the caller must derive a fresh address and
    /// retry.
    pub async fn reserve_operator_address(&self, address: &str) -> Result<bool, Error> {
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;

        let reserved = tx
            .kv_write_if_absent(
                BDK_NAMESPACE,
                RECEIVE_ADDRESS_RESERVATION_NAMESPACE,
                address,
                OPERATOR_ADDRESS_OWNER,
            )
            .await
            .map_err(Error::from)?;

        // Addresses tracked before reservations were recorded are only in the
        // quote index.
        let tracked_for_quote = tx
            .kv_read(BDK_NAMESPACE, RECEIVE_ADDRESS_QUOTE_ID_NAMESPACE, address)
            .await
            .map_err(Error::from)?
            .is_some();

        if !reserved || tracked_for_quote {
            tx.rollback().await.map_err(Error::from)?;
            return Ok(false);
        }

        tx.commit().await.map_err(Error::from)?;
        Ok(true)
    }

    /// Get the quote ID for a tracked receive address.
    pub async fn get_quote_id_by_receive_address(
        &self,
        address: &str,
    ) -> Result<Option<String>, Error> {
        let quote_id_bytes = self
            .kv_store
            .kv_read(BDK_NAMESPACE, RECEIVE_ADDRESS_QUOTE_ID_NAMESPACE, address)
            .await
            .map_err(Error::from)?;

        let Some(quote_id_bytes) = quote_id_bytes else {
            return Ok(None);
        };

        let quote_id = String::from_utf8(quote_id_bytes)
            .map_err(|e| Error::Wallet(format!("Invalid quote-id index entry: {}", e)))?;
        Ok(Some(quote_id))
    }

    /// Get all tracked receive addresses.
    pub async fn get_tracked_receive_addresses(&self) -> Result<Vec<String>, Error> {
        self.kv_store
            .kv_list(BDK_NAMESPACE, RECEIVE_ADDRESS_QUOTE_ID_NAMESPACE)
            .await
            .map_err(Error::from)
    }

    /// Get all external addresses in the reservation list.
    ///
    /// Quote addresses tracked before reservations were recorded are only
    /// returned by [`Self::get_tracked_receive_addresses`].
    pub async fn get_reserved_external_addresses(&self) -> Result<Vec<String>, Error> {
        self.kv_store
            .kv_list(BDK_NAMESPACE, RECEIVE_ADDRESS_RESERVATION_NAMESPACE)
            .await
            .map_err(Error::from)
    }

    // ── Receive Intent storage ───────────────────────────────────────

    /// Store a new receive intent if no intent already tracks the same outpoint.
    ///
    /// Uses the outpoint as a secondary index key to ensure idempotent
    /// detection. Returns `true` if the intent was created, `false` if a
    /// duplicate outpoint was found (silently skipped).
    pub async fn create_receive_intent_if_absent(
        &self,
        intent: &ReceiveIntentRecord,
    ) -> Result<bool, Error> {
        let outpoint = match &intent.state {
            crate::receive::receive_intent::record::ReceiveIntentState::Detected {
                outpoint,
                ..
            } => outpoint.clone(),
        };

        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;

        // Check outpoint index for duplicates (active and finalized)
        let outpoint_key = outpoint_to_key(&outpoint);
        let active = tx
            .kv_read(
                BDK_NAMESPACE,
                RECEIVE_INTENT_OUTPOINT_NAMESPACE,
                &outpoint_key,
            )
            .await
            .map_err(Error::from)?;

        if active.is_some() {
            tx.rollback().await.map_err(Error::from)?;
            return Ok(false);
        }

        let finalized = tx
            .kv_read(
                BDK_NAMESPACE,
                FINALIZED_RECEIVE_INTENT_OUTPOINT_NAMESPACE,
                &outpoint_key,
            )
            .await
            .map_err(Error::from)?;

        if finalized.is_some() {
            tx.rollback().await.map_err(Error::from)?;
            return Ok(false);
        }

        let serialized = serde_json::to_vec(intent)?;
        tx.kv_write(
            BDK_NAMESPACE,
            RECEIVE_INTENT_NAMESPACE,
            &intent.intent_id.to_string(),
            &serialized,
        )
        .await
        .map_err(Error::from)?;
        tx.kv_write(
            BDK_NAMESPACE,
            RECEIVE_INTENT_OUTPOINT_NAMESPACE,
            &outpoint_key,
            intent.intent_id.to_string().as_bytes(),
        )
        .await
        .map_err(Error::from)?;
        tx.commit().await.map_err(Error::from)?;
        Ok(true)
    }

    /// Get a receive intent by ID.
    pub async fn get_receive_intent(
        &self,
        intent_id: &Uuid,
    ) -> Result<Option<ReceiveIntentRecord>, Error> {
        self.get_record::<ReceiveIntentRecord>(&intent_id.to_string())
            .await
    }

    /// Get all active receive intents.
    pub async fn get_all_receive_intents(&self) -> Result<Vec<ReceiveIntentRecord>, Error> {
        self.list_records::<ReceiveIntentRecord>().await
    }

    /// Delete an active receive intent.
    #[cfg(test)]
    pub async fn delete_receive_intent(&self, intent_id: &Uuid) -> Result<(), Error> {
        let Some(intent) = self.get_receive_intent(intent_id).await? else {
            return Ok(());
        };

        let outpoint_key = match &intent.state {
            crate::receive::receive_intent::record::ReceiveIntentState::Detected {
                outpoint,
                ..
            } => outpoint_to_key(outpoint),
        };

        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;
        tx.kv_remove(
            BDK_NAMESPACE,
            RECEIVE_INTENT_NAMESPACE,
            &intent_id.to_string(),
        )
        .await
        .map_err(Error::from)?;
        tx.kv_remove(
            BDK_NAMESPACE,
            RECEIVE_INTENT_OUTPOINT_NAMESPACE,
            &outpoint_key,
        )
        .await
        .map_err(Error::from)?;
        tx.commit().await.map_err(Error::from)?;
        Ok(())
    }

    // ── Finalized Receive Intent storage (tombstones) ────────────────

    /// Atomically finalize an active receive intent and create a tombstone.
    pub async fn finalize_receive_intent(
        &self,
        intent_id: &Uuid,
        record: &FinalizedReceiveIntentRecord,
    ) -> Result<(), Error> {
        let Some(intent) = self.get_receive_intent(intent_id).await? else {
            return Err(Error::ReceiveIntentNotFound(*intent_id));
        };

        let outpoint_key = match &intent.state {
            crate::receive::receive_intent::record::ReceiveIntentState::Detected {
                outpoint,
                ..
            } => outpoint_to_key(outpoint),
        };

        let serialized = serde_json::to_vec(record)?;
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(Error::from)?;

        tx.kv_write(
            BDK_NAMESPACE,
            FINALIZED_RECEIVE_INTENT_NAMESPACE,
            &record.intent_id.to_string(),
            &serialized,
        )
        .await
        .map_err(Error::from)?;
        tx.kv_write(
            BDK_NAMESPACE,
            FINALIZED_RECEIVE_INTENT_OUTPOINT_NAMESPACE,
            &outpoint_key,
            record.intent_id.to_string().as_bytes(),
        )
        .await
        .map_err(Error::from)?;

        // Per-quote namespace, one key per intent; see
        // FINALIZED_RECEIVE_INTENT_BY_QUOTE_NAMESPACE_PREFIX for rationale.
        let quote_ns = finalized_receive_intent_by_quote_namespace(&record.quote_id);
        tx.kv_write(
            BDK_NAMESPACE,
            &quote_ns,
            &record.intent_id.to_string(),
            record.intent_id.to_string().as_bytes(),
        )
        .await
        .map_err(Error::from)?;

        tx.kv_remove(
            BDK_NAMESPACE,
            RECEIVE_INTENT_NAMESPACE,
            &intent_id.to_string(),
        )
        .await
        .map_err(Error::from)?;
        tx.kv_remove(
            BDK_NAMESPACE,
            RECEIVE_INTENT_OUTPOINT_NAMESPACE,
            &outpoint_key,
        )
        .await
        .map_err(Error::from)?;
        tx.commit().await.map_err(Error::from)?;
        Ok(())
    }

    /// Look up a finalized receive intent tombstone by intent ID.
    #[cfg(test)]
    pub async fn get_finalized_receive_intent(
        &self,
        intent_id: &Uuid,
    ) -> Result<Option<FinalizedReceiveIntentRecord>, Error> {
        self.get_record::<FinalizedReceiveIntentRecord>(&intent_id.to_string())
            .await
    }

    /// Look up finalized receive intent tombstones by quote ID.
    ///
    /// The index is stored as one key per finalized intent under the
    /// per-quote secondary namespace
    /// `finalized_receive_intent_by_quote__<quote_id>`, so listing the
    /// namespace yields all finalized intent IDs for this quote.
    pub async fn get_finalized_receive_intents_by_quote_id(
        &self,
        quote_id: &str,
    ) -> Result<Vec<FinalizedReceiveIntentRecord>, Error> {
        let quote_ns = finalized_receive_intent_by_quote_namespace(quote_id);
        let intent_id_keys = self
            .kv_store
            .kv_list(BDK_NAMESPACE, &quote_ns)
            .await
            .map_err(Error::from)?;

        let mut results = Vec::new();
        for intent_id_key in intent_id_keys {
            if let Some(record) = self
                .get_record::<FinalizedReceiveIntentRecord>(&intent_id_key)
                .await?
            {
                results.push(record);
            }
        }
        Ok(results)
    }
}
