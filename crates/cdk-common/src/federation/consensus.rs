//! Deterministic local consensus boundary.
//!
//! This is not a production quorum protocol. It validates federation identity,
//! appends operations to the accepted journal, and exposes the same
//! status/catch-up/submit payloads used by private REST. Production ordering
//! backends can replace the decision source while keeping this API shape.

use core::fmt;
use core::str::FromStr;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use super::canonical::canonical_json_bytes;
use super::canonical::impl_fixed_bytes;
use super::journal::PreparedFederationJournalFinalization;
use super::{
    federation_operation_guards_session, FederationAlephBftRecoveryCursor,
    FederationApplicationState, FederationCheckpoint, FederationCheckpointError,
    FederationCheckpointId, FederationConfig, FederationError, FederationId,
    FederationJournalCatchUpRequest, FederationJournalConsensusEvidence, FederationJournalEntry,
    FederationOperationConflictKey, FederationOperationEnvelope, FederationOperationId,
    FederationOperationStatus, FederationPeerStatus, FederationRestMessageKind,
    FederationSignedRequest, FederationSubmitOperationRequest, FederationSubmitOperationResponse,
    InMemoryFederationJournal, MemberId, Result, ThresholdParams,
    VerifiedFederationCheckpointQuorum, VerifiedFederationSuffix,
    FEDERATION_MAX_OPERATION_ENVELOPE_BYTES,
};
use bitcoin::hashes::sha256::Hash as Sha256Hash;
use bitcoin::hashes::Hash;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Version of consensus item payloads.
pub const FEDERATION_CONSENSUS_ITEM_VERSION: u16 = 1;

/// Default maximum canonical size for one consensus item.
pub const FEDERATION_MAX_CONSENSUS_ITEM_BYTES: usize =
    FEDERATION_MAX_OPERATION_ENVELOPE_BYTES + 4096;

const FEDERATION_ALEPH_BFT_UNIT_BODY_HASH_VERSION: &[u8] = b"cdk-federation-aleph-bft-unit-body-v1";
const FEDERATION_RECOVERY_BARRIER_ID_VERSION: &[u8] = b"cdk-federation-recovery-barrier-id-v1";

/// Errors from AlephBFT units, sessions, network admission and finalized-item recovery.
///
/// Reasons are fixed text and every other field is public protocol data, so
/// the message never carries member-local details and needs no redaction.
#[derive(Debug, thiserror::Error)]
pub enum FederationAlephBftError {
    /// Inbound network admission exceeded the bounded message-count budget.
    #[error("AlephBFT inbound queue backpressure: session={session_id}, {detail}")]
    Backpressure {
        /// Session whose inbound queue is full.
        session_id: u64,
        /// Which bounded budget was exceeded.
        detail: &'static str,
    },
    /// Inbound network admission exceeded the bounded byte budget.
    #[error(
        "AlephBFT inbound queue backpressure: session={session_id}, inbound byte budget {byte_budget} exceeded (buffered={buffered}, incoming={incoming})"
    )]
    InboundByteBudgetExceeded {
        /// Session whose inbound queue is full.
        session_id: u64,
        /// Configured byte budget.
        byte_budget: usize,
        /// Bytes already buffered.
        buffered: usize,
        /// Bytes in the rejected message.
        incoming: usize,
    },
    /// A peer acknowledged activity for a different operation.
    #[error("Federation AlephBFT activity response mismatch: expected={expected}, found={found}")]
    ActivityOperationMismatch {
        /// Operation whose activity was announced.
        expected: FederationOperationId,
        /// Operation named in the acknowledgement.
        found: FederationOperationId,
    },
    /// The configured consensus threshold does not satisfy AlephBFT's quorum rule.
    #[error("Invalid AlephBFT consensus threshold: expected={expected}, found={found}")]
    InvalidConsensusThreshold {
        /// Threshold required by the roster size.
        expected: u16,
        /// Threshold configured by the federation.
        found: u16,
    },
    /// A unit body hash does not match the canonical item body.
    #[error("Federation AlephBFT unit body hash mismatch: expected={expected}, found={found}")]
    UnitBodyHashMismatch {
        /// Hash of the canonical item body.
        expected: FederationAlephBftUnitBodyHash,
        /// Hash carried by the unit.
        found: FederationAlephBftUnitBodyHash,
    },
    /// A unit's operation ID list does not match the canonical item body.
    #[error("Federation AlephBFT unit operation ids do not match item body")]
    UnitOperationIdsMismatch,
    /// A unit must contain at least one consensus item.
    #[error("Federation AlephBFT unit cannot be empty")]
    EmptyUnit,
    /// One ordered operation group cannot be represented safely in one unit.
    #[error("Federation AlephBFT ordered operation group is invalid: {reason}")]
    OrderedGroupInvalid {
        /// Which check failed.
        reason: &'static str,
    },
    /// An ordered operation group has more items than one unit may carry.
    #[error(
        "Federation AlephBFT ordered operation group is invalid: ordered group has {actual} items, exceeding unit limit {max}"
    )]
    OrderedGroupTooManyItems {
        /// Items in the group.
        actual: usize,
        /// Maximum items per unit.
        max: usize,
    },
    /// An ordered operation group body is larger than one unit may carry.
    #[error(
        "Federation AlephBFT ordered operation group is invalid: ordered group body is {actual} bytes, exceeding unit limit {max}"
    )]
    OrderedGroupBodyTooLarge {
        /// Canonical body bytes of the group.
        actual: usize,
        /// Maximum body bytes per unit.
        max: usize,
    },
    /// A unit belongs to a different finalization session.
    #[error("Federation AlephBFT unit session mismatch: expected={expected}, found={found}")]
    UnitSessionMismatch {
        /// Expected finalization session.
        expected: u64,
        /// Session found in the payload.
        found: u64,
    },
    /// A peer status omitted the durable finalized-item cursor.
    #[error("Federation member {member_id} AlephBFT status is missing its finalized-item cursor")]
    FinalizedCursorMissing {
        /// Member whose status omitted the cursor.
        member_id: MemberId,
    },
    /// A session cannot rotate while local units are awaiting finality.
    #[error(
        "Federation AlephBFT session rotation blocked: current_session={current_session}, requested_session={requested_session}, pending_units={pending_units}, pending_items={pending_items}"
    )]
    PendingFinalization {
        /// Session currently accepted by the adapter.
        current_session: u64,
        /// Later session requested by the caller.
        requested_session: u64,
        /// Locally drained units still waiting for finality.
        pending_units: usize,
        /// Consensus items inside those units.
        pending_items: usize,
    },
    /// A live-session rotation was requested while operations remained pending.
    #[error(
        "Federation AlephBFT session rotation blocked: session={session}, pending_items={pending_items}"
    )]
    SessionRotationBlocked {
        /// Current session.
        session: u64,
        /// Operations still pending.
        pending_items: usize,
    },
    /// An opaque network message could not be decoded.
    #[error("Invalid federation AlephBFT network message: {reason}")]
    InvalidNetworkMessage {
        /// Which decode step failed.
        reason: &'static str,
    },
    /// The same member unit was finalized more than once.
    #[error(
        "Duplicate federation AlephBFT unit: session={session}, member={member_id}, unit_index={unit_index}"
    )]
    DuplicateUnit {
        /// Finalization session.
        session: u64,
        /// Submitting member.
        member_id: MemberId,
        /// Unit index within the member's units.
        unit_index: u64,
    },
    /// Retained finalized-item metadata is not internally consistent.
    #[error("Federation AlephBFT finalized item recovery mismatch: {reason}")]
    RecoveryMismatch {
        /// Which check failed.
        reason: &'static str,
    },
    /// A retained finalized item differs from the one being recovered.
    #[error(
        "Federation AlephBFT finalized item recovery mismatch: finalized item mismatch at accepted item index {accepted_item_index}"
    )]
    RecoveryItemMismatch {
        /// Accepted-order index of the differing item.
        accepted_item_index: u64,
    },
    /// A finalized-item cursor skips or repeats a position.
    #[error(
        "Federation AlephBFT finalized item recovery mismatch: non-contiguous {cursor}: expected {expected}, found {found}"
    )]
    RecoveryNonContiguous {
        /// Which cursor is non-contiguous.
        cursor: &'static str,
        /// Next position expected.
        expected: u64,
        /// Position found.
        found: u64,
    },
    /// Finalized items move to an earlier session.
    #[error(
        "Federation AlephBFT finalized item recovery mismatch: finalized item session moved backwards: previous {previous}, found {found}"
    )]
    RecoverySessionRegressed {
        /// Session of the preceding item.
        previous: u64,
        /// Session found.
        found: u64,
    },
    /// The journal disagrees with finalized evidence at one operation index.
    #[error(
        "Federation AlephBFT finalized item recovery mismatch: {reason} at operation index {index}"
    )]
    RecoveryJournalMismatch {
        /// Which check failed.
        reason: &'static str,
        /// Journal index.
        index: u64,
    },
    /// Recovery disagrees about one operation.
    #[error(
        "Federation AlephBFT finalized item recovery mismatch: {reason} at operation {operation_id}"
    )]
    RecoveryOperationMismatch {
        /// Which check failed.
        reason: &'static str,
        /// Operation concerned.
        operation_id: FederationOperationId,
    },
    /// Recovery disagrees about one finalized item.
    #[error(
        "Federation AlephBFT finalized item recovery mismatch: {reason} at item index {accepted_item_index}"
    )]
    RecoveryItemIndexMismatch {
        /// Which check failed.
        reason: &'static str,
        /// Accepted-order index concerned.
        accepted_item_index: u64,
    },
    /// Recovery produced a different number of entries than expected.
    #[error(
        "Federation AlephBFT finalized item recovery mismatch: {reason}: expected={expected}, found={found}"
    )]
    RecoveryCountMismatch {
        /// Which count differs.
        reason: &'static str,
        /// Count expected.
        expected: usize,
        /// Count recovered.
        found: usize,
    },
    /// A finalized unit cannot be replayed onto the recovered state.
    #[error(
        "Federation AlephBFT finalized item recovery mismatch: {reason}: member={member_id} session={session} unit={unit_index}"
    )]
    RecoveryUnitMismatch {
        /// Which check failed.
        reason: &'static str,
        /// Submitting member.
        member_id: MemberId,
        /// Finalization session.
        session: u64,
        /// Unit index within the member's units.
        unit_index: u64,
    },
}

impl FederationAlephBftError {
    /// Whether retained finalized history disagrees with recovered or peer evidence.
    pub const fn is_recovery_mismatch(&self) -> bool {
        matches!(
            self,
            Self::RecoveryMismatch { .. }
                | Self::RecoveryItemMismatch { .. }
                | Self::RecoveryNonContiguous { .. }
                | Self::RecoverySessionRegressed { .. }
                | Self::RecoveryJournalMismatch { .. }
                | Self::RecoveryOperationMismatch { .. }
                | Self::RecoveryItemIndexMismatch { .. }
                | Self::RecoveryCountMismatch { .. }
                | Self::RecoveryUnitMismatch { .. }
        )
    }
}

/// Version of AlephBFT unit payloads carrying CDK consensus items.
pub const FEDERATION_ALEPH_BFT_UNIT_PAYLOAD_VERSION: u16 = 1;

/// Version of ordered recovery-barrier consensus items.
pub const FEDERATION_RECOVERY_BARRIER_VERSION: u16 = 1;

/// Default maximum number of consensus items in one AlephBFT unit payload.
pub const FEDERATION_MAX_ALEPH_BFT_UNIT_ITEMS: usize = 256;

/// Default maximum canonical item-body bytes in one AlephBFT unit payload.
pub const FEDERATION_MAX_ALEPH_BFT_UNIT_BODY_BYTES: usize = FEDERATION_MAX_CONSENSUS_ITEM_BYTES * 4;

/// Default maximum canonical bytes for one complete AlephBFT unit payload.
pub const FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES: usize =
    FEDERATION_MAX_ALEPH_BFT_UNIT_BODY_BYTES + 16 * 1024;

/// Digest of the ordered consensus-item body in an AlephBFT unit payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FederationAlephBftUnitBodyHash([u8; 32]);

impl_fixed_bytes!(
    FederationAlephBftUnitBodyHash,
    32,
    "federation AlephBFT unit body hash"
);

/// Canonical payload carried by an AlephBFT unit.
///
/// The payload deliberately remains CDK-specific: AlephBFT orders units, while
/// the unit body carries already-versioned CDK consensus items.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationAlephBftUnitPayload {
    /// AlephBFT unit payload version.
    pub version: u16,
    /// Federation whose consensus instance produced the unit.
    pub federation_id: FederationId,
    /// Member that submitted this unit.
    pub submitting_member: MemberId,
    /// Consensus session containing this unit.
    pub session: u64,
    /// Submitting member's unit index within the session.
    pub unit_index: u64,
    /// Operation IDs derived from operation items, in body order.
    pub operation_ids: Vec<FederationOperationId>,
    /// Hash of the ordered canonical item body.
    pub body_hash: FederationAlephBftUnitBodyHash,
    /// Ordered CDK consensus items proposed by this unit.
    pub items: Vec<FederationConsensusItem>,
}

impl FederationAlephBftUnitPayload {
    /// Build a canonical AlephBFT unit payload from ordered consensus items.
    pub fn new(
        federation_id: FederationId,
        submitting_member: MemberId,
        session: u64,
        unit_index: u64,
        items: Vec<FederationConsensusItem>,
    ) -> Result<Self> {
        let operation_ids = collect_operation_ids(&items)?;
        let body_hash = compute_aleph_bft_unit_body_hash(&items)?;
        let payload = Self {
            version: FEDERATION_ALEPH_BFT_UNIT_PAYLOAD_VERSION,
            federation_id,
            submitting_member,
            session,
            unit_index,
            operation_ids,
            body_hash,
            items,
        };
        payload.ensure_supported_version()?;
        Ok(payload)
    }

    /// Return canonical JSON bytes with all object keys sorted.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        self.ensure_supported_version()?;
        canonical_json_bytes(self)
    }

    /// Return this unit payload's canonical size.
    pub fn canonical_size(&self) -> Result<usize> {
        Ok(self.canonical_bytes()?.len())
    }

    /// Reject this payload if its canonical encoding exceeds `max_bytes`.
    pub fn ensure_within_size_limit(&self, max_bytes: usize) -> Result<usize> {
        let actual = self.canonical_size()?;
        if actual > max_bytes {
            return Err(FederationError::ConsensusItemTooLarge {
                actual,
                max: max_bytes,
            });
        }

        Ok(actual)
    }

    /// Reject this payload if its metadata or body hash cannot be verified.
    pub fn ensure_supported_version(&self) -> Result<()> {
        if self.version != FEDERATION_ALEPH_BFT_UNIT_PAYLOAD_VERSION {
            return Err(FederationError::ProtocolVersionMismatch {
                component: "aleph_bft_unit_payload",
                expected: FEDERATION_ALEPH_BFT_UNIT_PAYLOAD_VERSION,
                found: self.version,
            });
        }
        for item in &self.items {
            item.ensure_supported_version()?;
            item.ensure_federation_id(self.federation_id)?;
        }

        let expected_operation_ids = collect_operation_ids(&self.items)?;
        if self.operation_ids != expected_operation_ids {
            return Err(FederationAlephBftError::UnitOperationIdsMismatch.into());
        }

        let expected_hash = compute_aleph_bft_unit_body_hash(&self.items)?;
        if self.body_hash != expected_hash {
            return Err(FederationAlephBftError::UnitBodyHashMismatch {
                expected: expected_hash,
                found: self.body_hash,
            }
            .into());
        }

        Ok(())
    }
}

/// Deterministic status for one finalized consensus item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationAlephBftFinalizedItemStatus {
    /// The item should be considered by the deterministic apply loop.
    Accepted,
    /// The item wraps an operation already seen in finalized order.
    DuplicateOperation,
    /// The operation failed durable member-authentication checks.
    RejectedInvalidOperation,
    /// The recovery barrier requested a cursor beyond its own finalized position.
    RejectedInvalidRecoveryBarrier,
}

/// One consensus item after AlephBFT finalized its containing unit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederationAlephBftFinalizedItem {
    /// Global accepted item index assigned by the local finalization handler.
    pub accepted_item_index: u64,
    /// AlephBFT session containing the finalized unit.
    pub session: u64,
    /// Unit position in finalized order within the session.
    pub unit_finalization_index: u64,
    /// Member that submitted the finalized unit.
    pub unit_submitting_member: MemberId,
    /// Submitting member's unit index within the session.
    pub unit_index: u64,
    /// Item index inside the finalized unit body.
    pub item_index_in_unit: u64,
    /// Operation ID when this item wraps an operation envelope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<FederationOperationId>,
    /// Status to guide deterministic application.
    pub status: FederationAlephBftFinalizedItemStatus,
    /// Hash of the ordered unit body that produced this item.
    pub unit_body_hash: FederationAlephBftUnitBodyHash,
    /// Finalized consensus item body.
    pub item: FederationConsensusItem,
}

/// Result of finalizing one AlephBFT unit payload locally.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederationAlephBftFinalizedUnitOutcome {
    /// AlephBFT session containing the finalized unit.
    pub session: u64,
    /// Unit position in finalized order within the session.
    pub unit_finalization_index: u64,
    /// Member that submitted the finalized unit.
    pub unit_submitting_member: MemberId,
    /// Submitting member's unit index within the session.
    pub unit_index: u64,
    /// Hash of the ordered unit body.
    pub unit_body_hash: FederationAlephBftUnitBodyHash,
    /// Ordered consensus items produced from the finalized unit.
    pub items: Vec<FederationAlephBftFinalizedItem>,
}

impl FederationAlephBftFinalizedUnitOutcome {
    /// Return operation IDs that were seen before this finalized unit.
    #[must_use]
    pub fn duplicate_operation_ids(&self) -> Vec<FederationOperationId> {
        self.items
            .iter()
            .filter_map(|item| {
                if item.status == FederationAlephBftFinalizedItemStatus::DuplicateOperation {
                    item.operation_id
                } else {
                    None
                }
            })
            .collect()
    }
}

/// Non-mutating finalized-unit delta ready for durable persistence and commit.
#[derive(Debug)]
#[must_use = "prepared finalization must be persisted and committed or explicitly discarded"]
pub struct FederationPreparedAlephBftFinalization {
    payload: FederationAlephBftUnitPayload,
    outcome: FederationAlephBftFinalizedUnitOutcome,
    journal: PreparedFederationJournalFinalization,
    responses: Vec<FederationSubmitOperationResponse>,
    finalized_item_canonical_bytes: Vec<u64>,
}

impl FederationPreparedAlephBftFinalization {
    /// Return finalized items that must be persisted atomically.
    #[must_use]
    pub fn finalized_items(&self) -> &[FederationAlephBftFinalizedItem] {
        &self.outcome.items
    }

    /// Return newly appended journal entries that must be persisted atomically.
    #[must_use]
    pub fn appended_entries(&self) -> &[FederationJournalEntry] {
        &self.journal.appended_entries
    }

    /// Return deterministic operation responses produced by this unit.
    #[must_use]
    pub fn responses(&self) -> &[FederationSubmitOperationResponse] {
        &self.responses
    }
}

fn finalized_item_canonical_byte_sizes(
    items: &[FederationAlephBftFinalizedItem],
) -> Result<Vec<u64>> {
    items
        .iter()
        .map(|item| {
            u64::try_from(item.canonical_size()?).map_err(|_| {
                FederationCheckpointError::Invalid {
                    reason: "canonical finalized item size exceeds u64",
                }
                .into()
            })
        })
        .collect()
}

#[cfg(any(test, feature = "test"))]
fn canonical_byte_prefix_sums(item_bytes: &[u64]) -> Result<Vec<u64>> {
    let mut prefix_sums = Vec::with_capacity(item_bytes.len().saturating_add(1));
    prefix_sums.push(0_u64);
    for item_bytes in item_bytes {
        let next = prefix_sums
            .last()
            .copied()
            .expect("canonical byte prefix always contains its zero base")
            .checked_add(*item_bytes)
            .ok_or(FederationCheckpointError::Invalid {
                reason: "checkpoint canonical byte count overflow",
            })?;
        prefix_sums.push(next);
    }
    Ok(prefix_sums)
}

impl FederationAlephBftFinalizedItem {
    /// Return this finalized fact's canonical encoded size for checkpoint budgeting.
    pub fn canonical_size(&self) -> Result<usize> {
        Ok(canonical_json_bytes(self)?.len())
    }

    /// Return consensus evidence matching this finalized item.
    #[must_use]
    pub fn consensus_evidence(&self) -> FederationJournalConsensusEvidence {
        FederationJournalConsensusEvidence::new(
            self.session,
            self.accepted_item_index,
            self.unit_finalization_index,
            self.unit_submitting_member,
            self.unit_index,
        )
    }

    /// Validate that another retained item is the exact same finalized fact.
    pub fn ensure_matches(&self, other: &Self) -> Result<()> {
        if self.accepted_item_index != other.accepted_item_index
            || self.session != other.session
            || self.unit_finalization_index != other.unit_finalization_index
            || self.unit_submitting_member != other.unit_submitting_member
            || self.unit_index != other.unit_index
            || self.item_index_in_unit != other.item_index_in_unit
            || self.operation_id != other.operation_id
            || self.status != other.status
            || self.unit_body_hash != other.unit_body_hash
            || self.item.canonical_bytes()? != other.item.canonical_bytes()?
        {
            return Err(FederationAlephBftError::RecoveryItemMismatch {
                accepted_item_index: other.accepted_item_index,
            }
            .into());
        }
        Ok(())
    }
}

/// Operator-facing status for the consensus runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederationConsensusRuntimeStatus {
    /// Federation whose operations are being ordered.
    pub federation_id: FederationId,
    /// Local member producing unit payloads.
    pub local_member: MemberId,
    /// Current AlephBFT session accepted by the runtime.
    pub session: u64,
    /// Next local unit index that will be used by the data provider.
    pub next_unit_index: u64,
    /// Next finalized unit index expected by the finalization handler.
    pub next_unit_finalization_index: u64,
    /// Next global finalized consensus-item index.
    pub next_item_index: u64,
    /// Number of local consensus items waiting to be proposed.
    pub queued_item_count: u64,
    /// Number of drained local consensus items waiting for finality.
    pub pending_finalization_item_count: u64,
    /// Total number of finalized consensus items including the trusted base.
    pub finalized_item_count: u64,
    /// Number of accepted operation entries in the runtime journal.
    pub accepted_operation_count: u64,
    /// First finalized-item index retained after the trusted recovery base.
    pub retained_finalized_item_from_index: u64,
    /// Number of finalized items retained in the current in-memory suffix.
    pub retained_finalized_item_count: u64,
    /// Canonical bytes retained for finalized items in the current suffix.
    pub retained_finalized_canonical_bytes: u64,
    /// First accepted-operation index retained after the trusted recovery base.
    pub retained_operation_from_index: u64,
    /// Number of accepted operations retained in the current in-memory suffix.
    pub retained_operation_count: u64,
    /// Highest accepted operation index, if any operation has been accepted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_accepted_operation_index: Option<u64>,
    /// Number of members allowed to submit finalized units, when roster-bound.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_member_count: Option<u64>,
}

/// Persisted local AlephBFT operation that has been accepted into the pending
/// mempool but not yet finalized.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederationAlephBftPendingOperationRecord {
    /// Operation identifier derived from the canonical operation envelope.
    pub operation_id: FederationOperationId,
    /// AlephBFT session this local operation is queued for.
    pub session_id: u64,
    /// Canonical operation envelope to replay into the local AlephBFT queue.
    pub envelope: FederationOperationEnvelope,
    /// Ordered group that must be reconstructed into one AlephBFT unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordered_group: Option<FederationAlephBftOrderedOperationGroup>,
}

/// Durable identity and order for operations that must share one AlephBFT unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederationAlephBftOrderedOperationGroup {
    /// Operation IDs in their required in-unit application order.
    pub operation_ids: Vec<FederationOperationId>,
}

/// Stable generation identifier for one ordered recovery-barrier request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FederationRecoveryBarrierId([u8; 32]);

impl FederationRecoveryBarrierId {
    /// Create a barrier ID from raw bytes.
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Parse a barrier ID from a byte slice.
    pub fn from_slice(bytes: &[u8]) -> Result<Self> {
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| FederationError::InvalidByteLength {
                kind: "recovery barrier id",
                expected: 32,
                found: bytes.len(),
            })?;
        Ok(Self(bytes))
    }

    /// Parse a barrier ID from hex.
    pub fn from_hex<S>(hex: S) -> Result<Self>
    where
        S: AsRef<str>,
    {
        let bytes = crate::util::hex::decode(hex.as_ref())?;
        Self::from_slice(&bytes)
    }

    /// Return the raw barrier ID bytes.
    #[must_use]
    pub fn to_bytes(self) -> [u8; 32] {
        self.0
    }

    /// Return the barrier ID as hex.
    #[must_use]
    pub fn to_hex(self) -> String {
        crate::util::hex::encode(self.0)
    }
}

impl fmt::Display for FederationRecoveryBarrierId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for FederationRecoveryBarrierId {
    type Err = FederationError;

    fn from_str(value: &str) -> Result<Self> {
        Self::from_hex(value)
    }
}

impl Serialize for FederationRecoveryBarrierId {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for FederationRecoveryBarrierId {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::from_hex(value).map_err(serde::de::Error::custom)
    }
}

/// Bounded request to select a recovery checkpoint through AlephBFT order.
///
/// The request commits only to the latest scheduled anchor known by the
/// proposer and the finalized cursor that needed coverage. It never carries a
/// checkpoint boundary, rolling digest, or materialized-state claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationRecoveryBarrier {
    /// Barrier format version.
    pub version: u16,
    /// Federation whose ordered log must select the checkpoint boundary.
    pub federation_id: FederationId,
    /// Latest scheduled checkpoint sequence known by the proposer.
    pub scheduled_checkpoint_sequence: u64,
    /// Latest scheduled checkpoint ID, absent before the first scheduled checkpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled_anchor_id: Option<FederationCheckpointId>,
    /// Finalized cursor that the resulting checkpoint must move beyond.
    pub requested_after_finalized_item_index: u64,
    /// Stable generation derived from the other fields and federation ID.
    pub generation: FederationRecoveryBarrierId,
}

impl FederationRecoveryBarrier {
    /// Construct a canonical recovery-barrier request.
    pub fn new(
        federation_id: FederationId,
        scheduled_checkpoint_sequence: u64,
        scheduled_anchor_id: Option<FederationCheckpointId>,
        requested_after_finalized_item_index: u64,
    ) -> Result<Self> {
        let generation = recovery_barrier_id(
            federation_id,
            scheduled_checkpoint_sequence,
            scheduled_anchor_id,
            requested_after_finalized_item_index,
        )?;
        let barrier = Self {
            version: FEDERATION_RECOVERY_BARRIER_VERSION,
            federation_id,
            scheduled_checkpoint_sequence,
            scheduled_anchor_id,
            requested_after_finalized_item_index,
            generation,
        };
        barrier.ensure_supported_version()?;
        Ok(barrier)
    }

    /// Validate version, anchor shape, and generation binding.
    pub fn ensure_supported_version(&self) -> Result<()> {
        if self.version != FEDERATION_RECOVERY_BARRIER_VERSION {
            return Err(FederationError::ProtocolVersionMismatch {
                component: "recovery_barrier",
                expected: FEDERATION_RECOVERY_BARRIER_VERSION,
                found: self.version,
            });
        }
        if (self.scheduled_checkpoint_sequence == 0) != self.scheduled_anchor_id.is_none() {
            return Err(FederationCheckpointError::Invalid {
                reason: "recovery barrier scheduled anchor shape is invalid",
            }
            .into());
        }
        let expected = recovery_barrier_id(
            self.federation_id,
            self.scheduled_checkpoint_sequence,
            self.scheduled_anchor_id,
            self.requested_after_finalized_item_index,
        )?;
        if self.generation != expected {
            return Err(FederationCheckpointError::Invalid {
                reason: "recovery barrier generation does not match its request",
            }
            .into());
        }
        Ok(())
    }
}

fn recovery_barrier_covers(
    pending: &FederationRecoveryBarrier,
    requested: &FederationRecoveryBarrier,
) -> bool {
    pending.federation_id == requested.federation_id
        && pending.scheduled_checkpoint_sequence == requested.scheduled_checkpoint_sequence
        && pending.scheduled_anchor_id == requested.scheduled_anchor_id
        && pending.requested_after_finalized_item_index
            >= requested.requested_after_finalized_item_index
}

/// One item that can enter the federation consensus pipeline.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum FederationConsensusItem {
    /// A canonical Cashu mint operation envelope.
    Operation(FederationOperationEnvelope),
    /// A bounded request to select a recovery checkpoint after this ordered unit.
    RecoveryBarrier(FederationRecoveryBarrier),
    /// An opaque test item without an operation id, used by tests as a
    /// variable-size stand-in. It does not exist in production builds.
    #[cfg(any(test, feature = "test"))]
    ModuleFact(FederationConsensusModuleFact),
}

impl FederationConsensusItem {
    /// Wrap an operation envelope as a consensus item.
    #[must_use]
    pub fn operation(envelope: FederationOperationEnvelope) -> Self {
        Self::Operation(envelope)
    }

    /// Wrap a recovery barrier as a consensus item.
    #[must_use]
    pub fn recovery_barrier(barrier: FederationRecoveryBarrier) -> Self {
        Self::RecoveryBarrier(barrier)
    }

    /// Return canonical JSON bytes with all object keys sorted.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        self.ensure_supported_version()?;
        canonical_json_bytes(self)
    }

    /// Return this item's canonical size.
    pub fn canonical_size(&self) -> Result<usize> {
        Ok(self.canonical_bytes()?.len())
    }

    /// Reject this item if its canonical encoding exceeds `max_bytes`.
    pub fn ensure_within_size_limit(&self, max_bytes: usize) -> Result<usize> {
        self.ensure_supported_version()?;
        if let Self::Operation(envelope) = self {
            envelope.ensure_admissible_size()?;
        }

        let actual = self.canonical_size()?;
        if actual > max_bytes {
            return Err(FederationError::ConsensusItemTooLarge {
                actual,
                max: max_bytes,
            });
        }

        Ok(actual)
    }

    /// Reject this item if its canonical encoding exceeds the default limit.
    pub fn ensure_admissible_size(&self) -> Result<usize> {
        self.ensure_within_size_limit(FEDERATION_MAX_CONSENSUS_ITEM_BYTES)
    }

    /// Return the operation ID when this item wraps an operation envelope.
    pub fn operation_id(&self) -> Result<Option<FederationOperationId>> {
        match self {
            Self::Operation(envelope) => Ok(Some(envelope.operation_id()?)),
            Self::RecoveryBarrier(_) => Ok(None),
            #[cfg(any(test, feature = "test"))]
            Self::ModuleFact(_) => Ok(None),
        }
    }

    /// The recovery barrier this item carries, if it is one.
    #[must_use]
    pub fn as_recovery_barrier(&self) -> Option<&FederationRecoveryBarrier> {
        match self {
            Self::RecoveryBarrier(barrier) => Some(barrier),
            Self::Operation(_) => None,
            #[cfg(any(test, feature = "test"))]
            Self::ModuleFact(_) => None,
        }
    }

    /// Reject consensus items from unsupported item encodings.
    pub fn ensure_supported_version(&self) -> Result<()> {
        match self {
            Self::Operation(envelope) => envelope.ensure_supported_version(),
            Self::RecoveryBarrier(barrier) => barrier.ensure_supported_version(),
            #[cfg(any(test, feature = "test"))]
            Self::ModuleFact(item) => item.ensure_supported_version(),
        }
    }

    fn ensure_federation_id(&self, federation_id: FederationId) -> Result<()> {
        match self {
            Self::RecoveryBarrier(barrier) if barrier.federation_id != federation_id => {
                Err(FederationCheckpointError::Invalid {
                    reason: "recovery barrier federation does not match its AlephBFT unit",
                }
                .into())
            }
            Self::Operation(_) | Self::RecoveryBarrier(_) => Ok(()),
            #[cfg(any(test, feature = "test"))]
            Self::ModuleFact(_) => Ok(()),
        }
    }
}

/// A member-to-member operation submission that passed signed REST admission checks.
#[derive(Debug, Clone)]
pub struct FederationVerifiedOperationAdmission {
    /// Member that signed the private REST submission.
    pub sender: MemberId,
    /// Sender-local private REST sequence covered by the signature.
    pub sequence: u64,
    /// Operation ID computed from the exact submitted operation envelope.
    pub operation_id: FederationOperationId,
    /// Consensus item preserving the submitted operation envelope.
    pub item: FederationConsensusItem,
}

impl FederationVerifiedOperationAdmission {
    /// Verify a signed private REST operation submission and prepare it for consensus admission.
    pub fn from_signed_submit_request(
        request: &FederationSignedRequest<FederationSubmitOperationRequest>,
        public_config: &FederationConfig,
        expected_receiver: MemberId,
    ) -> Result<Self> {
        request.verify(public_config, expected_receiver)?;
        if request.kind != FederationRestMessageKind::SubmitOperation {
            return Err(FederationError::RestMessageKindMismatch {
                expected: FederationRestMessageKind::SubmitOperation,
                found: request.kind,
            });
        }

        request.payload.ensure_admissible_size()?;
        let operation_id = request.payload.operation_id()?;
        let item = FederationConsensusItem::operation(request.payload.envelope.clone());
        item.ensure_admissible_size()?;

        Ok(Self {
            sender: request.sender,
            sequence: request.sequence,
            operation_id,
            item,
        })
    }

    /// Return the operation envelope carried by this verified admission.
    #[must_use]
    pub fn operation_envelope(&self) -> &FederationOperationEnvelope {
        match &self.item {
            FederationConsensusItem::Operation(envelope) => envelope,
            FederationConsensusItem::RecoveryBarrier(_) => {
                unreachable!("verified operation admissions always carry operation items")
            }
            #[cfg(any(test, feature = "test"))]
            FederationConsensusItem::ModuleFact(_) => {
                unreachable!("verified operation admissions always carry operation items")
            }
        }
    }

    /// Return the sender and sequence covered by the signed REST request.
    #[must_use]
    pub fn sender_sequence(&self) -> (MemberId, u64) {
        (self.sender, self.sequence)
    }
}

/// Opaque test item to order through consensus; test builds only.
#[cfg(any(test, feature = "test"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationConsensusModuleFact {
    /// Item format version.
    pub version: u16,
    /// Module namespace.
    pub module: String,
    /// Fact kind within the module namespace.
    pub kind: String,
    /// Canonical JSON payload.
    pub payload: serde_json::Value,
}

#[cfg(any(test, feature = "test"))]
impl FederationConsensusModuleFact {
    /// Create a module fact consensus item.
    #[must_use]
    pub fn new<M, K>(module: M, kind: K, payload: serde_json::Value) -> Self
    where
        M: Into<String>,
        K: Into<String>,
    {
        Self {
            version: FEDERATION_CONSENSUS_ITEM_VERSION,
            module: module.into(),
            kind: kind.into(),
            payload,
        }
    }

    /// Reject module facts from unsupported consensus-item encodings.
    pub fn ensure_supported_version(&self) -> Result<()> {
        ensure_consensus_item_version(self.version)
    }
}

#[cfg(any(test, feature = "test"))]
fn ensure_consensus_item_version(version: u16) -> Result<()> {
    if version != FEDERATION_CONSENSUS_ITEM_VERSION {
        return Err(FederationError::ConsensusItemVersionMismatch {
            expected: FEDERATION_CONSENSUS_ITEM_VERSION,
            found: version,
        });
    }

    Ok(())
}

fn recovery_barrier_id(
    federation_id: FederationId,
    scheduled_checkpoint_sequence: u64,
    scheduled_anchor_id: Option<FederationCheckpointId>,
    requested_after_finalized_item_index: u64,
) -> Result<FederationRecoveryBarrierId> {
    if (scheduled_checkpoint_sequence == 0) != scheduled_anchor_id.is_none() {
        return Err(FederationCheckpointError::Invalid {
            reason: "recovery barrier scheduled anchor shape is invalid",
        }
        .into());
    }

    let mut transcript = Vec::new();
    append_len_prefixed_bytes(&mut transcript, FEDERATION_RECOVERY_BARRIER_ID_VERSION);
    transcript.extend_from_slice(&FEDERATION_RECOVERY_BARRIER_VERSION.to_be_bytes());
    append_len_prefixed_bytes(&mut transcript, &federation_id.to_bytes());
    transcript.extend_from_slice(&scheduled_checkpoint_sequence.to_be_bytes());
    match scheduled_anchor_id {
        Some(anchor_id) => {
            transcript.push(1);
            append_len_prefixed_bytes(&mut transcript, &anchor_id.to_bytes());
        }
        None => transcript.push(0),
    }
    transcript.extend_from_slice(&requested_after_finalized_item_index.to_be_bytes());
    Ok(FederationRecoveryBarrierId::from_bytes(
        Sha256Hash::hash(&transcript).to_byte_array(),
    ))
}

fn collect_operation_ids(items: &[FederationConsensusItem]) -> Result<Vec<FederationOperationId>> {
    let mut operation_ids = Vec::new();
    for item in items {
        if let Some(operation_id) = item.operation_id()? {
            operation_ids.push(operation_id);
        }
    }

    Ok(operation_ids)
}

fn compute_aleph_bft_unit_body_hash(
    items: &[FederationConsensusItem],
) -> Result<FederationAlephBftUnitBodyHash> {
    let mut transcript = Vec::new();
    append_len_prefixed_bytes(&mut transcript, FEDERATION_ALEPH_BFT_UNIT_BODY_HASH_VERSION);
    transcript.extend_from_slice(
        &u64::try_from(items.len())
            .expect("consensus item count fits in u64")
            .to_be_bytes(),
    );

    for item in items {
        let canonical = item.canonical_bytes()?;
        append_len_prefixed_bytes(&mut transcript, &canonical);
    }

    Ok(FederationAlephBftUnitBodyHash::from_bytes(
        Sha256Hash::hash(&transcript).to_byte_array(),
    ))
}

fn append_len_prefixed_bytes(transcript: &mut Vec<u8>, bytes: &[u8]) {
    transcript.extend_from_slice(
        &u64::try_from(bytes.len())
            .expect("byte slice length fits in u64")
            .to_be_bytes(),
    );
    transcript.extend_from_slice(bytes);
}

/// Admission result for the pending consensus item queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FederationConsensusItemAdmission {
    /// The item was queued.
    Accepted,
    /// An operation with the same operation ID is already pending.
    DuplicateOperation,
}

#[derive(Debug)]
struct PreparedFederationConsensusItem {
    item: FederationConsensusItem,
    metadata: Option<(FederationOperationId, Vec<FederationOperationConflictKey>)>,
    admission: FederationConsensusItemAdmission,
}

/// Non-mutating admission decision ready for persistence and commit.
#[derive(Debug)]
#[must_use = "prepared submission must be persisted and committed or explicitly discarded"]
pub struct FederationPreparedAlephBftSubmission {
    item: PreparedFederationConsensusItem,
}

impl FederationPreparedAlephBftSubmission {
    /// Return the deterministic admission decision.
    #[must_use]
    pub fn admission(&self) -> FederationConsensusItemAdmission {
        self.item.admission
    }
}

/// Non-mutating admission decision for one indivisible ordered operation group.
#[derive(Debug)]
#[must_use = "prepared submission group must be persisted and committed or explicitly discarded"]
pub struct FederationPreparedAlephBftSubmissionGroup {
    items: Vec<PreparedFederationConsensusItem>,
    admission: FederationConsensusItemAdmission,
}

impl FederationPreparedAlephBftSubmissionGroup {
    /// Return the deterministic admission decision shared by every group item.
    #[must_use]
    pub fn admission(&self) -> FederationConsensusItemAdmission {
        self.admission
    }
}

/// Bounded pending-item queue for consensus data providers.
#[derive(Debug, Clone)]
pub(crate) struct FederationConsensusItemQueue {
    max_item_bytes: usize,
    pending: VecDeque<Vec<FederationConsensusItem>>,
    pending_operation_ids: BTreeSet<FederationOperationId>,
    pending_conflict_keys: HashMap<FederationOperationConflictKey, FederationOperationId>,
}

impl Default for FederationConsensusItemQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl FederationConsensusItemQueue {
    /// Create an empty queue with the default item size limit.
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_item_bytes(FEDERATION_MAX_CONSENSUS_ITEM_BYTES)
    }

    /// Create an empty queue with a custom item size limit.
    #[must_use]
    pub fn with_max_item_bytes(max_item_bytes: usize) -> Self {
        Self {
            max_item_bytes,
            pending: VecDeque::new(),
            pending_operation_ids: BTreeSet::new(),
            pending_conflict_keys: HashMap::new(),
        }
    }

    /// Return the number of queued items.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pending.iter().map(Vec::len).sum()
    }

    /// Return whether a recovery barrier is waiting for unit construction.
    #[must_use]
    pub fn has_recovery_barrier(&self) -> bool {
        self.pending
            .iter()
            .flatten()
            .any(|item| matches!(item, FederationConsensusItem::RecoveryBarrier(_)))
    }

    fn has_recovery_barrier_covering(&self, requested: &FederationRecoveryBarrier) -> bool {
        self.pending.iter().flatten().any(|item| match item {
            FederationConsensusItem::RecoveryBarrier(pending) => {
                recovery_barrier_covers(pending, requested)
            }
            FederationConsensusItem::Operation(_) => false,
            #[cfg(any(test, feature = "test"))]
            FederationConsensusItem::ModuleFact(_) => false,
        })
    }

    fn release_accepted_recovery_barriers(
        &mut self,
        generations: &BTreeSet<FederationRecoveryBarrierId>,
    ) {
        if generations.is_empty() {
            return;
        }
        // Barriers have no operation/conflict metadata. Preserve the ordering
        // and grouping of every unrelated item while removing satisfied work.
        self.pending.retain_mut(|items| {
            items.retain(|item| {
                !matches!(item, FederationConsensusItem::RecoveryBarrier(barrier)
                    if generations.contains(&barrier.generation))
            });
            !items.is_empty()
        });
    }

    /// Return true when the queue has no pending items.
    #[must_use]
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Submit an item to the pending queue after size and duplicate checks.
    pub fn submit(
        &mut self,
        item: FederationConsensusItem,
    ) -> Result<FederationConsensusItemAdmission> {
        let prepared = self.prepare(item)?;
        Ok(self.commit(prepared))
    }

    fn prepare(&self, item: FederationConsensusItem) -> Result<PreparedFederationConsensusItem> {
        item.ensure_within_size_limit(self.max_item_bytes)?;
        let metadata = pending_consensus_item_operation_metadata(&item)?;
        if let Some((operation_id, conflict_keys)) = &metadata {
            if self.pending_operation_ids.contains(operation_id) {
                return Ok(PreparedFederationConsensusItem {
                    item,
                    metadata,
                    admission: FederationConsensusItemAdmission::DuplicateOperation,
                });
            }
            for conflict_key in conflict_keys {
                if let Some(existing_operation_id) = self.pending_conflict_keys.get(conflict_key) {
                    return Err(FederationError::ConflictingOperation {
                        conflict_key: serde_json::to_string(conflict_key)?,
                        existing_operation_id: existing_operation_id.to_string(),
                        attempted_operation_id: operation_id.to_string(),
                    });
                }
            }
        }

        Ok(PreparedFederationConsensusItem {
            item,
            metadata,
            admission: FederationConsensusItemAdmission::Accepted,
        })
    }

    fn commit(
        &mut self,
        prepared: PreparedFederationConsensusItem,
    ) -> FederationConsensusItemAdmission {
        if prepared.admission == FederationConsensusItemAdmission::DuplicateOperation {
            return prepared.admission;
        }
        if let Some((operation_id, conflict_keys)) = prepared.metadata {
            self.pending_operation_ids.insert(operation_id);
            for conflict_key in conflict_keys {
                self.pending_conflict_keys
                    .insert(conflict_key, operation_id);
            }
        }

        self.pending.push_back(vec![prepared.item]);
        prepared.admission
    }

    fn prepare_group(
        &self,
        items: Vec<FederationConsensusItem>,
    ) -> Result<FederationPreparedAlephBftSubmissionGroup> {
        if items.is_empty() {
            return Err(FederationAlephBftError::OrderedGroupInvalid {
                reason: "ordered group cannot be empty",
            }
            .into());
        }
        let mut operation_ids = self.pending_operation_ids.clone();
        let mut conflict_keys = self.pending_conflict_keys.clone();
        let mut prepared_items = Vec::with_capacity(items.len());
        for item in items {
            item.ensure_within_size_limit(self.max_item_bytes)?;
            let metadata = pending_consensus_item_operation_metadata(&item)?;
            let admission = match &metadata {
                Some((operation_id, _)) if operation_ids.contains(operation_id) => {
                    FederationConsensusItemAdmission::DuplicateOperation
                }
                Some((operation_id, item_conflict_keys)) => {
                    for conflict_key in item_conflict_keys {
                        if let Some(existing_operation_id) = conflict_keys.get(conflict_key) {
                            return Err(FederationError::ConflictingOperation {
                                conflict_key: serde_json::to_string(conflict_key)?,
                                existing_operation_id: existing_operation_id.to_string(),
                                attempted_operation_id: operation_id.to_string(),
                            });
                        }
                    }
                    operation_ids.insert(*operation_id);
                    for conflict_key in item_conflict_keys {
                        conflict_keys.insert(conflict_key.clone(), *operation_id);
                    }
                    FederationConsensusItemAdmission::Accepted
                }
                None => FederationConsensusItemAdmission::Accepted,
            };
            prepared_items.push(PreparedFederationConsensusItem {
                item,
                metadata,
                admission,
            });
        }
        let admission = prepared_items[0].admission;
        if prepared_items
            .iter()
            .any(|item| item.admission != admission)
        {
            return Err(FederationAlephBftError::OrderedGroupInvalid {
                reason: "ordered group must be entirely new or entirely pending",
            }
            .into());
        }
        Ok(FederationPreparedAlephBftSubmissionGroup {
            items: prepared_items,
            admission,
        })
    }

    fn commit_group(
        &mut self,
        prepared: FederationPreparedAlephBftSubmissionGroup,
    ) -> FederationConsensusItemAdmission {
        if prepared.admission == FederationConsensusItemAdmission::DuplicateOperation {
            return prepared.admission;
        }
        let mut items = Vec::with_capacity(prepared.items.len());
        for prepared_item in prepared.items {
            if let Some((operation_id, conflict_keys)) = prepared_item.metadata {
                self.pending_operation_ids.insert(operation_id);
                for conflict_key in conflict_keys {
                    self.pending_conflict_keys
                        .insert(conflict_key, operation_id);
                }
            }
            items.push(prepared_item.item);
        }
        self.pending.push_back(items);
        prepared.admission
    }

    /// Drain up to `limit` items in FIFO order.
    #[cfg(test)]
    pub fn drain_batch(&mut self, limit: usize) -> Vec<FederationConsensusItem> {
        let mut batch = Vec::new();
        while batch.len() < limit {
            let Some(group) = self.pending.front() else {
                break;
            };
            if group.len() > limit.saturating_sub(batch.len()) {
                break;
            }
            let Some(group) = self.pending.pop_front() else {
                break;
            };
            for item in group {
                self.release_pending_operation_metadata(&item);
                batch.push(item);
            }
        }
        batch
    }

    /// Drain up to `max_items` FIFO items without exceeding `max_bytes`.
    ///
    /// If the first queued item is larger than `max_bytes`, the queue is left
    /// unchanged and an error is returned so the caller can apply backpressure
    /// or surface the invalid batching limit.
    pub fn drain_batch_until(
        &mut self,
        max_items: usize,
        max_bytes: usize,
    ) -> Result<Vec<FederationConsensusItem>> {
        let mut batch = Vec::new();
        let mut batch_bytes = 0usize;

        while batch.len() < max_items {
            let Some(group) = self.pending.front() else {
                break;
            };
            if group.len() > max_items {
                if batch.is_empty() {
                    return Err(FederationAlephBftError::OrderedGroupTooManyItems {
                        actual: group.len(),
                        max: max_items,
                    }
                    .into());
                }
                break;
            }
            if group.len() > max_items.saturating_sub(batch.len()) {
                break;
            }
            let group_bytes = group.iter().try_fold(0usize, |total, item| {
                Ok::<_, FederationError>(total.saturating_add(item.canonical_size()?))
            })?;
            if group_bytes > max_bytes {
                if batch.is_empty() {
                    if group.len() == 1 {
                        return Err(FederationError::ConsensusItemTooLarge {
                            actual: group_bytes,
                            max: max_bytes,
                        });
                    }
                    return Err(FederationAlephBftError::OrderedGroupBodyTooLarge {
                        actual: group_bytes,
                        max: max_bytes,
                    }
                    .into());
                }
                break;
            }
            if !batch.is_empty() && batch_bytes.saturating_add(group_bytes) > max_bytes {
                break;
            }
            let Some(group) = self.pending.pop_front() else {
                break;
            };
            for item in group {
                self.release_pending_operation_metadata(&item);
                batch.push(item);
            }
            batch_bytes = batch_bytes.saturating_add(group_bytes);
        }

        Ok(batch)
    }

    fn release_pending_operation_metadata(&mut self, item: &FederationConsensusItem) {
        let Ok(Some((operation_id, conflict_keys))) =
            pending_consensus_item_operation_metadata(item)
        else {
            return;
        };
        self.pending_operation_ids.remove(&operation_id);
        for conflict_key in conflict_keys {
            if self.pending_conflict_keys.get(&conflict_key) == Some(&operation_id) {
                self.pending_conflict_keys.remove(&conflict_key);
            }
        }
    }
}

fn pending_consensus_item_operation_metadata(
    item: &FederationConsensusItem,
) -> Result<Option<(FederationOperationId, Vec<FederationOperationConflictKey>)>> {
    match item {
        FederationConsensusItem::Operation(envelope) => {
            Ok(Some(pending_operation_metadata_from_envelope(envelope)?))
        }
        FederationConsensusItem::RecoveryBarrier(_) => Ok(None),
        #[cfg(any(test, feature = "test"))]
        FederationConsensusItem::ModuleFact(_) => Ok(None),
    }
}

fn pending_operation_metadata_from_envelope(
    envelope: &FederationOperationEnvelope,
) -> Result<(FederationOperationId, Vec<FederationOperationConflictKey>)> {
    let operation_id = envelope.operation_id()?;
    let conflict_keys = envelope.operation.conflict_keys();
    Ok((operation_id, conflict_keys))
}

/// Bounded AlephBFT data provider for local pending CDK consensus items.
#[derive(Debug, Clone)]
pub(crate) struct FederationAlephBftUnitDataProvider {
    federation_id: FederationId,
    submitting_member: MemberId,
    session: u64,
    next_unit_index: u64,
    max_items_per_unit: usize,
    max_unit_body_bytes: usize,
    queue: FederationConsensusItemQueue,
}

impl FederationAlephBftUnitDataProvider {
    /// Create an empty data provider with default batching limits.
    pub fn new(federation_id: FederationId, submitting_member: MemberId, session: u64) -> Self {
        Self::with_limits(
            federation_id,
            submitting_member,
            session,
            FEDERATION_MAX_CONSENSUS_ITEM_BYTES,
            FEDERATION_MAX_ALEPH_BFT_UNIT_ITEMS,
            FEDERATION_MAX_ALEPH_BFT_UNIT_BODY_BYTES,
        )
        .expect("default AlephBFT data-provider limits are non-zero")
    }

    /// Create an empty data provider with explicit batching limits.
    pub fn with_limits(
        federation_id: FederationId,
        submitting_member: MemberId,
        session: u64,
        max_item_bytes: usize,
        max_items_per_unit: usize,
        max_unit_body_bytes: usize,
    ) -> Result<Self> {
        ensure_non_zero_consensus_limit("max_item_bytes", max_item_bytes)?;
        ensure_non_zero_consensus_limit("max_items_per_unit", max_items_per_unit)?;
        ensure_non_zero_consensus_limit("max_unit_body_bytes", max_unit_body_bytes)?;

        Ok(Self {
            federation_id,
            submitting_member,
            session,
            next_unit_index: 0,
            max_items_per_unit,
            max_unit_body_bytes,
            queue: FederationConsensusItemQueue::with_max_item_bytes(max_item_bytes),
        })
    }

    /// Return the session used for newly produced unit payloads.
    #[must_use]
    pub fn session(&self) -> u64 {
        self.session
    }

    /// Return the index that will be used by the next non-empty unit.
    #[must_use]
    pub fn next_unit_index(&self) -> u64 {
        self.next_unit_index
    }

    /// Return the number of queued consensus items.
    #[must_use]
    pub fn queued_len(&self) -> usize {
        self.queue.len()
    }

    /// Return whether a recovery barrier is waiting for unit construction.
    #[must_use]
    pub fn has_recovery_barrier(&self) -> bool {
        self.queue.has_recovery_barrier()
    }

    fn has_recovery_barrier_covering(&self, requested: &FederationRecoveryBarrier) -> bool {
        self.queue.has_recovery_barrier_covering(requested)
    }

    /// Return true when the provider has no queued consensus items.
    #[must_use]
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Begin a new AlephBFT session and reset local unit indexing.
    pub fn begin_session(&mut self, session: u64) {
        self.session = session;
        self.next_unit_index = 0;
    }

    fn advance_next_unit_index_after_finalized_local_unit(
        &mut self,
        payload: &FederationAlephBftUnitPayload,
    ) {
        if payload.session == self.session && payload.submitting_member == self.submitting_member {
            self.next_unit_index = self
                .next_unit_index
                .max(payload.unit_index.saturating_add(1));
        }
    }

    fn with_next_unit_index(mut self, next_unit_index: u64) -> Self {
        self.next_unit_index = next_unit_index;
        self
    }

    /// Queue a consensus item for the next unit payload.
    pub fn submit_item(
        &mut self,
        item: FederationConsensusItem,
    ) -> Result<FederationConsensusItemAdmission> {
        self.queue.submit(item)
    }

    /// Queue an operation envelope for the next unit payload.
    #[cfg(test)]
    pub fn submit_operation(
        &mut self,
        envelope: FederationOperationEnvelope,
    ) -> Result<FederationConsensusItemAdmission> {
        let prepared = self.prepare_operation(envelope)?;
        Ok(self.commit_operation(prepared))
    }

    fn prepare_operation(
        &self,
        envelope: FederationOperationEnvelope,
    ) -> Result<PreparedFederationConsensusItem> {
        self.queue
            .prepare(FederationConsensusItem::operation(envelope))
    }

    fn commit_operation(
        &mut self,
        prepared: PreparedFederationConsensusItem,
    ) -> FederationConsensusItemAdmission {
        self.queue.commit(prepared)
    }

    fn prepare_item_group(
        &self,
        items: Vec<FederationConsensusItem>,
    ) -> Result<FederationPreparedAlephBftSubmissionGroup> {
        if items.len() > self.max_items_per_unit {
            return Err(FederationAlephBftError::OrderedGroupTooManyItems {
                actual: items.len(),
                max: self.max_items_per_unit,
            }
            .into());
        }
        let body_bytes = items.iter().try_fold(0usize, |total, item| {
            Ok::<_, FederationError>(total.saturating_add(item.canonical_size()?))
        })?;
        if body_bytes > self.max_unit_body_bytes {
            return Err(FederationAlephBftError::OrderedGroupBodyTooLarge {
                actual: body_bytes,
                max: self.max_unit_body_bytes,
            }
            .into());
        }
        self.queue.prepare_group(items)
    }

    fn commit_item_group(
        &mut self,
        prepared: FederationPreparedAlephBftSubmissionGroup,
    ) -> FederationConsensusItemAdmission {
        self.queue.commit_group(prepared)
    }

    /// Return the next non-empty unit payload, or `None` when no item is ready.
    pub fn next_unit_payload(&mut self) -> Result<Option<FederationAlephBftUnitPayload>> {
        let items = self
            .queue
            .drain_batch_until(self.max_items_per_unit, self.max_unit_body_bytes)?;
        if items.is_empty() {
            return Ok(None);
        }

        let payload = FederationAlephBftUnitPayload::new(
            self.federation_id,
            self.submitting_member,
            self.session,
            self.next_unit_index,
            items,
        )?;
        self.next_unit_index = self.next_unit_index.saturating_add(1);
        Ok(Some(payload))
    }
}

/// Whether an accepted operation id still guards a unit finalized in `session`.
fn operation_id_guards_session(
    finalized_operation_ids: &BTreeMap<FederationOperationId, Option<u64>>,
    operation_id: FederationOperationId,
    session: u64,
) -> bool {
    finalized_operation_ids
        .get(&operation_id)
        .is_some_and(|ordered_session| {
            federation_operation_guards_session(*ordered_session, session)
        })
}

/// Converts verified AlephBFT unit payloads into deterministic accepted items.
#[derive(Debug, Clone)]
pub(crate) struct FederationAlephBftFinalizationHandler {
    federation_id: FederationId,
    session: u64,
    next_unit_finalization_index: u64,
    next_item_index: u64,
    max_unit_payload_bytes: usize,
    allowed_members: Option<BTreeSet<MemberId>>,
    operation_config: Option<FederationConfig>,
    finalized_units: BTreeSet<(u64, MemberId, u64)>,
    /// Accepted operation ids with the session that ordered them (`None`
    /// when unknown). Only ids that still guard the current session count as
    /// duplicates; see [`federation_operation_guards_session`].
    finalized_operation_ids: BTreeMap<FederationOperationId, Option<u64>>,
    next_unit_index_by_member: BTreeMap<MemberId, u64>,
    replay_floor_by_member: BTreeMap<MemberId, u64>,
}

impl FederationAlephBftFinalizationHandler {
    /// Create a finalization handler for session zero with default limits.
    #[cfg(test)]
    pub fn new(federation_id: FederationId) -> Self {
        Self::with_limits(
            federation_id,
            0,
            0,
            FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES,
        )
        .expect("default AlephBFT finalization limits are non-zero")
    }

    /// Create a finalization handler with explicit session, item index, and limits.
    pub fn with_limits(
        federation_id: FederationId,
        session: u64,
        next_item_index: u64,
        max_unit_payload_bytes: usize,
    ) -> Result<Self> {
        ensure_non_zero_consensus_limit("max_unit_payload_bytes", max_unit_payload_bytes)?;

        Ok(Self {
            federation_id,
            session,
            next_unit_finalization_index: 0,
            next_item_index,
            max_unit_payload_bytes,
            allowed_members: None,
            operation_config: None,
            finalized_units: BTreeSet::new(),
            finalized_operation_ids: BTreeMap::new(),
            next_unit_index_by_member: BTreeMap::new(),
            replay_floor_by_member: BTreeMap::new(),
        })
    }

    /// Create a finalization handler that only accepts units from known members.
    pub fn with_allowed_members<I>(
        federation_id: FederationId,
        session: u64,
        next_item_index: u64,
        max_unit_payload_bytes: usize,
        allowed_members: I,
    ) -> Result<Self>
    where
        I: IntoIterator<Item = MemberId>,
    {
        let mut handler = Self::with_limits(
            federation_id,
            session,
            next_item_index,
            max_unit_payload_bytes,
        )?;
        let allowed_members = allowed_members.into_iter().collect::<BTreeSet<_>>();
        handler.next_unit_index_by_member = allowed_members
            .iter()
            .copied()
            .map(|member_id| (member_id, 0))
            .collect();
        handler.replay_floor_by_member = handler.next_unit_index_by_member.clone();
        handler.allowed_members = Some(allowed_members);
        Ok(handler)
    }

    fn at_checkpoint_base(
        config: &FederationConfig,
        checkpoint: &FederationCheckpoint,
    ) -> Result<Self> {
        checkpoint.validate_against_validated_config(config)?;
        let allowed_members = config.members.keys().copied().collect::<BTreeSet<_>>();
        Ok(Self {
            federation_id: config.federation_id,
            session: checkpoint.aleph_bft_session,
            next_unit_finalization_index: checkpoint.next_unit_finalization_index,
            next_item_index: checkpoint.finalized_next_item_index,
            max_unit_payload_bytes: FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES,
            allowed_members: Some(allowed_members),
            operation_config: Some(config.clone()),
            finalized_units: BTreeSet::new(),
            finalized_operation_ids: BTreeMap::new(),
            next_unit_index_by_member: checkpoint.next_unit_index_by_member.clone(),
            replay_floor_by_member: checkpoint.next_unit_index_by_member.clone(),
        })
    }

    #[cfg(any(test, feature = "test"))]
    fn reconstruct_retained_items(
        federation_id: FederationId,
        session: u64,
        max_unit_payload_bytes: usize,
        allowed_members: Option<BTreeSet<MemberId>>,
        operation_config: Option<FederationConfig>,
        checkpoint: Option<&FederationCheckpoint>,
        finalized_items: &[FederationAlephBftFinalizedItem],
    ) -> Result<Self> {
        ensure_non_zero_consensus_limit("max_unit_payload_bytes", max_unit_payload_bytes)?;

        let mut finalized_units = BTreeSet::new();
        let mut finalized_unit_metadata = BTreeMap::new();
        let mut finalized_unit_items = BTreeMap::new();
        let mut finalized_operation_ids = BTreeMap::new();
        let mut last_unit_key = None;
        let mut closed_unit_keys = BTreeSet::new();
        let mut next_item_index_by_unit = BTreeMap::new();
        let mut next_unit_finalization_index_by_session = checkpoint
            .map(|checkpoint| {
                BTreeMap::from([(
                    checkpoint.aleph_bft_session,
                    checkpoint.next_unit_finalization_index,
                )])
            })
            .unwrap_or_default();
        let mut next_unit_finalization_index = checkpoint.map_or(0, |checkpoint| {
            if checkpoint.aleph_bft_session == session {
                checkpoint.next_unit_finalization_index
            } else {
                0
            }
        });
        let base_next_item_index =
            checkpoint.map_or(0, |checkpoint| checkpoint.finalized_next_item_index);
        let mut next_item_index = base_next_item_index;
        let mut last_seen_session = checkpoint.map(|checkpoint| checkpoint.aleph_bft_session);
        let mut next_unit_index_by_member = match checkpoint {
            Some(checkpoint) if checkpoint.aleph_bft_session == session => {
                checkpoint.next_unit_index_by_member.clone()
            }
            _ => allowed_members
                .iter()
                .flatten()
                .copied()
                .map(|member_id| (member_id, 0))
                .collect::<BTreeMap<_, _>>(),
        };
        let replay_floor_by_member = next_unit_index_by_member.clone();

        for (expected_index, finalized_item) in finalized_items.iter().enumerate() {
            let expected_index = base_next_item_index.saturating_add(
                u64::try_from(expected_index).expect("finalized item count fits in u64"),
            );
            if finalized_item.accepted_item_index != expected_index {
                return Err(FederationAlephBftError::RecoveryNonContiguous {
                    cursor: "accepted item index",
                    expected: expected_index,
                    found: finalized_item.accepted_item_index,
                }
                .into());
            }
            if finalized_item.session > session {
                return Err(FederationAlephBftError::UnitSessionMismatch {
                    expected: session,
                    found: finalized_item.session,
                }
                .into());
            }
            if let Some(previous_session) = last_seen_session {
                if finalized_item.session < previous_session {
                    return Err(FederationAlephBftError::RecoverySessionRegressed {
                        previous: previous_session,
                        found: finalized_item.session,
                    }
                    .into());
                }
            }
            last_seen_session = Some(finalized_item.session);
            if let Some(allowed_members) = &allowed_members {
                if !allowed_members.contains(&finalized_item.unit_submitting_member) {
                    return Err(FederationError::UnknownMember {
                        member_id: finalized_item.unit_submitting_member,
                    });
                }
            }
            finalized_item.item.ensure_supported_version()?;
            finalized_item.item.ensure_federation_id(federation_id)?;

            let computed_operation_id = finalized_item.item.operation_id()?;
            if computed_operation_id != finalized_item.operation_id {
                return Err(FederationAlephBftError::RecoveryMismatch {
                    reason: "finalized item operation id does not match item body",
                }
                .into());
            }

            if let (Some(operation_config), FederationConsensusItem::Operation(envelope)) =
                (&operation_config, &finalized_item.item)
            {
                let operation_valid = envelope.verify_authorization(operation_config).is_ok()
                    && envelope.is_valid_in_session(finalized_item.session);
                let marked_rejected = finalized_item.status
                    == FederationAlephBftFinalizedItemStatus::RejectedInvalidOperation;
                if operation_valid == marked_rejected {
                    return Err(FederationAlephBftError::RecoveryMismatch {
                        reason: "finalized operation authentication does not match its status",
                    }
                    .into());
                }
            }
            if let FederationConsensusItem::RecoveryBarrier(barrier) = &finalized_item.item {
                let barrier_valid = barrier.requested_after_finalized_item_index
                    <= finalized_item.accepted_item_index;
                let marked_rejected = finalized_item.status
                    == FederationAlephBftFinalizedItemStatus::RejectedInvalidRecoveryBarrier;
                if barrier_valid == marked_rejected {
                    return Err(FederationAlephBftError::RecoveryMismatch {
                        reason: "recovery barrier cursor does not match its status",
                    }
                    .into());
                }
            }

            match (finalized_item.status, finalized_item.operation_id) {
                (FederationAlephBftFinalizedItemStatus::Accepted, Some(operation_id)) => {
                    if operation_id_guards_session(
                        &finalized_operation_ids,
                        operation_id,
                        finalized_item.session,
                    ) {
                        return Err(FederationAlephBftError::RecoveryMismatch {
                            reason: "accepted finalized item repeats an operation id",
                        }
                        .into());
                    }
                    finalized_operation_ids.insert(operation_id, Some(finalized_item.session));
                }
                (FederationAlephBftFinalizedItemStatus::DuplicateOperation, Some(operation_id)) => {
                    if !operation_id_guards_session(
                        &finalized_operation_ids,
                        operation_id,
                        finalized_item.session,
                    ) && checkpoint.is_none()
                    {
                        return Err(FederationAlephBftError::RecoveryMismatch {
                            reason: "duplicate operation finalized before its accepted item",
                        }
                        .into());
                    }
                }
                (FederationAlephBftFinalizedItemStatus::DuplicateOperation, None) => {
                    return Err(FederationAlephBftError::RecoveryMismatch {
                        reason: "non-operation finalized item cannot be a duplicate operation",
                    }
                    .into());
                }
                (FederationAlephBftFinalizedItemStatus::RejectedInvalidOperation, Some(_)) => {}
                (FederationAlephBftFinalizedItemStatus::RejectedInvalidOperation, None) => {
                    return Err(FederationAlephBftError::RecoveryMismatch {
                        reason: "non-operation finalized item cannot be an invalid operation",
                    }
                    .into());
                }
                (FederationAlephBftFinalizedItemStatus::RejectedInvalidRecoveryBarrier, None) => {}
                (
                    FederationAlephBftFinalizedItemStatus::RejectedInvalidRecoveryBarrier,
                    Some(_),
                ) => {
                    return Err(FederationAlephBftError::RecoveryMismatch {
                        reason: "operation item cannot be an invalid recovery barrier",
                    }
                    .into());
                }
                (FederationAlephBftFinalizedItemStatus::Accepted, None) => {}
            }

            let unit_key = (
                finalized_item.session,
                finalized_item.unit_submitting_member,
                finalized_item.unit_index,
            );
            if checkpoint.is_some_and(|checkpoint| {
                finalized_item.session == checkpoint.aleph_bft_session
                    && checkpoint
                        .next_unit_index_by_member
                        .get(&finalized_item.unit_submitting_member)
                        .is_some_and(|floor| finalized_item.unit_index < *floor)
            }) {
                return Err(FederationAlephBftError::RecoveryMismatch {
                    reason: "finalized suffix replays a pre-checkpoint unit",
                }
                .into());
            }
            if last_unit_key != Some(unit_key) {
                if let Some(previous_unit_key) = last_unit_key {
                    closed_unit_keys.insert(previous_unit_key);
                }
                if closed_unit_keys.contains(&unit_key) {
                    return Err(FederationAlephBftError::RecoveryMismatch {
                        reason: "finalized unit items are not contiguous in accepted item order",
                    }
                    .into());
                }
                last_unit_key = Some(unit_key);
            }

            let expected_item_index = next_item_index_by_unit.entry(unit_key).or_insert(0);
            if finalized_item.item_index_in_unit != *expected_item_index {
                return Err(FederationAlephBftError::RecoveryNonContiguous {
                    cursor: "item index in finalized unit accepted order",
                    expected: *expected_item_index,
                    found: finalized_item.item_index_in_unit,
                }
                .into());
            }
            *expected_item_index = (*expected_item_index).saturating_add(1);

            let is_new_unit = !finalized_unit_metadata.contains_key(&unit_key);
            if is_new_unit {
                let expected_unit_finalization_index = next_unit_finalization_index_by_session
                    .entry(finalized_item.session)
                    .or_insert(0);
                if finalized_item.unit_finalization_index != *expected_unit_finalization_index {
                    return Err(FederationAlephBftError::RecoveryNonContiguous {
                        cursor: "unit finalization index",
                        expected: *expected_unit_finalization_index,
                        found: finalized_item.unit_finalization_index,
                    }
                    .into());
                }
                *expected_unit_finalization_index =
                    (*expected_unit_finalization_index).saturating_add(1);
            }

            let unit_metadata = (
                finalized_item.unit_finalization_index,
                finalized_item.unit_body_hash,
            );
            match finalized_unit_metadata.get(&unit_key) {
                Some(existing) if *existing != unit_metadata => {
                    return Err(FederationAlephBftError::RecoveryMismatch {
                        reason: "finalized unit metadata changed within retained items",
                    }
                    .into());
                }
                Some(_) => {}
                None => {
                    finalized_unit_metadata.insert(unit_key, unit_metadata);
                    finalized_units.insert(unit_key);
                }
            }
            finalized_unit_items
                .entry(unit_key)
                .or_insert_with(Vec::new)
                .push((
                    finalized_item.item_index_in_unit,
                    finalized_item.item.clone(),
                ));

            if finalized_item.session == session {
                next_unit_finalization_index = next_unit_finalization_index
                    .max(finalized_item.unit_finalization_index.saturating_add(1));
                let next_unit_index = finalized_item.unit_index.saturating_add(1);
                next_unit_index_by_member
                    .entry(finalized_item.unit_submitting_member)
                    .and_modify(|current| *current = (*current).max(next_unit_index))
                    .or_insert(next_unit_index);
            }
            next_item_index = finalized_item.accepted_item_index.saturating_add(1);
        }

        for (unit_key, mut indexed_items) in finalized_unit_items {
            indexed_items.sort_by_key(|(item_index, _)| *item_index);
            for (expected_index, (item_index, _)) in indexed_items.iter().enumerate() {
                let expected_index =
                    u64::try_from(expected_index).expect("unit item count fits in u64");
                if *item_index != expected_index {
                    return Err(FederationAlephBftError::RecoveryNonContiguous {
                        cursor: "item index in finalized unit",
                        expected: expected_index,
                        found: *item_index,
                    }
                    .into());
                }
            }
            let items = indexed_items
                .into_iter()
                .map(|(_, item)| item)
                .collect::<Vec<_>>();
            let expected_body_hash = compute_aleph_bft_unit_body_hash(&items)?;
            let Some((_, found_body_hash)) = finalized_unit_metadata.get(&unit_key) else {
                return Err(FederationAlephBftError::RecoveryMismatch {
                    reason: "missing finalized unit metadata for retained items",
                }
                .into());
            };
            if *found_body_hash != expected_body_hash {
                return Err(FederationAlephBftError::RecoveryMismatch {
                    reason: "finalized unit body hash does not match retained item body",
                }
                .into());
            }
        }

        if last_seen_session.is_some_and(|last_seen| last_seen < session) {
            next_unit_finalization_index = 0;
            for next_unit_index in next_unit_index_by_member.values_mut() {
                *next_unit_index = 0;
            }
        }

        Ok(Self {
            federation_id,
            session,
            next_unit_finalization_index,
            next_item_index,
            max_unit_payload_bytes,
            allowed_members,
            operation_config,
            finalized_units,
            finalized_operation_ids,
            replay_floor_by_member,
            next_unit_index_by_member,
        })
    }

    /// Return the session accepted by this handler.
    #[must_use]
    #[cfg(test)]
    pub fn session(&self) -> u64 {
        self.session
    }

    /// Return the next unit finalization index within the current session.
    #[must_use]
    pub fn next_unit_finalization_index(&self) -> u64 {
        self.next_unit_finalization_index
    }

    /// Return the next unit index expected from each member in the active session.
    #[must_use]
    pub fn next_unit_index_by_member(&self) -> &BTreeMap<MemberId, u64> {
        &self.next_unit_index_by_member
    }

    /// Return the next global accepted item index.
    #[must_use]
    pub fn next_item_index(&self) -> u64 {
        self.next_item_index
    }

    fn register_finalized_operation_id(
        &mut self,
        operation_id: FederationOperationId,
        ordered_session: Option<u64>,
    ) {
        match self.finalized_operation_ids.get(&operation_id) {
            Some(Some(existing)) if ordered_session.is_some_and(|session| session <= *existing) => {
            }
            _ => {
                self.finalized_operation_ids
                    .insert(operation_id, ordered_session);
            }
        }
    }

    /// Return the count of allowed unit submitters when this handler is roster-bound.
    #[must_use]
    pub fn allowed_member_count(&self) -> Option<u64> {
        self.allowed_members
            .as_ref()
            .map(|members| u64::try_from(members.len()).expect("member count fits in u64"))
    }

    /// Begin a later session and reset the per-session unit finalization index.
    pub fn begin_session(&mut self, session: u64) -> Result<()> {
        if session <= self.session {
            return Err(FederationAlephBftError::UnitSessionMismatch {
                expected: self.session.saturating_add(1),
                found: session,
            }
            .into());
        }

        self.session = session;
        self.next_unit_finalization_index = 0;
        for next_unit_index in self.next_unit_index_by_member.values_mut() {
            *next_unit_index = 0;
        }
        for replay_floor in self.replay_floor_by_member.values_mut() {
            *replay_floor = 0;
        }
        // Ids ordered before the validity window never guard again.
        self.finalized_operation_ids.retain(|_, ordered_session| {
            federation_operation_guards_session(*ordered_session, session)
        });
        Ok(())
    }

    /// Convert one finalized AlephBFT unit into accepted consensus items.
    #[cfg(test)]
    pub fn finalize_next_unit(
        &mut self,
        payload: FederationAlephBftUnitPayload,
    ) -> Result<FederationAlephBftFinalizedUnitOutcome> {
        let outcome = self.prepare_next_unit(&payload)?;
        self.commit_prepared_unit(&outcome);
        Ok(outcome)
    }

    /// Return true when a finalized operation envelope fails member
    /// authorization, falls outside its validity window, or fails pure
    /// operation-local validation. Such untrusted contents are rejected per
    /// item so one Byzantine operation cannot abort the containing unit.
    fn is_invalid_finalized_operation(&self, envelope: &FederationOperationEnvelope) -> bool {
        self.operation_config
            .as_ref()
            .is_some_and(|config| envelope.verify_authorization(config).is_err())
            || !envelope.is_valid_in_session(self.session)
            || envelope.operation.validate_pure().is_err()
    }

    fn prepare_next_unit(
        &self,
        payload: &FederationAlephBftUnitPayload,
    ) -> Result<FederationAlephBftFinalizedUnitOutcome> {
        payload.ensure_within_size_limit(self.max_unit_payload_bytes)?;
        if payload.federation_id != self.federation_id {
            return Err(FederationError::FederationIdMismatch {
                expected: self.federation_id,
                found: payload.federation_id,
            });
        }
        if payload.session != self.session {
            return Err(FederationAlephBftError::UnitSessionMismatch {
                expected: self.session,
                found: payload.session,
            }
            .into());
        }
        if let Some(allowed_members) = &self.allowed_members {
            if !allowed_members.contains(&payload.submitting_member) {
                return Err(FederationError::UnknownMember {
                    member_id: payload.submitting_member,
                });
            }
        }
        if self
            .replay_floor_by_member
            .get(&payload.submitting_member)
            .is_some_and(|floor| payload.unit_index < *floor)
        {
            return Err(FederationAlephBftError::DuplicateUnit {
                session: payload.session,
                member_id: payload.submitting_member,
                unit_index: payload.unit_index,
            }
            .into());
        }
        if payload.items.is_empty() {
            return Err(FederationAlephBftError::EmptyUnit.into());
        }

        let unit_key = (
            payload.session,
            payload.submitting_member,
            payload.unit_index,
        );
        if self.finalized_units.contains(&unit_key) {
            return Err(FederationAlephBftError::DuplicateUnit {
                session: payload.session,
                member_id: payload.submitting_member,
                unit_index: payload.unit_index,
            }
            .into());
        }

        let unit_finalization_index = self.next_unit_finalization_index;
        let unit_submitting_member = payload.submitting_member;
        let unit_index = payload.unit_index;
        let unit_body_hash = payload.body_hash;
        let mut items = Vec::with_capacity(payload.items.len());
        let mut next_item_index = self.next_item_index;
        let mut prepared_operation_ids = BTreeSet::new();

        for (item_index_in_unit, item) in payload.items.iter().cloned().enumerate() {
            let operation_id = item.operation_id()?;
            let status = match (&item, operation_id) {
                (FederationConsensusItem::RecoveryBarrier(barrier), None)
                    if barrier.requested_after_finalized_item_index > next_item_index =>
                {
                    FederationAlephBftFinalizedItemStatus::RejectedInvalidRecoveryBarrier
                }
                (FederationConsensusItem::Operation(envelope), Some(_))
                    if self.is_invalid_finalized_operation(envelope) =>
                {
                    FederationAlephBftFinalizedItemStatus::RejectedInvalidOperation
                }
                (_, Some(operation_id)) => {
                    if operation_id_guards_session(
                        &self.finalized_operation_ids,
                        operation_id,
                        self.session,
                    ) || !prepared_operation_ids.insert(operation_id)
                    {
                        FederationAlephBftFinalizedItemStatus::DuplicateOperation
                    } else {
                        FederationAlephBftFinalizedItemStatus::Accepted
                    }
                }
                (_, None) => FederationAlephBftFinalizedItemStatus::Accepted,
            };
            items.push(FederationAlephBftFinalizedItem {
                accepted_item_index: next_item_index,
                session: self.session,
                unit_finalization_index,
                unit_submitting_member,
                unit_index,
                item_index_in_unit: u64::try_from(item_index_in_unit)
                    .expect("item index fits in u64"),
                operation_id,
                status,
                unit_body_hash,
                item,
            });
            next_item_index = next_item_index.saturating_add(1);
        }

        Ok(FederationAlephBftFinalizedUnitOutcome {
            session: self.session,
            unit_finalization_index,
            unit_submitting_member,
            unit_index,
            unit_body_hash,
            items,
        })
    }

    fn commit_prepared_unit(&mut self, outcome: &FederationAlephBftFinalizedUnitOutcome) {
        let unit_key = (
            outcome.session,
            outcome.unit_submitting_member,
            outcome.unit_index,
        );
        debug_assert_eq!(outcome.session, self.session);
        debug_assert_eq!(
            outcome.unit_finalization_index,
            self.next_unit_finalization_index
        );
        debug_assert!(!self.finalized_units.contains(&unit_key));
        self.finalized_units.insert(unit_key);
        for finalized_item in &outcome.items {
            if finalized_item.status == FederationAlephBftFinalizedItemStatus::Accepted {
                if let Some(operation_id) = finalized_item.operation_id {
                    self.finalized_operation_ids
                        .insert(operation_id, Some(outcome.session));
                }
            }
        }
        self.next_item_index = self.next_item_index.saturating_add(
            u64::try_from(outcome.items.len()).expect("finalized item count fits in u64"),
        );
        self.next_unit_finalization_index = self.next_unit_finalization_index.saturating_add(1);
        let next_unit_index = outcome.unit_index.saturating_add(1);
        self.next_unit_index_by_member
            .entry(outcome.unit_submitting_member)
            .and_modify(|current| *current = (*current).max(next_unit_index))
            .or_insert(next_unit_index);
    }
}

/// Authenticated root from which a verified consensus suffix is reconstructed.
#[derive(Debug, Clone, Copy)]
pub enum FederationConsensusRecoveryBase<'a> {
    /// Recover from empty federation history.
    Genesis,
    /// Recover after a quorum-authenticated checkpoint.
    Checkpoint(&'a VerifiedFederationCheckpointQuorum),
}

/// AlephBFT consensus runtime for operation submission and finalization.
///
/// This does not run AlephBFT networking. It owns the CDK side of the boundary:
/// wallet/public handlers can enqueue operations, an AlephBFT task can pull
/// canonical unit payloads from the data provider, and finalized units are
/// converted back into deterministic journal responses.
#[derive(Debug, Clone)]
pub struct FederationConsensusRuntime {
    data_provider: FederationAlephBftUnitDataProvider,
    finalization_handler: FederationAlephBftFinalizationHandler,
    journal: InMemoryFederationJournal,
    finalized_items: Vec<FederationAlephBftFinalizedItem>,
    retained_finalized_canonical_bytes: u64,
    retained_finalized_canonical_byte_prefix_sums: Vec<u64>,
    pending_finalization_units:
        BTreeMap<FederationAlephBftPendingUnitKey, Vec<FederationConsensusItem>>,
    pending_finalization_operation_ids: BTreeSet<FederationOperationId>,
    pending_finalization_conflict_keys:
        HashMap<FederationOperationConflictKey, FederationOperationId>,
}

type FederationAlephBftPendingUnitKey = (u64, MemberId, u64, FederationAlephBftUnitBodyHash);

impl FederationConsensusRuntime {
    /// Create an AlephBFT runtime with default limits.
    ///
    /// # Panics
    ///
    /// Panics only if the compile-time default finalization limits are zero.
    #[must_use]
    #[cfg(any(test, feature = "test"))]
    pub fn new(federation_id: FederationId, local_member: MemberId, session: u64) -> Self {
        Self {
            data_provider: FederationAlephBftUnitDataProvider::new(
                federation_id,
                local_member,
                session,
            ),
            finalization_handler: FederationAlephBftFinalizationHandler::with_limits(
                federation_id,
                session,
                0,
                FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES,
            )
            .expect("default AlephBFT finalization limits are non-zero"),
            journal: InMemoryFederationJournal::new(),
            finalized_items: Vec::new(),
            retained_finalized_canonical_bytes: 0,
            retained_finalized_canonical_byte_prefix_sums: vec![0],
            pending_finalization_units: BTreeMap::new(),
            pending_finalization_operation_ids: BTreeSet::new(),
            pending_finalization_conflict_keys: HashMap::new(),
        }
    }

    /// Create a runtime that only accepts finalized units from known members.
    #[cfg(any(test, feature = "test"))]
    pub fn for_members<I>(
        federation_id: FederationId,
        local_member: MemberId,
        session: u64,
        allowed_members: I,
    ) -> Result<Self>
    where
        I: IntoIterator<Item = MemberId>,
    {
        Ok(Self {
            data_provider: FederationAlephBftUnitDataProvider::new(
                federation_id,
                local_member,
                session,
            ),
            finalization_handler: FederationAlephBftFinalizationHandler::with_allowed_members(
                federation_id,
                session,
                0,
                FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES,
                allowed_members,
            )?,
            journal: InMemoryFederationJournal::new(),
            finalized_items: Vec::new(),
            retained_finalized_canonical_bytes: 0,
            retained_finalized_canonical_byte_prefix_sums: vec![0],
            pending_finalization_units: BTreeMap::new(),
            pending_finalization_operation_ids: BTreeSet::new(),
            pending_finalization_conflict_keys: HashMap::new(),
        })
    }

    /// Create an AlephBFT runtime with explicit limits.
    #[cfg(any(test, feature = "test"))]
    pub fn with_limits(
        federation_id: FederationId,
        local_member: MemberId,
        session: u64,
        max_item_bytes: usize,
        max_items_per_unit: usize,
        max_unit_body_bytes: usize,
        max_unit_payload_bytes: usize,
    ) -> Result<Self> {
        Ok(Self {
            data_provider: FederationAlephBftUnitDataProvider::with_limits(
                federation_id,
                local_member,
                session,
                max_item_bytes,
                max_items_per_unit,
                max_unit_body_bytes,
            )?,
            finalization_handler: FederationAlephBftFinalizationHandler::with_limits(
                federation_id,
                session,
                0,
                max_unit_payload_bytes,
            )?,
            journal: InMemoryFederationJournal::new(),
            finalized_items: Vec::new(),
            retained_finalized_canonical_bytes: 0,
            retained_finalized_canonical_byte_prefix_sums: vec![0],
            pending_finalization_units: BTreeMap::new(),
            pending_finalization_operation_ids: BTreeSet::new(),
            pending_finalization_conflict_keys: HashMap::new(),
        })
    }

    /// Raw-history reconstruction used only by crate-local fault-injection tests.
    #[cfg(any(test, feature = "test"))]
    #[doc(hidden)]
    pub fn recover_raw_for_test(
        federation_id: FederationId,
        local_member: MemberId,
        session: u64,
        allowed_members: Option<BTreeSet<MemberId>>,
        finalized_items: Vec<FederationAlephBftFinalizedItem>,
    ) -> Result<Self> {
        Self::reconstruct_raw_test_history(
            federation_id,
            local_member,
            session,
            allowed_members,
            None,
            finalized_items,
        )
    }

    #[cfg(any(test, feature = "test"))]
    fn reconstruct_authenticated_test_history(
        public_config: FederationConfig,
        local_member: MemberId,
        session: u64,
        finalized_items: Vec<FederationAlephBftFinalizedItem>,
    ) -> Result<Self> {
        public_config.validate()?;
        let allowed_members = public_config.members.keys().copied().collect();
        Self::reconstruct_raw_test_history(
            public_config.federation_id,
            local_member,
            session,
            Some(allowed_members),
            Some(public_config),
            finalized_items,
        )
    }

    fn from_verified_checkpoint_base(
        public_config: FederationConfig,
        local_member: MemberId,
        checkpoint: &FederationCheckpoint,
    ) -> Result<Self> {
        checkpoint.validate_against_validated_config(&public_config)?;
        let next_local_unit_index = checkpoint
            .next_unit_index_by_member
            .get(&local_member)
            .copied()
            .ok_or(FederationError::UnknownMember {
                member_id: local_member,
            })?;
        Ok(Self {
            data_provider: FederationAlephBftUnitDataProvider::new(
                public_config.federation_id,
                local_member,
                checkpoint.aleph_bft_session,
            )
            .with_next_unit_index(next_local_unit_index),
            finalization_handler: FederationAlephBftFinalizationHandler::at_checkpoint_base(
                &public_config,
                checkpoint,
            )?,
            journal: InMemoryFederationJournal::from_base(
                checkpoint.journal_next_index,
                checkpoint.journal_order_digest,
            ),
            finalized_items: Vec::new(),
            retained_finalized_canonical_bytes: 0,
            retained_finalized_canonical_byte_prefix_sums: vec![0],
            pending_finalization_units: BTreeMap::new(),
            pending_finalization_operation_ids: BTreeSet::new(),
            pending_finalization_conflict_keys: HashMap::new(),
        })
    }

    #[cfg(test)]
    fn recover_checkpoint_suffix_for_test_inner(
        public_config: FederationConfig,
        local_member: MemberId,
        session: u64,
        checkpoint: &FederationCheckpoint,
        journal_entries: Vec<FederationJournalEntry>,
        finalized_items: Vec<FederationAlephBftFinalizedItem>,
    ) -> Result<Self> {
        checkpoint.validate_against_config(&public_config)?;
        let allowed_members = public_config
            .members
            .keys()
            .copied()
            .collect::<BTreeSet<_>>();
        let finalization_handler =
            FederationAlephBftFinalizationHandler::reconstruct_retained_items(
                public_config.federation_id,
                session,
                FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES,
                Some(allowed_members),
                Some(public_config.clone()),
                Some(checkpoint),
                &finalized_items,
            )?;
        let next_local_unit_index = finalization_handler
            .next_unit_index_by_member()
            .get(&local_member)
            .copied()
            .ok_or(FederationError::UnknownMember {
                member_id: local_member,
            })?;
        let journal = InMemoryFederationJournal::from_base_and_entries(
            checkpoint.journal_next_index,
            checkpoint.journal_order_digest,
            journal_entries,
        )?;
        let finalized_item_canonical_bytes = finalized_item_canonical_byte_sizes(&finalized_items)?;
        let retained_finalized_canonical_byte_prefix_sums =
            canonical_byte_prefix_sums(&finalized_item_canonical_bytes)?;
        let retained_finalized_canonical_bytes = retained_finalized_canonical_byte_prefix_sums
            .last()
            .copied()
            .expect("canonical byte prefix always contains its zero base");
        Ok(Self {
            data_provider: FederationAlephBftUnitDataProvider::new(
                public_config.federation_id,
                local_member,
                session,
            )
            .with_next_unit_index(next_local_unit_index),
            finalization_handler,
            journal,
            retained_finalized_canonical_bytes,
            retained_finalized_canonical_byte_prefix_sums,
            finalized_items,
            pending_finalization_units: BTreeMap::new(),
            pending_finalization_operation_ids: BTreeSet::new(),
            pending_finalization_conflict_keys: HashMap::new(),
        })
    }

    #[cfg(any(test, feature = "test"))]
    fn reconstruct_raw_test_history(
        federation_id: FederationId,
        local_member: MemberId,
        session: u64,
        allowed_members: Option<BTreeSet<MemberId>>,
        operation_config: Option<FederationConfig>,
        finalized_items: Vec<FederationAlephBftFinalizedItem>,
    ) -> Result<Self> {
        let finalization_handler =
            FederationAlephBftFinalizationHandler::reconstruct_retained_items(
                federation_id,
                session,
                FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES,
                allowed_members,
                operation_config,
                None,
                &finalized_items,
            )?;
        let mut journal = InMemoryFederationJournal::new();
        for finalized_item in &finalized_items {
            if finalized_item.status
                != FederationAlephBftFinalizedItemStatus::RejectedInvalidOperation
            {
                if let FederationConsensusItem::Operation(envelope) = &finalized_item.item {
                    journal.append_finalized_with_consensus_evidence(
                        envelope.clone(),
                        finalized_item.consensus_evidence(),
                    )?;
                }
            }
        }

        let finalized_item_canonical_bytes = finalized_item_canonical_byte_sizes(&finalized_items)?;
        let retained_finalized_canonical_byte_prefix_sums =
            canonical_byte_prefix_sums(&finalized_item_canonical_bytes)?;
        let retained_finalized_canonical_bytes = retained_finalized_canonical_byte_prefix_sums
            .last()
            .copied()
            .expect("canonical byte prefix always contains its zero base");
        Ok(Self {
            data_provider: FederationAlephBftUnitDataProvider::new(
                federation_id,
                local_member,
                session,
            )
            .with_next_unit_index(next_local_unit_index_after_recovery(
                local_member,
                session,
                &finalized_items,
            )),
            finalization_handler,
            journal,
            retained_finalized_canonical_bytes,
            retained_finalized_canonical_byte_prefix_sums,
            finalized_items,
            pending_finalization_units: BTreeMap::new(),
            pending_finalization_operation_ids: BTreeSet::new(),
            pending_finalization_conflict_keys: HashMap::new(),
        })
    }

    /// Return the current AlephBFT session.
    #[must_use]
    pub fn session(&self) -> u64 {
        self.data_provider.session()
    }

    /// Return the number of locally queued consensus items.
    #[must_use]
    pub fn queued_len(&self) -> usize {
        self.data_provider.queued_len()
    }

    /// Return the number of drained local consensus items awaiting finalization.
    #[must_use]
    pub fn pending_finalization_len(&self) -> usize {
        self.pending_finalization_units.values().map(Vec::len).sum()
    }

    /// Return whether a recovery barrier is queued or awaiting finality.
    #[must_use]
    pub fn has_pending_recovery_barrier(&self) -> bool {
        self.data_provider.has_recovery_barrier()
            || self.pending_finalization_units.values().any(|items| {
                items
                    .iter()
                    .any(|item| matches!(item, FederationConsensusItem::RecoveryBarrier(_)))
            })
    }

    /// Return the next unit index that the local data provider will use.
    #[must_use]
    pub fn next_unit_index(&self) -> u64 {
        self.data_provider.next_unit_index()
    }

    /// Return the next global finalized item index.
    #[must_use]
    pub fn next_item_index(&self) -> u64 {
        self.finalization_handler.next_item_index()
    }

    /// Return the next unit index expected from each configured member.
    #[must_use]
    pub fn next_unit_index_by_member(&self) -> &BTreeMap<MemberId, u64> {
        self.finalization_handler.next_unit_index_by_member()
    }

    /// Return accepted-operation journal state produced from finalized units.
    #[must_use]
    pub fn journal(&self) -> &InMemoryFederationJournal {
        &self.journal
    }

    /// Register one durable pre-checkpoint operation for live idempotency and conflict checks.
    pub fn register_historical_journal_entry(
        &mut self,
        entry: FederationJournalEntry,
    ) -> Result<()> {
        let operation_id = entry.operation_id;
        let ordered_session = entry.ordered_session();
        self.journal.register_historical_entry(entry)?;
        self.finalization_handler
            .register_finalized_operation_id(operation_id, ordered_session);
        Ok(())
    }

    /// Return finalized consensus items in local finalization order.
    #[must_use]
    pub fn finalized_items(&self) -> &[FederationAlephBftFinalizedItem] {
        &self.finalized_items
    }

    /// Return an operator-facing status snapshot for this runtime.
    ///
    /// # Panics
    ///
    /// Panics if an in-memory item count cannot be represented as `u64`.
    #[must_use]
    pub fn status(&self) -> FederationConsensusRuntimeStatus {
        let retained_finalized_item_count = u64::try_from(self.finalized_items.len())
            .expect("retained finalized item count fits in u64");
        let retained_operation_count =
            u64::try_from(self.journal.len()).expect("retained operation count fits in u64");
        FederationConsensusRuntimeStatus {
            federation_id: self.data_provider.federation_id,
            local_member: self.data_provider.submitting_member,
            session: self.session(),
            next_unit_index: self.next_unit_index(),
            next_unit_finalization_index: self.finalization_handler.next_unit_finalization_index(),
            next_item_index: self.next_item_index(),
            queued_item_count: u64::try_from(self.queued_len()).expect("queue length fits in u64"),
            pending_finalization_item_count: u64::try_from(self.pending_finalization_len())
                .expect("pending finalization item count fits in u64"),
            finalized_item_count: self.next_item_index(),
            accepted_operation_count: self.journal.operation_count(),
            retained_finalized_item_from_index: self
                .next_item_index()
                .saturating_sub(retained_finalized_item_count),
            retained_finalized_item_count,
            retained_finalized_canonical_bytes: self.retained_finalized_canonical_bytes,
            retained_operation_from_index: self
                .journal
                .operation_count()
                .saturating_sub(retained_operation_count),
            retained_operation_count,
            latest_accepted_operation_index: self.journal.next_index().checked_sub(1),
            allowed_member_count: self.finalization_handler.allowed_member_count(),
        }
    }

    /// Return canonical finalized-item bytes for an exact retained index range.
    ///
    /// The runtime constructs this prefix index while recovering durable history and
    /// extends it once per newly finalized item, so repeated checkpoint eligibility
    /// checks do not have to reload or re-encode the growing finalized suffix.
    ///
    /// # Panics
    ///
    /// Panics only if an index into the runtime's in-memory finalized-item vector
    /// cannot be represented as `usize`.
    pub fn retained_finalized_canonical_bytes_for_range(
        &self,
        from_item_index: u64,
        to_item_index: u64,
    ) -> Result<u64> {
        let retained_item_count = u64::try_from(self.finalized_items.len()).map_err(|_| {
            FederationCheckpointError::Invalid {
                reason: "retained finalized item count exceeds u64",
            }
        })?;
        let retained_from_item_index = self
            .next_item_index()
            .checked_sub(retained_item_count)
            .ok_or(FederationCheckpointError::Invalid {
                reason: "retained finalized item range underflow",
            })?;
        if from_item_index < retained_from_item_index
            || to_item_index > self.next_item_index()
            || from_item_index > to_item_index
        {
            return Err(FederationCheckpointError::RangeOutsideRetainedItems {
                from_item_index,
                to_item_index,
                retained_from_item_index,
                retained_to_item_index: self.next_item_index(),
            }
            .into());
        }
        let from_offset = usize::try_from(from_item_index - retained_from_item_index)
            .expect("retained finalized item offset fits in usize");
        let to_offset = usize::try_from(to_item_index - retained_from_item_index)
            .expect("retained finalized item offset fits in usize");
        let from_bytes = self
            .retained_finalized_canonical_byte_prefix_sums
            .get(from_offset)
            .copied()
            .ok_or(FederationCheckpointError::Invalid {
                reason: "canonical byte prefix is missing the requested range start",
            })?;
        let to_bytes = self
            .retained_finalized_canonical_byte_prefix_sums
            .get(to_offset)
            .copied()
            .ok_or(FederationCheckpointError::Invalid {
                reason: "canonical byte prefix is missing the requested range end",
            })?;
        to_bytes.checked_sub(from_bytes).ok_or_else(|| {
            FederationCheckpointError::Invalid {
                reason: "canonical byte prefix regressed",
            }
            .into()
        })
    }

    /// Return this member's current peer status from finalized operations.
    #[must_use]
    pub fn peer_status_for(
        &self,
        federation_id: FederationId,
        member_id: MemberId,
    ) -> FederationPeerStatus {
        FederationPeerStatus::from_journal(federation_id, member_id, &self.journal)
            .with_aleph_bft_next_item_index(self.next_item_index())
            .with_aleph_bft_next_unit_index_by_member(self.next_unit_index_by_member().clone())
            .with_aleph_bft_session(self.session())
    }

    /// Begin a later AlephBFT session for both data-provider and finalizer.
    pub fn begin_session(&mut self, session: u64) -> Result<()> {
        if !self.pending_finalization_units.is_empty() {
            return Err(FederationAlephBftError::PendingFinalization {
                current_session: self.session(),
                requested_session: session,
                pending_units: self.pending_finalization_units.len(),
                pending_items: self.pending_finalization_len(),
            }
            .into());
        }

        self.finalization_handler.begin_session(session)?;
        self.journal.forget_guards_before_session(session);
        self.data_provider.begin_session(session);
        Ok(())
    }

    /// Begin a later AlephBFT session and requeue local items from units that
    /// were dispatched but not finalized before the previous session ended.
    pub fn begin_session_requeue_pending_finalization(&mut self, session: u64) -> Result<usize> {
        let pending_units = self
            .pending_finalization_units
            .values()
            .cloned()
            .collect::<Vec<_>>();

        self.finalization_handler.begin_session(session)?;
        self.journal.forget_guards_before_session(session);
        self.data_provider.begin_session(session);
        self.pending_finalization_units.clear();
        self.pending_finalization_operation_ids.clear();
        self.pending_finalization_conflict_keys.clear();

        let mut requeued = 0usize;
        for unit in pending_units {
            let item_count = unit.len();
            let prepared = self.data_provider.prepare_item_group(unit)?;
            if self.data_provider.commit_item_group(prepared)
                == FederationConsensusItemAdmission::Accepted
            {
                requeued = requeued.saturating_add(item_count);
            }
        }

        Ok(requeued)
    }

    /// Queue one operation envelope for AlephBFT unit construction.
    pub fn submit_operation(
        &mut self,
        envelope: FederationOperationEnvelope,
    ) -> Result<FederationConsensusItemAdmission> {
        let prepared = self.prepare_operation(envelope)?;
        Ok(self.commit_prepared_operation(prepared))
    }

    fn prepare_operation(
        &self,
        envelope: FederationOperationEnvelope,
    ) -> Result<FederationPreparedAlephBftSubmission> {
        let (operation_id, conflict_keys) = pending_operation_metadata_from_envelope(&envelope)?;
        if self
            .pending_finalization_operation_ids
            .contains(&operation_id)
        {
            return Ok(FederationPreparedAlephBftSubmission {
                item: PreparedFederationConsensusItem {
                    item: FederationConsensusItem::operation(envelope),
                    metadata: Some((operation_id, conflict_keys)),
                    admission: FederationConsensusItemAdmission::DuplicateOperation,
                },
            });
        }
        for conflict_key in &conflict_keys {
            if let Some(existing_operation_id) =
                self.pending_finalization_conflict_keys.get(conflict_key)
            {
                return Err(FederationError::ConflictingOperation {
                    conflict_key: serde_json::to_string(conflict_key)?,
                    existing_operation_id: existing_operation_id.to_string(),
                    attempted_operation_id: operation_id.to_string(),
                });
            }
        }

        Ok(FederationPreparedAlephBftSubmission {
            item: self.data_provider.prepare_operation(envelope)?,
        })
    }

    fn commit_prepared_operation(
        &mut self,
        prepared: FederationPreparedAlephBftSubmission,
    ) -> FederationConsensusItemAdmission {
        self.data_provider.commit_operation(prepared.item)
    }

    fn prepare_operation_group(
        &self,
        envelopes: Vec<FederationOperationEnvelope>,
    ) -> Result<FederationPreparedAlephBftSubmissionGroup> {
        if envelopes.is_empty() {
            return Err(FederationAlephBftError::OrderedGroupInvalid {
                reason: "ordered group cannot be empty",
            }
            .into());
        }
        let metadata = envelopes
            .iter()
            .map(pending_operation_metadata_from_envelope)
            .collect::<Result<Vec<_>>>()?;
        let pending_finalization = metadata
            .iter()
            .map(|(operation_id, _)| {
                self.pending_finalization_operation_ids
                    .contains(operation_id)
            })
            .collect::<Vec<_>>();
        if pending_finalization.iter().any(|pending| *pending) {
            if !pending_finalization.iter().all(|pending| *pending) {
                return Err(FederationAlephBftError::OrderedGroupInvalid {
                    reason: "ordered group must be entirely new or entirely pending",
                }
                .into());
            }
            let items = envelopes
                .into_iter()
                .zip(metadata)
                .map(|(envelope, metadata)| PreparedFederationConsensusItem {
                    item: FederationConsensusItem::operation(envelope),
                    metadata: Some(metadata),
                    admission: FederationConsensusItemAdmission::DuplicateOperation,
                })
                .collect();
            return Ok(FederationPreparedAlephBftSubmissionGroup {
                items,
                admission: FederationConsensusItemAdmission::DuplicateOperation,
            });
        }
        for (operation_id, conflict_keys) in &metadata {
            for conflict_key in conflict_keys {
                if let Some(existing_operation_id) =
                    self.pending_finalization_conflict_keys.get(conflict_key)
                {
                    return Err(FederationError::ConflictingOperation {
                        conflict_key: serde_json::to_string(conflict_key)?,
                        existing_operation_id: existing_operation_id.to_string(),
                        attempted_operation_id: operation_id.to_string(),
                    });
                }
            }
        }
        self.data_provider.prepare_item_group(
            envelopes
                .into_iter()
                .map(FederationConsensusItem::operation)
                .collect(),
        )
    }

    fn commit_prepared_operation_group(
        &mut self,
        prepared: FederationPreparedAlephBftSubmissionGroup,
    ) -> FederationConsensusItemAdmission {
        self.data_provider.commit_item_group(prepared)
    }

    /// Queue one recovery barrier unless pending work already covers its frontier.
    pub fn submit_recovery_barrier(&mut self, barrier: FederationRecoveryBarrier) -> Result<bool> {
        barrier.ensure_supported_version()?;
        if barrier.federation_id != self.data_provider.federation_id {
            return Err(FederationCheckpointError::Invalid {
                reason: "recovery barrier federation does not match consensus runtime",
            }
            .into());
        }
        let pending_covers_request = self.data_provider.has_recovery_barrier_covering(&barrier)
            || self.pending_finalization_units.values().any(|items| {
                items.iter().any(|item| match item {
                    FederationConsensusItem::RecoveryBarrier(pending) => {
                        recovery_barrier_covers(pending, &barrier)
                    }
                    FederationConsensusItem::Operation(_) => false,
                    #[cfg(any(test, feature = "test"))]
                    FederationConsensusItem::ModuleFact(_) => false,
                })
            });
        if pending_covers_request
            || (self.has_pending_recovery_barrier()
                && barrier.requested_after_finalized_item_index != self.next_item_index())
        {
            return Ok(false);
        }

        let admission = self
            .data_provider
            .submit_item(FederationConsensusItem::recovery_barrier(barrier))?;
        Ok(admission == FederationConsensusItemAdmission::Accepted)
    }

    /// Pull the next local unit payload for the AlephBFT data provider.
    pub fn next_unit_payload(&mut self) -> Result<Option<FederationAlephBftUnitPayload>> {
        let Some(payload) = self.data_provider.next_unit_payload()? else {
            return Ok(None);
        };
        self.remember_pending_finalization_unit(&payload)?;
        Ok(Some(payload))
    }

    /// Apply one finalized AlephBFT unit to the local accepted-operation journal.
    pub fn finalize_unit(
        &mut self,
        payload: FederationAlephBftUnitPayload,
    ) -> Result<Vec<FederationSubmitOperationResponse>> {
        let prepared = self.prepare_finalized_unit(payload)?;
        Ok(self.commit_prepared_finalized_unit(prepared))
    }

    fn prepare_finalized_unit(
        &self,
        payload: FederationAlephBftUnitPayload,
    ) -> Result<FederationPreparedAlephBftFinalization> {
        let outcome = self.finalization_handler.prepare_next_unit(&payload)?;
        let journal = self
            .journal
            .prepare_finalized_appends(outcome.items.iter().filter_map(|finalized_item| {
                if finalized_item.status
                    == FederationAlephBftFinalizedItemStatus::RejectedInvalidOperation
                {
                    return None;
                }
                let FederationConsensusItem::Operation(envelope) = &finalized_item.item else {
                    return None;
                };
                Some((envelope.clone(), finalized_item.consensus_evidence()))
            }))?;
        let responses = journal
            .outcomes
            .iter()
            .cloned()
            .map(FederationSubmitOperationResponse::from_outcome)
            .collect();
        let finalized_item_canonical_bytes = finalized_item_canonical_byte_sizes(&outcome.items)?;

        Ok(FederationPreparedAlephBftFinalization {
            payload,
            outcome,
            journal,
            responses,
            finalized_item_canonical_bytes,
        })
    }

    fn commit_prepared_finalized_unit(
        &mut self,
        prepared: FederationPreparedAlephBftFinalization,
    ) -> Vec<FederationSubmitOperationResponse> {
        let FederationPreparedAlephBftFinalization {
            payload,
            outcome,
            journal,
            responses,
            finalized_item_canonical_bytes,
        } = prepared;
        self.finalization_handler.commit_prepared_unit(&outcome);
        self.data_provider
            .advance_next_unit_index_after_finalized_local_unit(&payload);
        self.journal.commit_prepared_finalized_appends(journal);
        self.release_pending_finalization_unit(&payload);
        self.release_pending_finalization_decisions(&outcome.items);
        self.finalized_items.extend(outcome.items);
        for item_bytes in finalized_item_canonical_bytes {
            self.retained_finalized_canonical_bytes = self
                .retained_finalized_canonical_bytes
                .saturating_add(item_bytes);
            self.retained_finalized_canonical_byte_prefix_sums
                .push(self.retained_finalized_canonical_bytes);
        }
        responses
    }

    fn remember_pending_finalization_unit(
        &mut self,
        payload: &FederationAlephBftUnitPayload,
    ) -> Result<()> {
        let mut operation_ids = BTreeSet::new();
        let mut conflict_keys = HashMap::new();
        for item in &payload.items {
            let Some((operation_id, item_conflict_keys)) =
                pending_consensus_item_operation_metadata(item)?
            else {
                continue;
            };
            operation_ids.insert(operation_id);
            for conflict_key in item_conflict_keys {
                if let Some(existing_operation_id) = self
                    .pending_finalization_conflict_keys
                    .get(&conflict_key)
                    .or_else(|| conflict_keys.get(&conflict_key))
                {
                    return Err(FederationError::ConflictingOperation {
                        conflict_key: serde_json::to_string(&conflict_key)?,
                        existing_operation_id: existing_operation_id.to_string(),
                        attempted_operation_id: operation_id.to_string(),
                    });
                }
                conflict_keys.insert(conflict_key, operation_id);
            }
        }

        self.pending_finalization_units
            .insert(aleph_bft_pending_unit_key(payload), payload.items.clone());
        for operation_id in operation_ids {
            self.pending_finalization_operation_ids.insert(operation_id);
        }
        for (conflict_key, operation_id) in conflict_keys {
            self.pending_finalization_conflict_keys
                .insert(conflict_key, operation_id);
        }

        Ok(())
    }

    fn release_pending_finalization_unit(&mut self, payload: &FederationAlephBftUnitPayload) {
        let Some(items) = self
            .pending_finalization_units
            .remove(&aleph_bft_pending_unit_key(payload))
        else {
            return;
        };
        for item in &items {
            self.release_pending_finalization_item_metadata(item);
        }
    }

    fn release_pending_finalization_decisions(
        &mut self,
        items: &[FederationAlephBftFinalizedItem],
    ) {
        let mut operation_ids = BTreeSet::new();
        let mut conflict_keys = HashSet::new();
        let mut accepted_barriers = BTreeSet::new();
        for finalized in items {
            if let FederationConsensusItem::RecoveryBarrier(barrier) = &finalized.item {
                if finalized.status == FederationAlephBftFinalizedItemStatus::Accepted {
                    accepted_barriers.insert(barrier.generation);
                }
            }
            let Ok(Some((operation_id, item_conflict_keys))) =
                pending_consensus_item_operation_metadata(&finalized.item)
            else {
                continue;
            };
            operation_ids.insert(operation_id);
            conflict_keys.extend(item_conflict_keys);
        }
        if operation_ids.is_empty() && conflict_keys.is_empty() && accepted_barriers.is_empty() {
            return;
        }

        self.data_provider
            .queue
            .release_accepted_recovery_barriers(&accepted_barriers);
        let pending_unit_keys = self
            .pending_finalization_units
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for unit_key in pending_unit_keys {
            let Some(unit_items) = self.pending_finalization_units.remove(&unit_key) else {
                continue;
            };
            let mut retained_items = Vec::new();
            for item in unit_items {
                if pending_finalization_item_matches_decision(
                    &item,
                    &operation_ids,
                    &conflict_keys,
                    &accepted_barriers,
                ) {
                    self.release_pending_finalization_item_metadata(&item);
                } else {
                    retained_items.push(item);
                }
            }
            if !retained_items.is_empty() {
                self.pending_finalization_units
                    .insert(unit_key, retained_items);
            }
        }
    }

    fn release_pending_finalization_item_metadata(&mut self, item: &FederationConsensusItem) {
        let Ok(Some((operation_id, conflict_keys))) =
            pending_consensus_item_operation_metadata(item)
        else {
            return;
        };
        self.pending_finalization_operation_ids
            .remove(&operation_id);
        for conflict_key in conflict_keys {
            if self.pending_finalization_conflict_keys.get(&conflict_key) == Some(&operation_id) {
                self.pending_finalization_conflict_keys
                    .remove(&conflict_key);
            }
        }
    }
}

#[cfg(any(test, feature = "test"))]
fn next_local_unit_index_after_recovery(
    local_member: MemberId,
    session: u64,
    finalized_items: &[FederationAlephBftFinalizedItem],
) -> u64 {
    finalized_items
        .iter()
        .filter(|item| item.session == session && item.unit_submitting_member == local_member)
        .map(|item| item.unit_index.saturating_add(1))
        .max()
        .unwrap_or(0)
}

fn pending_finalization_item_matches_decision(
    item: &FederationConsensusItem,
    operation_ids: &BTreeSet<FederationOperationId>,
    conflict_keys: &HashSet<FederationOperationConflictKey>,
    accepted_barriers: &BTreeSet<FederationRecoveryBarrierId>,
) -> bool {
    // An identical peer barrier already fulfilled this request. This only
    // releases local activity bookkeeping; late units still validate normally.
    if let FederationConsensusItem::RecoveryBarrier(barrier) = item {
        return accepted_barriers.contains(&barrier.generation);
    }
    let Ok(Some((operation_id, item_conflict_keys))) =
        pending_consensus_item_operation_metadata(item)
    else {
        return false;
    };

    operation_ids.contains(&operation_id)
        || item_conflict_keys
            .iter()
            .any(|conflict_key| conflict_keys.contains(conflict_key))
}

fn aleph_bft_pending_unit_key(
    payload: &FederationAlephBftUnitPayload,
) -> FederationAlephBftPendingUnitKey {
    (
        payload.session,
        payload.submitting_member,
        payload.unit_index,
        payload.body_hash,
    )
}

fn ensure_non_zero_consensus_limit(field: &'static str, value: usize) -> Result<()> {
    if value == 0 {
        return Err(FederationError::InvalidConsensusLimit { field, value: 0 });
    }

    Ok(())
}

impl FederationConsensusRuntime {
    /// Create an authenticated live runtime at empty history.
    pub fn authenticated_aleph_bft(
        public_config: &FederationConfig,
        member_id: MemberId,
        session: u64,
    ) -> Result<Self> {
        Self::from_recovery_base(
            public_config,
            member_id,
            session,
            FederationConsensusRecoveryBase::Genesis,
        )
    }

    pub(crate) fn from_recovery_base(
        public_config: &FederationConfig,
        member_id: MemberId,
        active_session: u64,
        base: FederationConsensusRecoveryBase<'_>,
    ) -> Result<Self> {
        public_config.validate()?;
        Self::from_recovery_base_for_validated_config(
            public_config,
            member_id,
            active_session,
            base,
        )
    }

    pub(crate) fn from_recovery_base_for_validated_config(
        public_config: &FederationConfig,
        member_id: MemberId,
        active_session: u64,
        base: FederationConsensusRecoveryBase<'_>,
    ) -> Result<Self> {
        let allowed_members = validate_runtime_roster(
            public_config.members.keys().copied(),
            public_config.threshold_params.consensus_threshold,
            member_id,
        )?;
        match base {
            FederationConsensusRecoveryBase::Genesis => {
                let mut finalization_handler =
                    FederationAlephBftFinalizationHandler::with_allowed_members(
                        public_config.federation_id,
                        active_session,
                        0,
                        FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES,
                        allowed_members,
                    )?;
                finalization_handler.operation_config = Some(public_config.clone());
                Ok(Self {
                    data_provider: FederationAlephBftUnitDataProvider::new(
                        public_config.federation_id,
                        member_id,
                        active_session,
                    ),
                    finalization_handler,
                    journal: InMemoryFederationJournal::new(),
                    finalized_items: Vec::new(),
                    retained_finalized_canonical_bytes: 0,
                    retained_finalized_canonical_byte_prefix_sums: vec![0],
                    pending_finalization_units: BTreeMap::new(),
                    pending_finalization_operation_ids: BTreeSet::new(),
                    pending_finalization_conflict_keys: HashMap::new(),
                })
            }
            FederationConsensusRecoveryBase::Checkpoint(checkpoint) => {
                let checkpoint = checkpoint.checkpoint();
                if active_session < checkpoint.aleph_bft_session {
                    return Err(FederationAlephBftError::UnitSessionMismatch {
                        expected: checkpoint.aleph_bft_session,
                        found: active_session,
                    }
                    .into());
                }
                Self::from_verified_checkpoint_base(public_config.clone(), member_id, checkpoint)
            }
        }
    }

    /// Recover a runtime from an exact suffix proof returned by the shared verifier.
    #[must_use]
    pub fn recover_verified_suffix(verified_suffix: VerifiedFederationSuffix) -> Self {
        verified_suffix.into_runtime()
    }

    /// Construct an unverified checkpoint base for cross-crate test fixtures.
    ///
    /// Production recovery must use [`Self::recover_verified_suffix`].
    #[cfg(any(test, feature = "test"))]
    #[doc(hidden)]
    pub fn checkpoint_base_for_test(
        public_config: &FederationConfig,
        member_id: MemberId,
        checkpoint: &FederationCheckpoint,
    ) -> Result<Self> {
        validate_runtime_roster(
            public_config.members.keys().copied(),
            public_config.threshold_params.consensus_threshold,
            member_id,
        )?;
        Self::from_verified_checkpoint_base(public_config.clone(), member_id, checkpoint)
    }

    /// Reconstruct an unverified checkpoint suffix for crate-local tests.
    #[cfg(test)]
    pub(crate) fn recover_checkpoint_suffix_for_test(
        public_config: &FederationConfig,
        member_id: MemberId,
        session: u64,
        checkpoint: &FederationCheckpoint,
        journal_entries: Vec<FederationJournalEntry>,
        finalized_items: Vec<FederationAlephBftFinalizedItem>,
    ) -> Result<Self> {
        validate_runtime_roster(
            public_config.members.keys().copied(),
            public_config.threshold_params.consensus_threshold,
            member_id,
        )?;
        Self::recover_checkpoint_suffix_for_test_inner(
            public_config.clone(),
            member_id,
            session,
            checkpoint,
            journal_entries,
            finalized_items,
        )
    }

    /// Reconstruct raw genesis history for cross-crate test fixtures.
    ///
    /// Production recovery must use [`Self::recover_verified_suffix`].
    #[cfg(any(test, feature = "test"))]
    #[doc(hidden)]
    pub fn recover_finalized_items_for_test(
        public_config: &FederationConfig,
        member_id: MemberId,
        session: u64,
        finalized_items: Vec<FederationAlephBftFinalizedItem>,
    ) -> Result<Self> {
        validate_runtime_roster(
            public_config.members.keys().copied(),
            public_config.threshold_params.consensus_threshold,
            member_id,
        )?;
        Self::reconstruct_authenticated_test_history(
            public_config.clone(),
            member_id,
            session,
            finalized_items,
        )
    }

    /// Return queued plus dispatched consensus items awaiting finalization.
    #[must_use]
    pub fn pending_mempool_len(&self) -> usize {
        self.queued_len()
            .saturating_add(self.pending_finalization_len())
    }

    /// Begin a later AlephBFT session for this runtime.
    pub fn begin_aleph_bft_session(&mut self, session: u64) -> Result<()> {
        self.begin_session(session)
    }

    /// Begin a later AlephBFT session, requeuing local units that were not
    /// finalized before the previous session ended.
    pub fn begin_aleph_bft_session_requeue_pending_finalization(
        &mut self,
        session: u64,
    ) -> Result<usize> {
        self.begin_session_requeue_pending_finalization(session)
    }

    /// Queue one operation for AlephBFT unit construction.
    pub fn submit_aleph_bft_envelope(
        &mut self,
        envelope: FederationOperationEnvelope,
    ) -> Result<FederationConsensusItemAdmission> {
        self.submit_operation(envelope)
    }

    /// Queue one indivisible ordered operation group for unit construction.
    pub fn submit_aleph_bft_envelope_group(
        &mut self,
        envelopes: Vec<FederationOperationEnvelope>,
    ) -> Result<FederationConsensusItemAdmission> {
        let prepared = self.prepare_operation_group(envelopes)?;
        Ok(self.commit_prepared_operation_group(prepared))
    }

    /// Validate one operation admission without mutating the runtime.
    pub fn prepare_aleph_bft_envelope(
        &self,
        envelope: FederationOperationEnvelope,
    ) -> Result<FederationPreparedAlephBftSubmission> {
        self.prepare_operation(envelope)
    }

    /// Commit one prepared operation admission after durable persistence.
    ///
    /// The delta must come from this runtime with no intervening mutation. The
    /// caller enforces that by holding the serialized consensus mutation lock.
    pub fn commit_prepared_aleph_bft_envelope(
        &mut self,
        prepared: FederationPreparedAlephBftSubmission,
    ) -> FederationConsensusItemAdmission {
        self.commit_prepared_operation(prepared)
    }

    /// Validate an indivisible ordered operation group without mutating the runtime.
    ///
    /// Every operation is admitted together and the data provider will never
    /// split the group across AlephBFT units.
    pub fn prepare_aleph_bft_envelope_group(
        &self,
        envelopes: Vec<FederationOperationEnvelope>,
    ) -> Result<FederationPreparedAlephBftSubmissionGroup> {
        self.prepare_operation_group(envelopes)
    }

    /// Commit one prepared indivisible ordered operation group.
    ///
    /// The group must come from this runtime with no intervening mutation.
    pub fn commit_prepared_aleph_bft_envelope_group(
        &mut self,
        prepared: FederationPreparedAlephBftSubmissionGroup,
    ) -> FederationConsensusItemAdmission {
        self.commit_prepared_operation_group(prepared)
    }

    /// Queue one bounded recovery barrier for AlephBFT ordering.
    pub fn submit_aleph_bft_recovery_barrier(
        &mut self,
        barrier: FederationRecoveryBarrier,
    ) -> Result<bool> {
        self.submit_recovery_barrier(barrier)
    }

    /// Return whether a recovery barrier is queued or awaiting finality.
    #[must_use]
    pub fn has_pending_aleph_bft_recovery_barrier(&self) -> bool {
        self.has_pending_recovery_barrier()
    }

    /// Pull the next local AlephBFT unit payload from the runtime.
    pub fn next_aleph_bft_unit_payload(&mut self) -> Result<Option<FederationAlephBftUnitPayload>> {
        self.next_unit_payload()
    }

    /// Apply one externally finalized AlephBFT unit payload.
    pub fn finalize_aleph_bft_unit(
        &mut self,
        payload: FederationAlephBftUnitPayload,
    ) -> Result<Vec<FederationSubmitOperationResponse>> {
        self.finalize_unit(payload)
    }

    /// Validate one finalized unit and build its bounded delta without mutation.
    pub fn prepare_aleph_bft_finalization(
        &self,
        payload: FederationAlephBftUnitPayload,
    ) -> Result<FederationPreparedAlephBftFinalization> {
        self.prepare_finalized_unit(payload)
    }

    /// Commit one prepared finalized-unit delta after durable persistence.
    ///
    /// The delta must come from this runtime with no intervening mutation. The
    /// caller enforces that by holding the serialized consensus mutation lock.
    pub fn commit_prepared_aleph_bft_finalization(
        &mut self,
        prepared: FederationPreparedAlephBftFinalization,
    ) -> Vec<FederationSubmitOperationResponse> {
        self.commit_prepared_finalized_unit(prepared)
    }

    /// Return finalized AlephBFT items held by this runtime.
    pub fn aleph_bft_finalized_items(&self) -> Result<&[FederationAlephBftFinalizedItem]> {
        Ok(self.finalized_items())
    }

    /// Return the current AlephBFT runtime status.
    pub fn aleph_bft_status(&self) -> Result<FederationConsensusRuntimeStatus> {
        Ok(self.status())
    }

    /// Return the complete-unit recovery cursor represented by this runtime.
    pub fn aleph_bft_recovery_cursor(&self) -> Result<FederationAlephBftRecoveryCursor> {
        let status = self.aleph_bft_status()?;
        Ok(FederationAlephBftRecoveryCursor {
            session: status.session,
            next_unit_finalization_index: status.next_unit_finalization_index,
            next_unit_index_by_member: self.next_unit_index_by_member().clone(),
        })
    }
}

impl FederationConsensusRuntime {
    /// Return this member's federation ID.
    #[must_use]
    pub fn federation_id(&self) -> FederationId {
        self.status().federation_id
    }

    /// Return this member's ID.
    #[must_use]
    pub fn member_id(&self) -> MemberId {
        self.status().local_member
    }

    fn journal_mut(&mut self) -> &mut InMemoryFederationJournal {
        &mut self.journal
    }

    /// Return this member's current peer status.
    #[must_use]
    pub fn peer_status(&self) -> FederationPeerStatus {
        self.peer_status_for(self.federation_id(), self.member_id())
    }

    /// Return a catch-up request for the next local finalized item.
    #[must_use]
    pub fn catch_up_request(&self) -> FederationJournalCatchUpRequest {
        FederationJournalCatchUpRequest::new(self.journal().next_index())
            .with_known_order_digest(self.journal().latest_order_digest())
            .with_aleph_bft_next_item_index(self.next_item_index())
    }

    /// Update local application status for an ordered operation.
    pub fn update_status(
        &mut self,
        operation_id: FederationOperationId,
        status: FederationOperationStatus,
    ) -> Result<FederationJournalEntry> {
        self.journal_mut().update_status(operation_id, status)
    }

    /// Update local post-consensus application state.
    pub fn update_application_state(
        &mut self,
        operation_id: FederationOperationId,
        application: FederationApplicationState,
    ) -> Result<FederationJournalEntry> {
        self.journal_mut()
            .update_application_state(operation_id, application)
    }

    /// Update the local application state for the exact entry at `operation_index`.
    pub fn update_application_state_at_index(
        &mut self,
        operation_index: u64,
        operation_id: FederationOperationId,
        application: FederationApplicationState,
    ) -> Result<FederationJournalEntry> {
        self.journal_mut().update_application_state_at_index(
            operation_index,
            operation_id,
            application,
        )
    }
}

fn validate_runtime_roster<I>(
    member_ids: I,
    consensus_threshold: u16,
    local_member: MemberId,
) -> Result<BTreeSet<MemberId>>
where
    I: IntoIterator<Item = MemberId>,
{
    let mut members = BTreeSet::new();
    for member_id in member_ids {
        if !members.insert(member_id) {
            return Err(FederationError::DuplicateMember { member_id });
        }
    }

    let member_count =
        u16::try_from(members.len()).map_err(|_| FederationError::InvalidThresholdParams {
            members: u16::MAX,
            signature_threshold: consensus_threshold,
            consensus_threshold,
        })?;
    ThresholdParams::new(member_count, consensus_threshold, consensus_threshold)?;
    if !members.contains(&local_member) {
        return Err(FederationError::UnknownMember {
            member_id: local_member,
        });
    }

    Ok(members)
}

#[cfg(test)]
mod tests;
