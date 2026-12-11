//! Deterministic Bark projection state machine and storage contract.
//!
//! Storage backends implement [`FederationBarkProjectionStorage`] with thin
//! CRUD operations; this module owns every Bark action, VTXO, reservation,
//! allocation, transition, observation, and snapshot-install invariant.

use async_trait::async_trait;
use cdk_common::federation::{
    FederationError, FederationJournalEntry, FederationMaterializedStateRow, FederationOperationId,
};
use cdk_common::Amount;
use serde::de::DeserializeOwned;

use crate::{
    validate_federation_bark_operation, FederationBarkActionId, FederationBarkActionKind,
    FederationBarkActionPlan, FederationBarkActionRecord, FederationBarkActionTransition,
    FederationBarkArtifact, FederationBarkArtifactKind, FederationBarkDerivationAllocationRecord,
    FederationBarkMemberObservation, FederationBarkObservationRecord, FederationBarkOperation,
    FederationBarkProjectionSnapshot, FederationBarkReceiveIntent, FederationBarkReceivePrepared,
    FederationBarkReservationRecord, FederationBarkSemanticPhase, FederationBarkTransitionRecord,
    FederationBarkVtxoId, FederationBarkVtxoInput, FederationBarkVtxoLocator,
    FederationBarkVtxoRecord, FederationBarkVtxoState, FederationBarkVtxoTransition,
};

fn invalid_projection<E>(reason: &'static str) -> E
where
    E: From<FederationError>,
{
    FederationError::OperationStateInvalid { reason }.into()
}

/// Thin transactional storage contract for the Bark projection state machine.
#[async_trait]
pub trait FederationBarkProjectionStorage: Send + Sync {
    /// Storage backend error type.
    type Error: From<FederationError> + Send;

    /// Whether an operation ID was already applied to the Bark projection.
    async fn operation_exists(
        &self,
        operation_id: FederationOperationId,
    ) -> Result<bool, Self::Error>;

    /// Fetch the current head record for one Bark action.
    async fn get_action(
        &self,
        action_id: FederationBarkActionId,
    ) -> Result<Option<FederationBarkActionRecord>, Self::Error>;

    /// Insert a newly created Bark action head, checking binding uniqueness.
    async fn insert_action(&self, action: &FederationBarkActionRecord) -> Result<(), Self::Error>;

    /// Compare-and-swap an existing Bark action head.
    async fn update_action(
        &self,
        previous: &FederationBarkActionRecord,
        updated: &FederationBarkActionRecord,
    ) -> Result<(), Self::Error>;

    /// Fetch and lock an existing derivation allocation by locator.
    async fn get_allocation(
        &self,
        locator: FederationBarkVtxoLocator,
    ) -> Result<Option<FederationBarkDerivationAllocationRecord>, Self::Error>;

    /// Insert a new derivation allocation (idempotent on exact equality).
    async fn insert_allocation(
        &self,
        allocation: &FederationBarkDerivationAllocationRecord,
    ) -> Result<(), Self::Error>;

    /// Update an allocation previously loaded in this transaction.
    async fn materialize_allocation(
        &self,
        updated: &FederationBarkDerivationAllocationRecord,
    ) -> Result<(), Self::Error>;

    /// Fetch and lock a VTXO record by identifier.
    async fn get_vtxo(
        &self,
        vtxo_id: FederationBarkVtxoId,
    ) -> Result<Option<FederationBarkVtxoRecord>, Self::Error>;

    /// Insert a newly materialized VTXO record.
    async fn insert_vtxo(&self, vtxo: &FederationBarkVtxoRecord) -> Result<(), Self::Error>;

    /// Update an existing VTXO record previously loaded in this transaction.
    async fn update_vtxo(&self, updated: &FederationBarkVtxoRecord) -> Result<(), Self::Error>;

    /// Insert a VTXO reservation record.
    async fn insert_reservation(
        &self,
        reservation: &FederationBarkReservationRecord,
    ) -> Result<(), Self::Error>;

    /// Insert a transition audit record (idempotent on exact equality).
    async fn insert_transition(
        &self,
        record: &FederationBarkTransitionRecord,
    ) -> Result<(), Self::Error>;

    /// Insert an observation audit record (idempotent on exact equality).
    async fn insert_observation(
        &self,
        record: &FederationBarkObservationRecord,
        observation: &FederationBarkMemberObservation,
    ) -> Result<(), Self::Error>;
}

/// Apply one accepted Bark journal operation to the projection via `storage`.
pub async fn apply_bark_projection_operation<S>(
    storage: &S,
    entry: &FederationJournalEntry,
    operation: &FederationBarkOperation,
) -> Result<(), S::Error>
where
    S: FederationBarkProjectionStorage + ?Sized,
{
    operation.validate()?;
    if entry.envelope.operation_id()? != entry.operation_id {
        return Err(invalid_projection(
            "Bark journal operation ID does not match its canonical envelope",
        ));
    }
    let entry_operation = validate_federation_bark_operation(&entry.envelope.operation)?;
    if &entry_operation != operation {
        return Err(invalid_projection(
            "Bark projection operation does not match its journal entry",
        ));
    }
    if storage.operation_exists(entry.operation_id).await? {
        return Ok(());
    }
    // A retired action changes no more, whether this is a replay of an
    // operation whose row was already deleted or a late one.
    if storage
        .get_action(operation.action_id())
        .await?
        .is_some_and(|action| action.retired_operation_index().is_some())
    {
        return Ok(());
    }
    if let Some(author) = operation.claimed_author() {
        if entry
            .envelope
            .authorization
            .as_ref()
            .map(|authorization| authorization.author)
            != Some(author)
        {
            return Err(invalid_projection(
                "Bark projection operation author does not match its envelope",
            ));
        }
    }

    match operation {
        FederationBarkOperation::ReceiveIntent(intent) => {
            apply_receive_intent(storage, entry, operation, intent).await
        }
        FederationBarkOperation::ReceivePrepared(prepared) => {
            apply_receive_prepared(storage, entry, operation, prepared).await
        }
        FederationBarkOperation::ActionPlan(plan) => {
            apply_action_plan(storage, entry, operation, plan).await
        }
        FederationBarkOperation::ActionTransition(transition) => {
            apply_action_transition(storage, entry, operation, transition).await
        }
        FederationBarkOperation::MemberObservation(_)
        | FederationBarkOperation::EvidenceCertificate(_) => {
            let observation = observation_record_for_operation(operation)?;
            apply_observation(storage, entry, operation, &observation).await
        }
    }
}

/// Decode materialized state rows and install a Bark projection snapshot into empty storage.
pub async fn install_bark_projection_rows<S>(
    storage: &S,
    rows: &[FederationMaterializedStateRow],
) -> Result<(), S::Error>
where
    S: FederationBarkProjectionStorage + ?Sized,
{
    fn decode_row<T, E>(row: &FederationMaterializedStateRow) -> Result<T, E>
    where
        T: DeserializeOwned,
        E: From<FederationError>,
    {
        let payload = row
            .fields
            .get("payload_json")
            .ok_or_else(|| invalid_projection("Bark state row has no payload"))?;
        serde_json::from_str(payload)
            .map_err(|_| invalid_projection("Bark state row payload is invalid"))
    }

    let mut actions = Vec::new();
    let mut allocations = Vec::new();
    let mut vtxos = Vec::new();
    let mut reservations = Vec::new();
    let mut transitions = Vec::new();
    let mut observations = Vec::new();
    for row in rows {
        match row.table.as_str() {
            "federation_bark_actions" => actions.push(decode_row(row)?),
            "federation_bark_derivation_allocations" => allocations.push(decode_row(row)?),
            "federation_bark_vtxos" => vtxos.push(decode_row(row)?),
            "federation_bark_reservations" => reservations.push(decode_row(row)?),
            "federation_bark_transitions" => transitions.push(decode_row(row)?),
            "federation_bark_observations" => observations.push(decode_row(row)?),
            _ => return Err(invalid_projection("Bark state row has an unknown table")),
        }
    }
    let snapshot = FederationBarkProjectionSnapshot {
        actions,
        vtxos,
        derivation_allocations: allocations,
        reservations,
        transitions,
        observations,
    };
    for action in &snapshot.actions {
        storage.insert_action(action).await?;
    }
    for allocation in &snapshot.derivation_allocations {
        storage.insert_allocation(allocation).await?;
    }
    for vtxo in &snapshot.vtxos {
        storage.insert_vtxo(vtxo).await?;
    }
    for reservation in &snapshot.reservations {
        storage.insert_reservation(reservation).await?;
    }
    for transition in &snapshot.transitions {
        storage.insert_transition(transition).await?;
    }
    for observation in &snapshot.observations {
        let member_observation = observation_record_for_operation(&observation.operation)?;
        storage
            .insert_observation(observation, &member_observation)
            .await?;
    }
    Ok(())
}

fn ensure_same_action_binding<E>(
    action: &FederationBarkActionRecord,
    operation: &FederationBarkOperation,
) -> Result<(), E>
where
    E: From<FederationError>,
{
    if action.action_id != operation.action_id() {
        return Err(invalid_projection(
            "Bark action ID changed within one lineage",
        ));
    }
    if let Some(quote) = operation.quote() {
        if action.quote.as_deref() != Some(quote) {
            return Err(invalid_projection(
                "Bark action quote does not match its lineage",
            ));
        }
    }
    if let Some(payment_hash) = operation.payment_hash() {
        if action.payment_hash != Some(payment_hash) {
            return Err(invalid_projection(
                "Bark action payment hash does not match its lineage",
            ));
        }
    }
    Ok(())
}

fn ensure_predecessor<E>(
    action: &FederationBarkActionRecord,
    predecessor: FederationOperationId,
) -> Result<(), E>
where
    E: From<FederationError>,
{
    if action.latest_operation_id != predecessor {
        return Err(invalid_projection(
            "Bark operation does not name the current action predecessor",
        ));
    }
    Ok(())
}

async fn reserve_input<S>(
    storage: &S,
    entry: &FederationJournalEntry,
    action_id: FederationBarkActionId,
    kind: FederationBarkActionKind,
    input: &FederationBarkVtxoInput,
) -> Result<(), S::Error>
where
    S: FederationBarkProjectionStorage + ?Sized,
{
    let previous = storage
        .get_vtxo(input.vtxo_id)
        .await?
        .ok_or_else(|| invalid_projection("Bark action plan references an unknown VTXO"))?;
    let expected_state = match kind {
        FederationBarkActionKind::IncomingClaim => FederationBarkVtxoState::Observed,
        FederationBarkActionKind::FailedSendRevocation => FederationBarkVtxoState::PendingSpend,
        _ => FederationBarkVtxoState::Spendable,
    };
    if previous.state != expected_state
        || previous.locator != input.locator
        || previous.amount != input.amount
        || match kind {
            FederationBarkActionKind::FailedSendRevocation => {
                previous.reservation_action_id != Some(action_id)
            }
            _ => previous.reservation_action_id.is_some(),
        }
    {
        return Err(invalid_projection(
            "Bark action plan input is not in its exact reservable state",
        ));
    }
    let updated = FederationBarkVtxoRecord {
        state: FederationBarkVtxoState::Reserved,
        reservation_action_id: Some(action_id),
        latest_operation_id: entry.operation_id,
        latest_operation_index: entry.index,
        ..previous.clone()
    };
    storage.update_vtxo(&updated).await?;

    let reservation = FederationBarkReservationRecord {
        vtxo_id: input.vtxo_id,
        action_id,
        operation_id: entry.operation_id,
        operation_index: entry.index,
        amount: input.amount,
    };
    storage.insert_reservation(&reservation).await
}

async fn retain_refresh_reservation_for_exit<S>(
    storage: &S,
    action_id: FederationBarkActionId,
    input: &FederationBarkVtxoInput,
) -> Result<(), S::Error>
where
    S: FederationBarkProjectionStorage + ?Sized,
{
    let reserved = storage
        .get_vtxo(input.vtxo_id)
        .await?
        .ok_or_else(|| invalid_projection("Bark exit escalation references an unknown VTXO"))?;
    if reserved.state != FederationBarkVtxoState::Reserved
        || reserved.reservation_action_id != Some(action_id)
        || reserved.locator != input.locator
        || reserved.amount != input.amount
    {
        return Err(invalid_projection(
            "Bark exit escalation differs from the existing refresh reservation",
        ));
    }
    Ok(())
}

async fn apply_vtxo_transition_from_artifacts<S>(
    storage: &S,
    entry: &FederationJournalEntry,
    action_id: FederationBarkActionId,
    artifacts: &[FederationBarkArtifact],
    mutation: &FederationBarkVtxoTransition,
) -> Result<(), S::Error>
where
    S: FederationBarkProjectionStorage + ?Sized,
{
    let artifact = artifacts
        .iter()
        .find(|artifact| {
            artifact.kind == FederationBarkArtifactKind::Vtxo
                && artifact.hash == mutation.artifact_hash
        })
        .cloned()
        .ok_or_else(|| invalid_projection("Bark VTXO artifact is missing"))?;

    match storage.get_vtxo(mutation.vtxo_id).await? {
        Some(previous) => {
            if mutation.previous_state != Some(previous.state)
                || previous.locator != mutation.locator
                || previous.amount != mutation.amount
                || previous.expiry_height != mutation.expiry_height
                || previous.artifact != artifact
            {
                return Err(invalid_projection(
                    "Bark VTXO transition does not match the current authoritative row",
                ));
            }
            if matches!(
                previous.state,
                FederationBarkVtxoState::Reserved
                    | FederationBarkVtxoState::PendingSpend
                    | FederationBarkVtxoState::Exiting
            ) && previous.reservation_action_id != Some(action_id)
            {
                return Err(invalid_projection(
                    "Bark VTXO transition is not owned by this action",
                ));
            }
            let reservation_action_id = match mutation.new_state {
                FederationBarkVtxoState::Reserved
                | FederationBarkVtxoState::PendingSpend
                | FederationBarkVtxoState::Exiting => Some(action_id),
                _ => None,
            };
            let updated = FederationBarkVtxoRecord {
                state: mutation.new_state,
                reservation_action_id,
                latest_operation_id: entry.operation_id,
                latest_operation_index: entry.index,
                ..previous.clone()
            };
            storage.update_vtxo(&updated).await
        }
        None => {
            if mutation.previous_state.is_some() {
                return Err(invalid_projection(
                    "Bark VTXO transition expected a missing prior row",
                ));
            }
            let allocation = storage
                .get_allocation(mutation.locator)
                .await?
                .ok_or_else(|| invalid_projection("Bark VTXO locator was not allocated"))?;
            let materialized_amount = allocation
                .materialized_amount
                .checked_add(mutation.amount)
                .ok_or_else(|| invalid_projection("Bark allocation amount overflow"))?;
            if allocation.action_id != action_id
                || materialized_amount > allocation.amount
                || allocation.vtxo_ids.contains(&mutation.vtxo_id)
            {
                return Err(invalid_projection(
                    "Bark VTXO does not match its derivation allocation",
                ));
            }
            let vtxo = FederationBarkVtxoRecord {
                vtxo_id: mutation.vtxo_id,
                locator: mutation.locator,
                amount: mutation.amount,
                expiry_height: mutation.expiry_height,
                state: mutation.new_state,
                artifact,
                reservation_action_id: match mutation.new_state {
                    FederationBarkVtxoState::Reserved
                    | FederationBarkVtxoState::PendingSpend
                    | FederationBarkVtxoState::Exiting => Some(action_id),
                    _ => None,
                },
                origin_operation_id: entry.operation_id,
                origin_operation_index: entry.index,
                latest_operation_id: entry.operation_id,
                latest_operation_index: entry.index,
            };
            storage.insert_vtxo(&vtxo).await?;
            let mut vtxo_ids = allocation.vtxo_ids.clone();
            vtxo_ids.push(mutation.vtxo_id);
            vtxo_ids.sort();
            let updated_allocation = FederationBarkDerivationAllocationRecord {
                vtxo_ids,
                materialized_amount,
                operation_id: entry.operation_id,
                operation_index: entry.index,
                ..allocation.clone()
            };
            storage.materialize_allocation(&updated_allocation).await
        }
    }
}

async fn apply_receive_intent<S>(
    storage: &S,
    entry: &FederationJournalEntry,
    operation: &FederationBarkOperation,
    intent: &FederationBarkReceiveIntent,
) -> Result<(), S::Error>
where
    S: FederationBarkProjectionStorage + ?Sized,
{
    if storage.get_action(intent.action_id).await?.is_some() {
        return Err(invalid_projection("Bark receive action already exists"));
    }
    let action = FederationBarkActionRecord::new(entry, operation)?;
    storage.insert_action(&action).await?;
    storage
        .insert_allocation(&FederationBarkDerivationAllocationRecord {
            locator: intent.destination,
            action_id: intent.action_id,
            amount: intent.minimum_net_amount,
            artifact_hash: None,
            vtxo_ids: Vec::new(),
            materialized_amount: Amount::ZERO,
            operation_id: entry.operation_id,
            operation_index: entry.index,
        })
        .await
}

async fn apply_receive_prepared<S>(
    storage: &S,
    entry: &FederationJournalEntry,
    operation: &FederationBarkOperation,
    prepared: &FederationBarkReceivePrepared,
) -> Result<(), S::Error>
where
    S: FederationBarkProjectionStorage + ?Sized,
{
    let action = storage
        .get_action(prepared.action_id)
        .await?
        .ok_or_else(|| invalid_projection("Bark receive intent does not exist"))?;
    let FederationBarkOperation::ReceiveIntent(intent) = &action.operation else {
        return Err(invalid_projection(
            "Bark receive preparation predecessor is not an intent",
        ));
    };
    prepared
        .validate_against_intent(intent)
        .map_err(|_| invalid_projection("Bark receive preparation differs from its intent"))?;
    ensure_same_action_binding(&action, operation)?;
    ensure_predecessor(&action, prepared.intent_operation_id)?;
    if !action.may_transition_to(operation.phase()) {
        return Err(invalid_projection(
            "invalid Bark receive preparation transition",
        ));
    }
    let updated = action.advanced(entry, operation)?;
    storage.update_action(&action, &updated).await?;
    storage
        .insert_transition(&FederationBarkTransitionRecord::new(entry, operation))
        .await
}

async fn apply_action_plan<S>(
    storage: &S,
    entry: &FederationJournalEntry,
    operation: &FederationBarkOperation,
    plan: &FederationBarkActionPlan,
) -> Result<(), S::Error>
where
    S: FederationBarkProjectionStorage + ?Sized,
{
    let existing = storage.get_action(plan.action_id).await?;
    let combined_receive_claim = plan.certified_receive_htlcs().is_some();
    let refresh_exit_escalation = existing
        .as_ref()
        .is_some_and(|action| action.is_refresh_exit_escalation(plan.kind()));
    let action = match &existing {
        Some(action) => {
            ensure_same_action_binding(action, operation)?;
            ensure_predecessor(action, plan.predecessor_operation_id)?;
            if !(action.may_transition_to(operation.phase())
                || combined_receive_claim
                    && action.phase == FederationBarkSemanticPhase::ReceivePrepared)
            {
                return Err(invalid_projection("invalid Bark action plan transition"));
            }
            action.advanced(entry, operation)?
        }
        None => {
            if matches!(
                plan.kind(),
                FederationBarkActionKind::IncomingClaim
                    | FederationBarkActionKind::FailedSendRevocation
            ) {
                return Err(invalid_projection(
                    "Bark recovery action plan has no existing lineage",
                ));
            }
            FederationBarkActionRecord::new(entry, operation)?
        }
    };
    match &existing {
        Some(previous) => storage.update_action(previous, &action).await?,
        None => storage.insert_action(&action).await?,
    }

    if let Some(certified) = plan.certified_receive_htlcs() {
        for mutation in &certified.vtxo_transitions {
            apply_vtxo_transition_from_artifacts(
                storage,
                entry,
                plan.action_id,
                &plan.artifacts,
                mutation,
            )
            .await?;
        }
    }

    for input in &plan.inputs {
        if refresh_exit_escalation {
            retain_refresh_reservation_for_exit(storage, plan.action_id, input).await?;
        } else {
            reserve_input(storage, entry, plan.action_id, plan.kind(), input).await?;
        }
    }
    for output in plan.outputs() {
        if plan.kind() == FederationBarkActionKind::FailedSendRevocation {
            let previous = storage
                .get_allocation(output.locator)
                .await?
                .ok_or_else(|| invalid_projection("Bark revocation locator was not reserved"))?;
            if previous.action_id != plan.action_id
                || previous.amount != Amount::ZERO
                || previous.artifact_hash.is_some()
                || !previous.vtxo_ids.is_empty()
                || previous.materialized_amount != Amount::ZERO
            {
                return Err(invalid_projection(
                    "Bark revocation locator differs from its send reservation",
                ));
            }
            let updated = FederationBarkDerivationAllocationRecord {
                amount: output.amount,
                artifact_hash: Some(output.artifact_hash),
                operation_id: entry.operation_id,
                operation_index: entry.index,
                ..previous.clone()
            };
            storage.materialize_allocation(&updated).await?;
        } else {
            let amount = if plan.kind() == FederationBarkActionKind::LightningSend {
                plan.inputs.iter().try_fold(Amount::ZERO, |sum, input| {
                    sum.checked_add(input.amount)
                        .ok_or_else(|| invalid_projection("Bark send allocation amount overflow"))
                })?
            } else {
                output.amount
            };
            storage
                .insert_allocation(&FederationBarkDerivationAllocationRecord {
                    locator: output.locator,
                    action_id: plan.action_id,
                    amount,
                    artifact_hash: Some(output.artifact_hash),
                    vtxo_ids: Vec::new(),
                    materialized_amount: Amount::ZERO,
                    operation_id: entry.operation_id,
                    operation_index: entry.index,
                })
                .await?;
        }
    }
    if let Some(locator) = plan.revocation_locator() {
        storage
            .insert_allocation(&FederationBarkDerivationAllocationRecord {
                locator,
                action_id: plan.action_id,
                amount: Amount::ZERO,
                artifact_hash: None,
                vtxo_ids: Vec::new(),
                materialized_amount: Amount::ZERO,
                operation_id: entry.operation_id,
                operation_index: entry.index,
            })
            .await?;
    }
    storage
        .insert_transition(&FederationBarkTransitionRecord::new(entry, operation))
        .await
}

async fn apply_action_transition<S>(
    storage: &S,
    entry: &FederationJournalEntry,
    operation: &FederationBarkOperation,
    transition: &FederationBarkActionTransition,
) -> Result<(), S::Error>
where
    S: FederationBarkProjectionStorage + ?Sized,
{
    let action = storage
        .get_action(transition.action_id)
        .await?
        .ok_or_else(|| invalid_projection("Bark action transition has no action"))?;
    ensure_same_action_binding(&action, operation)?;
    ensure_predecessor(&action, transition.predecessor_operation_id)?;
    let expected_plan = action
        .plan_operation_id
        .unwrap_or(action.latest_operation_id);
    if transition.plan_operation_id != expected_plan {
        return Err(invalid_projection(
            "Bark action transition does not reference the current plan",
        ));
    }
    if transition.phase == FederationBarkSemanticPhase::SigningAttemptAdvanced {
        if transition.attempt <= action.attempt {
            return Err(invalid_projection("Bark signing attempt did not advance"));
        }
    } else if transition.attempt != action.attempt && action.attempt != 0 {
        return Err(invalid_projection("Bark transition attempt is not current"));
    }
    if !action.may_transition_to(transition.phase) {
        return Err(invalid_projection("invalid Bark semantic phase transition"));
    }

    for mutation in &transition.vtxo_transitions {
        apply_vtxo_transition_from_artifacts(
            storage,
            entry,
            transition.action_id,
            &transition.artifacts,
            mutation,
        )
        .await?;
    }
    let updated = action.advanced(entry, operation)?;
    storage.update_action(&action, &updated).await?;
    storage
        .insert_transition(&FederationBarkTransitionRecord::new(entry, operation))
        .await
}

fn observation_record_for_operation<E>(
    operation: &FederationBarkOperation,
) -> Result<FederationBarkMemberObservation, E>
where
    E: From<FederationError>,
{
    match operation {
        FederationBarkOperation::MemberObservation(observation) => Ok(observation.clone()),
        FederationBarkOperation::EvidenceCertificate(certificate) => {
            let observer = certificate
                .attestations
                .first()
                .ok_or_else(|| invalid_projection("Bark evidence certificate has no signer"))?
                .signer;
            Ok(certificate.observation_for(observer))
        }
        _ => Err(invalid_projection(
            "Bark observation row does not hold a member observation or evidence certificate",
        )),
    }
}

async fn apply_observation<S>(
    storage: &S,
    entry: &FederationJournalEntry,
    operation: &FederationBarkOperation,
    observation: &FederationBarkMemberObservation,
) -> Result<(), S::Error>
where
    S: FederationBarkProjectionStorage + ?Sized,
{
    let action = storage
        .get_action(observation.action_id)
        .await?
        .ok_or_else(|| invalid_projection("Bark observation has no action"))?;
    ensure_same_action_binding(&action, operation)?;
    let record = FederationBarkObservationRecord {
        operation_id: entry.operation_id,
        operation_index: entry.index,
        operation: operation.clone(),
    };
    storage.insert_observation(&record, observation).await
}

#[cfg(test)]
mod tests {
    use cdk_common::federation::{FederationOperation, MemberId};

    use crate::{
        federation_bark_application_operation, validate_federation_bark_operation,
        FederationBarkActionId, FederationBarkDigest, FederationBarkMemberObservation,
        FederationBarkObservationStatus, FederationBarkOperation,
        FEDERATION_BARK_OPERATION_VERSION,
    };

    #[test]
    fn projection_accepts_established_bark_wire_operations() {
        let bark = FederationBarkOperation::MemberObservation(FederationBarkMemberObservation {
            version: FEDERATION_BARK_OPERATION_VERSION,
            action_id: FederationBarkActionId::from_bytes([1; 32]).expect("action id"),
            quote: None,
            observer: MemberId::new(1).expect("member"),
            observation_epoch: 1,
            source_scope: FederationBarkDigest::from_bytes([2; 32]).expect("source scope"),
            payment_hash: None,
            status: FederationBarkObservationStatus::Pending,
            amount: cdk_common::Amount::ZERO,
            fee: cdk_common::Amount::ZERO,
            result_hash: FederationBarkDigest::from_bytes([3; 32]).expect("result hash"),
        });
        let operation = federation_bark_application_operation(bark.clone()).expect("Bark wire");
        assert!(matches!(operation, FederationOperation::Application(_)));

        assert_eq!(
            validate_federation_bark_operation(&operation).expect("projection operation"),
            bark
        );
    }
}
