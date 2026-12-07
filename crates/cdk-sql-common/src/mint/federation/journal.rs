use super::*;

async fn ensure_federation_checkpoint_state<RM>(
    transaction: &SQLTransaction<RM>,
) -> Result<(), Error>
where
    RM: DatabasePool + 'static,
{
    query(
        r#"
        INSERT INTO federation_checkpoint_state
        (
            state_key,
            journal_next_index,
            journal_order_digest,
            finalized_next_item_index,
            finalized_item_digest,
            application_next_index,
            application_digest,
            materialized_state_audit_mismatch
        )
        VALUES
        (
            :state_key,
            0,
            :journal_order_digest,
            0,
            :finalized_item_digest,
            0,
            :application_digest,
            0
        )
        ON CONFLICT (state_key) DO NOTHING
        "#,
    )?
    .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
    .bind(
        "journal_order_digest",
        FederationJournalDigest::genesis().to_string(),
    )
    .bind(
        "finalized_item_digest",
        FederationFinalizedItemDigest::genesis().to_string(),
    )
    .bind(
        "application_digest",
        FederationApplicationDigest::genesis().to_string(),
    )
    .execute(&transaction.inner)
    .await?;
    Ok(())
}

async fn federation_checkpoint_frontier_for_update<RM>(
    transaction: &SQLTransaction<RM>,
) -> Result<FederationCheckpointFrontier, Error>
where
    RM: DatabasePool + 'static,
{
    ensure_federation_checkpoint_state(transaction).await?;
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
        FOR UPDATE
        "#,
    )?
    .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
    .fetch_one(&transaction.inner)
    .await?
    .ok_or_else(|| Error::Internal("Federation checkpoint state row disappeared".to_string()))
    .and_then(sql_row_to_federation_checkpoint_frontier)
}

const FEDERATION_FRONTIER_ADVANCE_BATCH_LIMIT: i64 = 1000;
const FEDERATION_SQL_IN_CLAUSE_CHUNK_SIZE: usize = 200;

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

async fn advance_federation_journal_frontier<RM>(
    transaction: &SQLTransaction<RM>,
) -> Result<(), Error>
where
    RM: DatabasePool + 'static,
{
    let mut frontier = federation_checkpoint_frontier_for_update(transaction).await?;
    let initial_next_index = frontier.journal_next_index;
    loop {
        let rows = query(
            r#"
            SELECT operation_index, previous_order_digest, order_digest
            FROM federation_journal_entries
            WHERE operation_index >= :start_index
            ORDER BY operation_index ASC
            LIMIT :limit
            FOR UPDATE
            "#,
        )?
        .bind("start_index", frontier.journal_next_index as i64)
        .bind("limit", FEDERATION_FRONTIER_ADVANCE_BATCH_LIMIT)
        .fetch_all(&transaction.inner)
        .await?;
        let fetched = rows.len();
        if fetched == 0 {
            break;
        }
        let mut hit_gap = false;
        for row in rows {
            unpack_into!(let (operation_index, previous_order_digest, order_digest) = row);
            let operation_index: u64 = column_as_number!(operation_index);
            if operation_index != frontier.journal_next_index {
                hit_gap = true;
                break;
            }
            let previous_order_digest =
                FederationJournalDigest::from_hex(column_as_string!(&previous_order_digest))
                    .map_err(|e| {
                        Error::Internal(format!("Invalid federation journal digest: {e}"))
                    })?;
            let order_digest = FederationJournalDigest::from_hex(column_as_string!(&order_digest))
                .map_err(|e| Error::Internal(format!("Invalid federation journal digest: {e}")))?;
            if previous_order_digest != frontier.journal_order_digest {
                return Err(Error::Internal(format!(
                    "Federation journal frontier digest mismatch at index {}",
                    frontier.journal_next_index
                )));
            }
            frontier.journal_next_index = frontier
                .journal_next_index
                .checked_add(1)
                .ok_or_else(|| Error::Internal("Federation journal cursor overflow".to_string()))?;
            frontier.journal_order_digest = order_digest;
        }
        if hit_gap || (fetched as i64) < FEDERATION_FRONTIER_ADVANCE_BATCH_LIMIT {
            break;
        }
    }

    if frontier.journal_next_index == initial_next_index {
        return Ok(());
    }

    query(
        r#"
        UPDATE federation_checkpoint_state
        SET
            journal_next_index = :journal_next_index,
            journal_order_digest = :journal_order_digest
        WHERE state_key = :state_key
        "#,
    )?
    .bind("journal_next_index", frontier.journal_next_index as i64)
    .bind(
        "journal_order_digest",
        frontier.journal_order_digest.to_string(),
    )
    .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
    .execute(&transaction.inner)
    .await?;
    Ok(())
}

async fn advance_federation_application_frontier<RM>(
    transaction: &SQLTransaction<RM>,
) -> Result<(), Error>
where
    RM: DatabasePool + 'static,
{
    let mut frontier = federation_checkpoint_frontier_for_update(transaction).await?;
    let initial_next_index = frontier.application_next_index;
    'outer: while frontier.application_next_index < frontier.journal_next_index {
        let rows = query(
            r#"
            SELECT operation_index, operation_id, status, rejection_json
            FROM federation_journal_entries
            WHERE operation_index >= :start_index
              AND operation_index < :end_index
            ORDER BY operation_index ASC
            LIMIT :limit
            FOR UPDATE
            "#,
        )?
        .bind("start_index", frontier.application_next_index as i64)
        .bind("end_index", frontier.journal_next_index as i64)
        .bind("limit", FEDERATION_FRONTIER_ADVANCE_BATCH_LIMIT)
        .fetch_all(&transaction.inner)
        .await?;
        if rows.is_empty() {
            return Err(Error::Internal(format!(
                "Federation application frontier is missing journal index {}",
                frontier.application_next_index
            )));
        }
        for row in rows {
            unpack_into!(let (operation_index, operation_id, status, rejection_json) = row);
            let operation_index: u64 = column_as_number!(operation_index);
            if operation_index != frontier.application_next_index {
                return Err(Error::Internal(format!(
                    "Federation application frontier is missing journal index {}",
                    frontier.application_next_index
                )));
            }
            let operation_id = FederationOperationId::from_hex(column_as_string!(&operation_id))
                .map_err(|e| Error::Internal(format!("Invalid federation operation id: {e}")))?;
            let application = FederationApplicationState::from_parts(
                operation_index,
                status_from_str(&column_as_string!(&status))?,
                optional_json(&rejection_json, "journal rejection")?,
            )
            .map_err(|e| Error::Internal(format!("Invalid federation application state: {e}")))?;
            if !application.is_terminal() {
                break 'outer;
            }
            let next_digest = frontier
                .application_digest
                .append_terminal(operation_index, operation_id, &application)
                .map_err(|e| Error::Internal(format!("Invalid terminal application state: {e}")))?;
            let rows_affected = query(
                r#"
                UPDATE federation_journal_entries
                SET application_digest = :application_digest
                WHERE operation_index = :operation_index
                  AND (
                        application_digest IS NULL
                        OR application_digest = :application_digest
                      )
                "#,
            )?
            .bind("operation_index", operation_index as i64)
            .bind("application_digest", next_digest.to_string())
            .execute(&transaction.inner)
            .await?;
            if rows_affected == 0 {
                return Err(Error::Internal(format!(
                    "Conflicting federation application digest at index {}",
                    operation_index
                )));
            }
            frontier.application_next_index = frontier
                .application_next_index
                .checked_add(1)
                .ok_or_else(|| {
                    Error::Internal("Federation application cursor overflow".to_string())
                })?;
            frontier.application_digest = next_digest;
        }
    }

    if frontier.application_next_index == initial_next_index {
        return Ok(());
    }

    query(
        r#"
        UPDATE federation_checkpoint_state
        SET
            application_next_index = :application_next_index,
            application_digest = :application_digest
        WHERE state_key = :state_key
        "#,
    )?
    .bind(
        "application_next_index",
        frontier.application_next_index as i64,
    )
    .bind(
        "application_digest",
        frontier.application_digest.to_string(),
    )
    .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
    .execute(&transaction.inner)
    .await?;
    Ok(())
}

async fn record_federation_materialized_state_keys<RM>(
    transaction: &SQLTransaction<RM>,
    entry: &FederationJournalEntry,
) -> Result<(), Error>
where
    RM: DatabasePool + 'static,
{
    let records = entry.materialized_state_keys().map_err(|e| {
        Error::Internal(format!(
            "Could not derive federation materialized-state keys: {e}"
        ))
    })?;
    for record in records {
        query(
            r#"
            INSERT INTO federation_materialized_state_keys
            (state_kind, state_key, operation_index, operation_id, record_json)
            VALUES
            (:state_kind, :state_key, :operation_index, :operation_id, :record_json)
            ON CONFLICT (state_kind, state_key)
            DO UPDATE SET
                operation_index = EXCLUDED.operation_index,
                operation_id = EXCLUDED.operation_id,
                record_json = EXCLUDED.record_json
            WHERE federation_materialized_state_keys.operation_id <> EXCLUDED.operation_id
            "#,
        )?
        .bind("state_kind", record.kind_label())
        .bind("state_key", record.row_key())
        .bind("operation_index", record.operation_index as i64)
        .bind("operation_id", record.operation_id.to_string())
        .bind("record_json", serde_json::to_string(&record)?)
        .execute(&transaction.inner)
        .await?;
    }
    Ok(())
}

async fn advance_federation_finalized_item_frontier<RM>(
    transaction: &SQLTransaction<RM>,
) -> Result<(), Error>
where
    RM: DatabasePool + 'static,
{
    let mut frontier = federation_checkpoint_frontier_for_update(transaction).await?;
    let initial_next_index = frontier.finalized_next_item_index;
    loop {
        let rows = query(federation_aleph_bft_finalized_item_select!(
            "WHERE accepted_item_index >= :start_index
             ORDER BY accepted_item_index ASC
             LIMIT :limit
             FOR UPDATE"
        ))?
        .bind("start_index", frontier.finalized_next_item_index as i64)
        .bind("limit", FEDERATION_FRONTIER_ADVANCE_BATCH_LIMIT)
        .fetch_all(&transaction.inner)
        .await?;
        let fetched = rows.len();
        if fetched == 0 {
            break;
        }
        let mut hit_gap = false;
        for row in rows {
            let item = sql_row_to_federation_aleph_bft_finalized_item(row)?;
            if item.accepted_item_index != frontier.finalized_next_item_index {
                hit_gap = true;
                break;
            }
            let next_digest = frontier
                .finalized_item_digest
                .append(&item)
                .map_err(|e| Error::Internal(format!("Invalid finalized item: {e}")))?;
            let rows_affected = query(
                r#"
                UPDATE federation_aleph_bft_finalized_items
                SET finalized_item_digest = :finalized_item_digest
                WHERE accepted_item_index = :accepted_item_index
                  AND (
                        finalized_item_digest IS NULL
                        OR finalized_item_digest = :finalized_item_digest
                      )
                "#,
            )?
            .bind("accepted_item_index", item.accepted_item_index as i64)
            .bind("finalized_item_digest", next_digest.to_string())
            .execute(&transaction.inner)
            .await?;
            if rows_affected == 0 {
                return Err(Error::Internal(format!(
                    "Conflicting federation finalized-item digest at index {}",
                    item.accepted_item_index
                )));
            }
            frontier.finalized_next_item_index = frontier
                .finalized_next_item_index
                .checked_add(1)
                .ok_or_else(|| {
                    Error::Internal("Federation finalized-item cursor overflow".to_string())
                })?;
            frontier.finalized_item_digest = next_digest;
        }
        if hit_gap || (fetched as i64) < FEDERATION_FRONTIER_ADVANCE_BATCH_LIMIT {
            break;
        }
    }

    if frontier.finalized_next_item_index == initial_next_index {
        return Ok(());
    }

    query(
        r#"
        UPDATE federation_checkpoint_state
        SET
            finalized_next_item_index = :finalized_next_item_index,
            finalized_item_digest = :finalized_item_digest
        WHERE state_key = :state_key
        "#,
    )?
    .bind(
        "finalized_next_item_index",
        frontier.finalized_next_item_index as i64,
    )
    .bind(
        "finalized_item_digest",
        frontier.finalized_item_digest.to_string(),
    )
    .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
    .execute(&transaction.inner)
    .await?;
    Ok(())
}

async fn insert_federation_checkpoint<RM>(
    transaction: &SQLTransaction<RM>,
    checkpoint: &FederationCheckpoint,
) -> Result<FederationCheckpointId, Error>
where
    RM: DatabasePool + 'static,
{
    let checkpoint_id = checkpoint
        .id()
        .map_err(|e| Error::Internal(format!("Invalid federation checkpoint: {e}")))?;
    let checkpoint_json = serde_json::to_string(checkpoint)?;
    let rows_affected = query(
        r#"
        INSERT INTO federation_checkpoints
        (
            checkpoint_id,
            checkpoint_kind,
            scheduled_checkpoint_sequence,
            scheduled_anchor_id,
            journal_next_index,
            finalized_next_item_index,
            checkpoint_json
        )
        VALUES
        (
            :checkpoint_id,
            :checkpoint_kind,
            :scheduled_checkpoint_sequence,
            :scheduled_anchor_id,
            :journal_next_index,
            :finalized_next_item_index,
            :checkpoint_json
        )
        ON CONFLICT (checkpoint_id)
        DO UPDATE SET checkpoint_json = EXCLUDED.checkpoint_json
        WHERE federation_checkpoints.checkpoint_kind = EXCLUDED.checkpoint_kind
          AND federation_checkpoints.scheduled_checkpoint_sequence = EXCLUDED.scheduled_checkpoint_sequence
          AND (
                federation_checkpoints.scheduled_anchor_id = EXCLUDED.scheduled_anchor_id
                OR (
                    federation_checkpoints.scheduled_anchor_id IS NULL
                    AND EXCLUDED.scheduled_anchor_id IS NULL
                )
              )
          AND federation_checkpoints.journal_next_index = EXCLUDED.journal_next_index
          AND federation_checkpoints.finalized_next_item_index = EXCLUDED.finalized_next_item_index
          AND federation_checkpoints.checkpoint_json = EXCLUDED.checkpoint_json
        "#,
    )?
    .bind("checkpoint_id", checkpoint_id.to_string())
    .bind("checkpoint_kind", checkpoint_kind_to_str(checkpoint.kind))
    .bind(
        "scheduled_checkpoint_sequence",
        checkpoint.scheduled_checkpoint_sequence as i64,
    )
    .bind(
        "scheduled_anchor_id",
        checkpoint.scheduled_anchor_id.map(|anchor| anchor.to_string()),
    )
    .bind("journal_next_index", checkpoint.journal_next_index as i64)
    .bind(
        "finalized_next_item_index",
        checkpoint.finalized_next_item_index as i64,
    )
    .bind("checkpoint_json", checkpoint_json)
    .execute(&transaction.inner)
    .await?;
    if rows_affected == 0 {
        return Err(Error::Internal(format!(
            "Conflicting federation checkpoint payload for ID {checkpoint_id}"
        )));
    }
    Ok(checkpoint_id)
}

/// Checkpoint whose snapshot this member installed, if any.
///
/// Journal and finalized-item positions at or below it hold no local rows;
/// its signed cursors stand for them.
async fn federation_state_transfer_base<C>(
    connection: &C,
) -> Result<Option<FederationCheckpoint>, Error>
where
    C: DatabaseExecutor,
{
    query(
        r#"
        SELECT c.checkpoint_id, c.checkpoint_json
        FROM federation_checkpoint_state AS s
        INNER JOIN federation_checkpoints AS c
            ON c.checkpoint_id = s.state_transfer_base_checkpoint_id
        WHERE s.state_key = :state_key
        "#,
    )?
    .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
    .fetch_one(connection)
    .await?
    .map(sql_row_to_federation_checkpoint)
    .transpose()
}

/// Retention floor recorded by history pruning or a state transfer, if any.
async fn federation_retention_floor<C>(
    connection: &C,
) -> Result<Option<FederationRetentionFloor>, Error>
where
    C: DatabaseExecutor,
{
    let Some(row) = query(
        r#"
        SELECT retention_floor_json
        FROM federation_checkpoint_state
        WHERE state_key = :state_key
        "#,
    )?
    .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
    .fetch_one(connection)
    .await?
    else {
        return Ok(None);
    };
    unpack_into!(let (floor_json) = row);
    column_as_nullable_string!(&floor_json)
        .map(|json| {
            serde_json::from_str(&json)
                .map_err(|e| Error::Internal(format!("Invalid federation retention floor: {e}")))
        })
        .transpose()
}

async fn store_federation_retention_floor<RM>(
    transaction: &SQLTransaction<RM>,
    floor: &FederationRetentionFloor,
) -> Result<(), Error>
where
    RM: DatabasePool + 'static,
{
    query(
        r#"
        UPDATE federation_checkpoint_state
        SET retention_floor_json = :floor_json
        WHERE state_key = :state_key
        "#,
    )?
    .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
    .bind("floor_json", serde_json::to_string(floor)?)
    .execute(&transaction.inner)
    .await?;
    Ok(())
}

/// Session that finalized the item at `item_index`, if it is stored.
async fn federation_finalized_item_session<C>(
    connection: &C,
    item_index: u64,
) -> Result<Option<u64>, Error>
where
    C: DatabaseExecutor,
{
    query(
        r#"
        SELECT session
        FROM federation_aleph_bft_finalized_items
        WHERE accepted_item_index = :accepted_item_index
        "#,
    )?
    .bind("accepted_item_index", item_index as i64)
    .fetch_one(connection)
    .await?
    .and_then(|row| row.into_iter().next())
    .map(|column| Ok::<u64, Error>(column_as_number!(column)))
    .transpose()
}

/// Advance the retention floor if the scheduled checkpoint sequence moved.
///
/// The floor is the scheduled checkpoint before the latest one the trusted
/// checkpoint covers, or the start of the latest one's validity window if
/// that is earlier, and never above `keep_journal_from`. It never moves back,
/// and it is recorded with the digests just before it while those rows exist.
async fn advance_federation_retention_floor<RM>(
    transaction: &SQLTransaction<RM>,
    trusted: &FederationCheckpoint,
    stored: Option<FederationRetentionFloor>,
    keep_journal_from: Option<u64>,
) -> Result<Option<FederationRetentionFloor>, Error>
where
    RM: DatabasePool + 'static,
{
    let checkpoints = query(
        r#"
        SELECT c.checkpoint_id, c.checkpoint_json
        FROM federation_checkpoints AS c
        INNER JOIN federation_checkpoint_quorums AS q
            ON q.checkpoint_id = c.checkpoint_id
        WHERE c.checkpoint_kind = :checkpoint_kind
          AND c.journal_next_index <= :journal_next_index
          AND c.finalized_next_item_index <= :finalized_next_item_index
        ORDER BY
            c.scheduled_checkpoint_sequence DESC,
            c.finalized_next_item_index DESC,
            c.checkpoint_id DESC
        LIMIT 2
        "#,
    )?
    .bind(
        "checkpoint_kind",
        checkpoint_kind_to_str(FederationCheckpointKind::Scheduled),
    )
    .bind("journal_next_index", trusted.journal_next_index as i64)
    .bind(
        "finalized_next_item_index",
        trusted.finalized_next_item_index as i64,
    )
    .fetch_all(&transaction.inner)
    .await?
    .into_iter()
    .map(sql_row_to_federation_checkpoint)
    .collect::<Result<Vec<_>, _>>()?;
    let (Some(latest), Some(previous)) = (checkpoints.first(), checkpoints.get(1)) else {
        return Ok(stored);
    };
    // A window that reaches below the floor cannot be measured from the rows
    // that are left; keep the floor until the checkpoints move on.
    if stored.is_some_and(|stored| !stored.retains_window_of(latest)) {
        return Ok(stored);
    }
    let (mut journal_start, mut item_start) =
        federation_unpinned_retention_floor(&transaction.inner, latest, previous).await?;
    if let Some(keep) = keep_journal_from.filter(|keep| *keep < journal_start) {
        journal_start = keep;
        let pinned_item = query(
            r#"
            SELECT ordered_item_index
            FROM federation_journal_entries
            WHERE operation_index = :operation_index
            "#,
        )?
        .bind("operation_index", keep as i64)
        .fetch_one(&transaction.inner)
        .await?
        .and_then(|row| row.into_iter().next())
        .and_then(|column| match column {
            Column::Null => None,
            column => Some(column),
        })
        .map(|column| Ok::<u64, Error>(column_as_number!(column)))
        .transpose()?;
        if let Some(pinned_item) = pinned_item {
            item_start = item_start.min(pinned_item);
        }
    }
    if let Some(stored) = stored {
        if journal_start <= stored.journal_start && item_start <= stored.item_start {
            return Ok(Some(stored));
        }
        journal_start = journal_start.max(stored.journal_start);
        item_start = item_start.max(stored.item_start);
    }
    let floor = FederationRetentionFloor {
        checkpoint_id: previous
            .id()
            .map_err(|e| Error::Internal(format!("Invalid federation checkpoint: {e}")))?,
        journal_start,
        item_start,
        item_start_session: federation_finalized_item_session(&transaction.inner, item_start)
            .await?
            .unwrap_or(latest.aleph_bft_session),
        journal_base_digest: federation_journal_digest_at(&transaction.inner, journal_start)
            .await?,
        item_base_digest: federation_finalized_item_digest_at(&transaction.inner, item_start)
            .await?,
        application_base_digest: federation_application_digest_at(
            &transaction.inner,
            journal_start,
        )
        .await?,
    };
    store_federation_retention_floor(transaction, &floor).await?;
    Ok(Some(floor))
}

/// Earliest journal entry that live mint state still reads by operation id.
///
/// A melt saga finalizes against its operation's entry, and a Bark action
/// reads its plan entries until it is retired (a final phase, and its bound
/// quote settled): observations of a finished payment still read the plan
/// until the quote is paid. A retired action is never read again. The table
/// exists whether or not Bark is built.
async fn federation_live_state_retention_pin<C>(connection: &C) -> Result<Option<u64>, Error>
where
    C: DatabaseExecutor,
{
    let mut pins = Vec::with_capacity(2);
    for sql in [
        r#"
        SELECT MIN(j.operation_index)
        FROM saga_state AS s
        INNER JOIN federation_journal_entries AS j
            ON j.operation_id = s.federation_operation_id
        "#,
        r#"
        SELECT MIN(origin_operation_index)
        FROM federation_bark_actions
        WHERE retired_operation_index IS NULL
        "#,
    ] {
        let pin = query(sql)?
            .fetch_one(connection)
            .await?
            .and_then(|row| row.into_iter().next())
            .and_then(|column| match column {
                Column::Null => None,
                column => Some(column),
            })
            .map(|column| Ok::<u64, Error>(column_as_number!(column)))
            .transpose()?;
        pins.extend(pin);
    }
    Ok(pins.into_iter().min())
}

/// Tables a member reset empties, children before the rows they reference.
/// Every table exists whether or not Bark is built.
const FEDERATION_MEMBER_RESET_TABLES: &[&str] = &[
    // Federation consensus history and checkpoints.
    "federation_journal_conflict_keys",
    "federation_journal_entries",
    "federation_aleph_bft_finalized_items",
    "federation_aleph_bft_backups",
    "federation_aleph_bft_pending_operations",
    "federation_aleph_bft_session_state",
    "federation_checkpoint_signatures",
    "federation_checkpoint_quorums",
    "federation_checkpoints",
    "federation_checkpoint_state",
    "federation_state_snapshot_rows",
    "federation_state_snapshots",
    // Federation application state.
    "federation_materialized_state_keys",
    "federation_payment_observations",
    "federation_signature_shares",
    "federation_bark_transitions",
    "federation_bark_observations",
    "federation_bark_reservations",
    "federation_bark_derivation_allocations",
    "federation_bark_vtxos",
    "federation_bark_actions",
    // Mint business rows.
    "mint_quote_payments",
    "mint_quote_issued",
    "melt_request",
    "proof",
    "blind_signature",
    "saga_state",
    "completed_operations",
    "keyset_amounts",
    "melt_quote",
    "mint_quote",
];

/// Key-value namespaces a member reset empties: the consensus projections,
/// the federation payment schedule and the Bark replay markers.
const FEDERATION_MEMBER_RESET_KV_NAMESPACES: &[&str] =
    &["federation", "cdk_federation", "cdk_bark"];

async fn reset_federation_member_state_rows<C>(connection: &C) -> Result<u64, Error>
where
    C: DatabaseExecutor,
{
    let mut deleted = 0_u64;
    for table in FEDERATION_MEMBER_RESET_TABLES {
        let rows = query(&format!("DELETE FROM {table}"))?
            .execute(connection)
            .await?;
        deleted = deleted.saturating_add(u64::try_from(rows).unwrap_or(u64::MAX));
    }
    for namespace in FEDERATION_MEMBER_RESET_KV_NAMESPACES {
        let rows = query(
            r#"
            DELETE FROM kv_store
            WHERE primary_namespace = :primary_namespace
            "#,
        )?
        .bind("primary_namespace", *namespace)
        .execute(connection)
        .await?;
        deleted = deleted.saturating_add(u64::try_from(rows).unwrap_or(u64::MAX));
    }
    Ok(deleted)
}

/// Delete one bounded batch of retired terminal rows below `floor`.
///
/// Every row deleted here is retired below the retention floor, so every
/// later checkpoint's materialized-state digest already leaves it out and no
/// operation reads it.
async fn prune_federation_terminal_rows_below<C>(
    connection: &C,
    floor: u64,
    limit: u64,
) -> Result<u64, Error>
where
    C: DatabaseExecutor,
{
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = query(
        r#"
        DELETE FROM federation_payment_observations
        WHERE operation_id IN (
            SELECT operation_id
            FROM federation_payment_observations
            WHERE terminal_operation_index < :floor
            ORDER BY terminal_operation_index ASC, operation_id ASC
            LIMIT :limit
        )
        "#,
    )?
    .bind("floor", floor as i64)
    .bind("limit", limit)
    .execute(connection)
    .await?;
    let mut deleted = u64::try_from(rows).unwrap_or(u64::MAX);
    // Transitions and observations of Bark actions retired below the floor;
    // the action row stays as the guard against replays. The tables exist
    // whether or not Bark is built.
    for table in [
        "federation_bark_transitions",
        "federation_bark_observations",
    ] {
        let sql = format!(
            r#"
            DELETE FROM {table}
            WHERE operation_id IN (
                SELECT r.operation_id
                FROM {table} AS r
                INNER JOIN federation_bark_actions AS a
                    ON a.action_id = r.action_id
                WHERE a.retired_operation_index < :floor
                ORDER BY r.operation_index ASC
                LIMIT :limit
            )
            "#
        );
        let rows = query(&sql)?
            .bind("floor", floor as i64)
            .bind("limit", limit)
            .execute(connection)
            .await?;
        deleted = deleted.saturating_add(u64::try_from(rows).unwrap_or(u64::MAX));
    }
    Ok(deleted)
}

/// Delete one bounded batch of consensus history below the retention floor.
async fn prune_federation_history_below_floor<RM>(
    transaction: &SQLTransaction<RM>,
    limit: u64,
    keep_journal_from: Option<u64>,
) -> Result<u64, Error>
where
    RM: DatabasePool + 'static,
{
    let frontier = federation_checkpoint_frontier_for_update(transaction).await?;
    let Some(trusted_id) = frontier.trusted_checkpoint_id else {
        return Ok(0);
    };
    let Some(trusted) = query(
        r#"
        SELECT checkpoint_id, checkpoint_json
        FROM federation_checkpoints
        WHERE checkpoint_id = :checkpoint_id
        "#,
    )?
    .bind("checkpoint_id", trusted_id.to_string())
    .fetch_one(&transaction.inner)
    .await?
    .map(sql_row_to_federation_checkpoint)
    .transpose()?
    else {
        return Ok(0);
    };
    let stored = federation_retention_floor(&transaction.inner).await?;
    let keep_journal_from = keep_journal_from
        .into_iter()
        .chain(federation_live_state_retention_pin(&transaction.inner).await?)
        .min();
    let Some(floor) =
        advance_federation_retention_floor(transaction, &trusted, stored, keep_journal_from)
            .await?
    else {
        return Ok(0);
    };
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut deleted = 0_u64;

    let journal_batch_end = query(
        r#"
        SELECT MAX(operation_index)
        FROM (
            SELECT operation_index
            FROM federation_journal_entries
            WHERE operation_index < :floor
            ORDER BY operation_index ASC
            LIMIT :limit
        ) AS batch
        "#,
    )?
    .bind("floor", floor.journal_start as i64)
    .bind("limit", limit)
    .fetch_one(&transaction.inner)
    .await?
    .and_then(|row| row.into_iter().next())
    .and_then(|column| match column {
        Column::Null => None,
        column => Some(column),
    })
    .map(|column| Ok::<u64, Error>(column_as_number!(column)))
    .transpose()?;
    if let Some(end) = journal_batch_end {
        query(
            r#"
            DELETE FROM federation_journal_conflict_keys
            WHERE operation_index <= :end
            "#,
        )?
        .bind("end", end as i64)
        .execute(&transaction.inner)
        .await?;
        let rows = query(
            r#"
            DELETE FROM federation_journal_entries
            WHERE operation_index <= :end
            "#,
        )?
        .bind("end", end as i64)
        .execute(&transaction.inner)
        .await?;
        deleted = deleted.saturating_add(u64::try_from(rows).unwrap_or(u64::MAX));
    }

    let item_batch_end = query(
        r#"
        SELECT MAX(accepted_item_index)
        FROM (
            SELECT accepted_item_index
            FROM federation_aleph_bft_finalized_items
            WHERE accepted_item_index < :floor
            ORDER BY accepted_item_index ASC
            LIMIT :limit
        ) AS batch
        "#,
    )?
    .bind("floor", floor.item_start as i64)
    .bind("limit", limit)
    .fetch_one(&transaction.inner)
    .await?
    .and_then(|row| row.into_iter().next())
    .and_then(|column| match column {
        Column::Null => None,
        column => Some(column),
    })
    .map(|column| Ok::<u64, Error>(column_as_number!(column)))
    .transpose()?;
    if let Some(end) = item_batch_end {
        let rows = query(
            r#"
            DELETE FROM federation_aleph_bft_finalized_items
            WHERE accepted_item_index <= :end
            "#,
        )?
        .bind("end", end as i64)
        .execute(&transaction.inner)
        .await?;
        deleted = deleted.saturating_add(u64::try_from(rows).unwrap_or(u64::MAX));
    }

    let floor_checkpoint = query(
        r#"
        SELECT scheduled_checkpoint_sequence
        FROM federation_checkpoints
        WHERE checkpoint_id = :checkpoint_id
        "#,
    )?
    .bind("checkpoint_id", floor.checkpoint_id.to_string())
    .fetch_one(&transaction.inner)
    .await?
    .and_then(|row| row.into_iter().next())
    .map(|column| Ok::<u64, Error>(column_as_number!(column)))
    .transpose()?;
    if let Some(floor_sequence) = floor_checkpoint {
        let rows = query(
            r#"
            SELECT checkpoint_id
            FROM federation_checkpoints
            WHERE checkpoint_kind = :checkpoint_kind
              AND scheduled_checkpoint_sequence < :sequence
            ORDER BY scheduled_checkpoint_sequence ASC, checkpoint_id ASC
            LIMIT :limit
            "#,
        )?
        .bind(
            "checkpoint_kind",
            checkpoint_kind_to_str(FederationCheckpointKind::Scheduled),
        )
        .bind("sequence", floor_sequence as i64)
        .bind("limit", limit)
        .fetch_all(&transaction.inner)
        .await?;
        for row in rows {
            unpack_into!(let (checkpoint_id) = row);
            let checkpoint_id = FederationCheckpointId::from_hex(column_as_string!(&checkpoint_id))
                .map_err(|e| Error::Internal(format!("Invalid federation checkpoint ID: {e}")))?;
            if frontier.trusted_checkpoint_id != Some(checkpoint_id)
                && frontier.latest_audited_checkpoint_id != Some(checkpoint_id)
            {
                deleted = deleted.saturating_add(
                    delete_federation_checkpoint(transaction, checkpoint_id).await?,
                );
            }
        }
    }
    Ok(deleted)
}

/// Window bounds stored by a state transfer, if this member installed one.
async fn federation_state_transfer_window_bounds<C>(
    connection: &C,
) -> Result<Option<FederationStateTransferWindowBounds>, Error>
where
    C: DatabaseExecutor,
{
    let Some(row) = query(
        r#"
        SELECT state_transfer_window_json
        FROM federation_checkpoint_state
        WHERE state_key = :state_key
        "#,
    )?
    .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
    .fetch_one(connection)
    .await?
    else {
        return Ok(None);
    };
    unpack_into!(let (window_json) = row);
    column_as_nullable_string!(&window_json)
        .map(|json| {
            serde_json::from_str(&json).map_err(|e| {
                Error::Internal(format!("Invalid federation state transfer window: {e}"))
            })
        })
        .transpose()
}

/// Accepted-order digest before journal position `next_index`.
///
/// A member that installed a state transfer holds no rows below its window;
/// at the window's start the first window entry, or the installed checkpoint,
/// stands for them.
async fn federation_journal_digest_at<C>(
    connection: &C,
    next_index: u64,
) -> Result<FederationJournalDigest, Error>
where
    C: DatabaseExecutor,
{
    if next_index == 0 {
        return Ok(FederationJournalDigest::genesis());
    }
    let index = next_index - 1;
    let row = query(
        r#"
        SELECT order_digest
        FROM federation_journal_entries
        WHERE operation_index = :operation_index
        "#,
    )?
    .bind("operation_index", index as i64)
    .fetch_one(connection)
    .await?;
    let digest = match row {
        Some(row) => row.into_iter().next(),
        None => {
            let next = query(
                r#"
                SELECT previous_order_digest
                FROM federation_journal_entries
                WHERE operation_index = :operation_index
                "#,
            )?
            .bind("operation_index", next_index as i64)
            .fetch_one(connection)
            .await?;
            match next {
                Some(row) => row.into_iter().next(),
                None => {
                    if let Some(floor) = federation_retention_floor(connection).await? {
                        if floor.journal_start == next_index {
                            return Ok(floor.journal_base_digest);
                        }
                    }
                    return match federation_state_transfer_base(connection).await? {
                        Some(base) if base.journal_next_index == next_index => {
                            Ok(base.journal_order_digest)
                        }
                        _ => Err(Error::Internal(format!(
                            "Federation checkpoint journal boundary is missing index {index}"
                        ))),
                    };
                }
            }
        }
    }
    .ok_or_else(|| {
        Error::Internal("Federation checkpoint journal digest row had no value".to_string())
    })?;
    FederationJournalDigest::from_hex(column_as_string!(&digest))
        .map_err(|e| Error::Internal(format!("Invalid federation journal digest: {e}")))
}

/// Application digest before journal position `next_index`.
async fn federation_application_digest_at<C>(
    connection: &C,
    next_index: u64,
) -> Result<FederationApplicationDigest, Error>
where
    C: DatabaseExecutor,
{
    if next_index == 0 {
        return Ok(FederationApplicationDigest::genesis());
    }
    let index = next_index - 1;
    let row = query(
        r#"
        SELECT application_digest
        FROM federation_journal_entries
        WHERE operation_index = :operation_index
        "#,
    )?
    .bind("operation_index", index as i64)
    .fetch_one(connection)
    .await?;
    let Some(row) = row else {
        if let Some(floor) = federation_retention_floor(connection).await? {
            if floor.journal_start == next_index {
                return Ok(floor.application_base_digest);
            }
        }
        if let Some(window) = federation_state_transfer_window_bounds(connection).await? {
            if window.journal_start == next_index {
                return Ok(window.application_base_digest);
            }
        }
        return match federation_state_transfer_base(connection).await? {
            Some(base) if base.journal_next_index == next_index => Ok(base.application_digest),
            _ => Err(Error::Internal(format!(
                "Federation checkpoint application boundary is missing index {index}"
            ))),
        };
    };
    let digest = row.into_iter().next().ok_or_else(|| {
        Error::Internal("Federation checkpoint application digest row had no value".to_string())
    })?;
    let digest = column_as_nullable_string!(&digest).ok_or_else(|| {
        Error::Internal(format!(
            "Federation checkpoint application boundary is non-terminal at index {index}"
        ))
    })?;
    FederationApplicationDigest::from_hex(digest)
        .map_err(|e| Error::Internal(format!("Invalid federation application digest: {e}")))
}

/// Finalized-item digest before finalized-item position `next_index`.
async fn federation_finalized_item_digest_at<C>(
    connection: &C,
    next_index: u64,
) -> Result<FederationFinalizedItemDigest, Error>
where
    C: DatabaseExecutor,
{
    if next_index == 0 {
        return Ok(FederationFinalizedItemDigest::genesis());
    }
    let index = next_index - 1;
    let row = query(
        r#"
        SELECT finalized_item_digest
        FROM federation_aleph_bft_finalized_items
        WHERE accepted_item_index = :accepted_item_index
        "#,
    )?
    .bind("accepted_item_index", index as i64)
    .fetch_one(connection)
    .await?;
    let Some(row) = row else {
        if let Some(floor) = federation_retention_floor(connection).await? {
            if floor.item_start == next_index {
                return Ok(floor.item_base_digest);
            }
        }
        if let Some(window) = federation_state_transfer_window_bounds(connection).await? {
            if window.item_start == next_index {
                return Ok(window.item_base_digest);
            }
        }
        return match federation_state_transfer_base(connection).await? {
            Some(base) if base.finalized_next_item_index == next_index => {
                Ok(base.finalized_item_digest)
            }
            _ => Err(Error::Internal(format!(
                "Federation checkpoint finalized-item boundary is missing index {index}"
            ))),
        };
    };
    let digest = row.into_iter().next().ok_or_else(|| {
        Error::Internal("Federation checkpoint finalized digest row had no value".to_string())
    })?;
    let digest = column_as_nullable_string!(&digest).ok_or_else(|| {
        Error::Internal(format!(
            "Federation finalized-item digest is missing at index {index}"
        ))
    })?;
    FederationFinalizedItemDigest::from_hex(digest)
        .map_err(|e| Error::Internal(format!("Invalid finalized-item digest: {e}")))
}

/// Where the validity window before `checkpoint` starts in this member's
/// history, and the digests just before it.
async fn federation_state_transfer_window_start<C>(
    connection: &C,
    checkpoint: &FederationCheckpoint,
) -> Result<FederationStateTransferWindowBounds, Error>
where
    C: DatabaseExecutor,
{
    let (item_start, journal_start) =
        federation_validity_window_positions(connection, checkpoint).await?;
    Ok(FederationStateTransferWindowBounds {
        item_start,
        journal_start,
        item_base_digest: federation_finalized_item_digest_at(connection, item_start).await?,
        application_base_digest: federation_application_digest_at(connection, journal_start)
            .await?,
    })
}

/// First finalized item and journal entry of the validity window before
/// `checkpoint`, including the one older item that proves it complete.
async fn federation_validity_window_positions<C>(
    connection: &C,
    checkpoint: &FederationCheckpoint,
) -> Result<(u64, u64), Error>
where
    C: DatabaseExecutor,
{
    let item_end = checkpoint.finalized_next_item_index;
    let floor = checkpoint
        .aleph_bft_session
        .saturating_sub(FEDERATION_OPERATION_VALIDITY_SESSIONS);
    let first_in_window = query(
        r#"
        SELECT MIN(accepted_item_index)
        FROM federation_aleph_bft_finalized_items
        WHERE session >= :session AND accepted_item_index < :item_end
        "#,
    )?
    .bind("session", floor as i64)
    .bind("item_end", item_end as i64)
    .fetch_one(connection)
    .await?
    .and_then(|row| row.into_iter().next())
    .and_then(|column| match column {
        Column::Null => None,
        column => Some(column),
    })
    .map(|column| Ok::<u64, Error>(column_as_number!(column)))
    .transpose()?
    .unwrap_or(item_end);
    // One older item proves that nothing of the window is left out.
    let item_start = first_in_window.saturating_sub(1);
    // Entries are matched to items by the item index in their consensus
    // evidence: an operation id may repeat across the window boundary.
    let journal_start = query(
        r#"
        SELECT MIN(operation_index)
        FROM federation_journal_entries
        WHERE ordered_item_index >= :item_start
          AND ordered_item_index < :item_end
        "#,
    )?
    .bind("item_start", item_start as i64)
    .bind("item_end", item_end as i64)
    .fetch_one(connection)
    .await?
    .and_then(|row| row.into_iter().next())
    .and_then(|column| match column {
        Column::Null => None,
        column => Some(column),
    })
    .map(|column| Ok::<u64, Error>(column_as_number!(column)))
    .transpose()?
    .unwrap_or(checkpoint.journal_next_index);
    Ok((item_start, journal_start))
}

/// Journal and finalized-item positions of the retention floor that
/// `latest` sets over `previous`, the scheduled checkpoint before it, before
/// any live-state pin: `previous`, or the start of `latest`'s validity window
/// if that is earlier.
async fn federation_unpinned_retention_floor<C>(
    connection: &C,
    latest: &FederationCheckpoint,
    previous: &FederationCheckpoint,
) -> Result<(u64, u64), Error>
where
    C: DatabaseExecutor,
{
    let (window_item_start, window_journal_start) =
        federation_validity_window_positions(connection, latest).await?;
    Ok(if previous.finalized_next_item_index <= window_item_start {
        (
            previous.journal_next_index,
            previous.finalized_next_item_index,
        )
    } else {
        (window_journal_start, window_item_start)
    })
}

/// Journal index below which `checkpoint`'s materialized-state digest leaves
/// out terminal entities: the retention floor it sets over its anchored
/// scheduled predecessor, before pins, or zero when no anchored predecessor
/// is present locally (first scheduled checkpoint, pre-scheduled recovery
/// checkpoint, or state-transfer base).
async fn federation_materialized_state_floor<C>(
    connection: &C,
    checkpoint: &FederationCheckpoint,
) -> Result<u64, Error>
where
    C: DatabaseExecutor,
{
    let Some(anchor_id) = checkpoint.scheduled_anchor_id else {
        return Ok(0);
    };
    let sql = match checkpoint.kind {
        FederationCheckpointKind::Recovery => {
            r#"
            SELECT c.checkpoint_id, c.checkpoint_json
            FROM federation_checkpoints AS c
            INNER JOIN federation_checkpoint_quorums AS q
                ON q.checkpoint_id = c.checkpoint_id
            WHERE c.checkpoint_id = :checkpoint_id
              AND c.checkpoint_kind = :checkpoint_kind
            LIMIT 1
            "#
        }
        FederationCheckpointKind::Scheduled => {
            r#"
            SELECT checkpoint_id, checkpoint_json
            FROM federation_checkpoints
            WHERE checkpoint_id = :checkpoint_id
              AND checkpoint_kind = :checkpoint_kind
            LIMIT 1
            "#
        }
    };
    let previous = query(sql)?
        .bind("checkpoint_id", anchor_id.to_string())
        .bind(
            "checkpoint_kind",
            checkpoint_kind_to_str(FederationCheckpointKind::Scheduled),
        )
        .fetch_one(connection)
        .await?
        .map(sql_row_to_federation_checkpoint)
        .transpose()?;
    match previous {
        Some(previous) => Ok(federation_unpinned_retention_floor(
            connection, checkpoint, &previous,
        )
        .await?
        .0),
        // A state-transfer base stands for the scheduled checkpoint below it.
        None => Ok(0),
    }
}

/// Store a verified validity window below an installed checkpoint, as the
/// apply path would have stored it: finalized items with their cumulative
/// digests, terminal journal entries with their application digests, and the
/// conflict keys those entries reserve.
async fn install_federation_state_transfer_window<RM>(
    transaction: &SQLTransaction<RM>,
    window: &VerifiedFederationStateTransferWindow,
) -> Result<(), Error>
where
    RM: DatabasePool + 'static,
{
    for (item, digest) in window.items() {
        query(
            r#"
            INSERT INTO federation_aleph_bft_finalized_items
            (
                accepted_item_index,
                session,
                unit_finalization_index,
                unit_submitting_member,
                unit_index,
                item_index_in_unit,
                operation_id,
                status,
                unit_body_hash,
                finalized_item_digest,
                item_json
            )
            VALUES
            (
                :accepted_item_index,
                :session,
                :unit_finalization_index,
                :unit_submitting_member,
                :unit_index,
                :item_index_in_unit,
                :operation_id,
                :status,
                :unit_body_hash,
                :finalized_item_digest,
                :item_json
            )
            "#,
        )?
        .bind("accepted_item_index", item.accepted_item_index as i64)
        .bind("session", item.session as i64)
        .bind(
            "unit_finalization_index",
            item.unit_finalization_index as i64,
        )
        .bind(
            "unit_submitting_member",
            i64::from(item.unit_submitting_member.get()),
        )
        .bind("unit_index", item.unit_index as i64)
        .bind("item_index_in_unit", item.item_index_in_unit as i64)
        .bind(
            "operation_id",
            item.operation_id
                .map(|operation_id| operation_id.to_string()),
        )
        .bind(
            "status",
            aleph_bft_finalized_item_status_to_str(item.status),
        )
        .bind("unit_body_hash", item.unit_body_hash.to_hex())
        .bind("finalized_item_digest", digest.to_string())
        .bind("item_json", serde_json::to_string(item)?)
        .execute(&transaction.inner)
        .await?;
    }
    for (entry, application_digest) in window.entries() {
        query(
            r#"
            INSERT INTO federation_journal_entries
            (operation_index, operation_id, envelope_json, conflict_keys_json, previous_order_digest, order_digest, consensus_evidence_json, ordered_session, ordered_item_index, rejection_json, application_digest, status)
            VALUES
            (:operation_index, :operation_id, :envelope_json, :conflict_keys_json, :previous_order_digest, :order_digest, :consensus_evidence_json, :ordered_session, :ordered_item_index, :rejection_json, :application_digest, :status)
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
        .bind("application_digest", application_digest.to_string())
        .bind("status", status_to_str(entry.status()))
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
    }
    Ok(())
}

async fn ensure_checkpoint_not_ahead_of_local_state<RM>(
    transaction: &SQLTransaction<RM>,
    checkpoint: &FederationCheckpoint,
) -> Result<FederationCheckpointFrontier, Error>
where
    RM: DatabasePool + 'static,
{
    let frontier = federation_checkpoint_frontier_for_update(transaction).await?;
    if frontier.materialized_state_audit_mismatch {
        return Err(Error::Internal(
            "Federation materialized-state audit mismatch is latched".to_string(),
        ));
    }
    frontier
        .ensure_covers_checkpoint_position(checkpoint)
        .map_err(|error| Error::Internal(error.to_string()))?;
    if federation_journal_digest_at(&transaction.inner, checkpoint.journal_next_index).await?
        != checkpoint.journal_order_digest
        || federation_application_digest_at(&transaction.inner, checkpoint.journal_next_index)
            .await?
            != checkpoint.application_digest
        || federation_finalized_item_digest_at(
            &transaction.inner,
            checkpoint.finalized_next_item_index,
        )
        .await?
            != checkpoint.finalized_item_digest
    {
        return Err(Error::Internal(
            "Federation checkpoint digest does not match durable local state".to_string(),
        ));
    }
    Ok(frontier)
}

async fn latest_federation_checkpoint_id_for_kind<RM>(
    transaction: &SQLTransaction<RM>,
    kind: FederationCheckpointKind,
) -> Result<Option<FederationCheckpointId>, Error>
where
    RM: DatabasePool + 'static,
{
    query(
        r#"
        SELECT checkpoint_id
        FROM federation_checkpoints
        WHERE checkpoint_kind = :checkpoint_kind
        ORDER BY
            scheduled_checkpoint_sequence DESC,
            finalized_next_item_index DESC,
            journal_next_index DESC,
            checkpoint_id DESC
        LIMIT 1
        "#,
    )?
    .bind("checkpoint_kind", checkpoint_kind_to_str(kind))
    .fetch_one(&transaction.inner)
    .await?
    .map(|row| {
        unpack_into!(let (checkpoint_id) = row);
        FederationCheckpointId::from_hex(column_as_string!(&checkpoint_id))
            .map_err(|e| Error::Internal(format!("Invalid federation checkpoint ID: {e}")))
    })
    .transpose()
}

async fn delete_federation_checkpoint<RM>(
    transaction: &SQLTransaction<RM>,
    checkpoint_id: FederationCheckpointId,
) -> Result<u64, Error>
where
    RM: DatabasePool + 'static,
{
    query(
        r#"
        DELETE FROM federation_checkpoint_signatures
        WHERE checkpoint_id = :checkpoint_id
        "#,
    )?
    .bind("checkpoint_id", checkpoint_id.to_string())
    .execute(&transaction.inner)
    .await?;
    query(
        r#"
        DELETE FROM federation_checkpoint_quorums
        WHERE checkpoint_id = :checkpoint_id
        "#,
    )?
    .bind("checkpoint_id", checkpoint_id.to_string())
    .execute(&transaction.inner)
    .await?;
    let deleted = query(
        r#"
        DELETE FROM federation_checkpoints
        WHERE checkpoint_id = :checkpoint_id
        "#,
    )?
    .bind("checkpoint_id", checkpoint_id.to_string())
    .execute(&transaction.inner)
    .await?;
    Ok(u64::try_from(deleted).unwrap_or(u64::MAX))
}

async fn prune_unreferenced_nonquorum_checkpoint<RM>(
    transaction: &SQLTransaction<RM>,
    checkpoint_id: FederationCheckpointId,
) -> Result<u64, Error>
where
    RM: DatabasePool + 'static,
{
    let frontier = federation_checkpoint_frontier_for_update(transaction).await?;
    if frontier.trusted_checkpoint_id == Some(checkpoint_id)
        || frontier.latest_audited_checkpoint_id == Some(checkpoint_id)
    {
        return Ok(0);
    }
    let has_quorum = query(
        r#"
        SELECT checkpoint_id
        FROM federation_checkpoint_quorums
        WHERE checkpoint_id = :checkpoint_id
        "#,
    )?
    .bind("checkpoint_id", checkpoint_id.to_string())
    .fetch_one(&transaction.inner)
    .await?
    .is_some();
    if has_quorum {
        return Ok(0);
    }
    delete_federation_checkpoint(transaction, checkpoint_id).await
}

async fn prune_federation_checkpoint_retention<RM>(
    transaction: &SQLTransaction<RM>,
) -> Result<u64, Error>
where
    RM: DatabasePool + 'static,
{
    let frontier = federation_checkpoint_frontier_for_update(transaction).await?;
    let Some(latest_scheduled) = query(
        r#"
        SELECT checkpoints.checkpoint_id, checkpoints.checkpoint_json
        FROM federation_checkpoints AS checkpoints
        INNER JOIN federation_checkpoint_quorums AS quorums
            ON quorums.checkpoint_id = checkpoints.checkpoint_id
        WHERE checkpoints.checkpoint_kind = :checkpoint_kind
        ORDER BY
            checkpoints.scheduled_checkpoint_sequence DESC,
            checkpoints.finalized_next_item_index DESC,
            checkpoints.journal_next_index DESC,
            checkpoints.checkpoint_id DESC
        LIMIT 1
        "#,
    )?
    .bind(
        "checkpoint_kind",
        checkpoint_kind_to_str(FederationCheckpointKind::Scheduled),
    )
    .fetch_one(&transaction.inner)
    .await?
    .map(sql_row_to_federation_checkpoint)
    .transpose()?
    else {
        return Ok(0);
    };
    let rows = query(
        r#"
        SELECT checkpoint_id
        FROM federation_checkpoints
        WHERE checkpoint_kind = :checkpoint_kind
          AND scheduled_checkpoint_sequence < :scheduled_checkpoint_sequence
          AND finalized_next_item_index <= :finalized_next_item_index
          AND journal_next_index <= :journal_next_index
        ORDER BY
            scheduled_checkpoint_sequence ASC,
            finalized_next_item_index ASC,
            journal_next_index ASC,
            checkpoint_id ASC
        "#,
    )?
    .bind(
        "checkpoint_kind",
        checkpoint_kind_to_str(FederationCheckpointKind::Recovery),
    )
    .bind(
        "scheduled_checkpoint_sequence",
        latest_scheduled.scheduled_checkpoint_sequence as i64,
    )
    .bind(
        "finalized_next_item_index",
        latest_scheduled.finalized_next_item_index as i64,
    )
    .bind(
        "journal_next_index",
        latest_scheduled.journal_next_index as i64,
    )
    .fetch_all(&transaction.inner)
    .await?;

    let mut pruned = 0_u64;
    for row in rows {
        unpack_into!(let (checkpoint_id) = row);
        let checkpoint_id = FederationCheckpointId::from_hex(column_as_string!(&checkpoint_id))
            .map_err(|e| Error::Internal(format!("Invalid federation checkpoint ID: {e}")))?;
        if frontier.trusted_checkpoint_id != Some(checkpoint_id)
            && frontier.latest_audited_checkpoint_id != Some(checkpoint_id)
        {
            pruned = pruned
                .saturating_add(delete_federation_checkpoint(transaction, checkpoint_id).await?);
        }
    }
    Ok(pruned)
}

/// Store one finalized item without advancing the finalized-item frontier yet.
async fn insert_federation_aleph_bft_finalized_item_without_frontier_advance<RM>(
    transaction: &mut SQLTransaction<RM>,
    item: &FederationAlephBftFinalizedItem,
) -> Result<(), Error>
where
    RM: DatabasePool + 'static,
{
    let rows_affected = query(
        r#"
        INSERT INTO federation_aleph_bft_finalized_items
        (
            accepted_item_index,
            session,
            unit_finalization_index,
            unit_submitting_member,
            unit_index,
            item_index_in_unit,
            operation_id,
            status,
            unit_body_hash,
            item_json
        )
        VALUES
        (
            :accepted_item_index,
            :session,
            :unit_finalization_index,
            :unit_submitting_member,
            :unit_index,
            :item_index_in_unit,
            :operation_id,
            :status,
            :unit_body_hash,
            :item_json
        )
        ON CONFLICT (accepted_item_index)
        DO UPDATE SET
            session = EXCLUDED.session,
            unit_finalization_index = EXCLUDED.unit_finalization_index,
            unit_submitting_member = EXCLUDED.unit_submitting_member,
            unit_index = EXCLUDED.unit_index,
            item_index_in_unit = EXCLUDED.item_index_in_unit,
            operation_id = EXCLUDED.operation_id,
            status = EXCLUDED.status,
            unit_body_hash = EXCLUDED.unit_body_hash,
            item_json = EXCLUDED.item_json
        WHERE federation_aleph_bft_finalized_items.session = EXCLUDED.session
          AND federation_aleph_bft_finalized_items.unit_finalization_index = EXCLUDED.unit_finalization_index
          AND federation_aleph_bft_finalized_items.unit_submitting_member = EXCLUDED.unit_submitting_member
          AND federation_aleph_bft_finalized_items.unit_index = EXCLUDED.unit_index
          AND federation_aleph_bft_finalized_items.item_index_in_unit = EXCLUDED.item_index_in_unit
          AND (
                federation_aleph_bft_finalized_items.operation_id = EXCLUDED.operation_id
                OR (
                    federation_aleph_bft_finalized_items.operation_id IS NULL
                    AND EXCLUDED.operation_id IS NULL
                )
              )
          AND federation_aleph_bft_finalized_items.status = EXCLUDED.status
          AND federation_aleph_bft_finalized_items.unit_body_hash = EXCLUDED.unit_body_hash
          AND federation_aleph_bft_finalized_items.item_json = EXCLUDED.item_json
        "#,
    )?
    .bind("accepted_item_index", item.accepted_item_index as i64)
    .bind("session", item.session as i64)
    .bind(
        "unit_finalization_index",
        item.unit_finalization_index as i64,
    )
    .bind(
        "unit_submitting_member",
        i64::from(item.unit_submitting_member.get()),
    )
    .bind("unit_index", item.unit_index as i64)
    .bind("item_index_in_unit", item.item_index_in_unit as i64)
    .bind(
        "operation_id",
        item.operation_id.map(|operation_id| operation_id.to_string()),
    )
    .bind("status", aleph_bft_finalized_item_status_to_str(item.status))
    .bind("unit_body_hash", item.unit_body_hash.to_hex())
    .bind("item_json", serde_json::to_string(item)?)
    .execute(&transaction.inner)
    .await?;
    if rows_affected == 0 {
        return Err(federation_aleph_bft_finalized_item_conflict_error(item));
    }

    Ok(())
}

/// Insert one accepted journal entry row and its reserved conflict keys without
/// advancing durable frontiers yet.
async fn insert_federation_journal_entry_without_frontier_advance<RM>(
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
    .bind("status", status_to_str(entry.status()))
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
async fn update_federation_operation_application_state_without_frontier_advance<RM>(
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
    .bind("status", status_to_str(application.status()))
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

            return Err(federation_config_conflict_error(config));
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
        let last_sequence = i64::try_from(sequence).map_err(|_| {
            Error::Internal("Federation DKG member sequence exceeds SQL range".to_string())
        })?;
        query(
            r#"
            INSERT INTO federation_dkg_member_sequences
            (member_id, last_sequence)
            VALUES
            (:member_id, :last_sequence)
            ON CONFLICT (member_id)
            DO UPDATE SET last_sequence = EXCLUDED.last_sequence
            WHERE federation_dkg_member_sequences.last_sequence < EXCLUDED.last_sequence
            "#,
        )?
        .bind("member_id", i64::from(member_id.get()))
        .bind("last_sequence", last_sequence)
        .execute(&self.inner)
        .await?;

        Ok(())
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
    let status_applied = status_to_str(FederationOperationStatus::Applied);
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

/// The stored checkpoint `selector` names.
async fn federation_checkpoint<C>(
    connection: &C,
    selector: FederationCheckpointSelector,
) -> Result<Option<FederationCheckpoint>, Error>
where
    C: DatabaseExecutor,
{
    match selector {
        FederationCheckpointSelector::Id(checkpoint_id) => query(
            r#"
            SELECT checkpoint_id, checkpoint_json
            FROM federation_checkpoints
            WHERE checkpoint_id = :checkpoint_id
            "#,
        )?
        .bind("checkpoint_id", checkpoint_id.to_string())
        .fetch_one(connection)
        .await?
        .map(sql_row_to_federation_checkpoint)
        .transpose(),
        FederationCheckpointSelector::Latest(kind) => query(
            r#"
            SELECT checkpoint_id, checkpoint_json
            FROM federation_checkpoints
            WHERE checkpoint_kind = :checkpoint_kind
            ORDER BY
                scheduled_checkpoint_sequence DESC,
                finalized_next_item_index DESC,
                journal_next_index DESC,
                checkpoint_id DESC
            LIMIT 1
            "#,
        )?
        .bind("checkpoint_kind", checkpoint_kind_to_str(kind))
        .fetch_one(connection)
        .await?
        .map(sql_row_to_federation_checkpoint)
        .transpose(),
        FederationCheckpointSelector::NextScheduled(scheduled_checkpoint_sequence) => {
            let Some(sequence) = scheduled_checkpoint_sequence.checked_add(1) else {
                return Ok(None);
            };
            let sequence = i64::try_from(sequence).map_err(|_| {
                Error::Internal("Checkpoint sequence exceeds SQL range".to_string())
            })?;
            let checkpoint = query(
                r#"
                SELECT checkpoint_id, checkpoint_json
                FROM federation_checkpoints
                WHERE checkpoint_kind = 'scheduled'
                    AND scheduled_checkpoint_sequence = :sequence
                ORDER BY finalized_next_item_index ASC, checkpoint_id ASC
                LIMIT 1
                "#,
            )?
            .bind("sequence", sequence)
            .fetch_one(connection)
            .await?
            .map(sql_row_to_federation_checkpoint)
            .transpose()?;
            if checkpoint.as_ref().is_some_and(|checkpoint| {
                checkpoint.kind != FederationCheckpointKind::Scheduled
                    || checkpoint.scheduled_checkpoint_sequence != sequence as u64
            }) {
                return Err(Error::Internal(
                    "Federation scheduled checkpoint index returned an invalid next candidate"
                        .to_string(),
                ));
            }
            Ok(checkpoint)
        }
        FederationCheckpointSelector::Trusted => query(
            r#"
            SELECT c.checkpoint_id, c.checkpoint_json
            FROM federation_checkpoint_state AS s
            INNER JOIN federation_checkpoints AS c
                ON c.checkpoint_id = s.trusted_checkpoint_id
            WHERE s.state_key = :state_key
            "#,
        )?
        .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
        .fetch_one(connection)
        .await?
        .map(sql_row_to_federation_checkpoint)
        .transpose(),
        FederationCheckpointSelector::StateTransferBase => {
            federation_state_transfer_base(connection).await
        }
    }
}

/// The stored assembled quorum of the checkpoint `selector` names.
async fn federation_checkpoint_quorum<C>(
    connection: &C,
    selector: FederationCheckpointSelector,
) -> Result<Option<FederationCheckpointQuorum>, Error>
where
    C: DatabaseExecutor,
{
    match selector {
        FederationCheckpointSelector::Id(checkpoint_id) => query(
            r#"
            SELECT checkpoint_id, quorum_json
            FROM federation_checkpoint_quorums
            WHERE checkpoint_id = :checkpoint_id
            "#,
        )?
        .bind("checkpoint_id", checkpoint_id.to_string())
        .fetch_one(connection)
        .await?
        .map(sql_row_to_federation_checkpoint_quorum)
        .transpose(),
        FederationCheckpointSelector::Latest(kind) => {
            let quorum = query(
                r#"
                SELECT q.checkpoint_id, q.quorum_json
                FROM federation_checkpoint_quorums AS q
                INNER JOIN federation_checkpoints AS c
                    ON c.checkpoint_id = q.checkpoint_id
                WHERE c.checkpoint_kind = :checkpoint_kind
                ORDER BY
                    c.scheduled_checkpoint_sequence DESC,
                    c.finalized_next_item_index DESC,
                    c.journal_next_index DESC,
                    c.checkpoint_id DESC
                LIMIT 1
                "#,
            )?
            .bind("checkpoint_kind", checkpoint_kind_to_str(kind))
            .fetch_one(connection)
            .await?
            .map(sql_row_to_federation_checkpoint_quorum)
            .transpose()?;
            if quorum
                .as_ref()
                .is_some_and(|quorum| quorum.checkpoint.kind != kind)
            {
                return Err(Error::Internal(
                    "Federation checkpoint kind index does not match the stored quorum".to_string(),
                ));
            }
            Ok(quorum)
        }
        FederationCheckpointSelector::NextScheduled(scheduled_checkpoint_sequence) => {
            let Some(next_scheduled_checkpoint_sequence) =
                scheduled_checkpoint_sequence.checked_add(1)
            else {
                return Ok(None);
            };
            let quorum = query(
                r#"
                SELECT q.checkpoint_id, q.quorum_json
                FROM federation_checkpoint_quorums AS q
                INNER JOIN federation_checkpoints AS c
                    ON c.checkpoint_id = q.checkpoint_id
                WHERE c.checkpoint_kind = :checkpoint_kind
                    AND c.scheduled_checkpoint_sequence = :scheduled_checkpoint_sequence
                ORDER BY
                    c.scheduled_checkpoint_sequence ASC,
                    c.finalized_next_item_index ASC,
                    c.journal_next_index ASC,
                    c.checkpoint_id ASC
                LIMIT 1
                "#,
            )?
            .bind(
                "checkpoint_kind",
                checkpoint_kind_to_str(FederationCheckpointKind::Scheduled),
            )
            .bind(
                "scheduled_checkpoint_sequence",
                next_scheduled_checkpoint_sequence as i64,
            )
            .fetch_one(connection)
            .await?
            .map(sql_row_to_federation_checkpoint_quorum)
            .transpose()?;
            if quorum.as_ref().is_some_and(|quorum| {
                quorum.checkpoint.kind != FederationCheckpointKind::Scheduled
                    || quorum.checkpoint.scheduled_checkpoint_sequence
                        != next_scheduled_checkpoint_sequence
            }) {
                return Err(Error::Internal(
                    "Federation scheduled checkpoint index returned an invalid next quorum"
                        .to_string(),
                ));
            }
            Ok(quorum)
        }
        FederationCheckpointSelector::Trusted => query(
            r#"
            SELECT q.checkpoint_id, q.quorum_json
            FROM federation_checkpoint_state AS s
            INNER JOIN federation_checkpoint_quorums AS q
                ON q.checkpoint_id = s.trusted_checkpoint_id
            WHERE s.state_key = :state_key
            "#,
        )?
        .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
        .fetch_one(connection)
        .await?
        .map(sql_row_to_federation_checkpoint_quorum)
        .transpose(),
        FederationCheckpointSelector::StateTransferBase => query(
            r#"
            SELECT q.checkpoint_id, q.quorum_json
            FROM federation_checkpoint_state AS s
            INNER JOIN federation_checkpoint_quorums AS q
                ON q.checkpoint_id = s.state_transfer_base_checkpoint_id
            WHERE s.state_key = :state_key
            "#,
        )?
        .bind("state_key", FEDERATION_CHECKPOINT_STATE_KEY)
        .fetch_one(connection)
        .await?
        .map(sql_row_to_federation_checkpoint_quorum)
        .transpose(),
    }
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
        federation_journal_entry(&*conn, key, before).await
    }

    async fn get_federation_applied_conflict_key_index(
        &self,
        conflict_key: &FederationOperationConflictKey,
        before: Option<u64>,
    ) -> Result<Option<u64>, Self::Err> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
        let rows = query(
            r#"
            SELECT member_id, last_sequence
            FROM federation_dkg_member_sequences
            ORDER BY member_id ASC
            "#,
        )?
        .fetch_all(&*conn)
        .await?;

        let mut sequences = std::collections::BTreeMap::new();
        for row in rows {
            unpack_into!(let (member_id, last_sequence) = row);
            let member_id = sql_member_id(member_id)?;
            let last_sequence: u64 = column_as_number!(last_sequence);
            sequences.insert(member_id, last_sequence);
        }

        Ok(sequences)
    }

    async fn get_federation_checkpoint_frontier(
        &self,
    ) -> Result<FederationCheckpointFrontier, Self::Err> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
        federation_checkpoint(&*conn, selector).await
    }

    async fn get_federation_checkpoint_signatures(
        &self,
        checkpoint_id: FederationCheckpointId,
    ) -> Result<Vec<FederationCheckpointSignature>, Self::Err> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
        federation_checkpoint_quorum(&*conn, selector).await
    }

    async fn get_federation_state_snapshots(
        &self,
    ) -> Result<Vec<FederationStateSnapshotInfo>, Self::Err> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
        super::state_transfer::get_state_snapshots(&*conn).await
    }

    async fn get_federation_state_snapshot_rows(
        &self,
        checkpoint_id: FederationCheckpointId,
        from_row_index: u64,
        limit: usize,
    ) -> Result<Vec<FederationStateSnapshotRow>, Self::Err> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
        super::state_transfer::get_state_snapshot_rows(&*conn, checkpoint_id, from_row_index, limit)
            .await
    }

    async fn get_federation_state_transfer_window_bounds(
        &self,
        checkpoint: &FederationCheckpoint,
    ) -> Result<FederationStateTransferWindowBounds, Self::Err> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
        federation_state_transfer_window_start(&*conn, checkpoint).await
    }

    async fn get_federation_retention_floor(
        &self,
    ) -> Result<Option<FederationRetentionFloor>, Self::Err> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
        federation_retention_floor(&*conn).await
    }

    async fn get_federation_materialized_state_floor(
        &self,
        checkpoint: &FederationCheckpoint,
    ) -> Result<u64, Self::Err> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
        federation_materialized_state_floor(&*conn, checkpoint).await
    }

    async fn get_federation_aleph_bft_finalized_items(
        &self,
        range: FederationIndexRange,
    ) -> Result<Vec<FederationAlephBftFinalizedItem>, Self::Err> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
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
