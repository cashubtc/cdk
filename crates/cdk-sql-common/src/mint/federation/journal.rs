//! Federation journal, checkpoint, retention, and AlephBFT SQL trait implementations.

use super::aleph_bft::insert_federation_aleph_bft_finalized_item_without_frontier_advance;
use super::checkpoint::{
    advance_federation_application_frontier, advance_federation_finalized_item_frontier,
    advance_federation_journal_frontier, ensure_checkpoint_not_ahead_of_local_state,
    ensure_federation_checkpoint_state, federation_checkpoint,
    federation_checkpoint_frontier_for_update, federation_checkpoint_quorum,
    insert_federation_checkpoint, latest_federation_checkpoint_id_for_kind,
    prune_federation_checkpoint_retention, prune_unreferenced_nonquorum_checkpoint,
    record_federation_materialized_state_keys, FEDERATION_SQL_IN_CLAUSE_CHUNK_SIZE,
};
use super::dkg::{
    get_federation_dkg_member_sequences_inner, set_federation_dkg_member_sequence_inner,
};
use super::retention::{
    federation_materialized_state_floor, federation_retention_floor,
    federation_state_transfer_window_start, install_federation_state_transfer_window,
    prune_federation_history_below_floor, prune_federation_terminal_rows_below,
    reset_federation_member_state_rows, store_federation_retention_floor,
};
use super::*;

fn ensure_valid_federation_savepoint_name(name: &str) -> Result<(), Error> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(Error::Internal(
            "Federation savepoint name cannot be empty".to_string(),
        ));
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err(Error::Internal(format!(
            "Invalid federation savepoint name: {name}"
        )));
    }
    Ok(())
}

/// Insert one accepted journal entry row and its reserved conflict keys without
/// advancing durable frontiers yet.
pub(super) async fn insert_federation_journal_entry_without_frontier_advance<RM>(
    transaction: &SQLTransaction<RM>,
    entry: &FederationJournalEntry,
) -> Result<(), Error>
where
    RM: DatabasePool + 'static,
{
    query(
        r#"
        INSERT INTO federation_journal_entries
        (operation_index, operation_id, envelope_json, conflict_keys_json, previous_order_digest, order_digest, consensus_evidence_json, ordered_session, ordered_item_index, rejection_json, application_digest, status)
        VALUES
        (:operation_index, :operation_id, :envelope_json, :conflict_keys_json, :previous_order_digest, :order_digest, :consensus_evidence_json, :ordered_session, :ordered_item_index, :rejection_json, NULL, :status)
        "#,
    )?
    .bind("operation_index", entry.index as i64)
    .bind(
        "ordered_session",
        entry
            .consensus_evidence
            .map(|evidence| evidence.session as i64),
    )
    .bind(
        "ordered_item_index",
        entry
            .consensus_evidence
            .map(|evidence| evidence.item_index as i64),
    )
    .bind("operation_id", entry.operation_id.to_string())
    .bind("envelope_json", serde_json::to_string(&entry.envelope)?)
    .bind(
        "conflict_keys_json",
        serde_json::to_string(&entry.conflict_keys)?,
    )
    .bind(
        "previous_order_digest",
        entry.previous_order_digest.to_string(),
    )
    .bind("order_digest", entry.order_digest.to_string())
    .bind(
        "consensus_evidence_json",
        entry
            .consensus_evidence
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?,
    )
    .bind(
        "rejection_json",
        entry
            .rejection()
            .map(serde_json::to_string)
            .transpose()?,
    )
    .bind("status", entry.status().as_str())
    .execute(&transaction.inner)
    .await?;

    if entry.reserves_conflict_keys() {
        for conflict_key in &entry.conflict_keys {
            query(
                r#"
                INSERT INTO federation_journal_conflict_keys
                (conflict_key_json, operation_index, operation_id)
                VALUES (:conflict_key_json, :operation_index, :operation_id)
                ON CONFLICT (conflict_key_json, operation_index) DO NOTHING
                "#,
            )?
            .bind("conflict_key_json", serde_json::to_string(conflict_key)?)
            .bind("operation_index", entry.index as i64)
            .bind("operation_id", entry.operation_id.to_string())
            .execute(&transaction.inner)
            .await?;
        }
    }

    Ok(())
}

/// Update one operation's application state without advancing the application
/// frontier. When `preloaded_entry` matches the target row's index, materialized
/// state keys are derived directly from it without re-fetching `envelope_json`.
pub(super) async fn update_federation_operation_application_state_without_frontier_advance<RM>(
    transaction: &SQLTransaction<RM>,
    operation_id: FederationOperationId,
    preloaded_entry: Option<&FederationJournalEntry>,
    application: &FederationApplicationState,
) -> Result<(), Error>
where
    RM: DatabasePool + 'static,
{
    let existing = match preloaded_entry {
        Some(entry) => {
            match query(
                r#"
                SELECT operation_index, status, rejection_json, application_digest
                FROM federation_journal_entries
                WHERE operation_index = :operation_index
                  AND operation_id = :operation_id
                FOR UPDATE
                "#,
            )?
            .bind("operation_index", entry.index as i64)
            .bind("operation_id", operation_id.to_string())
            .fetch_one(&transaction.inner)
            .await?
            {
                Some(row) => Some(row),
                None => {
                    query(
                        r#"
                        SELECT operation_index, status, rejection_json, application_digest
                        FROM federation_journal_entries
                        WHERE operation_id = :operation_id
                        ORDER BY operation_index DESC
                        LIMIT 1
                        FOR UPDATE
                        "#,
                    )?
                    .bind("operation_id", operation_id.to_string())
                    .fetch_one(&transaction.inner)
                    .await?
                }
            }
        }
        None => {
            query(
                r#"
                SELECT operation_index, status, rejection_json, application_digest
                FROM federation_journal_entries
                WHERE operation_id = :operation_id
                ORDER BY operation_index DESC
                LIMIT 1
                FOR UPDATE
                "#,
            )?
            .bind("operation_id", operation_id.to_string())
            .fetch_one(&transaction.inner)
            .await?
        }
    }
    .ok_or_else(|| {
        Error::Internal(format!(
            "Cannot update missing federation operation {operation_id}"
        ))
    })?;

    unpack_into!(let (operation_index, status, rejection_json, application_digest) = existing);
    let operation_index: u64 = column_as_number!(operation_index);
    let existing_application = FederationApplicationState::from_parts(
        operation_index,
        status_from_str(&column_as_string!(&status))?,
        optional_json(&rejection_json, "journal rejection")?,
    )
    .map_err(|e| Error::Internal(format!("Invalid federation application state: {e}")))?;
    let already_digest_committed = column_as_nullable_string!(&application_digest).is_some();
    if (already_digest_committed || existing_application.is_terminal())
        && existing_application != *application
    {
        return Err(Error::Internal(format!(
            "Cannot change terminal federation application state at index {operation_index}"
        )));
    }

    if matches!(application, FederationApplicationState::Applied {}) {
        match preloaded_entry {
            Some(entry) if entry.index == operation_index && entry.operation_id == operation_id => {
                record_federation_materialized_state_keys(transaction, entry).await?;
            }
            _ => {
                let entry = query(federation_journal_entry_select!(
                    "WHERE operation_index = :operation_index FOR UPDATE"
                ))?
                .bind("operation_index", operation_index as i64)
                .fetch_one(&transaction.inner)
                .await?
                .map(sql_row_to_federation_journal_entry)
                .transpose()?
                .ok_or_else(|| {
                    Error::Internal(format!(
                        "Cannot index missing federation operation {operation_id}"
                    ))
                })?;
                record_federation_materialized_state_keys(transaction, &entry).await?;
            }
        }
    }

    query(
        r#"
        UPDATE federation_journal_entries
        SET status = :status, rejection_json = :rejection_json
        WHERE operation_index = :operation_index
        "#,
    )?
    .bind("operation_index", operation_index as i64)
    .bind("status", application.status().as_str())
    .bind(
        "rejection_json",
        application
            .rejection()
            .map(serde_json::to_string)
            .transpose()?,
    )
    .execute(&transaction.inner)
    .await?;

    Ok(())
}

#[async_trait]
impl<RM> FederationJournalTransaction for SQLTransaction<RM>
where
    RM: DatabasePool + 'static,
{
    type Err = Error;

    async fn set_federation_config(
        &mut self,
        config: &FederationConfigSnapshot,
    ) -> Result<(), Self::Err> {
        let config_json = serde_json::to_string(&config.config)?;
        let rows_affected = query(
            r#"
            INSERT INTO federation_config
            (federation_id, config_digest, config_json)
            VALUES
            (:federation_id, :config_digest, :config_json)
            ON CONFLICT (federation_id)
            DO UPDATE SET
                config_digest = EXCLUDED.config_digest,
                config_json = EXCLUDED.config_json
            WHERE federation_config.config_digest = EXCLUDED.config_digest
              AND federation_config.config_json = EXCLUDED.config_json
            "#,
        )?
        .bind("federation_id", config.federation_id.to_string())
        .bind("config_digest", config.config_digest.to_string())
        .bind("config_json", config_json.clone())
        .execute(&self.inner)
        .await?;
        if rows_affected == 0 {
            let mut rows = query(
                r#"
                SELECT
                    federation_id,
                    config_digest,
                    config_json
                FROM federation_config
                WHERE federation_id = :federation_id
                "#,
            )?
            .bind("federation_id", config.federation_id.to_string())
            .fetch_all(&self.inner)
            .await?
            .into_iter();

            if let Some(existing) = rows
                .next()
                .map(sql_row_to_federation_config_snapshot)
                .transpose()?
            {
                if is_dkg_finalization_config_update(&existing, config) {
                    query(
                        r#"
                        UPDATE federation_config
                        SET
                            config_digest = :config_digest,
                            config_json = :config_json
                        WHERE federation_id = :federation_id
                        "#,
                    )?
                    .bind("federation_id", config.federation_id.to_string())
                    .bind("config_digest", config.config_digest.to_string())
                    .bind("config_json", config_json)
                    .execute(&self.inner)
                    .await?;
                    return Ok(());
                }
            }

            return Err(Error::Internal(format!(
                "Conflicting federation config for federation {}",
                config.federation_id
            )));
        }

        Ok(())
    }

    async fn get_federation_journal_entry(
        &mut self,
        key: FederationJournalEntryKey<'_>,
        before: Option<u64>,
    ) -> Result<Option<FederationJournalEntry>, Self::Err> {
        federation_journal_entry(&self.inner, key, before).await
    }

    async fn get_federation_applied_conflict_key_index(
        &mut self,
        conflict_key: &FederationOperationConflictKey,
        before: Option<u64>,
    ) -> Result<Option<u64>, Self::Err> {
        federation_applied_conflict_key_index(&self.inner, conflict_key, before).await
    }

    async fn add_federation_journal_entry(
        &mut self,
        entry: &FederationJournalEntry,
    ) -> Result<(), Self::Err> {
        insert_federation_journal_entry_without_frontier_advance(self, entry).await?;
        advance_federation_journal_frontier(self).await?;
        advance_federation_application_frontier(self).await?;
        Ok(())
    }

    async fn add_federation_journal_entries(
        &mut self,
        entries: &[FederationJournalEntry],
    ) -> Result<(), Self::Err> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut any_terminal = false;
        for entry in entries {
            any_terminal |= entry.application.is_terminal();
            insert_federation_journal_entry_without_frontier_advance(self, entry).await?;
        }
        advance_federation_journal_frontier(self).await?;
        if any_terminal {
            advance_federation_application_frontier(self).await?;
        }
        Ok(())
    }

    async fn set_federation_operation_application_state(
        &mut self,
        operation_id: FederationOperationId,
        application: &FederationApplicationState,
    ) -> Result<(), Self::Err> {
        update_federation_operation_application_state_without_frontier_advance(
            self,
            operation_id,
            None,
            application,
        )
        .await?;
        advance_federation_application_frontier(self).await?;
        Ok(())
    }

    async fn record_federation_operation_application_state_deferred(
        &mut self,
        entry: &FederationJournalEntry,
        application: &FederationApplicationState,
    ) -> Result<(), Self::Err> {
        update_federation_operation_application_state_without_frontier_advance(
            self,
            entry.operation_id,
            Some(entry),
            application,
        )
        .await
    }

    async fn advance_federation_application_frontier(&mut self) -> Result<(), Self::Err> {
        advance_federation_application_frontier(self).await
    }

    async fn begin_federation_apply_savepoint(&mut self, name: &str) -> Result<(), Self::Err> {
        ensure_valid_federation_savepoint_name(name)?;
        query(&format!("SAVEPOINT {name}"))?
            .batch(&self.inner)
            .await
    }

    async fn release_federation_apply_savepoint(&mut self, name: &str) -> Result<(), Self::Err> {
        ensure_valid_federation_savepoint_name(name)?;
        query(&format!("RELEASE SAVEPOINT {name}"))?
            .batch(&self.inner)
            .await
    }

    async fn rollback_federation_apply_savepoint(&mut self, name: &str) -> Result<(), Self::Err> {
        ensure_valid_federation_savepoint_name(name)?;
        query(&format!("ROLLBACK TO SAVEPOINT {name}"))?
            .batch(&self.inner)
            .await?;
        query(&format!("RELEASE SAVEPOINT {name}"))?
            .batch(&self.inner)
            .await
    }

    async fn set_federation_dkg_member_sequence(
        &mut self,
        member_id: MemberId,
        sequence: u64,
    ) -> Result<(), Self::Err> {
        set_federation_dkg_member_sequence_inner(&self.inner, member_id, sequence).await
    }

    async fn add_federation_checkpoint_candidate(
        &mut self,
        checkpoint: &FederationCheckpoint,
    ) -> Result<(), Self::Err> {
        let frontier = ensure_checkpoint_not_ahead_of_local_state(self, checkpoint).await?;
        if !frontier.is_at_checkpoint_position(checkpoint) {
            return Err(Error::Internal(
                "Federation checkpoint candidate does not equal the current durable frontier"
                    .to_string(),
            ));
        }
        let previous_checkpoint_id =
            latest_federation_checkpoint_id_for_kind(self, checkpoint.kind).await?;
        let checkpoint_id = insert_federation_checkpoint(self, checkpoint).await?;
        if let Some(previous_checkpoint_id) = previous_checkpoint_id {
            // Scheduled candidates form a deterministic lineage even before
            // their signatures arrive. Retain its ancestors for quorum exchange.
            if checkpoint.kind == FederationCheckpointKind::Recovery
                && previous_checkpoint_id != checkpoint_id
            {
                prune_unreferenced_nonquorum_checkpoint(self, previous_checkpoint_id).await?;
            }
        }
        prune_federation_checkpoint_retention(self).await?;
        Ok(())
    }

    async fn record_federation_materialized_state_audit(
        &mut self,
        checkpoint: &FederationCheckpoint,
    ) -> Result<(), Self::Err> {
        let frontier = ensure_checkpoint_not_ahead_of_local_state(self, checkpoint).await?;
        if !frontier.is_at_checkpoint_position(checkpoint) {
            return Err(Error::Internal(
                "Federation materialized-state audit does not equal the current durable frontier"
                    .to_string(),
            ));
        }
        let checkpoint_id = checkpoint
            .id()
            .map_err(|e| Error::Internal(format!("Invalid federation checkpoint: {e}")))?;
        let stored = query(
            r#"
            SELECT checkpoint_id, checkpoint_json
            FROM federation_checkpoints
            WHERE checkpoint_id = :checkpoint_id
            "#,
        )?
        .bind("checkpoint_id", checkpoint_id.to_string())
        .fetch_one(&self.inner)
        .await?
        .map(sql_row_to_federation_checkpoint)
        .transpose()?;
        if stored.as_ref() != Some(checkpoint) {
            return Err(Error::Internal(
                "Federation materialized-state audit checkpoint is not stored exactly".to_string(),
            ));
        }
        query(
            r#"
            UPDATE federation_checkpoint_state
            SET
                latest_audited_checkpoint_id = :checkpoint_id,
                latest_materialized_state_digest = :materialized_state_digest
            WHERE state_key = :state_key
            "#,
        )?
        .bind("checkpoint_id", checkpoint_id.to_string())
        .bind(
            "materialized_state_digest",
            checkpoint.materialized_state_digest.to_string(),
        )
        .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
        .execute(&self.inner)
        .await?;
        Ok(())
    }

    async fn add_federation_checkpoint_signature(
        &mut self,
        signature: &FederationCheckpointSignature,
    ) -> Result<(), Self::Err> {
        let checkpoint_exists = query(
            r#"
            SELECT checkpoint_id
            FROM federation_checkpoints
            WHERE checkpoint_id = :checkpoint_id
            "#,
        )?
        .bind("checkpoint_id", signature.checkpoint_id.to_string())
        .fetch_one(&self.inner)
        .await?
        .is_some();
        if !checkpoint_exists {
            return Err(Error::Internal(format!(
                "Cannot store a signature for unknown federation checkpoint {}",
                signature.checkpoint_id
            )));
        }

        let signature_json = serde_json::to_string(signature)?;
        let rows_affected = query(
            r#"
            INSERT INTO federation_checkpoint_signatures
            (checkpoint_id, signer_member_id, signature_json)
            VALUES
            (:checkpoint_id, :signer_member_id, :signature_json)
            ON CONFLICT (checkpoint_id, signer_member_id)
            DO UPDATE SET signature_json = EXCLUDED.signature_json
            WHERE federation_checkpoint_signatures.signature_json = EXCLUDED.signature_json
            "#,
        )?
        .bind("checkpoint_id", signature.checkpoint_id.to_string())
        .bind("signer_member_id", i64::from(signature.signer.get()))
        .bind("signature_json", signature_json)
        .execute(&self.inner)
        .await?;
        if rows_affected == 0 {
            return Err(Error::Internal(format!(
                "Conflicting federation checkpoint signature from member {} for {}",
                signature.signer, signature.checkpoint_id
            )));
        }
        Ok(())
    }

    async fn add_federation_checkpoint_quorum(
        &mut self,
        quorum: &FederationCheckpointQuorum,
    ) -> Result<(), Self::Err> {
        let checkpoint_id = insert_federation_checkpoint(self, &quorum.checkpoint).await?;
        for signature in &quorum.signatures {
            if signature.checkpoint_id != checkpoint_id {
                return Err(Error::Internal(
                    "Federation checkpoint quorum contains a mismatched signature".to_string(),
                ));
            }
            self.add_federation_checkpoint_signature(signature).await?;
        }

        let signatures = query(
            r#"
            SELECT checkpoint_id, signer_member_id, signature_json
            FROM federation_checkpoint_signatures
            WHERE checkpoint_id = :checkpoint_id
            ORDER BY signer_member_id ASC
            "#,
        )?
        .bind("checkpoint_id", checkpoint_id.to_string())
        .fetch_all(&self.inner)
        .await?
        .into_iter()
        .map(sql_row_to_federation_checkpoint_signature)
        .collect::<Result<Vec<_>, _>>()?;
        let stored_quorum = FederationCheckpointQuorum::new(quorum.checkpoint.clone(), signatures);
        query(
            r#"
            INSERT INTO federation_checkpoint_quorums
            (checkpoint_id, quorum_json)
            VALUES
            (:checkpoint_id, :quorum_json)
            ON CONFLICT (checkpoint_id)
            DO UPDATE SET quorum_json = EXCLUDED.quorum_json
            "#,
        )?
        .bind("checkpoint_id", checkpoint_id.to_string())
        .bind("quorum_json", serde_json::to_string(&stored_quorum)?)
        .execute(&self.inner)
        .await?;
        prune_federation_checkpoint_retention(self).await?;
        Ok(())
    }

    async fn promote_verified_federation_checkpoint(
        &mut self,
        verified_quorum: &VerifiedFederationCheckpointQuorum,
    ) -> Result<(), Self::Err> {
        let quorum = verified_quorum.as_quorum();
        self.add_federation_checkpoint_quorum(quorum).await?;
        let frontier = ensure_checkpoint_not_ahead_of_local_state(self, &quorum.checkpoint).await?;
        let current = match frontier.trusted_checkpoint_id {
            Some(checkpoint_id) => query(
                r#"
                SELECT checkpoint_id, checkpoint_json
                FROM federation_checkpoints
                WHERE checkpoint_id = :checkpoint_id
                "#,
            )?
            .bind("checkpoint_id", checkpoint_id.to_string())
            .fetch_one(&self.inner)
            .await?
            .map(sql_row_to_federation_checkpoint)
            .transpose()?
            .ok_or_else(|| {
                Error::Internal(format!(
                    "Trusted federation checkpoint {checkpoint_id} is missing"
                ))
            })?,
            None => {
                query(
                    r#"
                    UPDATE federation_checkpoint_state
                    SET trusted_checkpoint_id = :trusted_checkpoint_id
                    WHERE state_key = :state_key
                    "#,
                )?
                .bind(
                    "trusted_checkpoint_id",
                    quorum
                        .checkpoint
                        .id()
                        .map_err(|e| {
                            Error::Internal(format!("Invalid federation checkpoint: {e}"))
                        })?
                        .to_string(),
                )
                .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
                .execute(&self.inner)
                .await?;
                prune_federation_checkpoint_retention(self).await?;
                return Ok(());
            }
        };
        quorum
            .checkpoint
            .validate_promotion_from(Some(&current))
            .map_err(|e| Error::Internal(format!("Invalid checkpoint promotion: {e}")))?;
        query(
            r#"
            UPDATE federation_checkpoint_state
            SET trusted_checkpoint_id = :trusted_checkpoint_id
            WHERE state_key = :state_key
            "#,
        )?
        .bind(
            "trusted_checkpoint_id",
            quorum
                .checkpoint
                .id()
                .map_err(|e| Error::Internal(format!("Invalid federation checkpoint: {e}")))?
                .to_string(),
        )
        .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
        .execute(&self.inner)
        .await?;
        prune_federation_checkpoint_retention(self).await?;
        Ok(())
    }

    async fn add_federation_state_snapshot(
        &mut self,
        checkpoint: &FederationCheckpoint,
        rows: &[FederationStateSnapshotRow],
    ) -> Result<(), Self::Err> {
        if checkpoint.kind != FederationCheckpointKind::Scheduled {
            return Err(Error::Internal(
                "Federation state snapshots are taken at scheduled checkpoints".to_string(),
            ));
        }
        let digest = federation_state_snapshot_digest(rows)
            .map_err(|e| Error::Internal(format!("Invalid federation state snapshot: {e}")))?;
        if digest != checkpoint.materialized_state_digest {
            return Err(Error::Internal(
                "Federation state snapshot does not hash to its checkpoint digest".to_string(),
            ));
        }
        let info = FederationStateSnapshotInfo {
            checkpoint_id: checkpoint
                .id()
                .map_err(|e| Error::Internal(format!("Invalid federation checkpoint: {e}")))?,
            scheduled_checkpoint_sequence: checkpoint.scheduled_checkpoint_sequence,
            row_count: rows.len() as u64,
            materialized_state_digest: digest,
        };
        super::state_transfer::add_state_snapshot(&self.inner, &info, rows).await
    }

    async fn install_federation_state_transfer_frontier(
        &mut self,
        verified_quorum: &VerifiedFederationCheckpointQuorum,
        window: &VerifiedFederationStateTransferWindow,
    ) -> Result<(), Self::Err> {
        let quorum = verified_quorum.as_quorum();
        let checkpoint = &quorum.checkpoint;
        let frontier = federation_checkpoint_frontier_for_update(self).await?;
        if frontier != FederationCheckpointFrontier::genesis() {
            return Err(Error::Internal(
                "Federation state transfer needs a member without a frontier".to_string(),
            ));
        }
        let has_history = query(
            r#"
            SELECT 1 FROM federation_journal_entries
            UNION ALL
            SELECT 1 FROM federation_aleph_bft_finalized_items
            LIMIT 1
            "#,
        )?
        .fetch_one(&self.inner)
        .await?
        .is_some();
        if has_history {
            return Err(Error::Internal(
                "Federation state transfer needs a member without journal history".to_string(),
            ));
        }
        self.add_federation_checkpoint_quorum(quorum).await?;
        let checkpoint_id = checkpoint
            .id()
            .map_err(|e| Error::Internal(format!("Invalid federation checkpoint: {e}")))?
            .to_string();
        query(
            r#"
            UPDATE federation_checkpoint_state
            SET
                journal_next_index = :journal_next_index,
                journal_order_digest = :journal_order_digest,
                finalized_next_item_index = :finalized_next_item_index,
                finalized_item_digest = :finalized_item_digest,
                application_next_index = :application_next_index,
                application_digest = :application_digest,
                trusted_checkpoint_id = :checkpoint_id,
                latest_audited_checkpoint_id = :checkpoint_id,
                latest_materialized_state_digest = :materialized_state_digest,
                state_transfer_base_checkpoint_id = :checkpoint_id,
                state_transfer_window_json = :window_json
            WHERE state_key = :state_key
            "#,
        )?
        .bind("journal_next_index", checkpoint.journal_next_index as i64)
        .bind(
            "journal_order_digest",
            checkpoint.journal_order_digest.to_string(),
        )
        .bind(
            "finalized_next_item_index",
            checkpoint.finalized_next_item_index as i64,
        )
        .bind(
            "finalized_item_digest",
            checkpoint.finalized_item_digest.to_string(),
        )
        .bind(
            "application_next_index",
            checkpoint.journal_next_index as i64,
        )
        .bind(
            "application_digest",
            checkpoint.application_digest.to_string(),
        )
        .bind("checkpoint_id", checkpoint_id)
        .bind(
            "materialized_state_digest",
            checkpoint.materialized_state_digest.to_string(),
        )
        .bind("window_json", serde_json::to_string(&window.bounds())?)
        .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
        .execute(&self.inner)
        .await?;
        install_federation_state_transfer_window(self, window).await?;
        // The member holds nothing below its window: that is its retention
        // floor, so peers asking for older history are told to transfer too.
        let bounds = window.bounds();
        let floor = FederationRetentionFloor {
            checkpoint_id: checkpoint
                .id()
                .map_err(|e| Error::Internal(format!("Invalid federation checkpoint: {e}")))?,
            journal_start: bounds.journal_start,
            item_start: bounds.item_start,
            item_start_session: window
                .items()
                .first()
                .map_or(checkpoint.aleph_bft_session, |(item, _)| item.session),
            journal_base_digest: window
                .entries()
                .first()
                .map_or(checkpoint.journal_order_digest, |(entry, _)| {
                    entry.previous_order_digest
                }),
            item_base_digest: bounds.item_base_digest,
            application_base_digest: bounds.application_base_digest,
        };
        store_federation_retention_floor(self, &floor).await?;
        self.set_federation_aleph_bft_active_session(checkpoint.aleph_bft_session)
            .await?;
        Ok(())
    }

    async fn prune_federation_history(
        &mut self,
        limit: u64,
        keep_journal_from: Option<u64>,
    ) -> Result<u64, Self::Err> {
        prune_federation_history_below_floor(self, limit, keep_journal_from).await
    }

    async fn prune_federation_terminal_rows(
        &mut self,
        floor: u64,
        limit: u64,
    ) -> Result<u64, Self::Err> {
        prune_federation_terminal_rows_below(&self.inner, floor, limit).await
    }

    async fn reset_federation_member_state(&mut self) -> Result<u64, Self::Err> {
        reset_federation_member_state_rows(&self.inner).await
    }

    async fn latch_federation_materialized_state_audit_mismatch(
        &mut self,
    ) -> Result<(), Self::Err> {
        ensure_federation_checkpoint_state(self).await?;
        query(
            r#"
            UPDATE federation_checkpoint_state
            SET materialized_state_audit_mismatch = 1
            WHERE state_key = :state_key
            "#,
        )?
        .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
        .execute(&self.inner)
        .await?;
        Ok(())
    }

    async fn add_federation_aleph_bft_finalized_items(
        &mut self,
        items: &[FederationAlephBftFinalizedItem],
    ) -> Result<(), Self::Err> {
        if items.is_empty() {
            return Ok(());
        }
        for item in items {
            insert_federation_aleph_bft_finalized_item_without_frontier_advance(self, item).await?;
        }
        advance_federation_finalized_item_frontier(self).await?;

        Ok(())
    }

    async fn append_federation_aleph_bft_backup_bytes(
        &mut self,
        session: u64,
        bytes: &[u8],
    ) -> Result<(), Self::Err> {
        if bytes.is_empty() {
            return Ok(());
        }

        query(
            r#"
            INSERT INTO federation_aleph_bft_backups
            (session, chunk_index, backup_bytes)
            SELECT
                :session,
                COALESCE(MAX(chunk_index), -1) + 1,
                :backup_bytes
            FROM federation_aleph_bft_backups
            WHERE session = :session
            "#,
        )?
        .bind("session", session as i64)
        .bind("backup_bytes", bytes)
        .execute(&self.inner)
        .await?;

        Ok(())
    }

    async fn replace_federation_aleph_bft_backup_chunks(
        &mut self,
        session: u64,
        chunks: &[Vec<u8>],
    ) -> Result<(), Self::Err> {
        query(
            r#"
            DELETE FROM federation_aleph_bft_backups
            WHERE session = :session
            "#,
        )?
        .bind("session", session as i64)
        .execute(&self.inner)
        .await?;

        for chunk in chunks {
            self.append_federation_aleph_bft_backup_bytes(session, chunk)
                .await?;
        }

        Ok(())
    }

    async fn prune_federation_aleph_bft_backups_before(
        &mut self,
        session: u64,
    ) -> Result<(), Self::Err> {
        query(
            r#"
            DELETE FROM federation_aleph_bft_backups
            WHERE session < :session
              AND session < COALESCE(
                    (
                        SELECT active_session
                        FROM federation_aleph_bft_session_state
                        WHERE session_key = :session_key
                    ),
                    :session
                  )
            "#,
        )?
        .bind("session", session as i64)
        .bind("session_key", FEDERATION_ALEPH_BFT_ACTIVE_SESSION_KEY)
        .execute(&self.inner)
        .await?;
        Ok(())
    }

    async fn set_federation_aleph_bft_active_session(
        &mut self,
        session: u64,
    ) -> Result<(), Self::Err> {
        query(
            r#"
            INSERT INTO federation_aleph_bft_session_state
            (session_key, active_session)
            VALUES
            (:session_key, :active_session)
            ON CONFLICT (session_key)
            DO UPDATE SET active_session =
                CASE
                    WHEN federation_aleph_bft_session_state.active_session < EXCLUDED.active_session
                    THEN EXCLUDED.active_session
                    ELSE federation_aleph_bft_session_state.active_session
                END
            "#,
        )?
        .bind("session_key", FEDERATION_ALEPH_BFT_ACTIVE_SESSION_KEY)
        .bind("active_session", session as i64)
        .execute(&self.inner)
        .await?;

        let active_session_row = query(
            r#"
            SELECT active_session
            FROM federation_aleph_bft_session_state
            WHERE session_key = :session_key
            FOR UPDATE
            "#,
        )?
        .bind("session_key", FEDERATION_ALEPH_BFT_ACTIVE_SESSION_KEY)
        .fetch_one(&self.inner)
        .await?
        .ok_or_else(|| {
            Error::Internal(
                "Federation AlephBFT active session disappeared during update".to_string(),
            )
        })?;
        let active_session_column = active_session_row.into_iter().next().ok_or_else(|| {
            Error::Internal(
                "Federation AlephBFT active session row had no value during update".to_string(),
            )
        })?;
        let active_session: u64 = column_as_number!(active_session_column);

        let pending_operations = query(
            r#"
            SELECT
                operation_id,
                session,
                envelope_json
            FROM federation_aleph_bft_pending_operations
            ORDER BY operation_id ASC
            FOR UPDATE
            "#,
        )?
        .fetch_all(&self.inner)
        .await?
        .into_iter()
        .map(sql_row_to_federation_aleph_bft_pending_operation)
        .collect::<Result<Vec<_>, _>>()?;
        if let Some(future) = pending_operations
            .iter()
            .find(|operation| operation.session_id > active_session)
        {
            return Err(Error::Internal(format!(
                "Federation AlephBFT pending operation {} belongs to future session {} while active session is {}",
                future.operation_id, future.session_id, active_session
            )));
        }

        query(
            r#"
            UPDATE federation_aleph_bft_pending_operations
            SET session = :active_session
            WHERE session < :active_session
            "#,
        )?
        .bind("active_session", active_session as i64)
        .execute(&self.inner)
        .await?;

        Ok(())
    }

    async fn add_federation_aleph_bft_pending_operation(
        &mut self,
        operation: &FederationAlephBftPendingOperationRecord,
    ) -> Result<(), Self::Err> {
        let computed_operation_id = operation.envelope.operation_id().map_err(|err| {
            Error::Internal(format!(
                "Invalid federation AlephBFT pending operation envelope: {err}"
            ))
        })?;
        if computed_operation_id != operation.operation_id {
            return Err(Error::Internal(format!(
                "Federation AlephBFT pending operation ID mismatch: stored {}, envelope {}",
                operation.operation_id, computed_operation_id
            )));
        }
        if operation.ordered_group.as_ref().is_some_and(|group| {
            group
                .operation_ids
                .iter()
                .filter(|operation_id| **operation_id == operation.operation_id)
                .count()
                != 1
        }) {
            return Err(Error::Internal(format!(
                "Federation AlephBFT pending ordered group does not contain operation {} exactly once",
                operation.operation_id
            )));
        }

        let active_session_row = query(
            r#"
            SELECT active_session
            FROM federation_aleph_bft_session_state
            WHERE session_key = :session_key
            FOR UPDATE
            "#,
        )?
        .bind("session_key", FEDERATION_ALEPH_BFT_ACTIVE_SESSION_KEY)
        .fetch_one(&self.inner)
        .await?;
        let active_session = match active_session_row {
            Some(row) => {
                let column = row.into_iter().next().ok_or_else(|| {
                    Error::Internal(
                        "Federation AlephBFT active session row had no value during pending insert"
                            .to_string(),
                    )
                })?;
                Some(column_as_number!(column))
            }
            None => None,
        };
        if active_session.is_some_and(|active| operation.session_id < active) {
            return Err(Error::Internal(format!(
                "Federation AlephBFT pending operation {} belongs to stale session {}",
                operation.operation_id, operation.session_id
            )));
        }

        query(
            r#"
            INSERT INTO federation_aleph_bft_pending_operations
            (operation_id, session, envelope_json)
            VALUES
            (:operation_id, :session, :envelope_json)
            ON CONFLICT (operation_id)
            DO UPDATE SET
                session = EXCLUDED.session,
                envelope_json = EXCLUDED.envelope_json
            "#,
        )?
        .bind("operation_id", operation.operation_id.to_string())
        .bind("session", operation.session_id as i64)
        .bind(
            "envelope_json",
            serde_json::to_string(&StoredFederationAlephBftPendingEnvelope {
                envelope: operation.envelope.clone(),
                ordered_group: operation.ordered_group.clone(),
            })?,
        )
        .execute(&self.inner)
        .await?;

        Ok(())
    }

    async fn remove_federation_aleph_bft_pending_operation(
        &mut self,
        operation_id: FederationOperationId,
    ) -> Result<(), Self::Err> {
        query(
            r#"
            DELETE FROM federation_aleph_bft_pending_operations
            WHERE operation_id = :operation_id
            "#,
        )?
        .bind("operation_id", operation_id.to_string())
        .execute(&self.inner)
        .await?;

        Ok(())
    }

    async fn remove_federation_aleph_bft_pending_operations(
        &mut self,
        operation_ids: &[FederationOperationId],
    ) -> Result<(), Self::Err> {
        if operation_ids.is_empty() {
            return Ok(());
        }
        let ids = operation_ids
            .iter()
            .map(ToString::to_string)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        for chunk in ids.chunks(FEDERATION_SQL_IN_CLAUSE_CHUNK_SIZE) {
            query(
                r#"
                DELETE FROM federation_aleph_bft_pending_operations
                WHERE operation_id IN (:operation_ids)
                "#,
            )?
            .bind_vec("operation_ids", chunk.to_vec())?
            .execute(&self.inner)
            .await?;
        }
        Ok(())
    }
}

/// SQL bounds of an index range: start, exclusive end and row limit, each
/// saturated to the SQL integer range.
fn sql_index_range(range: FederationIndexRange) -> (i64, i64, i64) {
    let start = i64::try_from(range.start).unwrap_or(i64::MAX);
    let end = range
        .end
        .map_or(i64::MAX, |end| i64::try_from(end).unwrap_or(i64::MAX));
    let limit = range
        .limit
        .map_or(i64::MAX, |limit| i64::try_from(limit).unwrap_or(i64::MAX));
    (start, end, limit)
}

/// The latest accepted journal entry for `key`, ordered before `before`
/// when it is given.
async fn federation_journal_entry<C>(
    connection: &C,
    key: FederationJournalEntryKey<'_>,
    before: Option<u64>,
) -> Result<Option<FederationJournalEntry>, Error>
where
    C: DatabaseExecutor,
{
    let row = match (key, before) {
        (FederationJournalEntryKey::Index(operation_index), None) => {
            query(federation_journal_entry_select!(
                "WHERE operation_index = :operation_index"
            ))?
            .bind(
                "operation_index",
                i64::try_from(operation_index).unwrap_or(i64::MAX),
            )
            .fetch_one(connection)
            .await?
        }
        (FederationJournalEntryKey::Index(operation_index), Some(next_index)) => {
            if operation_index >= next_index {
                None
            } else {
                query(federation_journal_entry_select!(
                    "WHERE operation_index = :operation_index"
                ))?
                .bind(
                    "operation_index",
                    i64::try_from(operation_index).unwrap_or(i64::MAX),
                )
                .fetch_one(connection)
                .await?
            }
        }
        (FederationJournalEntryKey::Operation(operation_id), None) => {
            query(federation_journal_entry_select!(
                "WHERE operation_id = :operation_id ORDER BY operation_index DESC LIMIT 1"
            ))?
            .bind("operation_id", operation_id.to_string())
            .fetch_one(connection)
            .await?
        }
        (FederationJournalEntryKey::Operation(operation_id), Some(next_index)) => {
            query(federation_journal_entry_select!(
                "WHERE operation_id = :operation_id
                   AND operation_index < :next_index
                 ORDER BY operation_index DESC
                 LIMIT 1"
            ))?
            .bind("operation_id", operation_id.to_string())
            .bind("next_index", i64::try_from(next_index).unwrap_or(i64::MAX))
            .fetch_one(connection)
            .await?
        }
        (FederationJournalEntryKey::ConflictKey(conflict_key), None) => {
            query(federation_journal_entry_select!(
                "WHERE operation_index = (
                    SELECT MAX(operation_index)
                    FROM federation_journal_conflict_keys
                    WHERE conflict_key_json = :conflict_key_json
                )"
            ))?
            .bind("conflict_key_json", serde_json::to_string(conflict_key)?)
            .fetch_one(connection)
            .await?
        }
        (FederationJournalEntryKey::ConflictKey(conflict_key), Some(next_index)) => {
            query(federation_journal_entry_select!(
                "WHERE operation_index = (
                    SELECT MAX(operation_index)
                    FROM federation_journal_conflict_keys
                    WHERE conflict_key_json = :conflict_key_json
                      AND operation_index < :next_index
                )"
            ))?
            .bind("conflict_key_json", serde_json::to_string(conflict_key)?)
            .bind("next_index", i64::try_from(next_index).unwrap_or(i64::MAX))
            .fetch_one(connection)
            .await?
        }
    };
    row.map(sql_row_to_federation_journal_entry).transpose()
}

/// Highest `operation_index` of an `Applied` journal entry that reserved
/// `conflict_key`, optionally restricted to indices strictly below `before`.
async fn federation_applied_conflict_key_index<C>(
    connection: &C,
    conflict_key: &FederationOperationConflictKey,
    before: Option<u64>,
) -> Result<Option<u64>, Error>
where
    C: DatabaseExecutor,
{
    let conflict_key_json = serde_json::to_string(conflict_key)?;
    let status_applied = FederationOperationStatus::Applied.as_str();
    let column = match before {
        None => {
            query(
                r#"
                SELECT k.operation_index
                FROM federation_journal_conflict_keys AS k
                INNER JOIN federation_journal_entries AS e
                    ON e.operation_index = k.operation_index
                WHERE k.conflict_key_json = :conflict_key_json
                  AND e.status = :status
                ORDER BY k.operation_index DESC
                LIMIT 1
                "#,
            )?
            .bind("conflict_key_json", conflict_key_json)
            .bind("status", status_applied)
            .pluck(connection)
            .await?
        }
        Some(next_index) => {
            query(
                r#"
                SELECT k.operation_index
                FROM federation_journal_conflict_keys AS k
                INNER JOIN federation_journal_entries AS e
                    ON e.operation_index = k.operation_index
                WHERE k.conflict_key_json = :conflict_key_json
                  AND k.operation_index < :next_index
                  AND e.status = :status
                ORDER BY k.operation_index DESC
                LIMIT 1
                "#,
            )?
            .bind("conflict_key_json", conflict_key_json)
            .bind("next_index", i64::try_from(next_index).unwrap_or(i64::MAX))
            .bind("status", status_applied)
            .pluck(connection)
            .await?
        }
    };
    column
        .map(|col| Ok::<u64, Error>(column_as_number!(col)))
        .transpose()
}

#[async_trait]
impl<RM> FederationJournalDatabase for SQLMintDatabase<RM>
where
    RM: DatabasePool + 'static,
{
    type Err = Error;

    async fn get_federation_config(
        &self,
        federation_id: FederationId,
    ) -> Result<Option<FederationConfigSnapshot>, Self::Err> {
        let conn = self.conn().await?;
        let mut rows = query(
            r#"
            SELECT
                federation_id,
                config_digest,
                config_json
            FROM federation_config
            WHERE federation_id = :federation_id
            "#,
        )?
        .bind("federation_id", federation_id.to_string())
        .fetch_all(&*conn)
        .await?
        .into_iter();
        match rows.next() {
            Some(row) => sql_row_to_federation_config_snapshot(row).map(Some),
            None => Ok(None),
        }
    }

    async fn get_federation_journal_entries(
        &self,
        range: FederationIndexRange,
    ) -> Result<Vec<FederationJournalEntry>, Self::Err> {
        let conn = self.conn().await?;
        let (start, end, limit) = sql_index_range(range);
        query(federation_journal_entry_select!(
            "WHERE operation_index >= :start
             AND operation_index < :end
             ORDER BY operation_index ASC
             LIMIT :limit"
        ))?
        .bind("start", start)
        .bind("end", end)
        .bind("limit", limit)
        .fetch_all(&*conn)
        .await?
        .into_iter()
        .map(sql_row_to_federation_journal_entry)
        .collect()
    }

    async fn get_federation_journal_tip(&self) -> Result<Option<FederationJournalTip>, Self::Err> {
        let conn = self.conn().await?;
        query(
            r#"
            SELECT operation_index, order_digest, status
            FROM federation_journal_entries
            ORDER BY operation_index DESC
            LIMIT 1
            "#,
        )?
        .fetch_one(&*conn)
        .await?
        .map(sql_row_to_federation_journal_tip)
        .transpose()
    }

    async fn get_federation_journal_entry(
        &self,
        key: FederationJournalEntryKey<'_>,
        before: Option<u64>,
    ) -> Result<Option<FederationJournalEntry>, Self::Err> {
        let conn = self.conn().await?;
        federation_journal_entry(&*conn, key, before).await
    }

    async fn get_federation_applied_conflict_key_index(
        &self,
        conflict_key: &FederationOperationConflictKey,
        before: Option<u64>,
    ) -> Result<Option<u64>, Self::Err> {
        let conn = self.conn().await?;
        federation_applied_conflict_key_index(&*conn, conflict_key, before).await
    }

    async fn get_federation_journal_entries_by_keys(
        &self,
        operation_ids: &[FederationOperationId],
        conflict_keys: &[FederationOperationConflictKey],
        before: Option<u64>,
    ) -> Result<Vec<FederationJournalEntry>, Self::Err> {
        if operation_ids.is_empty() && conflict_keys.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn().await?;
        let mut entries = std::collections::BTreeMap::new();

        if !operation_ids.is_empty() {
            let unique_ids = operation_ids
                .iter()
                .map(ToString::to_string)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            for chunk in unique_ids.chunks(FEDERATION_SQL_IN_CLAUSE_CHUNK_SIZE) {
                let rows = match before {
                    None => {
                        query(federation_journal_entry_select!(
                            "WHERE operation_index IN (
                                SELECT MAX(operation_index)
                                FROM federation_journal_entries
                                WHERE operation_id IN (:operation_ids)
                                GROUP BY operation_id
                            )"
                        ))?
                        .bind_vec("operation_ids", chunk.to_vec())?
                        .fetch_all(&*conn)
                        .await?
                    }
                    Some(next_index) => {
                        query(federation_journal_entry_select!(
                            "WHERE operation_index IN (
                                SELECT MAX(operation_index)
                                FROM federation_journal_entries
                                WHERE operation_id IN (:operation_ids)
                                  AND operation_index < :next_index
                                GROUP BY operation_id
                            )"
                        ))?
                        .bind_vec("operation_ids", chunk.to_vec())?
                        .bind("next_index", i64::try_from(next_index).unwrap_or(i64::MAX))
                        .fetch_all(&*conn)
                        .await?
                    }
                };
                for row in rows {
                    let entry = sql_row_to_federation_journal_entry(row)?;
                    entries.insert(entry.index, entry);
                }
            }
        }

        if !conflict_keys.is_empty() {
            let unique_keys = conflict_keys
                .iter()
                .map(serde_json::to_string)
                .collect::<Result<std::collections::BTreeSet<_>, _>>()?
                .into_iter()
                .collect::<Vec<_>>();
            for chunk in unique_keys.chunks(FEDERATION_SQL_IN_CLAUSE_CHUNK_SIZE) {
                let rows = match before {
                    None => {
                        query(federation_journal_entry_select!(
                            "WHERE operation_index IN (
                                SELECT MAX(operation_index)
                                FROM federation_journal_conflict_keys
                                WHERE conflict_key_json IN (:conflict_keys)
                                GROUP BY conflict_key_json
                            )"
                        ))?
                        .bind_vec("conflict_keys", chunk.to_vec())?
                        .fetch_all(&*conn)
                        .await?
                    }
                    Some(next_index) => {
                        query(federation_journal_entry_select!(
                            "WHERE operation_index IN (
                                SELECT MAX(operation_index)
                                FROM federation_journal_conflict_keys
                                WHERE conflict_key_json IN (:conflict_keys)
                                  AND operation_index < :next_index
                                GROUP BY conflict_key_json
                            )"
                        ))?
                        .bind_vec("conflict_keys", chunk.to_vec())?
                        .bind("next_index", i64::try_from(next_index).unwrap_or(i64::MAX))
                        .fetch_all(&*conn)
                        .await?
                    }
                };
                for row in rows {
                    let entry = sql_row_to_federation_journal_entry(row)?;
                    entries.insert(entry.index, entry);
                }
            }
        }

        Ok(entries.into_values().collect())
    }

    async fn get_federation_journal_application_states(
        &self,
        operation_ids: &[FederationOperationId],
    ) -> Result<
        std::collections::BTreeMap<FederationOperationId, (u64, FederationApplicationState)>,
        Self::Err,
    > {
        if operation_ids.is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        let conn = self.conn().await?;
        let unique_ids = operation_ids
            .iter()
            .map(ToString::to_string)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let mut states = std::collections::BTreeMap::new();
        for chunk in unique_ids.chunks(FEDERATION_SQL_IN_CLAUSE_CHUNK_SIZE) {
            let rows = query(
                r#"
                SELECT operation_index, operation_id, status, rejection_json
                FROM federation_journal_entries
                WHERE operation_id IN (:operation_ids)
                ORDER BY operation_index ASC
                "#,
            )?
            .bind_vec("operation_ids", chunk.to_vec())?
            .fetch_all(&*conn)
            .await?;
            for row in rows {
                unpack_into!(let (operation_index, operation_id, status, rejection_json) = row);
                let operation_index: u64 = column_as_number!(operation_index);
                let operation_id = FederationOperationId::from_hex(column_as_string!(
                    &operation_id
                ))
                .map_err(|e| Error::Internal(format!("Invalid federation operation id: {e}")))?;
                let application = FederationApplicationState::from_parts(
                    operation_index,
                    status_from_str(&column_as_string!(&status))?,
                    optional_json(&rejection_json, "journal rejection")?,
                )
                .map_err(|e| {
                    Error::Internal(format!("Invalid federation application state: {e}"))
                })?;
                states.insert(operation_id, (operation_index, application));
            }
        }
        Ok(states)
    }

    async fn get_federation_journal_application_states_by_indices(
        &self,
        operation_indices: &[u64],
    ) -> Result<std::collections::BTreeMap<u64, FederationApplicationState>, Self::Err> {
        if operation_indices.is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        let conn = self.conn().await?;
        let unique_indices = operation_indices
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|index| i64::try_from(index).unwrap_or(i64::MAX))
            .collect::<Vec<_>>();
        let mut states = std::collections::BTreeMap::new();
        for chunk in unique_indices.chunks(FEDERATION_SQL_IN_CLAUSE_CHUNK_SIZE) {
            let rows = query(
                r#"
                SELECT operation_index, status, rejection_json
                FROM federation_journal_entries
                WHERE operation_index IN (:operation_indices)
                ORDER BY operation_index ASC
                "#,
            )?
            .bind_vec("operation_indices", chunk.to_vec())?
            .fetch_all(&*conn)
            .await?;
            for row in rows {
                unpack_into!(let (operation_index, status, rejection_json) = row);
                let operation_index: u64 = column_as_number!(operation_index);
                let application = FederationApplicationState::from_parts(
                    operation_index,
                    status_from_str(&column_as_string!(&status))?,
                    optional_json(&rejection_json, "journal rejection")?,
                )
                .map_err(|e| {
                    Error::Internal(format!("Invalid federation application state: {e}"))
                })?;
                states.insert(operation_index, application);
            }
        }
        Ok(states)
    }

    async fn get_federation_dkg_member_sequences(
        &self,
    ) -> Result<std::collections::BTreeMap<MemberId, u64>, Self::Err> {
        let conn = self.conn().await?;
        get_federation_dkg_member_sequences_inner(&*conn).await
    }

    async fn get_federation_checkpoint_frontier(
        &self,
    ) -> Result<FederationCheckpointFrontier, Self::Err> {
        let conn = self.conn().await?;
        query(
            r#"
            SELECT
                journal_next_index,
                journal_order_digest,
                finalized_next_item_index,
                finalized_item_digest,
                application_next_index,
                application_digest,
                trusted_checkpoint_id,
                latest_audited_checkpoint_id,
                latest_materialized_state_digest,
                materialized_state_audit_mismatch
            FROM federation_checkpoint_state
            WHERE state_key = :state_key
            "#,
        )?
        .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
        .fetch_one(&*conn)
        .await?
        .map(sql_row_to_federation_checkpoint_frontier)
        .transpose()
        .map(|frontier| frontier.unwrap_or_else(FederationCheckpointFrontier::genesis))
    }

    async fn get_federation_checkpoint(
        &self,
        selector: FederationCheckpointSelector,
    ) -> Result<Option<FederationCheckpoint>, Self::Err> {
        let conn = self.conn().await?;
        federation_checkpoint(&*conn, selector).await
    }

    async fn get_federation_checkpoint_signatures(
        &self,
        checkpoint_id: FederationCheckpointId,
    ) -> Result<Vec<FederationCheckpointSignature>, Self::Err> {
        let conn = self.conn().await?;
        query(
            r#"
            SELECT checkpoint_id, signer_member_id, signature_json
            FROM federation_checkpoint_signatures
            WHERE checkpoint_id = :checkpoint_id
            ORDER BY signer_member_id ASC
            "#,
        )?
        .bind("checkpoint_id", checkpoint_id.to_string())
        .fetch_all(&*conn)
        .await?
        .into_iter()
        .map(sql_row_to_federation_checkpoint_signature)
        .collect()
    }

    async fn get_federation_checkpoint_quorum(
        &self,
        selector: FederationCheckpointSelector,
    ) -> Result<Option<FederationCheckpointQuorum>, Self::Err> {
        let conn = self.conn().await?;
        federation_checkpoint_quorum(&*conn, selector).await
    }

    async fn get_federation_state_snapshots(
        &self,
    ) -> Result<Vec<FederationStateSnapshotInfo>, Self::Err> {
        let conn = self.conn().await?;
        super::state_transfer::get_state_snapshots(&*conn).await
    }

    async fn get_federation_state_snapshot_rows(
        &self,
        checkpoint_id: FederationCheckpointId,
        from_row_index: u64,
        limit: usize,
    ) -> Result<Vec<FederationStateSnapshotRow>, Self::Err> {
        let conn = self.conn().await?;
        super::state_transfer::get_state_snapshot_rows(&*conn, checkpoint_id, from_row_index, limit)
            .await
    }

    async fn get_federation_state_transfer_window_bounds(
        &self,
        checkpoint: &FederationCheckpoint,
    ) -> Result<FederationStateTransferWindowBounds, Self::Err> {
        let conn = self.conn().await?;
        federation_state_transfer_window_start(&*conn, checkpoint).await
    }

    async fn get_federation_retention_floor(
        &self,
    ) -> Result<Option<FederationRetentionFloor>, Self::Err> {
        let conn = self.conn().await?;
        federation_retention_floor(&*conn).await
    }

    async fn get_federation_materialized_state_floor(
        &self,
        checkpoint: &FederationCheckpoint,
    ) -> Result<u64, Self::Err> {
        let conn = self.conn().await?;
        federation_materialized_state_floor(&*conn, checkpoint).await
    }

    async fn get_federation_aleph_bft_finalized_items(
        &self,
        range: FederationIndexRange,
    ) -> Result<Vec<FederationAlephBftFinalizedItem>, Self::Err> {
        let conn = self.conn().await?;
        let (start, end, limit) = sql_index_range(range);
        query(federation_aleph_bft_finalized_item_select!(
            "WHERE accepted_item_index >= :start
             AND accepted_item_index < :end
             ORDER BY accepted_item_index ASC
             LIMIT :limit"
        ))?
        .bind("start", start)
        .bind("end", end)
        .bind("limit", limit)
        .fetch_all(&*conn)
        .await?
        .into_iter()
        .map(sql_row_to_federation_aleph_bft_finalized_item)
        .collect()
    }

    async fn get_federation_aleph_bft_backup_chunks(
        &self,
        session: u64,
        range: FederationIndexRange,
    ) -> Result<Vec<Vec<u8>>, Self::Err> {
        let conn = self.conn().await?;
        let (start, end, limit) = sql_index_range(range);
        let rows = query(
            r#"
            SELECT backup_bytes
            FROM federation_aleph_bft_backups
            WHERE session = :session
              AND chunk_index >= :start
              AND chunk_index < :end
            ORDER BY chunk_index ASC
            LIMIT :limit
            "#,
        )?
        .bind("session", session as i64)
        .bind("start", start)
        .bind("end", end)
        .bind("limit", limit)
        .fetch_all(&*conn)
        .await?;

        let mut chunks = Vec::with_capacity(rows.len());
        for mut row in rows {
            let bytes = row.remove(0);
            chunks.push(column_as_binary!(&bytes).to_vec());
        }

        Ok(chunks)
    }

    async fn get_federation_aleph_bft_backup_metadata(
        &self,
        session: u64,
    ) -> Result<FederationAlephBftBackupMetadata, Self::Err> {
        let conn = self.conn().await?;
        let mut row = query(
            r#"
            SELECT COUNT(*), COALESCE(SUM(LENGTH(backup_bytes)), 0)
            FROM federation_aleph_bft_backups
            WHERE session = :session
            "#,
        )?
        .bind("session", session as i64)
        .fetch_one(&*conn)
        .await?
        .ok_or_else(|| Error::Internal("AlephBFT backup metadata row is missing".to_string()))?;
        if row.len() != 2 {
            return Err(Error::Internal(
                "AlephBFT backup metadata row has an unexpected shape".to_string(),
            ));
        }
        let total_bytes = row.pop().expect("backup metadata length checked");
        let chunk_count = row.pop().expect("backup metadata length checked");
        Ok(FederationAlephBftBackupMetadata {
            chunk_count: column_as_number!(chunk_count),
            total_bytes: column_as_number!(total_bytes),
        })
    }

    async fn get_federation_aleph_bft_active_session(&self) -> Result<Option<u64>, Self::Err> {
        let conn = self.conn().await?;
        query(
            r#"
            SELECT active_session
            FROM federation_aleph_bft_session_state
            WHERE session_key = :session_key
            "#,
        )?
        .bind("session_key", FEDERATION_ALEPH_BFT_ACTIVE_SESSION_KEY)
        .fetch_one(&*conn)
        .await?
        .map(|mut row| {
            let active_session = row.remove(0);
            Ok(column_as_number!(active_session))
        })
        .transpose()
    }

    async fn get_federation_aleph_bft_pending_operations(
        &self,
        session: u64,
    ) -> Result<Vec<FederationAlephBftPendingOperationRecord>, Self::Err> {
        let conn = self.conn().await?;
        query(
            r#"
            SELECT
                operation_id,
                session,
                envelope_json
            FROM federation_aleph_bft_pending_operations
            WHERE session = :session
            ORDER BY operation_id ASC
            "#,
        )?
        .bind("session", session as i64)
        .fetch_all(&*conn)
        .await?
        .into_iter()
        .map(sql_row_to_federation_aleph_bft_pending_operation)
        .collect()
    }
}
