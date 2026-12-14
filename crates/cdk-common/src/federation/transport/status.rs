//! Peer and local federation operator status transport payloads.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::super::{
    FederationApplicationDigest, FederationCheckpointFrontier, FederationCheckpointId,
    FederationCheckpointQuorum, FederationConsensusRuntimeStatus, FederationId,
    FederationJournalDigest, FederationMaterializedStateDigest,
    FederationMaterializedStateRowFingerprint, FederationPaymentObservationReportSummary,
    FederationWalletRecoveryStatus, InMemoryFederationJournal, MemberId, Result,
};
use super::{FederationCheckpointSummary, FEDERATION_REST_API_VERSION};

/// Signed payload used to request a peer status snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationPeerStatusRequest {
    /// Include per-row materialized state fingerprints for operator diffing.
    pub include_materialized_rows: bool,
}

impl FederationPeerStatusRequest {
    /// Request materialized-state row fingerprints in addition to status digests.
    #[must_use]
    pub const fn with_materialized_rows() -> Self {
        Self {
            include_materialized_rows: true,
        }
    }
}

/// Summary of one redacted invalid-operation alert source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationInvalidOperationAlertSummary {
    /// Redacted source category, such as `auth_token` or `client_ip`.
    pub source: String,
    /// Number of source buckets currently above the alert threshold.
    pub alerting_buckets: u64,
    /// Highest invalid-operation count among alerting buckets.
    pub max_count: u64,
    /// Count required for one bucket to alert.
    pub threshold: u64,
    /// Alert aggregation window in seconds.
    pub window_secs: u64,
}

/// Redacted local status for one active federated on-chain wallet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationOnchainWalletStatus {
    /// Non-sensitive source implementation name.
    pub source: String,
    /// Operator-declared source independence (`independent` or `shared`).
    pub source_scope: String,
    /// Stable opaque source identity; never an endpoint or credential.
    pub source_id: String,
    /// Whether this source is intentionally correlated with other members.
    pub correlated_source_warning: bool,
    /// Stable health name (`never_synced`, `healthy`, or `degraded`).
    pub health: String,
    /// Latest locally persisted BDK checkpoint height.
    pub local_tip_height: u32,
    /// Latest locally persisted BDK checkpoint hash.
    pub local_tip_hash: String,
    /// Unix time of the most recent successful synchronization.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_success_unix: Option<u64>,
    /// Saturating consecutive failure count.
    pub consecutive_failures: u32,
}

/// Detailed private federation member status used by operator tooling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationLocalStatusResponse {
    /// Private REST payload version.
    pub version: u16,
    /// Consensus-order and materialized-state status for this member.
    pub peer_status: FederationPeerStatus,
    /// Stable local synchronization state name.
    pub sync_state: String,
    /// Whether public federation operations may currently be served.
    pub sync_ready: bool,
    /// Redacted operator-facing synchronization detail.
    pub sync_message: String,
    /// Peer involved in the current synchronization state, when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_peer: Option<MemberId>,
    /// Local operation count for a lagging state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_local_operation_count: Option<u64>,
    /// Peer operation count for a lagging state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_peer_operation_count: Option<u64>,
    /// Operation count being verified after catch-up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_operation_count: Option<u64>,
    /// Operations waiting in the local AlephBFT mempool.
    pub pending_mempool_items: u64,
    /// Public requests waiting for an operation result.
    pub pending_response_waiters: u64,
    /// Cached completed operation responses.
    pub response_cache_items: u64,
    /// Total response-cache lookups.
    pub response_cache_lookups: u64,
    /// Total response-cache hits.
    pub response_cache_hits: u64,
    /// Response-cache hit rate in basis points.
    pub response_cache_hit_rate_bps: u64,
    /// Duplicate operation submissions observed locally.
    pub duplicate_submissions: u64,
    /// Duplicate submissions joined to an existing pending waiter.
    pub duplicate_pending_waiter_joins: u64,
    /// Bounded checkpoint, quorum, application-digest, and audit status.
    pub checkpoint: FederationCheckpointStatus,
    /// Payment-observation health summaries.
    pub payment_observation_reports: Vec<FederationPaymentObservationReportSummary>,
    /// Local AlephBFT runtime counters, when the runtime is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aleph_bft_status: Option<FederationConsensusRuntimeStatus>,
    /// Whether the local AlephBFT live session is active.
    pub aleph_bft_live_session_active: bool,
    /// Whether the AlephBFT network inbound queue is active.
    pub aleph_bft_network_inbound_active: bool,
    /// Optional redacted materialized-state row fingerprints.
    pub materialized_state_rows: Vec<FederationMaterializedStateRowFingerprint>,
    /// Aggregated invalid-operation alerts.
    pub invalid_operation_alerts: Vec<FederationInvalidOperationAlertSummary>,
    /// Active local federated on-chain wallet health records.
    pub onchain_wallets: Vec<FederationOnchainWalletStatus>,
    /// Redacted state-to-action recovery classification for the joint wallet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallet_recovery: Option<FederationWalletRecoveryStatus>,
    /// Redacted proposer and signing-coordinator liveness state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallet_liveness: Option<super::super::FederationWalletLivenessStatus>,
    /// Bounded accepted-state wallet diagnosis without addresses or transaction contents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallet_operator: Option<super::super::FederationWalletOperatorStatus>,
    /// Redacted operator views supplied by separately feature-gated applications.
    pub application_operators: BTreeMap<String, serde_json::Value>,
}

impl FederationLocalStatusResponse {
    /// Whether the authoritative checkpoint audit has latched a digest mismatch.
    pub const fn has_digest_alert(&self) -> bool {
        self.checkpoint.frontier.materialized_state_audit_mismatch
    }
}

/// Scalar metadata for one stored, previously verified checkpoint quorum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointQuorumSummary {
    /// Checkpoint identity and recovery cursors.
    pub checkpoint: FederationCheckpointSummary,
    /// Configured member IDs whose stored signatures form the proof.
    pub signers: Vec<MemberId>,
}

/// Oldest durable history retained for local bootstrap and backup recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationRecoveryRetentionStatus {
    /// First journal index retained durably for bootstrap.
    pub journal_from_index: u64,
    /// First finalized-item index retained durably for bootstrap.
    pub finalized_item_from_index: u64,
}

/// Redacted scalar status for the active local AlephBFT backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationAlephBftBackupStatus {
    /// Active AlephBFT session represented by this backup.
    pub session: u64,
    /// Number of persisted backup chunks.
    pub chunk_count: u64,
    /// Total persisted backup bytes.
    pub total_bytes: u64,
}

impl FederationCheckpointQuorumSummary {
    /// Build bounded status metadata from a quorum verified before persistence.
    pub fn from_stored_quorum(quorum: &FederationCheckpointQuorum) -> Result<Self> {
        let signers = quorum
            .signatures
            .iter()
            .map(|signature| signature.signer)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Ok(Self {
            checkpoint: FederationCheckpointSummary::from_checkpoint(&quorum.checkpoint)?,
            signers,
        })
    }
}

/// Bounded checkpoint status used by ordinary operator polling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCheckpointStatus {
    /// Current durable rolling digests and local audit latch.
    pub frontier: FederationCheckpointFrontier,
    /// Newest locally captured scheduled checkpoint candidate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_scheduled_checkpoint: Option<FederationCheckpointSummary>,
    /// Newest stored scheduled checkpoint quorum.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_scheduled_quorum: Option<FederationCheckpointQuorumSummary>,
    /// Newest stored recovery checkpoint quorum.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_recovery_quorum: Option<FederationCheckpointQuorumSummary>,
    /// Locally trusted checkpoint used as the recovery base.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted_checkpoint: Option<FederationCheckpointQuorumSummary>,
    /// Accepted operations after the locally trusted checkpoint.
    pub lag_from_trusted_checkpoint: u64,
    /// Oldest durable body indexes retained for supported recovery.
    #[serde(default)]
    pub retained_recovery_floor: FederationRecoveryRetentionStatus,
    /// Active-session backup size without backup contents or local paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session_backup: Option<FederationAlephBftBackupStatus>,
}

impl Default for FederationCheckpointStatus {
    fn default() -> Self {
        Self {
            frontier: FederationCheckpointFrontier::genesis(),
            latest_scheduled_checkpoint: None,
            latest_scheduled_quorum: None,
            latest_recovery_quorum: None,
            trusted_checkpoint: None,
            lag_from_trusted_checkpoint: 0,
            retained_recovery_floor: FederationRecoveryRetentionStatus::default(),
            active_session_backup: None,
        }
    }
}

/// Peer status response for federation health and catch-up checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationPeerStatus {
    /// Private REST payload version.
    pub version: u16,
    /// Federation served by this peer.
    pub federation_id: FederationId,
    /// Member ID of this peer.
    pub member_id: MemberId,
    /// Next AlephBFT finalized-item index required by this peer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aleph_bft_next_item_index: Option<u64>,
    /// Per-member next finalized unit indexes represented by this peer.
    pub aleph_bft_next_unit_index_by_member: BTreeMap<MemberId, u64>,
    /// AlephBFT session represented by this peer status.
    pub aleph_bft_session: u64,
    /// Number of accepted operations in the local journal.
    pub operation_count: u64,
    /// Highest accepted operation index, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_index: Option<u64>,
    /// Latest accepted-order digest.
    pub latest_order_digest: FederationJournalDigest,
    /// Cumulative terminal-application digest at `operation_count`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_digest: Option<FederationApplicationDigest>,
    /// Checkpoint that owns `materialized_state_digest`, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_audited_checkpoint_id: Option<FederationCheckpointId>,
    /// Digest of deterministic materialized database state, when computed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub materialized_state_digest: Option<FederationMaterializedStateDigest>,
    /// Optional member-signed wall-clock attestation used to bound consensus
    /// locktime evaluation timestamps without trusting a single member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_attestation: Option<super::super::FederationTimeAttestation>,
}

impl FederationPeerStatus {
    /// Return whether both members report the same authoritative application frontier.
    ///
    /// This deliberately ignores the AlephBFT finalized-item cursor and latest local
    /// checkpoint audit. Empty/default consensus items may advance the former without
    /// changing mint state, while honest members may have audited different unpromoted
    /// checkpoint candidates.
    #[must_use]
    pub fn has_same_application_frontier(&self, other: &Self) -> bool {
        self.federation_id == other.federation_id
            && self.operation_count == other.operation_count
            && self.latest_index == other.latest_index
            && self.latest_order_digest == other.latest_order_digest
            && self.application_digest == other.application_digest
    }

    /// Return whether both members report the same session and application frontier.
    #[must_use]
    pub fn has_same_application_state(&self, other: &Self) -> bool {
        self.aleph_bft_session == other.aleph_bft_session
            && self.has_same_application_frontier(other)
    }

    /// Return whether committed history and audit state match, ignoring active session.
    #[must_use]
    pub fn has_same_committed_history_and_audit(&self, other: &Self) -> bool {
        self.federation_id == other.federation_id
            && self.aleph_bft_next_item_index == other.aleph_bft_next_item_index
            && self.operation_count == other.operation_count
            && self.latest_index == other.latest_index
            && self.latest_order_digest == other.latest_order_digest
            && self.application_digest == other.application_digest
            && self.latest_audited_checkpoint_id == other.latest_audited_checkpoint_id
            && self.materialized_state_digest == other.materialized_state_digest
    }

    /// Create a peer status snapshot.
    #[must_use]
    pub fn new(
        federation_id: FederationId,
        member_id: MemberId,
        operation_count: u64,
        latest_index: Option<u64>,
        latest_order_digest: FederationJournalDigest,
    ) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            federation_id,
            member_id,
            aleph_bft_next_item_index: Some(0),
            aleph_bft_next_unit_index_by_member: BTreeMap::new(),
            aleph_bft_session: 0,
            operation_count,
            latest_index,
            latest_order_digest,
            application_digest: None,
            latest_audited_checkpoint_id: None,
            materialized_state_digest: None,
            time_attestation: None,
        }
    }

    /// Create a peer status snapshot with an explicit materialized-state digest.
    #[must_use]
    pub fn new_with_materialized_state_digest(
        federation_id: FederationId,
        member_id: MemberId,
        operation_count: u64,
        latest_index: Option<u64>,
        latest_order_digest: FederationJournalDigest,
        materialized_state_digest: FederationMaterializedStateDigest,
    ) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            federation_id,
            member_id,
            aleph_bft_next_item_index: Some(0),
            aleph_bft_next_unit_index_by_member: BTreeMap::new(),
            aleph_bft_session: 0,
            operation_count,
            latest_index,
            latest_order_digest,
            application_digest: None,
            latest_audited_checkpoint_id: None,
            materialized_state_digest: Some(materialized_state_digest),
            time_attestation: None,
        }
    }

    /// Attach a member-signed wall-clock attestation to this peer status.
    #[must_use]
    pub fn with_time_attestation(
        mut self,
        time_attestation: super::super::FederationTimeAttestation,
    ) -> Self {
        self.time_attestation = Some(time_attestation);
        self
    }

    /// Return this status with an explicit AlephBFT finalized-item cursor.
    #[must_use]
    pub fn with_aleph_bft_next_item_index(mut self, next_item_index: u64) -> Self {
        self.aleph_bft_next_item_index = Some(next_item_index);
        self
    }

    /// Return this status with explicit per-member finalized-unit cursors.
    #[must_use]
    pub fn with_aleph_bft_next_unit_index_by_member(
        mut self,
        next_unit_index_by_member: BTreeMap<MemberId, u64>,
    ) -> Self {
        self.aleph_bft_next_unit_index_by_member = next_unit_index_by_member;
        self
    }

    /// Return this status with an explicit AlephBFT session.
    #[must_use]
    pub fn with_aleph_bft_session(mut self, session: u64) -> Self {
        self.aleph_bft_session = session;
        self
    }

    /// Create an order-only peer status snapshot from the in-memory journal.
    ///
    /// The materialized-state digest is absent and must be supplied by an owner
    /// that can read the durable mint state before convergence comparison.
    #[must_use]
    pub fn from_journal(
        federation_id: FederationId,
        member_id: MemberId,
        journal: &InMemoryFederationJournal,
    ) -> Self {
        let latest_index = journal.next_index().checked_sub(1);
        Self::new(
            federation_id,
            member_id,
            journal.operation_count(),
            latest_index,
            journal.latest_order_digest(),
        )
    }
}
