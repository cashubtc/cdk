//! Retention floor, history pruning, and state-transfer window installation helpers.

use super::aleph_bft::federation_finalized_item_session;
use super::checkpoint::{
    delete_federation_checkpoint, federation_application_digest_at,
    federation_checkpoint_frontier_for_update, federation_finalized_item_digest_at,
    federation_journal_digest_at,
};
use super::*;

/// Checkpoint whose snapshot this member installed, if any.
///
/// Journal and finalized-item positions at or below it hold no local rows;
/// its signed cursors stand for them.
pub(super) async fn federation_state_transfer_base<C>(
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
pub(super) async fn federation_retention_floor<C>(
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

pub(super) async fn store_federation_retention_floor<RM>(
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

/// Advance the retention floor if the scheduled checkpoint sequence moved.
///
/// The floor is the scheduled checkpoint before the latest one the trusted
/// checkpoint covers, or the start of the latest one's validity window if
/// that is earlier, and never above `keep_journal_from`. It never moves back,
/// and it is recorded with the digests just before it while those rows exist.
pub(super) async fn advance_federation_retention_floor<RM>(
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
        FederationCheckpointKind::Scheduled.as_str(),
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
pub(super) async fn federation_live_state_retention_pin<C>(
    connection: &C,
) -> Result<Option<u64>, Error>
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

pub(super) async fn reset_federation_member_state_rows<C>(connection: &C) -> Result<u64, Error>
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
pub(super) async fn prune_federation_terminal_rows_below<C>(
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
pub(super) async fn prune_federation_history_below_floor<RM>(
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
            FederationCheckpointKind::Scheduled.as_str(),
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
pub(super) async fn federation_state_transfer_window_bounds<C>(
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

/// Where the validity window before `checkpoint` starts in this member's
/// history, and the digests just before it.
pub(super) async fn federation_state_transfer_window_start<C>(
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
pub(super) async fn federation_validity_window_positions<C>(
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
    let first_in_window = optional_u64_row(
        query(
            r#"
            SELECT MIN(accepted_item_index)
            FROM federation_aleph_bft_finalized_items
            WHERE session >= :session AND accepted_item_index < :item_end
            "#,
        )?
        .bind("session", floor as i64)
        .bind("item_end", item_end as i64)
        .fetch_one(connection)
        .await?,
    )?
    .unwrap_or(item_end);
    // One older item proves that nothing of the window is left out.
    let item_start = first_in_window.saturating_sub(1);
    // Entries are matched to items by the item index in their consensus
    // evidence: an operation id may repeat across the window boundary.
    let journal_start = optional_u64_row(
        query(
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
        .await?,
    )?
    .unwrap_or(checkpoint.journal_next_index);
    Ok((item_start, journal_start))
}

/// Journal and finalized-item positions of the retention floor that
/// `latest` sets over `previous`, the scheduled checkpoint before it, before
/// any live-state pin: `previous`, or the start of `latest`'s validity window
/// if that is earlier.
pub(super) async fn federation_unpinned_retention_floor<C>(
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
pub(super) async fn federation_materialized_state_floor<C>(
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
            FederationCheckpointKind::Scheduled.as_str(),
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
pub(super) async fn install_federation_state_transfer_window<RM>(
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
        .bind("status", item.status.as_str())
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
    }
    Ok(())
}
