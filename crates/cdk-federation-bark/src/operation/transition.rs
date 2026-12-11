//! Externally observed Bark action transitions and VTXO state-machine rules.

use cdk_common::federation::canonical::canonical_json_bytes;
use cdk_common::federation::{FederationOperationId, MemberId, Result};
use cdk_common::Amount;
use serde::{Deserialize, Serialize};

use crate::{FederationBarkEvidenceCertificate, FederationBarkEvidencePhase};

use super::{
    checked_sum, domain_hash, ensure_count, ensure_members_sorted_unique, ensure_optional_quote,
    ensure_strictly_sorted, ensure_version, invalid_bark, validate_artifacts,
    FederationBarkActionId, FederationBarkActionPlan, FederationBarkArtifact,
    FederationBarkArtifactKind, FederationBarkDigest, FederationBarkExternalId,
    FederationBarkOperation, FederationBarkSemanticPhase, FederationBarkVtxoState,
    FederationBarkVtxoTransition, BARK_SIGNING_ATTEMPT_RESULT_DOMAIN,
    FEDERATION_BARK_OPERATION_VERSION,
};

/// Accepted externally observed transition of one Bark action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkActionTransition {
    /// Nested operation format.
    pub version: u16,
    /// Stable action lineage.
    pub action_id: FederationBarkActionId,
    /// Cashu quote bound to the action, when quote-scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    /// New semantic phase.
    pub phase: FederationBarkSemanticPhase,
    /// Member that obtained and validated the result.
    pub actor: MemberId,
    /// Accepted plan operation.
    pub plan_operation_id: FederationOperationId,
    /// Exact predecessor transition or plan.
    pub predecessor_operation_id: FederationOperationId,
    /// Payment hash for payment-scoped transitions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_hash: Option<FederationBarkDigest>,
    /// Attempt that produced this result.
    pub attempt: u32,
    /// Exact signer set for this attempt, sorted by member.
    pub signer_set: Vec<MemberId>,
    /// Commitment to the exact external request.
    pub request_hash: FederationBarkDigest,
    /// Commitment to the complete canonical result.
    pub result_hash: FederationBarkDigest,
    /// Stable external retry identifier.
    pub external_id: FederationBarkExternalId,
    /// Exact sorted result artifacts.
    pub artifacts: Vec<FederationBarkArtifact>,
    /// Exact sorted VTXO state mutations proven by the result.
    ///
    /// Defaulting this additive field preserves decoding of the frozen v1 Bark
    /// operation shape emitted before the SQL projection was installed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vtxo_transitions: Vec<FederationBarkVtxoTransition>,
    /// Independent-member evidence certificate when this transition replaces
    /// separately ordered member observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_certificate: Option<Box<FederationBarkEvidenceCertificate>>,
    /// Earlier attempt whose joined Ark round a refresh signing retry finishes.
    ///
    /// Bark keeps a joined round, and the inputs it locks, under the custody
    /// session of the attempt that joined it. A retry by the same actor finishes
    /// that round instead of joining another one, and members accept round
    /// signatures only for this attempt. `None` means the retry joins a new
    /// round under its own attempt. Set only on `SigningAttemptAdvanced`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_round_attempt: Option<u32>,
}

#[derive(Serialize)]
struct FederationBarkSigningAttemptResultBinding<'a> {
    domain: &'static str,
    action_id: FederationBarkActionId,
    plan_operation_id: FederationOperationId,
    predecessor_operation_id: FederationOperationId,
    actor: MemberId,
    attempt: u32,
    signer_set: &'a [MemberId],
    request_hash: FederationBarkDigest,
    external_id: FederationBarkExternalId,
    #[serde(skip_serializing_if = "Option::is_none")]
    resumed_round_attempt: Option<u32>,
}

impl FederationBarkActionTransition {
    /// Construct the sole canonical transition that authorizes the next
    /// deterministic custody signer attempt for an unchanged action plan.
    pub fn signing_attempt_advanced(
        plan_operation_id: FederationOperationId,
        predecessor_operation_id: FederationOperationId,
        plan: &FederationBarkActionPlan,
        actor: MemberId,
        attempt: u32,
        signer_set: Vec<MemberId>,
    ) -> Result<Self> {
        Self::signing_attempt_advanced_resuming_round(
            plan_operation_id,
            predecessor_operation_id,
            plan,
            actor,
            attempt,
            signer_set,
            None,
        )
    }

    /// Attempt whose custody session holds the Ark round this attempt signs.
    #[must_use]
    pub fn custody_round_attempt(&self) -> u32 {
        self.resumed_round_attempt.unwrap_or(self.attempt)
    }

    /// Construct the canonical next signer attempt, recording which earlier
    /// attempt's joined Ark round a refresh retry finishes.
    ///
    /// Only a refresh joins a round, and only an earlier attempt of the same
    /// plan can have joined it.
    pub fn signing_attempt_advanced_resuming_round(
        plan_operation_id: FederationOperationId,
        predecessor_operation_id: FederationOperationId,
        plan: &FederationBarkActionPlan,
        actor: MemberId,
        attempt: u32,
        signer_set: Vec<MemberId>,
        resumed_round_attempt: Option<u32>,
    ) -> Result<Self> {
        if attempt <= plan.attempt {
            return Err(invalid_bark("Bark signing attempt did not advance"));
        }
        if resumed_round_attempt.is_some_and(|round_attempt| {
            plan.kind() != super::FederationBarkActionKind::Refresh
                || round_attempt < plan.attempt
                || round_attempt >= attempt
        }) {
            return Err(invalid_bark(
                "Bark resumed round attempt is not an earlier refresh attempt",
            ));
        }
        ensure_count("Bark signer set", signer_set.len(), false)?;
        ensure_members_sorted_unique(&signer_set)?;
        let plan_operation = FederationBarkOperation::ActionPlan(plan.clone());
        let request_hash = plan_operation.commitment()?;
        let result_binding = FederationBarkSigningAttemptResultBinding {
            domain: "cdk/federation/bark-signing-attempt-result/v1",
            action_id: plan.action_id,
            plan_operation_id,
            predecessor_operation_id,
            actor,
            attempt,
            signer_set: &signer_set,
            request_hash,
            external_id: plan.external_id,
            resumed_round_attempt,
        };
        let result_hash = domain_hash(
            BARK_SIGNING_ATTEMPT_RESULT_DOMAIN,
            &canonical_json_bytes(&result_binding)?,
        )?;
        Ok(Self {
            version: FEDERATION_BARK_OPERATION_VERSION,
            action_id: plan.action_id,
            quote: plan.quote().map(ToOwned::to_owned),
            phase: FederationBarkSemanticPhase::SigningAttemptAdvanced,
            actor,
            plan_operation_id,
            predecessor_operation_id,
            payment_hash: plan.payment_hash(),
            attempt,
            signer_set,
            request_hash,
            result_hash,
            external_id: plan.external_id,
            artifacts: Vec::new(),
            vtxo_transitions: Vec::new(),
            evidence_certificate: None,
            resumed_round_attempt,
        })
    }

    fn validate_evidence_certificate(
        &self,
        certificate: &FederationBarkEvidenceCertificate,
    ) -> Result<()> {
        let expected_evidence_phase = match self.phase {
            FederationBarkSemanticPhase::ReceiveHtlcsReady => {
                FederationBarkEvidencePhase::ReceiveHtlcsReady
            }
            FederationBarkSemanticPhase::PaymentSucceeded => {
                FederationBarkEvidencePhase::SendSucceeded
            }
            _ => {
                return Err(invalid_bark(
                    "Bark evidence certificate does not match its transition",
                ));
            }
        };
        let binding = &certificate.binding;
        if binding.phase != expected_evidence_phase
            || binding.action_id != self.action_id
            || binding.quote != self.quote.as_deref().unwrap_or_default()
            || Some(binding.payment_hash) != self.payment_hash
            || binding.evidence_operation_id != self.predecessor_operation_id
            || binding.attempt != self.attempt
            || binding.evidence_digest != self.result_hash
        {
            return Err(invalid_bark(
                "Bark evidence certificate does not match its transition",
            ));
        }
        match self.phase {
            FederationBarkSemanticPhase::ReceiveHtlcsReady => {
                let certified_amount = checked_sum(
                    self.vtxo_transitions
                        .iter()
                        .filter(|transition| transition.previous_state.is_none())
                        .map(|transition| transition.amount),
                )?;
                if certified_amount != binding.amount {
                    return Err(invalid_bark(
                        "Bark HTLC certificate amount differs from its artifacts",
                    ));
                }
            }
            FederationBarkSemanticPhase::PaymentSucceeded => {
                let certified_total = binding
                    .amount
                    .checked_add(binding.fee)
                    .ok_or_else(|| invalid_bark("Bark send certificate amount overflow"))?;
                let spent_amount = checked_sum(
                    self.vtxo_transitions
                        .iter()
                        .filter(|transition| {
                            transition.previous_state == Some(FederationBarkVtxoState::PendingSpend)
                                && transition.new_state == FederationBarkVtxoState::Spent
                        })
                        .map(|transition| transition.amount),
                )?;
                if spent_amount != certified_total {
                    return Err(invalid_bark(
                        "Bark send certificate amount differs from its spent value",
                    ));
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<()> {
        ensure_version(self.version)?;
        ensure_optional_quote(self.quote.as_deref())?;
        if matches!(
            self.phase,
            FederationBarkSemanticPhase::ReceiveIntent
                | FederationBarkSemanticPhase::ReceivePrepared
                | FederationBarkSemanticPhase::SendPlanned
                | FederationBarkSemanticPhase::ClaimPlanned
                | FederationBarkSemanticPhase::RevocationPlanned
                | FederationBarkSemanticPhase::RefreshPlanned
                | FederationBarkSemanticPhase::ExitPlanned
                | FederationBarkSemanticPhase::Observation
        ) {
            return Err(invalid_bark("phase is not a Bark action transition"));
        }
        if self.attempt == 0 {
            return Err(invalid_bark("Bark transition attempt must be non-zero"));
        }
        if self.resumed_round_attempt.is_some_and(|round_attempt| {
            self.phase != FederationBarkSemanticPhase::SigningAttemptAdvanced
                || round_attempt == 0
                || round_attempt >= self.attempt
        }) {
            return Err(invalid_bark(
                "Bark resumed round attempt is only valid on an earlier signing attempt",
            ));
        }
        ensure_count("Bark signer set", self.signer_set.len(), true)?;
        ensure_count("Bark artifacts", self.artifacts.len(), true)?;
        ensure_count("Bark VTXO transitions", self.vtxo_transitions.len(), true)?;
        ensure_members_sorted_unique(&self.signer_set)?;
        ensure_strictly_sorted("Bark artifacts", &self.artifacts)?;
        ensure_strictly_sorted("Bark VTXO transitions", &self.vtxo_transitions)?;
        validate_artifacts(&self.artifacts)?;
        if let Some(certificate) = &self.evidence_certificate {
            self.validate_evidence_certificate(certificate)?;
        }
        if self.phase == FederationBarkSemanticPhase::SigningAttemptAdvanced
            && (!self.artifacts.is_empty() || !self.vtxo_transitions.is_empty())
        {
            return Err(invalid_bark(
                "Bark signing-attempt transition cannot carry result artifacts",
            ));
        }
        for transition in &self.vtxo_transitions {
            transition.locator.validate()?;
            if transition.amount == Amount::ZERO || transition.expiry_height == 0 {
                return Err(invalid_bark(
                    "Bark VTXO transition amount and expiry must be non-zero",
                ));
            }
            let artifact_matches = self.artifacts.iter().any(|artifact| {
                artifact.kind == FederationBarkArtifactKind::Vtxo
                    && artifact.hash == transition.artifact_hash
            });
            if !artifact_matches {
                return Err(invalid_bark(
                    "Bark VTXO transition does not reference a canonical VTXO artifact",
                ));
            }
            if !valid_vtxo_state_transition(transition.previous_state, transition.new_state) {
                return Err(invalid_bark("invalid Bark VTXO state transition"));
            }
        }
        match self.phase {
            FederationBarkSemanticPhase::ReceiveHtlcsReady
                if self.vtxo_transitions.is_empty()
                    || self.vtxo_transitions.iter().any(|transition| {
                        transition.previous_state.is_some()
                            || transition.new_state != FederationBarkVtxoState::Observed
                    }) =>
            {
                return Err(invalid_bark(
                    "HTLC-ready evidence must introduce observed, unclaimed VTXOs",
                ));
            }
            FederationBarkSemanticPhase::ReceivePreimageDisclosed
                if self.vtxo_transitions.is_empty()
                    || self.vtxo_transitions.iter().any(|transition| {
                        transition.previous_state != Some(FederationBarkVtxoState::Reserved)
                            || transition.new_state != FederationBarkVtxoState::PendingSpend
                    }) =>
            {
                return Err(invalid_bark(
                    "preimage disclosure must leave every claim input pending spend",
                ));
            }
            FederationBarkSemanticPhase::ReceiveClaimed => {
                let has_spent_input = self.vtxo_transitions.iter().any(|transition| {
                    transition.previous_state == Some(FederationBarkVtxoState::PendingSpend)
                        && transition.new_state == FederationBarkVtxoState::Spent
                });
                let has_spendable_output = self.vtxo_transitions.iter().any(|transition| {
                    transition.previous_state.is_none()
                        && transition.new_state == FederationBarkVtxoState::Spendable
                });
                if !has_spent_input || !has_spendable_output {
                    return Err(invalid_bark(
                        "claimed receive must spend pending HTLCs and create spendable outputs",
                    ));
                }
            }
            FederationBarkSemanticPhase::SendHtlcsCosigned => {
                let has_spent_input = self.vtxo_transitions.iter().any(|transition| {
                    transition.previous_state == Some(FederationBarkVtxoState::Reserved)
                        && transition.new_state == FederationBarkVtxoState::Spent
                });
                let has_pending_htlc = self.vtxo_transitions.iter().any(|transition| {
                    transition.previous_state.is_none()
                        && transition.new_state == FederationBarkVtxoState::PendingSpend
                });
                let valid_shape = self.vtxo_transitions.iter().all(|transition| {
                    (transition.previous_state == Some(FederationBarkVtxoState::Reserved)
                        && transition.new_state == FederationBarkVtxoState::Spent)
                        || (transition.previous_state.is_none()
                            && transition.new_state == FederationBarkVtxoState::PendingSpend)
                        || (transition.previous_state.is_none()
                            && transition.new_state == FederationBarkVtxoState::Spendable)
                });
                let result_count = self
                    .artifacts
                    .iter()
                    .filter(|artifact| artifact.kind == FederationBarkArtifactKind::ArkResult)
                    .count();
                if !has_spent_input || !has_pending_htlc || !valid_shape || result_count != 1 {
                    return Err(invalid_bark(
                        "outgoing HTLC result must spend inputs, retain HTLC value, and bind one Ark result",
                    ));
                }
            }
            FederationBarkSemanticPhase::PaymentSucceeded => {
                let valid_spends = !self.vtxo_transitions.is_empty()
                    && self.vtxo_transitions.iter().all(|transition| {
                        transition.previous_state == Some(FederationBarkVtxoState::PendingSpend)
                            && transition.new_state == FederationBarkVtxoState::Spent
                    });
                let proofs = self
                    .artifacts
                    .iter()
                    .filter(|artifact| artifact.kind == FederationBarkArtifactKind::Proof)
                    .collect::<Vec<_>>();
                if !valid_spends || proofs.len() != 1 || proofs[0].bytes.len() != 32 {
                    return Err(invalid_bark(
                        "payment success must spend pending inputs and bind one 32-byte proof",
                    ));
                }
            }
            FederationBarkSemanticPhase::PaymentFailed
                if !self.vtxo_transitions.is_empty()
                    || self
                        .artifacts
                        .iter()
                        .filter(|artifact| artifact.kind == FederationBarkArtifactKind::ArkResult)
                        .count()
                        != 1 =>
            {
                return Err(invalid_bark(
                    "payment failure must retain HTLC value and bind one exact result",
                ));
            }
            FederationBarkSemanticPhase::RevocationCompleted
            | FederationBarkSemanticPhase::RefreshCompleted => {
                let has_spent_input = self.vtxo_transitions.iter().any(|transition| {
                    transition.previous_state == Some(FederationBarkVtxoState::Reserved)
                        && transition.new_state == FederationBarkVtxoState::Spent
                });
                let has_spendable_output = self.vtxo_transitions.iter().any(|transition| {
                    transition.previous_state.is_none()
                        && transition.new_state == FederationBarkVtxoState::Spendable
                });
                let valid_shape = self.vtxo_transitions.iter().all(|transition| {
                    (transition.previous_state == Some(FederationBarkVtxoState::Reserved)
                        && transition.new_state == FederationBarkVtxoState::Spent)
                        || (transition.previous_state.is_none()
                            && transition.new_state == FederationBarkVtxoState::Spendable)
                });
                let result_count = self
                    .artifacts
                    .iter()
                    .filter(|artifact| artifact.kind == FederationBarkArtifactKind::ArkResult)
                    .count();
                if !has_spent_input || !has_spendable_output || !valid_shape || result_count != 1 {
                    let message = if self.phase == FederationBarkSemanticPhase::RevocationCompleted
                    {
                        "revocation must spend exact HTLCs and restore spendable value"
                    } else {
                        "refresh must spend reserved inputs, create spendable outputs, and bind one Ark result"
                    };
                    return Err(invalid_bark(message));
                }
            }
            FederationBarkSemanticPhase::ExitRegistered => {
                let valid_shape = !self.vtxo_transitions.is_empty()
                    && self.vtxo_transitions.iter().all(|transition| {
                        transition.previous_state == Some(FederationBarkVtxoState::Reserved)
                            && transition.new_state == FederationBarkVtxoState::Exiting
                    });
                let transaction_count = self
                    .artifacts
                    .iter()
                    .filter(|artifact| artifact.kind == FederationBarkArtifactKind::Transaction)
                    .count();
                let result_count = self
                    .artifacts
                    .iter()
                    .filter(|artifact| artifact.kind == FederationBarkArtifactKind::ArkResult)
                    .count();
                let recovery_packages = self
                    .artifacts
                    .iter()
                    .filter_map(|artifact| {
                        crate::recovery::FederationBarkCpfpPackageSet::from_artifact(artifact).ok()
                    })
                    .collect::<Vec<_>>();
                let recovery_is_bound = match recovery_packages.as_slice() {
                    [packages] => {
                        packages.action_id == self.action_id
                            && packages.plan_operation_id == self.plan_operation_id
                            && packages.actor == self.actor
                            && packages.attempt == self.attempt
                            && packages.signer_set == self.signer_set
                            && packages.packages.iter().all(|package| {
                                self.artifacts.iter().any(|artifact| {
                                    artifact.kind == FederationBarkArtifactKind::Transaction
                                        && artifact.bytes
                                            == bitcoin::consensus::serialize(&package.parent)
                                })
                            })
                    }
                    _ => false,
                };
                if !valid_shape || transaction_count == 0 || result_count != 1 || !recovery_is_bound
                {
                    return Err(invalid_bark(
                        "exit registration must move reserved inputs to exiting and bind exact transactions and recovery packages",
                    ));
                }
            }
            FederationBarkSemanticPhase::ExitPublished
                if !self.vtxo_transitions.is_empty()
                    || self
                        .artifacts
                        .iter()
                        .filter(|artifact| artifact.kind == FederationBarkArtifactKind::Transaction)
                        .count()
                        == 0
                    || self
                        .artifacts
                        .iter()
                        .filter(|artifact| artifact.kind == FederationBarkArtifactKind::ArkResult)
                        .count()
                        != 1
                    || self
                        .artifacts
                        .iter()
                        .filter_map(|artifact| {
                            crate::recovery::FederationBarkCpfpPublication::from_artifact(artifact)
                                .ok()
                        })
                        .count()
                        != 1 =>
            {
                return Err(invalid_bark(
                    "exit publication must retain VTXO state and bind exact transaction and CPFP evidence",
                ));
            }
            FederationBarkSemanticPhase::ExitConfirmed => {
                let valid_shape = !self.vtxo_transitions.is_empty()
                    && self.vtxo_transitions.iter().all(|transition| {
                        transition.previous_state == Some(FederationBarkVtxoState::Exiting)
                            && transition.new_state == FederationBarkVtxoState::Exited
                    });
                let transaction_count = self
                    .artifacts
                    .iter()
                    .filter(|artifact| artifact.kind == FederationBarkArtifactKind::Transaction)
                    .count();
                let result_count = self
                    .artifacts
                    .iter()
                    .filter(|artifact| artifact.kind == FederationBarkArtifactKind::ArkResult)
                    .count();
                if !valid_shape || transaction_count == 0 || result_count != 1 {
                    return Err(invalid_bark(
                        "exit confirmation must finalize every exiting input with exact chain evidence",
                    ));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn valid_vtxo_state_transition(
    previous: Option<FederationBarkVtxoState>,
    new: FederationBarkVtxoState,
) -> bool {
    use FederationBarkVtxoState::{
        Exited, Exiting, Observed, PendingSpend, Reserved, Spendable, Spent,
    };

    matches!(
        (previous, new),
        (None, Observed | PendingSpend | Spendable)
            | (Some(Observed), Reserved | Spendable | Exiting)
            | (Some(Reserved), PendingSpend | Spent | Spendable | Exiting)
            | (Some(PendingSpend), Spent | Spendable | Exiting)
            | (Some(Exiting), Exited)
    )
}
