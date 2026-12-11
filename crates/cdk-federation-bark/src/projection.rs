//! Deterministic, backend-neutral Bark projection records.

use serde::{Deserialize, Serialize};

use cdk_common::federation::{
    FederationError, FederationJournalEntry, FederationMaterializedStateRow, FederationOperationId,
    MemberId, Result,
};
use cdk_common::Amount;

use crate::{
    FederationBarkActionId, FederationBarkActionKind, FederationBarkActionTransition,
    FederationBarkArtifact, FederationBarkDigest, FederationBarkOperation,
    FederationBarkSemanticPhase, FederationBarkVtxoId, FederationBarkVtxoLocator,
    FederationBarkVtxoState, FEDERATION_MAX_BARK_REFRESH_INPUTS,
    FEDERATION_MAX_BARK_REFRESH_INPUT_ARTIFACT_BYTES,
};

/// Current action head reconstructed from accepted Bark operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkActionRecord {
    /// Stable action lineage.
    pub action_id: FederationBarkActionId,
    /// Bound Cashu quote, when present.
    pub quote: Option<String>,
    /// Bound Lightning payment hash, when present.
    pub payment_hash: Option<FederationBarkDigest>,
    /// Side-effecting action category once planned.
    pub action_kind: Option<FederationBarkActionKind>,
    /// Current semantic phase.
    pub phase: FederationBarkSemanticPhase,
    /// Semantic phase whose custody work is being retried.
    ///
    /// This is set only while `phase` is `SigningAttemptAdvanced`, so an
    /// attempt change cannot erase the action's position in the state machine.
    pub signing_retry_phase: Option<FederationBarkSemanticPhase>,
    /// Current deterministic actor.
    pub actor: MemberId,
    /// Current custody attempt, or zero before a plan.
    pub attempt: u32,
    /// First accepted operation in this lineage.
    pub origin_operation_id: FederationOperationId,
    /// Consensus index of the origin operation.
    pub origin_operation_index: u64,
    /// Current action-head operation.
    pub latest_operation_id: FederationOperationId,
    /// Consensus index of the action head.
    pub latest_operation_index: u64,
    /// Current accepted plan, when one exists.
    pub plan_operation_id: Option<FederationOperationId>,
    /// Exact predecessor named by the current head, when applicable.
    pub predecessor_operation_id: Option<FederationOperationId>,
    /// Commitment to the current canonical Bark operation.
    pub operation_commitment: FederationBarkDigest,
    /// Complete current operation for independent replay.
    pub operation: FederationBarkOperation,
    /// Journal index at which the bound quote became final (an issued mint
    /// quote or a paid melt quote), once it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_settled_operation_index: Option<u64>,
}

impl FederationBarkActionRecord {
    /// Attempt whose custody session holds the Ark round of the current
    /// signing attempt: the recorded resumed round, or the attempt itself.
    #[must_use]
    pub fn round_attempt(&self) -> u32 {
        match &self.operation {
            FederationBarkOperation::ActionTransition(transition)
                if transition.phase == FederationBarkSemanticPhase::SigningAttemptAdvanced =>
            {
                transition.custody_round_attempt()
            }
            _ => self.attempt,
        }
    }

    /// Return whether `retry`, the next signing attempt of this action, may
    /// resume the round it records.
    ///
    /// Only the actor that joined a refresh round holds its locked inputs, so
    /// only that actor resumes it, and only the round of the attempt it
    /// retries: the attempt itself, or the round that attempt already resumed.
    /// A retry handed to another actor joins a new round.
    #[must_use]
    pub fn accepts_resumed_round(
        &self,
        plan_kind: FederationBarkActionKind,
        retry: &FederationBarkActionTransition,
    ) -> bool {
        match retry.resumed_round_attempt {
            None => true,
            Some(round_attempt) => {
                plan_kind == FederationBarkActionKind::Refresh
                    && retry.actor == self.actor
                    && round_attempt == self.round_attempt()
            }
        }
    }

    /// Journal index from which the action is retired: it reached a final
    /// phase and, when it is bound to a quote, that quote is final too.
    ///
    /// Nothing can change a retired action: an operation naming it is
    /// already applied, whether it is a replay or a late observation. Its
    /// transitions and observations are no longer read, so history retention
    /// deletes them below the retention floor and keeps the action as the
    /// guard.
    #[must_use]
    pub fn retired_operation_index(&self) -> Option<u64> {
        if !self.phase.is_final() {
            return None;
        }
        match &self.quote {
            None => Some(self.latest_operation_index),
            Some(_) => self
                .quote_settled_operation_index
                .map(|settled| settled.max(self.latest_operation_index)),
        }
    }

    /// The action with its bound quote settled at `operation_index`, unless
    /// it was settled already.
    #[must_use]
    pub fn with_quote_settled(&self, operation_index: u64) -> Option<Self> {
        if self.quote.is_none() || self.quote_settled_operation_index.is_some() {
            return None;
        }
        Some(Self {
            quote_settled_operation_index: Some(operation_index),
            ..self.clone()
        })
    }

    /// The action's phase, or the retried phase while a signing retry is pending.
    #[must_use]
    pub fn effective_phase(&self) -> FederationBarkSemanticPhase {
        self.signing_retry_phase.unwrap_or(self.phase)
    }

    /// Whether the action may record a transition into `next`.
    ///
    /// During a signing retry the retried phase decides; a retry that lost
    /// its phase allows nothing.
    #[must_use]
    pub fn may_transition_to(&self, next: FederationBarkSemanticPhase) -> bool {
        let current = match self.phase {
            FederationBarkSemanticPhase::SigningAttemptAdvanced => match self.signing_retry_phase {
                Some(phase) => phase,
                None => return false,
            },
            phase => phase,
        };
        match next {
            FederationBarkSemanticPhase::SigningAttemptAdvanced => current.allows_signing_retry(),
            _ => current.may_advance_to(next),
        }
    }

    /// Whether a plan of `plan_kind` escalates this action's pending refresh into an emergency exit.
    ///
    /// The exit keeps the refresh's reservation instead of reserving again.
    #[must_use]
    pub fn is_refresh_exit_escalation(&self, plan_kind: FederationBarkActionKind) -> bool {
        self.effective_phase() == FederationBarkSemanticPhase::RefreshPlanned
            && plan_kind == FederationBarkActionKind::EmergencyExit
    }

    /// Build the first action head for a newly accepted lineage.
    pub fn new(
        entry: &FederationJournalEntry,
        operation: &FederationBarkOperation,
    ) -> Result<Self> {
        let (action_kind, attempt, plan_operation_id, predecessor_operation_id) =
            operation_head_fields(entry.operation_id, operation);
        Ok(Self {
            action_id: operation.action_id(),
            quote: operation.quote().map(ToOwned::to_owned),
            payment_hash: operation.payment_hash(),
            action_kind,
            phase: operation.phase(),
            signing_retry_phase: None,
            actor: operation.claimed_author().ok_or({
                FederationError::ApplicationOperationInvalid {
                    reason: "Bark action head requires a claimed author",
                }
            })?,
            attempt,
            origin_operation_id: entry.operation_id,
            origin_operation_index: entry.index,
            latest_operation_id: entry.operation_id,
            latest_operation_index: entry.index,
            plan_operation_id,
            predecessor_operation_id,
            operation_commitment: operation.commitment()?,
            operation: operation.clone(),
            quote_settled_operation_index: None,
        })
    }

    /// Advance this action head after stateful predecessor checks have passed.
    pub fn advanced(
        &self,
        entry: &FederationJournalEntry,
        operation: &FederationBarkOperation,
    ) -> Result<Self> {
        let (action_kind, attempt, plan_operation_id, predecessor_operation_id) =
            operation_head_fields(entry.operation_id, operation);
        let phase = operation.phase();
        let signing_retry_phase = match phase {
            FederationBarkSemanticPhase::SigningAttemptAdvanced => match self.phase {
                FederationBarkSemanticPhase::SigningAttemptAdvanced => self.signing_retry_phase,
                _ => Some(self.phase),
            },
            _ => None,
        };
        Ok(Self {
            action_id: self.action_id,
            quote: operation
                .quote()
                .map(ToOwned::to_owned)
                .or_else(|| self.quote.clone()),
            payment_hash: operation.payment_hash().or(self.payment_hash),
            action_kind: action_kind.or(self.action_kind),
            phase,
            signing_retry_phase,
            actor: match operation.claimed_author() {
                Some(actor) => actor,
                None if operation.preserves_action_actor() => self.actor,
                None => {
                    return Err(FederationError::ApplicationOperationInvalid {
                        reason: "Bark action transition has no authority",
                    });
                }
            },
            attempt,
            origin_operation_id: self.origin_operation_id,
            origin_operation_index: self.origin_operation_index,
            latest_operation_id: entry.operation_id,
            latest_operation_index: entry.index,
            plan_operation_id: plan_operation_id.or(self.plan_operation_id),
            predecessor_operation_id,
            operation_commitment: operation.commitment()?,
            operation: operation.clone(),
            quote_settled_operation_index: self.quote_settled_operation_index,
        })
    }

    /// Stable materialized-state row.
    pub fn materialized_row(&self) -> Result<FederationMaterializedStateRow> {
        Ok(FederationMaterializedStateRow::new(
            "federation_bark_actions",
            self.action_id.to_string(),
        )
        .with_field("payload_json", serde_json::to_string(self)?))
    }
}

/// Consensus-owned derivation locator allocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkDerivationAllocationRecord {
    /// Unique locator.
    pub locator: FederationBarkVtxoLocator,
    /// Owning action.
    pub action_id: FederationBarkActionId,
    /// Allocated value.
    pub amount: Amount,
    /// Expected VTXO template or policy commitment.
    pub artifact_hash: Option<FederationBarkDigest>,
    /// Every VTXO materialized under this locator, sorted by identifier.
    pub vtxo_ids: Vec<FederationBarkVtxoId>,
    /// Aggregate value materialized under this allocation.
    pub materialized_amount: Amount,
    /// Operation that allocated or last materialized this locator.
    pub operation_id: FederationOperationId,
    /// Consensus index of that operation.
    pub operation_index: u64,
}

impl FederationBarkDerivationAllocationRecord {
    /// Stable materialized-state row.
    pub fn materialized_row(&self) -> Result<FederationMaterializedStateRow> {
        Ok(FederationMaterializedStateRow::new(
            "federation_bark_derivation_allocations",
            self.locator.to_string(),
        )
        .with_field("payload_json", serde_json::to_string(self)?))
    }
}

/// Append-only ownership record for one planned VTXO reservation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkReservationRecord {
    /// Reserved VTXO.
    pub vtxo_id: FederationBarkVtxoId,
    /// Owning action.
    pub action_id: FederationBarkActionId,
    /// Accepted plan operation.
    pub operation_id: FederationOperationId,
    /// Consensus index of the plan.
    pub operation_index: u64,
    /// Exact reserved amount.
    pub amount: Amount,
}

impl FederationBarkReservationRecord {
    /// Stable materialized-state row.
    pub fn materialized_row(&self) -> Result<FederationMaterializedStateRow> {
        Ok(FederationMaterializedStateRow::new(
            "federation_bark_reservations",
            self.vtxo_id.to_string(),
        )
        .with_field("payload_json", serde_json::to_string(self)?))
    }
}

/// Current authoritative state of one canonical VTXO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkVtxoRecord {
    /// Canonical VTXO identifier.
    pub vtxo_id: FederationBarkVtxoId,
    /// Consensus-owned locator.
    pub locator: FederationBarkVtxoLocator,
    /// Exact value.
    pub amount: Amount,
    /// Absolute block height at which the VTXO expires.
    pub expiry_height: u32,
    /// Current lifecycle state.
    pub state: FederationBarkVtxoState,
    /// Immutable canonical VTXO bytes and hash.
    pub artifact: FederationBarkArtifact,
    /// Current action reservation owner, when applicable.
    pub reservation_action_id: Option<FederationBarkActionId>,
    /// Operation that first materialized the VTXO.
    pub origin_operation_id: FederationOperationId,
    /// Consensus index that first materialized the VTXO.
    pub origin_operation_index: u64,
    /// Operation that last changed this row.
    pub latest_operation_id: FederationOperationId,
    /// Consensus index of the latest change.
    pub latest_operation_index: u64,
}

impl FederationBarkVtxoRecord {
    /// Stable materialized-state row.
    pub fn materialized_row(&self) -> Result<FederationMaterializedStateRow> {
        Ok(
            FederationMaterializedStateRow::new("federation_bark_vtxos", self.vtxo_id.to_string())
                .with_field("payload_json", serde_json::to_string(self)?),
        )
    }
}

/// Select the canonical bounded prefix of the earliest-expiring spendable VTXOs.
///
/// The byte budget mirrors Bark's round-attempt authorization shape. Stopping
/// at the first input that does not fit preserves a single deterministic
/// prefix across every member and leaves the remainder for a later refresh.
#[must_use]
pub fn federation_bark_refresh_candidates(
    vtxos: &[FederationBarkVtxoRecord],
) -> Vec<&FederationBarkVtxoRecord> {
    let Some(minimum_expiry) = vtxos
        .iter()
        .filter(|record| record.state == FederationBarkVtxoState::Spendable)
        .map(|record| record.expiry_height)
        .min()
    else {
        return Vec::new();
    };
    let mut records = vtxos
        .iter()
        .filter(|record| {
            record.state == FederationBarkVtxoState::Spendable
                && record.expiry_height == minimum_expiry
        })
        .collect::<Vec<_>>();
    records.sort_by_key(|record| record.vtxo_id);

    let mut selected = Vec::new();
    let mut artifact_bytes = 0_usize;
    for record in records {
        let Some(next_artifact_bytes) = artifact_bytes.checked_add(record.artifact.bytes.len())
        else {
            break;
        };
        if selected.len() == FEDERATION_MAX_BARK_REFRESH_INPUTS
            || next_artifact_bytes > FEDERATION_MAX_BARK_REFRESH_INPUT_ARTIFACT_BYTES
        {
            break;
        }
        selected.push(record);
        artifact_bytes = next_artifact_bytes;
    }
    selected
}

/// Append-only accepted Bark action transition or preparation record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkTransitionRecord {
    /// Accepted operation.
    pub operation_id: FederationOperationId,
    /// Consensus index.
    pub operation_index: u64,
    /// Action lineage.
    pub action_id: FederationBarkActionId,
    /// Accepted phase.
    pub phase: FederationBarkSemanticPhase,
    /// Exact predecessor, when the operation names one.
    pub predecessor_operation_id: Option<FederationOperationId>,
    /// Custody attempt, or zero before a plan.
    pub attempt: u32,
    /// Complete accepted operation.
    pub operation: FederationBarkOperation,
}

impl FederationBarkTransitionRecord {
    /// Build an append-only transition record.
    #[must_use]
    pub fn new(entry: &FederationJournalEntry, operation: &FederationBarkOperation) -> Self {
        let (_, attempt, _, predecessor_operation_id) =
            operation_head_fields(entry.operation_id, operation);
        Self {
            operation_id: entry.operation_id,
            operation_index: entry.index,
            action_id: operation.action_id(),
            phase: operation.phase(),
            predecessor_operation_id,
            attempt,
            operation: operation.clone(),
        }
    }

    /// Stable materialized-state row.
    pub fn materialized_row(&self) -> Result<FederationMaterializedStateRow> {
        Ok(FederationMaterializedStateRow::new(
            "federation_bark_transitions",
            self.operation_id.to_string(),
        )
        .with_field("payload_json", serde_json::to_string(self)?))
    }
}

/// Append-only accepted member observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkObservationRecord {
    /// Accepted operation.
    pub operation_id: FederationOperationId,
    /// Consensus index.
    pub operation_index: u64,
    /// Complete observation operation.
    pub operation: FederationBarkOperation,
}

impl FederationBarkObservationRecord {
    /// Stable materialized-state row.
    pub fn materialized_row(&self) -> Result<FederationMaterializedStateRow> {
        Ok(FederationMaterializedStateRow::new(
            "federation_bark_observations",
            self.operation_id.to_string(),
        )
        .with_field("payload_json", serde_json::to_string(self)?))
    }
}

/// Complete backend-neutral Bark projection, sorted by SQL primary key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkProjectionSnapshot {
    /// Current action heads.
    pub actions: Vec<FederationBarkActionRecord>,
    /// Current VTXO rows.
    pub vtxos: Vec<FederationBarkVtxoRecord>,
    /// Locator allocations.
    pub derivation_allocations: Vec<FederationBarkDerivationAllocationRecord>,
    /// Append-only reservations.
    pub reservations: Vec<FederationBarkReservationRecord>,
    /// Append-only action transitions.
    pub transitions: Vec<FederationBarkTransitionRecord>,
    /// Append-only member observations.
    pub observations: Vec<FederationBarkObservationRecord>,
}

impl FederationBarkProjectionSnapshot {
    /// Highest allocated custody locator index, if any.
    #[must_use]
    pub fn max_locator_index(&self) -> Option<u32> {
        self.derivation_allocations
            .iter()
            .map(|allocation| allocation.locator.index)
            .max()
    }

    /// Highest accepted operation index represented by any materialized Bark row.
    #[must_use]
    pub fn frontier(&self) -> Option<u64> {
        self.actions
            .iter()
            .map(|record| record.latest_operation_index)
            .chain(
                self.vtxos
                    .iter()
                    .map(|record| record.latest_operation_index),
            )
            .chain(
                self.derivation_allocations
                    .iter()
                    .map(|record| record.operation_index),
            )
            .chain(
                self.reservations
                    .iter()
                    .map(|record| record.operation_index),
            )
            .chain(self.transitions.iter().map(|record| record.operation_index))
            .chain(
                self.observations
                    .iter()
                    .map(|record| record.operation_index),
            )
            .max()
    }

    /// Canonical backend-parity bytes.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    /// Return every projection row in deterministic table/key order.
    pub fn materialized_rows(&self) -> Result<Vec<FederationMaterializedStateRow>> {
        let mut rows = Vec::with_capacity(
            self.actions.len()
                + self.vtxos.len()
                + self.derivation_allocations.len()
                + self.reservations.len()
                + self.transitions.len()
                + self.observations.len(),
        );
        for record in &self.actions {
            rows.push(record.materialized_row()?);
        }
        for record in &self.vtxos {
            rows.push(record.materialized_row()?);
        }
        for record in &self.derivation_allocations {
            rows.push(record.materialized_row()?);
        }
        for record in &self.reservations {
            rows.push(record.materialized_row()?);
        }
        for record in &self.transitions {
            rows.push(record.materialized_row()?);
        }
        for record in &self.observations {
            rows.push(record.materialized_row()?);
        }
        Ok(rows)
    }
}

fn operation_head_fields(
    operation_id: FederationOperationId,
    operation: &FederationBarkOperation,
) -> (
    Option<FederationBarkActionKind>,
    u32,
    Option<FederationOperationId>,
    Option<FederationOperationId>,
) {
    match operation {
        FederationBarkOperation::ReceiveIntent(_) => (None, 0, None, None),
        FederationBarkOperation::ReceivePrepared(prepared) => {
            (None, 0, None, Some(prepared.intent_operation_id))
        }
        FederationBarkOperation::ActionPlan(plan) => (
            Some(plan.kind()),
            plan.attempt,
            Some(operation_id),
            Some(plan.predecessor_operation_id),
        ),
        FederationBarkOperation::ActionTransition(transition) => (
            None,
            transition.attempt,
            Some(transition.plan_operation_id),
            Some(transition.predecessor_operation_id),
        ),
        FederationBarkOperation::MemberObservation(_)
        | FederationBarkOperation::EvidenceCertificate(_) => (None, 0, None, None),
    }
}

#[cfg(test)]
mod tests {
    use cdk_common::federation::{FederationOperationId, MemberId};
    use cdk_common::Amount;

    use super::{
        federation_bark_refresh_candidates, FederationBarkActionRecord,
        FederationBarkObservationRecord, FederationBarkProjectionSnapshot,
        FederationBarkVtxoRecord,
    };
    use crate::{
        FederationBarkActionId, FederationBarkActionKind, FederationBarkArtifact,
        FederationBarkArtifactKind, FederationBarkDigest, FederationBarkMemberObservation,
        FederationBarkObservationStatus, FederationBarkOperation,
        FederationBarkSemanticPhase as Phase, FederationBarkVtxoId, FederationBarkVtxoLocator,
        FederationBarkVtxoState, FEDERATION_BARK_OPERATION_VERSION,
        FEDERATION_MAX_BARK_REFRESH_INPUTS,
    };

    fn spendable_vtxo(
        seed: u8,
        expiry_height: u32,
        artifact_bytes: usize,
    ) -> FederationBarkVtxoRecord {
        FederationBarkVtxoRecord {
            vtxo_id: FederationBarkVtxoId::from_bytes([seed; 36]).expect("VTXO ID"),
            locator: FederationBarkVtxoLocator::vtxo_custody(u32::from(seed)),
            amount: Amount::from(1_000),
            expiry_height,
            state: FederationBarkVtxoState::Spendable,
            artifact: FederationBarkArtifact {
                kind: FederationBarkArtifactKind::Vtxo,
                hash: FederationBarkDigest::from_bytes([seed; 32]).expect("artifact hash"),
                bytes: vec![seed; artifact_bytes],
            },
            reservation_action_id: None,
            origin_operation_id: FederationOperationId::from_bytes([seed; 32]),
            origin_operation_index: u64::from(seed),
            latest_operation_id: FederationOperationId::from_bytes([seed; 32]),
            latest_operation_index: u64::from(seed),
        }
    }

    #[test]
    fn refresh_candidates_are_a_deterministic_bounded_prefix() {
        let mut snapshot = FederationBarkProjectionSnapshot::default();
        for seed in (1..=10).rev() {
            snapshot.vtxos.push(spendable_vtxo(seed, 900, 1_500));
        }
        snapshot.vtxos.push(spendable_vtxo(11, 901, 1));

        let selected = federation_bark_refresh_candidates(&snapshot.vtxos);

        assert_eq!(selected.len(), FEDERATION_MAX_BARK_REFRESH_INPUTS);
        assert_eq!(selected.first().expect("first").locator.index, 1);
        assert_eq!(selected.last().expect("last").locator.index, 8);
        assert!(selected.iter().all(|record| record.expiry_height == 900));
    }

    #[test]
    fn refresh_candidates_stop_before_the_authorization_byte_budget() {
        let mut snapshot = FederationBarkProjectionSnapshot::default();
        for seed in 1..=5 {
            snapshot.vtxos.push(spendable_vtxo(seed, 900, 3_000));
        }

        let selected = federation_bark_refresh_candidates(&snapshot.vtxos);

        assert_eq!(selected.len(), 4);
        assert_eq!(
            selected
                .iter()
                .map(|record| record.artifact.bytes.len())
                .sum::<usize>(),
            12_000
        );
    }

    #[test]
    fn projection_frontier_covers_observation_only_progress() {
        let mut snapshot = FederationBarkProjectionSnapshot::default();
        assert_eq!(snapshot.frontier(), None);
        snapshot.observations.push(FederationBarkObservationRecord {
            operation_id: FederationOperationId::from_bytes([9; 32]),
            operation_index: 17,
            operation: FederationBarkOperation::MemberObservation(
                FederationBarkMemberObservation {
                    version: FEDERATION_BARK_OPERATION_VERSION,
                    action_id: FederationBarkActionId::from_bytes([8; 32]).expect("action ID"),
                    quote: None,
                    observer: MemberId::new(1).expect("member ID"),
                    observation_epoch: 1,
                    source_scope: FederationBarkDigest::from_bytes([7; 32]).expect("source scope"),
                    payment_hash: None,
                    status: FederationBarkObservationStatus::Pending,
                    amount: Amount::ZERO,
                    fee: Amount::ZERO,
                    result_hash: FederationBarkDigest::from_bytes([6; 32]).expect("result hash"),
                },
            ),
        });
        assert_eq!(snapshot.frontier(), Some(17));
    }

    fn action_record(
        phase: Phase,
        signing_retry_phase: Option<Phase>,
    ) -> FederationBarkActionRecord {
        let operation_id = FederationOperationId::from_bytes([1; 32]);
        FederationBarkActionRecord {
            action_id: FederationBarkActionId::from_bytes([1; 32]).expect("action ID"),
            quote: None,
            payment_hash: None,
            action_kind: None,
            phase,
            signing_retry_phase,
            actor: MemberId::new(1).expect("member"),
            attempt: 1,
            origin_operation_id: operation_id,
            origin_operation_index: 1,
            latest_operation_id: operation_id,
            latest_operation_index: 1,
            plan_operation_id: None,
            predecessor_operation_id: None,
            operation_commitment: FederationBarkDigest::from_bytes([2; 32]).expect("commitment"),
            operation: FederationBarkOperation::MemberObservation(
                FederationBarkMemberObservation {
                    version: FEDERATION_BARK_OPERATION_VERSION,
                    action_id: FederationBarkActionId::from_bytes([1; 32]).expect("action ID"),
                    quote: None,
                    observer: MemberId::new(1).expect("member"),
                    observation_epoch: 1,
                    source_scope: FederationBarkDigest::from_bytes([3; 32]).expect("scope"),
                    payment_hash: None,
                    status: FederationBarkObservationStatus::Pending,
                    amount: Amount::ZERO,
                    fee: Amount::ZERO,
                    result_hash: FederationBarkDigest::from_bytes([4; 32]).expect("result"),
                },
            ),
            quote_settled_operation_index: None,
        }
    }

    #[test]
    fn signing_retry_preserves_the_refresh_reservation_during_exit_escalation() {
        let exit = FederationBarkActionKind::EmergencyExit;
        assert!(
            action_record(Phase::SigningAttemptAdvanced, Some(Phase::RefreshPlanned))
                .is_refresh_exit_escalation(exit)
        );
        assert!(action_record(Phase::RefreshPlanned, None).is_refresh_exit_escalation(exit));
        assert!(
            !action_record(Phase::SigningAttemptAdvanced, Some(Phase::SendPlanned))
                .is_refresh_exit_escalation(exit)
        );
        assert!(!action_record(Phase::RefreshPlanned, None)
            .is_refresh_exit_escalation(FederationBarkActionKind::Refresh));
    }

    #[test]
    fn signing_retries_resume_from_the_retried_phase() {
        let retrying = action_record(Phase::SigningAttemptAdvanced, Some(Phase::SendPlanned));
        assert!(retrying.may_transition_to(Phase::SendHtlcsCosigned));
        assert!(retrying.may_transition_to(Phase::SigningAttemptAdvanced));
        assert!(!retrying.may_transition_to(Phase::PaymentSucceeded));

        let lost_phase = action_record(Phase::SigningAttemptAdvanced, None);
        assert!(!lost_phase.may_transition_to(Phase::SendHtlcsCosigned));
        assert!(!lost_phase.may_transition_to(Phase::SigningAttemptAdvanced));

        let completed = action_record(Phase::RefreshCompleted, None);
        assert!(!completed.may_transition_to(Phase::SigningAttemptAdvanced));
    }
}
