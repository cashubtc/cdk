//! Checkpoint audit/sync and on-chain wallet rebroadcast transport payloads.

use serde::{Deserialize, Serialize};

use super::super::{
    FederationCheckpoint, FederationCheckpointError, FederationCheckpointId,
    FederationCheckpointKind, FederationCheckpointQuorum, FederationCheckpointSignature,
    FederationCommittedFrontier, FederationConfig, FederationError, FederationId,
    FederationMaterializedStateDigest, MemberId, Result,
};
use super::{ensure_rest_federation, ensure_rest_version, FEDERATION_REST_API_VERSION};

/// Signed request for bounded scalar checkpoint metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointSummaryRequest {
    /// Private REST payload version.
    pub version: u16,
    /// Ask reachable members to form one recovery checkpoint at a stable converged tip.
    pub request_recovery_checkpoint: bool,
    /// Return the first stored scheduled quorum after this sequence, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_scheduled_quorum_after: Option<u64>,
}

impl FederationCheckpointSummaryRequest {
    /// Construct a checkpoint-summary request.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            request_recovery_checkpoint: false,
            next_scheduled_quorum_after: None,
        }
    }

    /// Request on-demand recovery-checkpoint formation.
    #[must_use]
    pub const fn with_recovery_checkpoint(mut self) -> Self {
        self.request_recovery_checkpoint = true;
        self
    }

    /// Request the first stored scheduled quorum after `scheduled_checkpoint_sequence`.
    #[must_use]
    pub const fn with_next_scheduled_quorum_after(
        mut self,
        scheduled_checkpoint_sequence: u64,
    ) -> Self {
        self.next_scheduled_quorum_after = Some(scheduled_checkpoint_sequence);
        self
    }

    /// Validate the private REST payload version.
    pub fn validate(&self) -> Result<()> {
        ensure_rest_version(self.version)
    }
}

impl Default for FederationCheckpointSummaryRequest {
    fn default() -> Self {
        Self::new()
    }
}

/// Bounded identity and canonical recovery frontier for one stored checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointSummary {
    /// Canonical checkpoint ID.
    pub checkpoint_id: FederationCheckpointId,
    /// Scheduled or recovery checkpoint policy.
    pub kind: FederationCheckpointKind,
    /// Latest scheduled sequence represented by the checkpoint.
    pub scheduled_checkpoint_sequence: u64,
    /// Exact committed recovery frontier represented by the checkpoint.
    pub frontier: FederationCommittedFrontier,
}

impl FederationCheckpointSummary {
    /// Build scalar metadata from a validated checkpoint payload.
    pub fn from_checkpoint(checkpoint: &FederationCheckpoint) -> Result<Self> {
        Ok(Self {
            checkpoint_id: checkpoint.id()?,
            kind: checkpoint.kind,
            scheduled_checkpoint_sequence: checkpoint.scheduled_checkpoint_sequence,
            frontier: checkpoint.committed_frontier(),
        })
    }

    /// Confirm that this summary describes the exact supplied checkpoint.
    pub fn validate_checkpoint(&self, checkpoint: &FederationCheckpoint) -> Result<()> {
        if *self != Self::from_checkpoint(checkpoint)? {
            return Err(FederationCheckpointError::Invalid {
                reason: "checkpoint summary does not match the checkpoint payload",
            }
            .into());
        }
        Ok(())
    }

    /// Return whether this summary makes the candidate proof redundant.
    #[must_use]
    pub fn covers(&self, candidate: &Self) -> bool {
        self.checkpoint_id == candidate.checkpoint_id
            || self.scheduled_checkpoint_sequence > candidate.scheduled_checkpoint_sequence
            || (self.scheduled_checkpoint_sequence == candidate.scheduled_checkpoint_sequence
                && self.frontier.ensure_covers(&candidate.frontier).is_ok())
    }
}

/// Bounded scalar checkpoint metadata returned during ordinary peer polling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointSummaryResponse {
    /// Private REST payload version.
    pub version: u16,
    /// Federation served by this peer.
    pub federation_id: FederationId,
    /// Member serving this response.
    pub member_id: MemberId,
    /// Newest locally stored scheduled candidate, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_scheduled_candidate: Option<FederationCheckpointSummary>,
    /// Newest locally stored recovery candidate, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_recovery_candidate: Option<FederationCheckpointSummary>,
    /// Newest locally stored scheduled quorum, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_scheduled_quorum: Option<FederationCheckpointSummary>,
    /// Newest locally stored recovery quorum, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_recovery_quorum: Option<FederationCheckpointSummary>,
    /// First locally stored scheduled quorum after the requested sequence, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_scheduled_quorum: Option<FederationCheckpointSummary>,
}

/// Explicit operator request to audit local state against the trusted checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointAuditRequest {
    /// Private REST payload version.
    pub version: u16,
}

impl FederationCheckpointAuditRequest {
    /// Construct a checkpoint audit request.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
        }
    }

    /// Validate the private REST payload version.
    pub fn validate(&self) -> Result<()> {
        ensure_rest_version(self.version)
    }
}

impl Default for FederationCheckpointAuditRequest {
    fn default() -> Self {
        Self::new()
    }
}

/// Successful explicit operator audit of one exact trusted checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointAuditResponse {
    /// Private REST payload version.
    pub version: u16,
    /// Federation served by this member.
    pub federation_id: FederationId,
    /// Member whose local state was audited.
    pub member_id: MemberId,
    /// Trusted checkpoint audited at the current exact frontier.
    pub checkpoint: FederationCheckpointSummary,
    /// Full materialized-state digest recomputed by the operator request.
    pub materialized_state_digest: FederationMaterializedStateDigest,
}

impl FederationCheckpointSummaryResponse {
    /// Validate response bindings and summary kinds.
    pub fn validate(&self, config: &FederationConfig, expected_member_id: MemberId) -> Result<()> {
        config.validate()?;
        self.validate_for_validated_config(config, expected_member_id)
    }

    /// Validate response bindings and summary kinds against an already-validated config.
    pub fn validate_for_validated_config(
        &self,
        config: &FederationConfig,
        expected_member_id: MemberId,
    ) -> Result<()> {
        ensure_rest_version(self.version)?;
        ensure_rest_federation(config.federation_id, self.federation_id)?;
        if self.member_id != expected_member_id {
            return Err(FederationCheckpointError::Invalid {
                reason: "checkpoint summary response member mismatch",
            }
            .into());
        }
        for (summary, expected_kind) in [
            (
                self.latest_scheduled_candidate.as_ref(),
                FederationCheckpointKind::Scheduled,
            ),
            (
                self.latest_recovery_candidate.as_ref(),
                FederationCheckpointKind::Recovery,
            ),
            (
                self.latest_scheduled_quorum.as_ref(),
                FederationCheckpointKind::Scheduled,
            ),
            (
                self.latest_recovery_quorum.as_ref(),
                FederationCheckpointKind::Recovery,
            ),
            (
                self.next_scheduled_quorum.as_ref(),
                FederationCheckpointKind::Scheduled,
            ),
        ] {
            if let Some(summary) = summary {
                if summary.kind != expected_kind {
                    return Err(FederationCheckpointError::Invalid {
                        reason: "checkpoint summary field contains the wrong checkpoint kind",
                    }
                    .into());
                }
                summary
                    .frontier
                    .validate_complete_unit_for_validated_config(config)?;
            }
        }
        Ok(())
    }
}

/// Signed request to fetch one stored checkpoint payload and quorum by ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointFetchRequest {
    /// Private REST payload version.
    pub version: u16,
    /// Exact checkpoint to fetch.
    pub checkpoint_id: FederationCheckpointId,
}

impl FederationCheckpointFetchRequest {
    /// Construct a checkpoint fetch request.
    #[must_use]
    pub const fn new(checkpoint_id: FederationCheckpointId) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            checkpoint_id,
        }
    }

    /// Validate the private REST payload version.
    pub fn validate(&self) -> Result<()> {
        ensure_rest_version(self.version)
    }
}

/// Stored checkpoint material returned without recomputation or new signing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointFetchResponse {
    /// Private REST payload version.
    pub version: u16,
    /// Federation served by this peer.
    pub federation_id: FederationId,
    /// Member serving this response.
    pub member_id: MemberId,
    /// Stored checkpoint payload, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<FederationCheckpoint>,
    /// Stored assembled quorum, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quorum: Option<FederationCheckpointQuorum>,
}

impl FederationCheckpointFetchResponse {
    /// Validate response bindings and all returned checkpoint material.
    pub fn validate(
        &self,
        config: &FederationConfig,
        expected_member_id: MemberId,
        expected_checkpoint_id: FederationCheckpointId,
    ) -> Result<()> {
        config.validate()?;
        self.validate_for_validated_config(config, expected_member_id, expected_checkpoint_id)
    }

    /// Validate response bindings and checkpoint evidence using an already-validated config.
    pub fn validate_for_validated_config(
        &self,
        config: &FederationConfig,
        expected_member_id: MemberId,
        expected_checkpoint_id: FederationCheckpointId,
    ) -> Result<()> {
        ensure_rest_version(self.version)?;
        ensure_rest_federation(config.federation_id, self.federation_id)?;
        if self.member_id != expected_member_id {
            return Err(FederationCheckpointError::Invalid {
                reason: "checkpoint fetch response member mismatch",
            }
            .into());
        }
        if let Some(checkpoint) = self.checkpoint.as_ref() {
            checkpoint.validate_against_validated_config(config)?;
            if checkpoint.id()? != expected_checkpoint_id {
                return Err(FederationCheckpointError::Invalid {
                    reason: "checkpoint fetch returned a different checkpoint payload",
                }
                .into());
            }
        }
        if let Some(quorum) = self.quorum.as_ref() {
            quorum.verify_against_validated_config(config)?;
            if quorum.checkpoint.id()? != expected_checkpoint_id {
                return Err(FederationCheckpointError::Invalid {
                    reason: "checkpoint fetch returned a quorum for a different checkpoint",
                }
                .into());
            }
            if self
                .checkpoint
                .as_ref()
                .is_some_and(|checkpoint| checkpoint != &quorum.checkpoint)
            {
                return Err(FederationCheckpointError::Invalid {
                    reason: "checkpoint fetch payload and quorum disagree",
                }
                .into());
            }
        }
        Ok(())
    }
}

/// Signed request for one member's signature over an exact checkpoint ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointSignatureRequest {
    /// Private REST payload version.
    pub version: u16,
    /// Exact locally derived checkpoint whose stored signature is requested.
    pub checkpoint_id: FederationCheckpointId,
}

impl FederationCheckpointSignatureRequest {
    /// Construct a checkpoint-signature request.
    #[must_use]
    pub const fn new(checkpoint_id: FederationCheckpointId) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            checkpoint_id,
        }
    }

    /// Validate the private REST payload version.
    pub fn validate(&self) -> Result<()> {
        ensure_rest_version(self.version)
    }
}

/// One already persisted member checkpoint signature, when available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointSignatureResponse {
    /// Private REST payload version.
    pub version: u16,
    /// Federation served by this peer.
    pub federation_id: FederationId,
    /// Member serving this response.
    pub member_id: MemberId,
    /// Stored local signature, if this member independently derived the checkpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<FederationCheckpointSignature>,
}

impl FederationCheckpointSignatureResponse {
    /// Validate response bindings and the optional signature.
    pub fn validate(
        &self,
        config: &FederationConfig,
        expected_member_id: MemberId,
        checkpoint: &FederationCheckpoint,
    ) -> Result<()> {
        ensure_rest_version(self.version)?;
        ensure_rest_federation(config.federation_id, self.federation_id)?;
        if self.member_id != expected_member_id {
            return Err(FederationCheckpointError::Invalid {
                reason: "checkpoint signature response member mismatch",
            }
            .into());
        }
        if let Some(signature) = self.signature.as_ref() {
            let member =
                config
                    .member(expected_member_id)
                    .ok_or(FederationError::UnknownMember {
                        member_id: expected_member_id,
                    })?;
            signature.verify(checkpoint, member)?;
        }
        Ok(())
    }
}

/// Signed publication of one already assembled transferable checkpoint quorum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointQuorumRequest {
    /// Private REST payload version.
    pub version: u16,
    /// Bounded quorum proof to verify and persist.
    pub quorum: FederationCheckpointQuorum,
}

impl FederationCheckpointQuorumRequest {
    /// Construct a checkpoint quorum publication.
    #[must_use]
    pub fn new(quorum: FederationCheckpointQuorum) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            quorum,
        }
    }

    /// Validate the payload version and bounded quorum proof.
    pub fn validate(&self, config: &FederationConfig) -> Result<()> {
        config.validate()?;
        self.validate_for_validated_config(config)
    }

    /// Validate the payload and quorum proof using an already-validated config.
    pub fn validate_for_validated_config(&self, config: &FederationConfig) -> Result<()> {
        ensure_rest_version(self.version)?;
        self.quorum.verify_against_validated_config(config)?;
        Ok(())
    }
}

/// Acknowledgement that a checkpoint quorum was verified and persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointQuorumResponse {
    /// Private REST payload version.
    pub version: u16,
    /// Federation served by this peer.
    pub federation_id: FederationId,
    /// Member serving this response.
    pub member_id: MemberId,
    /// Checkpoint whose quorum was persisted.
    pub checkpoint_id: FederationCheckpointId,
}

impl FederationCheckpointQuorumResponse {
    /// Validate the acknowledgement bindings.
    pub fn validate(
        &self,
        expected_federation_id: FederationId,
        expected_member_id: MemberId,
        expected_checkpoint_id: FederationCheckpointId,
    ) -> Result<()> {
        ensure_rest_version(self.version)?;
        ensure_rest_federation(expected_federation_id, self.federation_id)?;
        if self.member_id != expected_member_id || self.checkpoint_id != expected_checkpoint_id {
            return Err(FederationCheckpointError::Invalid {
                reason: "checkpoint quorum acknowledgement mismatch",
            }
            .into());
        }
        Ok(())
    }
}

/// Signed operator request targeting one accepted federation wallet transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationWalletTransactionRequest {
    /// Private REST payload version.
    pub version: u16,
    /// Canonical accepted transaction proposal identity.
    pub proposal_id: super::super::FederationTransactionProposalId,
}

impl FederationWalletTransactionRequest {
    /// Construct one versioned targeted operator request.
    #[must_use]
    pub fn new(proposal_id: super::super::FederationTransactionProposalId) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            proposal_id,
        }
    }

    /// Reject requests from incompatible private API versions.
    pub fn validate(&self) -> Result<()> {
        ensure_rest_version(self.version)?;
        Ok(())
    }
}

/// Result of a guarded immediate exact-byte rebroadcast attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationWalletRebroadcastResponse {
    /// Private REST payload version.
    pub version: u16,
    /// Whether this request submitted a durable consensus transition or observation.
    pub advanced: bool,
    /// Redacted transaction state after the attempt.
    pub status: super::super::FederationWalletTransactionStatus,
}
