//! Checkpoint frontier advancement, digest lookup, and checkpoint persistence helpers.

use super::retention::{
    federation_retention_floor, federation_state_transfer_base,
    federation_state_transfer_window_bounds,
};
use super::*;

pub(super) const FEDERATION_FRONTIER_ADVANCE_BATCH_LIMIT: i64 = 1000;
pub(super) const FEDERATION_SQL_IN_CLAUSE_CHUNK_SIZE: usize = 200;

pub(super) async fn ensure_federation_checkpoint_state<RM>(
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

pub(super) async fn federation_checkpoint_frontier_for_update<RM>(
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

pub(super) async fn advance_federation_journal_frontier<RM>(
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

pub(super) async fn advance_federation_application_frontier<RM>(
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

pub(super) async fn record_federation_materialized_state_keys<RM>(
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

pub(super) async fn advance_federation_finalized_item_frontier<RM>(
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

pub(super) async fn insert_federation_checkpoint<RM>(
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
    .bind("checkpoint_kind", checkpoint.kind.as_str())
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

/// Resolve a checkpoint boundary digest before `next_index`, falling back to
/// the retention floor, state-transfer window bounds, and state-transfer base.
#[allow(clippy::too_many_arguments)]
async fn boundary_digest_at<C, T, FFloor, FWindow, FBase, FParse>(
    connection: &C,
    next_index: u64,
    label: &str,
    genesis: T,
    primary_sql: &str,
    secondary_sql: Option<&str>,
    param_name: &str,
    from_floor: FFloor,
    from_window: Option<FWindow>,
    from_base: FBase,
    parse_hex: FParse,
) -> Result<T, Error>
where
    C: DatabaseExecutor,
    FFloor: FnOnce(&FederationRetentionFloor) -> Option<T>,
    FWindow: FnOnce(&FederationStateTransferWindowBounds) -> Option<T>,
    FBase: FnOnce(&FederationCheckpoint) -> Option<T>,
    FParse: FnOnce(String) -> Result<T, Error>,
{
    if next_index == 0 {
        return Ok(genesis);
    }
    let index = next_index - 1;
    let mut row = query(primary_sql)?
        .bind(param_name, sql_i64(label, index)?)
        .fetch_one(connection)
        .await?;
    if row.is_none() {
        if let Some(secondary_sql) = secondary_sql {
            row = query(secondary_sql)?
                .bind(param_name, sql_i64(label, next_index)?)
                .fetch_one(connection)
                .await?;
        }
    }
    let Some(row) = row else {
        if let Some(floor) = federation_retention_floor(connection).await? {
            if let Some(digest) = from_floor(&floor) {
                return Ok(digest);
            }
        }
        if let Some(from_window) = from_window {
            if let Some(window) = federation_state_transfer_window_bounds(connection).await? {
                if let Some(digest) = from_window(&window) {
                    return Ok(digest);
                }
            }
        }
        if let Some(base) = federation_state_transfer_base(connection).await? {
            if let Some(digest) = from_base(&base) {
                return Ok(digest);
            }
        }
        return Err(Error::Internal(format!(
            "Federation checkpoint {label} boundary is missing index {index}"
        )));
    };
    let digest = row.into_iter().next().ok_or_else(|| {
        Error::Internal(format!(
            "Federation checkpoint {label} digest row had no value"
        ))
    })?;
    let digest = column_as_nullable_string!(&digest).ok_or_else(|| {
        Error::Internal(format!(
            "Federation checkpoint {label} boundary is non-terminal at index {index}"
        ))
    })?;
    parse_hex(digest)
}

/// Accepted-order digest before journal position `next_index`.
pub(super) async fn federation_journal_digest_at<C>(
    connection: &C,
    next_index: u64,
) -> Result<FederationJournalDigest, Error>
where
    C: DatabaseExecutor,
{
    boundary_digest_at(
        connection,
        next_index,
        "journal",
        FederationJournalDigest::genesis(),
        "SELECT order_digest FROM federation_journal_entries WHERE operation_index = :operation_index",
        Some("SELECT previous_order_digest FROM federation_journal_entries WHERE operation_index = :operation_index"),
        "operation_index",
        |floor| (floor.journal_start == next_index).then_some(floor.journal_base_digest),
        None::<fn(&FederationStateTransferWindowBounds) -> Option<FederationJournalDigest>>,
        |base| (base.journal_next_index == next_index).then_some(base.journal_order_digest),
        |hex| {
            FederationJournalDigest::from_hex(hex)
                .map_err(|e| Error::Internal(format!("Invalid federation journal digest: {e}")))
        },
    )
    .await
}

/// Application digest before journal position `next_index`.
pub(super) async fn federation_application_digest_at<C>(
    connection: &C,
    next_index: u64,
) -> Result<FederationApplicationDigest, Error>
where
    C: DatabaseExecutor,
{
    boundary_digest_at(
        connection,
        next_index,
        "application",
        FederationApplicationDigest::genesis(),
        "SELECT application_digest FROM federation_journal_entries WHERE operation_index = :operation_index",
        None,
        "operation_index",
        |floor| (floor.journal_start == next_index).then_some(floor.application_base_digest),
        Some(|window: &FederationStateTransferWindowBounds| {
            (window.journal_start == next_index).then_some(window.application_base_digest)
        }),
        |base| (base.journal_next_index == next_index).then_some(base.application_digest),
        |hex| {
            FederationApplicationDigest::from_hex(hex)
                .map_err(|e| Error::Internal(format!("Invalid federation application digest: {e}")))
        },
    )
    .await
}

/// Finalized-item digest before finalized-item position `next_index`.
pub(super) async fn federation_finalized_item_digest_at<C>(
    connection: &C,
    next_index: u64,
) -> Result<FederationFinalizedItemDigest, Error>
where
    C: DatabaseExecutor,
{
    boundary_digest_at(
        connection,
        next_index,
        "finalized-item",
        FederationFinalizedItemDigest::genesis(),
        "SELECT finalized_item_digest FROM federation_aleph_bft_finalized_items WHERE accepted_item_index = :accepted_item_index",
        None,
        "accepted_item_index",
        |floor| (floor.item_start == next_index).then_some(floor.item_base_digest),
        Some(|window: &FederationStateTransferWindowBounds| {
            (window.item_start == next_index).then_some(window.item_base_digest)
        }),
        |base| (base.finalized_next_item_index == next_index).then_some(base.finalized_item_digest),
        |hex| {
            FederationFinalizedItemDigest::from_hex(hex)
                .map_err(|e| Error::Internal(format!("Invalid finalized-item digest: {e}")))
        },
    )
    .await
}

pub(super) async fn ensure_checkpoint_not_ahead_of_local_state<RM>(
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

pub(super) async fn latest_federation_checkpoint_id_for_kind<RM>(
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
    .bind("checkpoint_kind", kind.as_str())
    .fetch_one(&transaction.inner)
    .await?
    .map(|row| {
        unpack_into!(let (checkpoint_id) = row);
        FederationCheckpointId::from_hex(column_as_string!(&checkpoint_id))
            .map_err(|e| Error::Internal(format!("Invalid federation checkpoint ID: {e}")))
    })
    .transpose()
}

pub(super) async fn delete_federation_checkpoint<RM>(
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

pub(super) async fn prune_unreferenced_nonquorum_checkpoint<RM>(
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

pub(super) async fn prune_federation_checkpoint_retention<RM>(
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
        FederationCheckpointKind::Scheduled.as_str(),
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
        FederationCheckpointKind::Recovery.as_str(),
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

/// The stored checkpoint `selector` names.
pub(super) async fn federation_checkpoint<C>(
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
        .bind("checkpoint_kind", kind.as_str())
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
pub(super) async fn federation_checkpoint_quorum<C>(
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
            .bind("checkpoint_kind", kind.as_str())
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
                FederationCheckpointKind::Scheduled.as_str(),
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
