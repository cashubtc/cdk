//! Thin SQL storage adapter for the Bark federation projection.
//!
//! All Bark state-machine validation and transition rules live in
//! [`cdk_federation_bark::apply_bark_projection_operation`] and
//! [`cdk_federation_bark::install_bark_projection_rows`].

use cdk_federation_bark::{
    apply_bark_projection_operation, install_bark_projection_rows as install_bark_rows_via_engine,
    FederationBarkActionId, FederationBarkMemberObservation, FederationBarkProjectionStorage,
    FederationBarkVtxoId, FederationBarkVtxoLocator,
};

use super::*;

fn invalid_projection(reason: &'static str) -> Error {
    cdk_common::federation::FederationError::OperationStateInvalid { reason }.into()
}

fn sql_i64(label: &str, value: u64) -> Result<i64, Error> {
    i64::try_from(value).map_err(|_| {
        tracing::warn!(
            field = label,
            "Bark projection value exceeds the SQL integer range"
        );
        invalid_projection("Bark projection value exceeds the SQL integer range")
    })
}

struct SqlBarkProjectionStorage<'a, C> {
    connection: &'a C,
}

#[async_trait]
impl<C> FederationBarkProjectionStorage for SqlBarkProjectionStorage<'_, C>
where
    C: DatabaseExecutor,
{
    type Error = Error;

    async fn operation_exists(
        &self,
        operation_id: FederationOperationId,
    ) -> Result<bool, Self::Error> {
        Ok(query(
            r#"
            SELECT operation_id
            FROM federation_bark_transitions
            WHERE operation_id = :operation_id
            UNION ALL
            SELECT operation_id
            FROM federation_bark_observations
            WHERE operation_id = :operation_id
            UNION ALL
            SELECT origin_operation_id
            FROM federation_bark_actions
            WHERE origin_operation_id = :operation_id
            "#,
        )?
        .bind("operation_id", operation_id.to_string())
        .fetch_one(self.connection)
        .await?
        .is_some())
    }

    async fn get_action(
        &self,
        action_id: FederationBarkActionId,
    ) -> Result<Option<FederationBarkActionRecord>, Self::Error> {
        get_action(self.connection, action_id).await
    }

    async fn insert_action(&self, action: &FederationBarkActionRecord) -> Result<(), Self::Error> {
        insert_action(self.connection, action).await
    }

    async fn update_action(
        &self,
        previous: &FederationBarkActionRecord,
        updated: &FederationBarkActionRecord,
    ) -> Result<(), Self::Error> {
        update_action(self.connection, previous, updated).await
    }

    async fn get_allocation(
        &self,
        locator: FederationBarkVtxoLocator,
    ) -> Result<Option<FederationBarkDerivationAllocationRecord>, Self::Error> {
        get_allocation(self.connection, locator).await
    }

    async fn insert_allocation(
        &self,
        allocation: &FederationBarkDerivationAllocationRecord,
    ) -> Result<(), Self::Error> {
        insert_allocation(self.connection, allocation).await
    }

    async fn materialize_allocation(
        &self,
        updated: &FederationBarkDerivationAllocationRecord,
    ) -> Result<(), Self::Error> {
        materialize_allocation(self.connection, updated).await
    }

    async fn get_vtxo(
        &self,
        vtxo_id: FederationBarkVtxoId,
    ) -> Result<Option<FederationBarkVtxoRecord>, Self::Error> {
        get_vtxo(self.connection, vtxo_id).await
    }

    async fn insert_vtxo(&self, vtxo: &FederationBarkVtxoRecord) -> Result<(), Self::Error> {
        insert_vtxo(self.connection, vtxo).await
    }

    async fn update_vtxo(&self, updated: &FederationBarkVtxoRecord) -> Result<(), Self::Error> {
        update_vtxo(self.connection, updated).await
    }

    async fn insert_reservation(
        &self,
        reservation: &FederationBarkReservationRecord,
    ) -> Result<(), Self::Error> {
        insert_reservation(self.connection, reservation).await
    }

    async fn insert_transition(
        &self,
        record: &FederationBarkTransitionRecord,
    ) -> Result<(), Self::Error> {
        insert_transition(self.connection, record).await
    }

    async fn insert_observation(
        &self,
        record: &FederationBarkObservationRecord,
        observation: &FederationBarkMemberObservation,
    ) -> Result<(), Self::Error> {
        insert_observation(self.connection, record, observation).await
    }
}

pub(super) async fn apply_bark_operation<C>(
    connection: &C,
    entry: &FederationJournalEntry,
    operation: &FederationBarkOperation,
) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    let storage = SqlBarkProjectionStorage { connection };
    apply_bark_projection_operation(&storage, entry, operation).await
}

/// Install Bark projection rows from a state transfer into empty tables.
pub(super) async fn install_bark_projection_rows<C>(
    connection: &C,
    rows: &[cdk_common::federation::FederationMaterializedStateRow],
) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    let storage = SqlBarkProjectionStorage { connection };
    install_bark_rows_via_engine(&storage, rows).await
}

/// Record that `quote` became final at `operation_index` on the action bound
/// to it, which retires the action once it is in a final phase.
pub(super) async fn settle_quote_action<C>(
    connection: &C,
    quote: &str,
    operation_index: u64,
) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    let Some(action) = query(
        r#"
        SELECT record_json
        FROM federation_bark_actions
        WHERE quote = :quote
        "#,
    )?
    .bind("quote", quote)
    .fetch_one(connection)
    .await?
    .map(|row| decode_record::<FederationBarkActionRecord>(row, "Bark action"))
    .transpose()?
    else {
        return Ok(());
    };
    match action.with_quote_settled(operation_index) {
        Some(settled) => update_action(connection, &action, &settled).await,
        None => Ok(()),
    }
}

pub(super) async fn get_action<C>(
    connection: &C,
    action_id: FederationBarkActionId,
) -> Result<Option<FederationBarkActionRecord>, Error>
where
    C: DatabaseExecutor,
{
    query(
        r#"
        SELECT record_json
        FROM federation_bark_actions
        WHERE action_id = :action_id
        "#,
    )?
    .bind("action_id", action_id.to_string())
    .fetch_one(connection)
    .await?
    .map(|row| decode_record(row, "Bark action"))
    .transpose()
}

pub(super) async fn get_action_by_quote<C>(
    connection: &C,
    quote: &str,
) -> Result<Option<FederationBarkActionRecord>, Error>
where
    C: DatabaseExecutor,
{
    query(
        r#"
        SELECT record_json
        FROM federation_bark_actions
        WHERE quote = :quote
        "#,
    )?
    .bind("quote", quote)
    .fetch_one(connection)
    .await?
    .map(|row| decode_record(row, "Bark action"))
    .transpose()
}

pub(super) async fn get_action_by_payment_hash<C>(
    connection: &C,
    payment_hash: cdk_federation_bark::FederationBarkDigest,
) -> Result<Option<FederationBarkActionRecord>, Error>
where
    C: DatabaseExecutor,
{
    query(
        r#"
        SELECT record_json
        FROM federation_bark_actions
        WHERE payment_hash = :payment_hash
        "#,
    )?
    .bind("payment_hash", payment_hash.to_string())
    .fetch_one(connection)
    .await?
    .map(|row| decode_record(row, "Bark action"))
    .transpose()
}

async fn ensure_action_bindings_unique<C>(
    connection: &C,
    action: &FederationBarkActionRecord,
) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    for (column, value) in [
        ("quote", action.quote.clone()),
        (
            "payment_hash",
            action
                .payment_hash
                .map(|payment_hash| payment_hash.to_string()),
        ),
    ] {
        let Some(value) = value else {
            continue;
        };
        let sql = match column {
            "quote" => {
                r#"
                SELECT action_id FROM federation_bark_actions
                WHERE quote = :value AND action_id <> :action_id
                "#
            }
            "payment_hash" => {
                r#"
                SELECT action_id FROM federation_bark_actions
                WHERE payment_hash = :value AND action_id <> :action_id
                "#
            }
            _ => return Err(Error::Internal("Invalid Bark binding column".to_string())),
        };
        if query(sql)?
            .bind("value", value)
            .bind("action_id", action.action_id.to_string())
            .fetch_one(connection)
            .await?
            .is_some()
        {
            tracing::warn!(
                column = column,
                "Bark projection value is already owned by another action"
            );
            return Err(invalid_projection(
                "Bark projection value is already owned by another action",
            ));
        }
    }
    Ok(())
}

async fn insert_action<C>(connection: &C, action: &FederationBarkActionRecord) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    ensure_action_bindings_unique(connection, action).await?;
    query(
        r#"
        INSERT INTO federation_bark_actions
        (action_id, quote, payment_hash, action_kind, phase, actor_member_id, attempt,
         origin_operation_id, origin_operation_index, latest_operation_id,
         latest_operation_index, plan_operation_id, predecessor_operation_id,
         operation_commitment, record_json, retired_operation_index)
        VALUES
        (:action_id, :quote, :payment_hash, :action_kind, :phase, :actor_member_id, :attempt,
         :origin_operation_id, :origin_operation_index, :latest_operation_id,
         :latest_operation_index, :plan_operation_id, :predecessor_operation_id,
         :operation_commitment, :record_json, :retired_operation_index)
        "#,
    )?
    .bind("action_id", action.action_id.to_string())
    .bind("quote", action.quote.clone())
    .bind(
        "payment_hash",
        action
            .payment_hash
            .map(|payment_hash| payment_hash.to_string()),
    )
    .bind("action_kind", action.action_kind.map(|k| k.as_str()))
    .bind("phase", action.phase.as_str())
    .bind("actor_member_id", i64::from(action.actor.get()))
    .bind("attempt", i64::from(action.attempt))
    .bind(
        "origin_operation_id",
        action.origin_operation_id.to_string(),
    )
    .bind(
        "origin_operation_index",
        sql_i64("origin operation index", action.origin_operation_index)?,
    )
    .bind(
        "latest_operation_id",
        action.latest_operation_id.to_string(),
    )
    .bind(
        "latest_operation_index",
        sql_i64("latest operation index", action.latest_operation_index)?,
    )
    .bind(
        "plan_operation_id",
        action
            .plan_operation_id
            .map(|operation_id| operation_id.to_string()),
    )
    .bind(
        "predecessor_operation_id",
        action
            .predecessor_operation_id
            .map(|operation_id| operation_id.to_string()),
    )
    .bind(
        "operation_commitment",
        action.operation_commitment.to_string(),
    )
    .bind("record_json", serde_json::to_string(action)?)
    .bind(
        "retired_operation_index",
        action
            .retired_operation_index()
            .map(|index| sql_i64("retired operation index", index))
            .transpose()?,
    )
    .execute(connection)
    .await?;
    Ok(())
}

async fn update_action<C>(
    connection: &C,
    previous: &FederationBarkActionRecord,
    action: &FederationBarkActionRecord,
) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    ensure_action_bindings_unique(connection, action).await?;
    let rows_affected = query(
        r#"
        UPDATE federation_bark_actions
        SET quote = :quote,
            payment_hash = :payment_hash,
            action_kind = :action_kind,
            phase = :phase,
            actor_member_id = :actor_member_id,
            attempt = :attempt,
            latest_operation_id = :latest_operation_id,
            latest_operation_index = :latest_operation_index,
            plan_operation_id = :plan_operation_id,
            predecessor_operation_id = :predecessor_operation_id,
            operation_commitment = :operation_commitment,
            record_json = :record_json,
            retired_operation_index = :retired_operation_index
        WHERE action_id = :action_id
          AND latest_operation_id = :expected_latest_operation_id
        "#,
    )?
    .bind("quote", action.quote.clone())
    .bind(
        "payment_hash",
        action
            .payment_hash
            .map(|payment_hash| payment_hash.to_string()),
    )
    .bind("action_kind", action.action_kind.map(|k| k.as_str()))
    .bind("phase", action.phase.as_str())
    .bind("actor_member_id", i64::from(action.actor.get()))
    .bind("attempt", i64::from(action.attempt))
    .bind(
        "latest_operation_id",
        action.latest_operation_id.to_string(),
    )
    .bind(
        "latest_operation_index",
        sql_i64("latest operation index", action.latest_operation_index)?,
    )
    .bind(
        "plan_operation_id",
        action
            .plan_operation_id
            .map(|operation_id| operation_id.to_string()),
    )
    .bind(
        "predecessor_operation_id",
        action
            .predecessor_operation_id
            .map(|operation_id| operation_id.to_string()),
    )
    .bind(
        "operation_commitment",
        action.operation_commitment.to_string(),
    )
    .bind("record_json", serde_json::to_string(action)?)
    .bind(
        "retired_operation_index",
        action
            .retired_operation_index()
            .map(|index| sql_i64("retired operation index", index))
            .transpose()?,
    )
    .bind("action_id", action.action_id.to_string())
    .bind(
        "expected_latest_operation_id",
        previous.latest_operation_id.to_string(),
    )
    .execute(connection)
    .await?;
    if rows_affected != 1 {
        return Err(invalid_projection("Bark action head changed concurrently"));
    }
    Ok(())
}

async fn insert_allocation<C>(
    connection: &C,
    allocation: &FederationBarkDerivationAllocationRecord,
) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    let rows_affected = query(
        r#"
        INSERT INTO federation_bark_derivation_allocations
        (locator_role, locator_index, locator_version, action_id, amount, artifact_hash,
         operation_id, operation_index, record_json)
        VALUES
        (:locator_role, :locator_index, :locator_version, :action_id, :amount, :artifact_hash,
         :operation_id, :operation_index, :record_json)
        ON CONFLICT (locator_role, locator_index, locator_version)
        DO UPDATE SET record_json = EXCLUDED.record_json
        WHERE federation_bark_derivation_allocations.record_json = EXCLUDED.record_json
        "#,
    )?
    .bind("locator_role", i64::from(allocation.locator.role))
    .bind("locator_index", i64::from(allocation.locator.index))
    .bind("locator_version", i64::from(allocation.locator.version))
    .bind("action_id", allocation.action_id.to_string())
    .bind(
        "amount",
        sql_i64("allocation amount", u64::from(allocation.amount))?,
    )
    .bind(
        "artifact_hash",
        allocation.artifact_hash.map(|hash| hash.to_string()),
    )
    .bind("operation_id", allocation.operation_id.to_string())
    .bind(
        "operation_index",
        sql_i64("allocation operation index", allocation.operation_index)?,
    )
    .bind("record_json", serde_json::to_string(allocation)?)
    .execute(connection)
    .await?;
    if rows_affected == 0 {
        return Err(invalid_projection(
            "Bark derivation locator is already allocated differently",
        ));
    }
    Ok(())
}

async fn get_allocation<C>(
    connection: &C,
    locator: FederationBarkVtxoLocator,
) -> Result<Option<FederationBarkDerivationAllocationRecord>, Error>
where
    C: DatabaseExecutor,
{
    query(
        r#"
        SELECT record_json
        FROM federation_bark_derivation_allocations
        WHERE locator_role = :locator_role
          AND locator_index = :locator_index
          AND locator_version = :locator_version
        FOR UPDATE
        "#,
    )?
    .bind("locator_role", i64::from(locator.role))
    .bind("locator_index", i64::from(locator.index))
    .bind("locator_version", i64::from(locator.version))
    .fetch_one(connection)
    .await?
    .map(|row| decode_record(row, "Bark derivation allocation"))
    .transpose()
}

/// Overwrites an allocation the caller read with [`get_allocation`] in this transaction.
async fn materialize_allocation<C>(
    connection: &C,
    updated: &FederationBarkDerivationAllocationRecord,
) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    let rows_affected = query(
        r#"
        UPDATE federation_bark_derivation_allocations
        SET amount = :amount,
            artifact_hash = :artifact_hash,
            operation_id = :operation_id,
            operation_index = :operation_index,
            record_json = :record_json
        WHERE locator_role = :locator_role
          AND locator_index = :locator_index
          AND locator_version = :locator_version
        "#,
    )?
    .bind(
        "amount",
        sql_i64("allocation amount", u64::from(updated.amount))?,
    )
    .bind(
        "artifact_hash",
        updated.artifact_hash.map(|hash| hash.to_string()),
    )
    .bind("operation_id", updated.operation_id.to_string())
    .bind(
        "operation_index",
        sql_i64("allocation operation index", updated.operation_index)?,
    )
    .bind("record_json", serde_json::to_string(updated)?)
    .bind("locator_role", i64::from(updated.locator.role))
    .bind("locator_index", i64::from(updated.locator.index))
    .bind("locator_version", i64::from(updated.locator.version))
    .execute(connection)
    .await?;
    if rows_affected != 1 {
        return Err(invalid_projection(
            "Bark locator allocation changed concurrently",
        ));
    }
    Ok(())
}

async fn get_vtxo<C>(
    connection: &C,
    vtxo_id: FederationBarkVtxoId,
) -> Result<Option<FederationBarkVtxoRecord>, Error>
where
    C: DatabaseExecutor,
{
    query("SELECT record_json FROM federation_bark_vtxos WHERE vtxo_id = :vtxo_id FOR UPDATE")?
        .bind("vtxo_id", vtxo_id.to_string())
        .fetch_one(connection)
        .await?
        .map(|row| decode_record(row, "Bark VTXO"))
        .transpose()
}

async fn insert_vtxo<C>(connection: &C, vtxo: &FederationBarkVtxoRecord) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    query(
        r#"
        INSERT INTO federation_bark_vtxos
        (vtxo_id, locator_role, locator_index, locator_version, amount, state, artifact_hash,
         reservation_action_id, origin_operation_id, origin_operation_index,
         latest_operation_id, latest_operation_index, record_json)
        VALUES
        (:vtxo_id, :locator_role, :locator_index, :locator_version, :amount, :state, :artifact_hash,
         :reservation_action_id, :origin_operation_id, :origin_operation_index,
         :latest_operation_id, :latest_operation_index, :record_json)
        "#,
    )?
    .bind("vtxo_id", vtxo.vtxo_id.to_string())
    .bind("locator_role", i64::from(vtxo.locator.role))
    .bind("locator_index", i64::from(vtxo.locator.index))
    .bind("locator_version", i64::from(vtxo.locator.version))
    .bind("amount", sql_i64("VTXO amount", u64::from(vtxo.amount))?)
    .bind("state", vtxo.state.as_str())
    .bind("artifact_hash", vtxo.artifact.hash.to_string())
    .bind(
        "reservation_action_id",
        vtxo.reservation_action_id.map(|id| id.to_string()),
    )
    .bind("origin_operation_id", vtxo.origin_operation_id.to_string())
    .bind(
        "origin_operation_index",
        sql_i64("VTXO origin operation index", vtxo.origin_operation_index)?,
    )
    .bind("latest_operation_id", vtxo.latest_operation_id.to_string())
    .bind(
        "latest_operation_index",
        sql_i64("VTXO latest operation index", vtxo.latest_operation_index)?,
    )
    .bind("record_json", serde_json::to_string(vtxo)?)
    .execute(connection)
    .await?;
    Ok(())
}

async fn update_vtxo<C>(connection: &C, updated: &FederationBarkVtxoRecord) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    let rows_affected = query(
        r#"
        UPDATE federation_bark_vtxos
        SET state = :state,
            reservation_action_id = :reservation_action_id,
            latest_operation_id = :latest_operation_id,
            latest_operation_index = :latest_operation_index,
            record_json = :record_json
        WHERE vtxo_id = :vtxo_id
        "#,
    )?
    .bind("state", updated.state.as_str())
    .bind(
        "reservation_action_id",
        updated.reservation_action_id.map(|id| id.to_string()),
    )
    .bind(
        "latest_operation_id",
        updated.latest_operation_id.to_string(),
    )
    .bind(
        "latest_operation_index",
        sql_i64(
            "VTXO latest operation index",
            updated.latest_operation_index,
        )?,
    )
    .bind("record_json", serde_json::to_string(updated)?)
    .bind("vtxo_id", updated.vtxo_id.to_string())
    .execute(connection)
    .await?;
    if rows_affected != 1 {
        return Err(invalid_projection("Bark VTXO state changed concurrently"));
    }
    Ok(())
}

async fn insert_reservation<C>(
    connection: &C,
    reservation: &FederationBarkReservationRecord,
) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    query(
        r#"
        INSERT INTO federation_bark_reservations
        (vtxo_id, action_id, operation_id, operation_index, amount, record_json)
        VALUES (:vtxo_id, :action_id, :operation_id, :operation_index, :amount, :record_json)
        "#,
    )?
    .bind("vtxo_id", reservation.vtxo_id.to_string())
    .bind("action_id", reservation.action_id.to_string())
    .bind("operation_id", reservation.operation_id.to_string())
    .bind(
        "operation_index",
        sql_i64("reservation operation index", reservation.operation_index)?,
    )
    .bind(
        "amount",
        sql_i64("reservation amount", u64::from(reservation.amount))?,
    )
    .bind("record_json", serde_json::to_string(reservation)?)
    .execute(connection)
    .await?;
    Ok(())
}

async fn insert_transition<C>(
    connection: &C,
    record: &FederationBarkTransitionRecord,
) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    let rows_affected = query(
        r#"
        INSERT INTO federation_bark_transitions
        (operation_id, operation_index, action_id, phase, predecessor_operation_id,
         attempt, record_json)
        VALUES
        (:operation_id, :operation_index, :action_id, :phase, :predecessor_operation_id,
         :attempt, :record_json)
        ON CONFLICT (operation_id)
        DO UPDATE SET record_json = EXCLUDED.record_json
        WHERE federation_bark_transitions.record_json = EXCLUDED.record_json
        "#,
    )?
    .bind("operation_id", record.operation_id.to_string())
    .bind(
        "operation_index",
        sql_i64("transition operation index", record.operation_index)?,
    )
    .bind("action_id", record.action_id.to_string())
    .bind("phase", record.phase.as_str())
    .bind(
        "predecessor_operation_id",
        record
            .predecessor_operation_id
            .map(|operation_id| operation_id.to_string()),
    )
    .bind("attempt", i64::from(record.attempt))
    .bind("record_json", serde_json::to_string(record)?)
    .execute(connection)
    .await?;
    if rows_affected == 0 {
        return Err(invalid_projection("Bark transition operation conflicts"));
    }
    Ok(())
}

async fn insert_observation<C>(
    connection: &C,
    record: &FederationBarkObservationRecord,
    observation: &FederationBarkMemberObservation,
) -> Result<(), Error>
where
    C: DatabaseExecutor,
{
    let rows_affected = query(
        r#"
        INSERT INTO federation_bark_observations
        (operation_id, operation_index, action_id, observer_member_id, observation_epoch, record_json)
        VALUES
        (:operation_id, :operation_index, :action_id, :observer_member_id, :observation_epoch, :record_json)
        ON CONFLICT (operation_id)
        DO UPDATE SET record_json = EXCLUDED.record_json
        WHERE federation_bark_observations.record_json = EXCLUDED.record_json
        "#,
    )?
    .bind("operation_id", record.operation_id.to_string())
    .bind(
        "operation_index",
        sql_i64("observation operation index", record.operation_index)?,
    )
    .bind("action_id", observation.action_id.to_string())
    .bind("observer_member_id", i64::from(observation.observer.get()))
    .bind(
        "observation_epoch",
        sql_i64("observation epoch", observation.observation_epoch)?,
    )
    .bind("record_json", serde_json::to_string(record)?)
    .execute(connection)
    .await?;
    if rows_affected == 0 {
        return Err(invalid_projection("Bark observation operation conflicts"));
    }
    Ok(())
}

pub(super) async fn get_bark_projection_snapshot<C>(
    connection: &C,
) -> Result<FederationBarkProjectionSnapshot, Error>
where
    C: DatabaseExecutor,
{
    Ok(FederationBarkProjectionSnapshot {
        actions: fetch_records(
            connection,
            "SELECT record_json FROM federation_bark_actions ORDER BY action_id ASC",
            "Bark action",
        )
        .await?,
        vtxos: fetch_records(
            connection,
            "SELECT record_json FROM federation_bark_vtxos ORDER BY vtxo_id ASC",
            "Bark VTXO",
        )
        .await?,
        derivation_allocations: fetch_records(
            connection,
            "SELECT record_json FROM federation_bark_derivation_allocations ORDER BY locator_role ASC, locator_index ASC, locator_version ASC",
            "Bark derivation allocation",
        )
        .await?,
        reservations: fetch_records(
            connection,
            "SELECT record_json FROM federation_bark_reservations ORDER BY vtxo_id ASC",
            "Bark reservation",
        )
        .await?,
        transitions: fetch_records(
            connection,
            "SELECT record_json FROM federation_bark_transitions ORDER BY operation_id ASC",
            "Bark transition",
        )
        .await?,
        observations: fetch_records(
            connection,
            "SELECT record_json FROM federation_bark_observations ORDER BY operation_id ASC",
            "Bark observation",
        )
        .await?,
    })
}

pub(super) async fn get_action_transitions<C>(
    connection: &C,
    action_id: FederationBarkActionId,
) -> Result<Vec<FederationBarkTransitionRecord>, Error>
where
    C: DatabaseExecutor,
{
    query(
        r#"
        SELECT record_json
        FROM federation_bark_transitions
        WHERE action_id = :action_id
        ORDER BY operation_index ASC
        "#,
    )?
    .bind("action_id", action_id.to_string())
    .fetch_all(connection)
    .await?
    .into_iter()
    .map(|row| decode_record(row, "Bark transition"))
    .collect()
}

pub(super) async fn get_action_observations<C>(
    connection: &C,
    action_id: FederationBarkActionId,
) -> Result<Vec<FederationBarkObservationRecord>, Error>
where
    C: DatabaseExecutor,
{
    query(
        r#"
        SELECT record_json
        FROM federation_bark_observations
        WHERE action_id = :action_id
        ORDER BY operation_index ASC
        "#,
    )?
    .bind("action_id", action_id.to_string())
    .fetch_all(connection)
    .await?
    .into_iter()
    .map(|row| decode_record(row, "Bark observation"))
    .collect()
}

pub(super) async fn get_vtxos_in_state<C>(
    connection: &C,
    state: FederationBarkVtxoState,
) -> Result<Vec<FederationBarkVtxoRecord>, Error>
where
    C: DatabaseExecutor,
{
    query(
        r#"
        SELECT record_json
        FROM federation_bark_vtxos
        WHERE state = :state
        ORDER BY vtxo_id ASC
        "#,
    )?
    .bind("state", state.as_str())
    .fetch_all(connection)
    .await?
    .into_iter()
    .map(|row| decode_record(row, "Bark VTXO"))
    .collect()
}

pub(super) async fn get_vtxos<C>(
    connection: &C,
    vtxo_ids: &[FederationBarkVtxoId],
) -> Result<Vec<FederationBarkVtxoRecord>, Error>
where
    C: DatabaseExecutor,
{
    if vtxo_ids.is_empty() {
        return Ok(Vec::new());
    }
    query(
        r#"
        SELECT record_json
        FROM federation_bark_vtxos
        WHERE vtxo_id IN (:vtxo_ids)
        ORDER BY vtxo_id ASC
        "#,
    )?
    .bind_vec(
        "vtxo_ids",
        vtxo_ids.iter().map(ToString::to_string).collect(),
    )?
    .fetch_all(connection)
    .await?
    .into_iter()
    .map(|row| decode_record(row, "Bark VTXO"))
    .collect()
}

pub(super) async fn get_reserved_vtxos<C>(
    connection: &C,
    action_id: FederationBarkActionId,
) -> Result<Vec<FederationBarkVtxoRecord>, Error>
where
    C: DatabaseExecutor,
{
    query(
        r#"
        SELECT record_json
        FROM federation_bark_vtxos
        WHERE reservation_action_id = :action_id
        ORDER BY vtxo_id ASC
        "#,
    )?
    .bind("action_id", action_id.to_string())
    .fetch_all(connection)
    .await?
    .into_iter()
    .map(|row| decode_record(row, "Bark VTXO"))
    .collect()
}

pub(super) async fn get_max_locator_index<C>(connection: &C) -> Result<Option<u32>, Error>
where
    C: DatabaseExecutor,
{
    let Some(row) = query("SELECT MAX(locator_index) FROM federation_bark_derivation_allocations")?
        .fetch_one(connection)
        .await?
    else {
        return Ok(None);
    };
    unpack_into!(let (max_index) = row);
    match max_index {
        Column::Null => Ok(None),
        value => {
            let index: u32 = column_as_number!(value);
            Ok(Some(index))
        }
    }
}

/// Highest operation index of any Bark row: one indexed `MAX` per table.
pub(super) async fn get_projection_frontier<C>(connection: &C) -> Result<Option<u64>, Error>
where
    C: DatabaseExecutor,
{
    let Some(row) = query(
        r#"
        SELECT MAX(frontier)
        FROM (
            SELECT MAX(latest_operation_index) AS frontier FROM federation_bark_actions
            UNION ALL
            SELECT MAX(latest_operation_index) AS frontier FROM federation_bark_vtxos
            UNION ALL
            SELECT MAX(operation_index) AS frontier FROM federation_bark_derivation_allocations
            UNION ALL
            SELECT MAX(operation_index) AS frontier FROM federation_bark_reservations
            UNION ALL
            SELECT MAX(operation_index) AS frontier FROM federation_bark_transitions
            UNION ALL
            SELECT MAX(operation_index) AS frontier FROM federation_bark_observations
        ) AS frontiers
        "#,
    )?
    .fetch_one(connection)
    .await?
    else {
        return Ok(None);
    };
    unpack_into!(let (frontier) = row);
    match frontier {
        Column::Null => Ok(None),
        value => {
            let frontier: u64 = column_as_number!(value);
            Ok(Some(frontier))
        }
    }
}

async fn fetch_records<C, T>(connection: &C, sql: &str, label: &str) -> Result<Vec<T>, Error>
where
    C: DatabaseExecutor,
    T: DeserializeOwned,
{
    query(sql)?
        .fetch_all(connection)
        .await?
        .into_iter()
        .map(|row| decode_record(row, label))
        .collect()
}

fn decode_record<T>(row: Vec<Column>, label: &str) -> Result<T, Error>
where
    T: DeserializeOwned,
{
    unpack_into!(let (record_json) = row);
    serde_json::from_str(&column_as_string!(&record_json))
        .map_err(|error| Error::Internal(format!("Invalid federation {label} JSON: {error}")))
}
