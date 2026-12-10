//! AlephBFT finalized-item persistence helpers.

use super::*;

/// Session that finalized the item at `item_index`, if it is stored.
pub(super) async fn federation_finalized_item_session<C>(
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

/// Store one finalized item without advancing the finalized-item frontier yet.
pub(super) async fn insert_federation_aleph_bft_finalized_item_without_frontier_advance<RM>(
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
    .bind("status", item.status.as_str())
    .bind("unit_body_hash", item.unit_body_hash.to_hex())
    .bind("item_json", serde_json::to_string(item)?)
    .execute(&transaction.inner)
    .await?;
    if rows_affected == 0 {
        return Err(Error::Internal(format!(
            "Conflicting federation AlephBFT finalized item at accepted index {}",
            item.accepted_item_index
        )));
    }

    Ok(())
}
