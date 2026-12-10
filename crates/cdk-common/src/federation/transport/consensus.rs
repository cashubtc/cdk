//! Operation submission, AlephBFT network, and journal catch-up transport payloads.

use serde::{Deserialize, Serialize};

use super::super::{
    FederationAlephBftError, FederationAlephBftFinalizedItem, FederationApplicationState,
    FederationCheckpoint, FederationCheckpointError, FederationCheckpointId, FederationError,
    FederationId, FederationJournalAppendOutcome, FederationJournalDigest, FederationJournalEntry,
    FederationMaterializedStateDigest, FederationOperationEnvelope, FederationOperationId,
    FederationOperationStatus, InMemoryFederationJournal, Result,
    FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES, FEDERATION_MAX_CHECKPOINT_CATCH_UP_PAGE_BYTES,
};
use super::{ensure_rest_federation, ensure_rest_version, FEDERATION_REST_API_VERSION};

/// Request to submit an operation envelope to a federation peer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationSubmitOperationRequest {
    /// Operation envelope proposed for consensus.
    pub envelope: FederationOperationEnvelope,
}

impl FederationSubmitOperationRequest {
    /// Create an operation submit request.
    #[must_use]
    pub fn new(envelope: FederationOperationEnvelope) -> Self {
        Self { envelope }
    }

    /// Compute the submitted operation ID.
    pub fn operation_id(&self) -> super::Result<FederationOperationId> {
        self.envelope.operation_id()
    }

    /// Reject this submit request if its operation envelope exceeds the default consensus limit.
    pub fn ensure_admissible_size(&self) -> super::Result<usize> {
        self.envelope.ensure_admissible_size()
    }
}

/// Response to an operation submit request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationSubmitOperationResponse {
    /// Submitted operation ID.
    pub operation_id: FederationOperationId,
    /// Journal append result.
    pub outcome: FederationJournalAppendOutcome,
}

impl FederationSubmitOperationResponse {
    /// Create a submit response from a journal append outcome.
    #[must_use]
    pub fn from_outcome(outcome: FederationJournalAppendOutcome) -> Self {
        Self {
            operation_id: outcome.entry().operation_id,
            outcome,
        }
    }

    /// Verify this response matches the operation that was submitted.
    pub fn validate(&self, expected_operation_id: FederationOperationId) -> Result<()> {
        if self.operation_id != expected_operation_id {
            return Err(FederationError::SubmitOperationResponseMismatch {
                expected: expected_operation_id,
                found: self.operation_id,
            });
        }

        let outcome_operation_id = self.outcome.entry().operation_id;
        if outcome_operation_id != self.operation_id {
            return Err(FederationError::SubmitOperationResponseMismatch {
                expected: self.operation_id,
                found: outcome_operation_id,
            });
        }

        let outcome_envelope_operation_id = self.outcome.entry().envelope.operation_id()?;
        if outcome_envelope_operation_id != outcome_operation_id {
            return Err(FederationError::SubmitOperationResponseMismatch {
                expected: outcome_operation_id,
                found: outcome_envelope_operation_id,
            });
        }

        Ok(())
    }

    /// Reject terminal non-accepted consensus outcomes before callers read applied state.
    pub fn ensure_accepted(&self) -> Result<()> {
        match self.outcome.entry().status() {
            FederationOperationStatus::Accepted | FederationOperationStatus::Applied => Ok(()),
            FederationOperationStatus::Rejected | FederationOperationStatus::Failed => {
                Err(FederationError::RejectedOperation {
                    operation_id: self.operation_id,
                    status: self.outcome.entry().status(),
                })
            }
        }
    }
}

/// Signed control request that wakes one idle AlephBFT live session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationAlephBftActivityRequest {
    /// AlephBFT session containing the newly admitted operation.
    pub session_id: u64,
    /// Operation whose admission requires the federation to resume unit creation.
    pub operation_id: FederationOperationId,
}

impl FederationAlephBftActivityRequest {
    /// Create an operation-bound activity request.
    #[must_use]
    pub const fn new(session_id: u64, operation_id: FederationOperationId) -> Self {
        Self {
            session_id,
            operation_id,
        }
    }
}

/// Response acknowledging one authenticated AlephBFT activity request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationAlephBftActivityResponse {
    /// Private REST payload version.
    pub version: u16,
    /// Federation addressed by this response.
    pub federation_id: FederationId,
    /// AlephBFT session that was woken.
    pub session_id: u64,
    /// Operation bound to the accepted activity request.
    pub operation_id: FederationOperationId,
}

impl FederationAlephBftActivityResponse {
    /// Create an accepted activity response.
    #[must_use]
    pub const fn new(
        federation_id: FederationId,
        session_id: u64,
        operation_id: FederationOperationId,
    ) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            federation_id,
            session_id,
            operation_id,
        }
    }

    /// Verify this response belongs to the expected activity request.
    pub fn validate(
        &self,
        expected_federation_id: FederationId,
        expected_session_id: u64,
        expected_operation_id: FederationOperationId,
    ) -> Result<()> {
        ensure_rest_version(self.version)?;
        ensure_rest_federation(expected_federation_id, self.federation_id)?;
        if self.session_id != expected_session_id {
            return Err(FederationAlephBftError::UnitSessionMismatch {
                expected: expected_session_id,
                found: self.session_id,
            }
            .into());
        }
        if self.operation_id != expected_operation_id {
            return Err(FederationAlephBftError::ActivityOperationMismatch {
                expected: expected_operation_id,
                found: self.operation_id,
            }
            .into());
        }

        Ok(())
    }
}

/// Request to deliver one opaque AlephBFT network message to a federation peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationAlephBftNetworkMessageRequest {
    /// AlephBFT session this message belongs to.
    pub session_id: u64,
    /// SCALE-encoded upstream AlephBFT network message as hex.
    pub encoded_message: String,
}

impl FederationAlephBftNetworkMessageRequest {
    /// Create an AlephBFT network-message request.
    #[must_use]
    pub fn new(session_id: u64, encoded_message: Vec<u8>) -> Self {
        Self {
            session_id,
            encoded_message: crate::util::hex::encode(encoded_message),
        }
    }

    /// Decode the SCALE-encoded AlephBFT network message bytes.
    pub fn message_bytes(&self) -> Result<Vec<u8>> {
        Ok(crate::util::hex::decode(&self.encoded_message)?)
    }

    /// Reject this request if the encoded message is malformed or too large.
    pub fn ensure_admissible_size(&self) -> Result<usize> {
        let bytes = self.message_bytes()?;
        let actual = bytes.len();
        if actual > FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES {
            return Err(FederationError::too_large(
                "consensus item",
                actual,
                FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES,
            ));
        }

        Ok(actual)
    }
}

/// Response to an opaque AlephBFT network-message delivery request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationAlephBftNetworkMessageResponse {
    /// Private REST payload version.
    pub version: u16,
    /// Federation addressed by this response.
    pub federation_id: FederationId,
    /// AlephBFT session that accepted the message.
    pub session_id: u64,
}

impl FederationAlephBftNetworkMessageResponse {
    /// Create a response for an accepted AlephBFT network message.
    #[must_use]
    pub fn new(federation_id: FederationId, session_id: u64) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            federation_id,
            session_id,
        }
    }

    /// Verify this response belongs to the expected federation and session.
    pub fn validate(
        &self,
        expected_federation_id: FederationId,
        expected_session_id: u64,
    ) -> Result<()> {
        ensure_rest_version(self.version)?;
        ensure_rest_federation(expected_federation_id, self.federation_id)?;
        if self.session_id != expected_session_id {
            return Err(FederationAlephBftError::UnitSessionMismatch {
                expected: expected_session_id,
                found: self.session_id,
            }
            .into());
        }

        Ok(())
    }
}

/// Maximum number of opaque AlephBFT network messages carried in one batch request.
pub const FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_MESSAGES: usize = 128;

/// Maximum total decoded SCALE bytes carried in one AlephBFT network-message batch request.
pub const FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_BYTES: usize =
    FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES;

/// Maximum JSON request body accepted by the batched AlephBFT network-message route.
pub const FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_REQUEST_BYTES: usize =
    FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_BYTES * 2 + 64 * 1024;

/// Request to deliver a batch of opaque AlephBFT network messages to a federation peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationAlephBftNetworkMessageBatchRequest {
    /// AlephBFT session these messages belong to.
    pub session_id: u64,
    /// SCALE-encoded upstream AlephBFT network messages as hex, in delivery order.
    pub encoded_messages: Vec<String>,
}

impl FederationAlephBftNetworkMessageBatchRequest {
    /// Create a batched AlephBFT network-message request from raw SCALE payloads.
    #[must_use]
    pub fn new(session_id: u64, encoded_messages: Vec<Vec<u8>>) -> Self {
        Self {
            session_id,
            encoded_messages: encoded_messages
                .into_iter()
                .map(crate::util::hex::encode)
                .collect(),
        }
    }

    /// Create a batched AlephBFT network-message request from pre-encoded hex strings.
    #[must_use]
    pub fn from_encoded_hex(session_id: u64, encoded_messages: Vec<String>) -> Self {
        Self {
            session_id,
            encoded_messages,
        }
    }

    /// Decode and validate all SCALE-encoded AlephBFT network messages in this batch.
    pub fn decoded_messages(&self) -> Result<Vec<Vec<u8>>> {
        if self.encoded_messages.is_empty() {
            return Err(FederationAlephBftError::InvalidNetworkMessage {
                reason: "AlephBFT network-message batch must not be empty",
            }
            .into());
        }
        if self.encoded_messages.len() > FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_MESSAGES {
            return Err(FederationAlephBftError::InvalidNetworkMessage {
                reason: "AlephBFT network-message batch exceeds message limit",
            }
            .into());
        }

        let mut decoded = Vec::with_capacity(self.encoded_messages.len());
        let mut total_bytes = 0usize;
        for encoded in &self.encoded_messages {
            let bytes = crate::util::hex::decode(encoded)?;
            let actual = bytes.len();
            if actual > FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES {
                return Err(FederationError::too_large(
                    "consensus item",
                    actual,
                    FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES,
                ));
            }
            total_bytes = total_bytes.saturating_add(actual);
            if total_bytes > FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_BYTES {
                return Err(FederationError::too_large(
                    "consensus item",
                    total_bytes,
                    FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_BYTES,
                ));
            }
            decoded.push(bytes);
        }

        Ok(decoded)
    }

    /// Reject this batch request if empty, malformed, or over the bounded message/byte caps.
    pub fn ensure_admissible_size(&self) -> Result<usize> {
        let messages = self.decoded_messages()?;
        Ok(messages.iter().map(Vec::len).sum())
    }
}

/// Response to a batched opaque AlephBFT network-message delivery request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationAlephBftNetworkMessageBatchResponse {
    /// Private REST payload version.
    pub version: u16,
    /// Federation addressed by this response.
    pub federation_id: FederationId,
    /// AlephBFT session that accepted the batch.
    pub session_id: u64,
    /// Number of messages accepted from the batch.
    pub accepted_count: usize,
}

impl FederationAlephBftNetworkMessageBatchResponse {
    /// Create a response for an accepted batch of AlephBFT network messages.
    #[must_use]
    pub fn new(federation_id: FederationId, session_id: u64, accepted_count: usize) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            federation_id,
            session_id,
            accepted_count,
        }
    }

    /// Verify this response belongs to the expected federation, session, and batch size.
    pub fn validate(
        &self,
        expected_federation_id: FederationId,
        expected_session_id: u64,
        expected_accepted_count: usize,
    ) -> Result<()> {
        ensure_rest_version(self.version)?;
        ensure_rest_federation(expected_federation_id, self.federation_id)?;
        if self.session_id != expected_session_id {
            return Err(FederationAlephBftError::UnitSessionMismatch {
                expected: expected_session_id,
                found: self.session_id,
            }
            .into());
        }
        if self.accepted_count != expected_accepted_count {
            return Err(FederationAlephBftError::InvalidNetworkMessage {
                reason: "AlephBFT network-message batch accepted count mismatch",
            }
            .into());
        }

        Ok(())
    }
}

/// Request journal entries starting at the next missing index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationJournalCatchUpRequest {
    /// First missing zero-based journal index.
    pub next_index: u64,
    /// Stored quorum checkpoint that bounds this catch-up page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_checkpoint_id: Option<FederationCheckpointId>,
    /// Optional maximum entries to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u16>,
    /// Optional digest the requester has after `next_index - 1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_order_digest: Option<FederationJournalDigest>,
    /// Next missing AlephBFT finalized-item index for AlephBFT catch-up.
    pub aleph_bft_next_item_index: u64,
}

impl FederationJournalCatchUpRequest {
    /// Create a catch-up request from a next missing index.
    #[must_use]
    pub fn new(next_index: u64) -> Self {
        Self {
            next_index,
            target_checkpoint_id: None,
            limit: None,
            known_order_digest: None,
            aleph_bft_next_item_index: 0,
        }
    }

    /// Bound the returned bodies to one already fetched quorum checkpoint.
    #[must_use]
    pub fn with_target_checkpoint(mut self, checkpoint_id: FederationCheckpointId) -> Self {
        self.target_checkpoint_id = Some(checkpoint_id);
        self
    }

    /// Set an optional entry limit.
    #[must_use]
    pub fn with_limit(mut self, limit: u16) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Set the requester's known order digest.
    #[must_use]
    pub fn with_known_order_digest(mut self, digest: FederationJournalDigest) -> Self {
        self.known_order_digest = Some(digest);
        self
    }

    /// Set the requester's next missing AlephBFT finalized-item index.
    #[must_use]
    pub fn with_aleph_bft_next_item_index(mut self, next_item_index: u64) -> Self {
        self.aleph_bft_next_item_index = next_item_index;
        self
    }

    /// Return the bounded limit to apply to a response.
    #[must_use]
    pub fn effective_limit(&self, default_limit: u16, max_limit: u16) -> usize {
        let requested = self.limit.unwrap_or(default_limit).min(max_limit);
        usize::from(requested)
    }
}

/// Compact operation commitment and post-consensus application metadata for catch-up.
///
/// The finalized AlephBFT items in a catch-up response are the authoritative
/// replayable history. This projection deliberately does not duplicate the
/// operation envelope, conflict keys, or consensus evidence that replay derives
/// from those finalized items.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationCatchUpOperation {
    /// Zero-based accepted-operation index.
    pub index: u64,
    /// Stable operation ID committed by the accepted-order digest chain.
    pub operation_id: FederationOperationId,
    /// Digest before this operation was appended.
    pub previous_order_digest: FederationJournalDigest,
    /// Digest after this operation was appended.
    pub order_digest: FederationJournalDigest,
    /// Local post-consensus application state reported by the serving member.
    pub application: FederationApplicationState,
}

impl From<&FederationJournalEntry> for FederationCatchUpOperation {
    fn from(entry: &FederationJournalEntry) -> Self {
        Self {
            index: entry.index,
            operation_id: entry.operation_id,
            previous_order_digest: entry.previous_order_digest,
            order_digest: entry.order_digest,
            application: entry.application.clone(),
        }
    }
}

impl FederationCatchUpOperation {
    /// Validate one compact peer projection against its canonical journal entry.
    pub fn ensure_matches_journal_entry(&self, entry: &FederationJournalEntry) -> Result<()> {
        if entry.index != self.index {
            return Err(FederationError::CatchUpIndexMismatch {
                expected: entry.index,
                found: self.index,
            });
        }
        if entry.operation_id != self.operation_id {
            return Err(FederationError::CatchUpOperationIdMismatch {
                index: self.index,
                expected: entry.operation_id,
                found: self.operation_id,
            });
        }
        if entry.previous_order_digest != self.previous_order_digest {
            return Err(FederationError::CatchUpDigestMismatch {
                index: self.index,
                expected: entry.previous_order_digest,
                found: self.previous_order_digest,
            });
        }
        if entry.order_digest != self.order_digest {
            return Err(FederationError::CatchUpDigestMismatch {
                index: self.index.saturating_add(1),
                expected: entry.order_digest,
                found: self.order_digest,
            });
        }
        if entry.application.is_terminal()
            && self.application.is_terminal()
            && entry.application != self.application
        {
            return Err(FederationAlephBftError::RecoveryOperationMismatch {
                reason: "catch-up application outcome mismatch",
                operation_id: self.operation_id,
            }
            .into());
        }
        Ok(())
    }
}

/// Catch-up response containing finalized history and compact application metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationJournalCatchUpResponse {
    /// Private REST payload version.
    pub version: u16,
    /// Federation served by this peer.
    pub federation_id: FederationId,
    /// First requested index.
    pub from_index: u64,
    /// Exact quorum checkpoint that bounded this page, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_checkpoint_id: Option<FederationCheckpointId>,
    /// Compact operation commitments returned in ascending order.
    pub entries: Vec<FederationCatchUpOperation>,
    /// Highest local operation index, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_index: Option<u64>,
    /// Latest local accepted-order digest.
    pub latest_order_digest: FederationJournalDigest,
    /// Latest local materialized-state digest.
    pub materialized_state_digest: FederationMaterializedStateDigest,
    /// First requested AlephBFT finalized-item index.
    pub aleph_bft_from_item_index: u64,
    /// AlephBFT finalized items returned for exact adapter replay.
    pub aleph_bft_finalized_items: Vec<FederationAlephBftFinalizedItem>,
    /// Whether all requested AlephBFT finalized items were returned.
    pub aleph_bft_finalized_items_complete: bool,
    /// Whether the peer returned all entries currently available from `from_index`.
    pub complete: bool,
}

impl FederationJournalCatchUpResponse {
    /// Return the exact JSON bytes used on the private federation transport.
    pub fn encoded_size(&self) -> Result<usize> {
        Ok(serde_json::to_vec(self)?.len())
    }

    /// Reject a catch-up page above the fixed protocol response limit.
    pub fn ensure_within_checkpoint_page_limit(&self) -> Result<usize> {
        let actual = self.encoded_size()?;
        if actual > FEDERATION_MAX_CHECKPOINT_CATCH_UP_PAGE_BYTES {
            return Err(FederationCheckpointError::CatchUpTooLarge {
                resource: "page",
                actual: actual as u64,
                max: FEDERATION_MAX_CHECKPOINT_CATCH_UP_PAGE_BYTES as u64,
            }
            .into());
        }
        Ok(actual)
    }

    /// Validate the contiguous operation commitments carried by this page.
    pub fn validate_entries(&self) -> Result<()> {
        let mut expected_index = self.from_index;
        let mut expected_previous = self
            .entries
            .first()
            .map_or(self.latest_order_digest, |entry| {
                entry.previous_order_digest
            });
        for entry in &self.entries {
            if entry.index != expected_index {
                return Err(FederationError::CatchUpIndexMismatch {
                    expected: expected_index,
                    found: entry.index,
                });
            }
            if entry.previous_order_digest != expected_previous {
                return Err(FederationError::CatchUpDigestMismatch {
                    index: entry.index,
                    expected: expected_previous,
                    found: entry.previous_order_digest,
                });
            }
            let expected_order_digest = entry
                .previous_order_digest
                .append(entry.index, entry.operation_id);
            if entry.order_digest != expected_order_digest {
                return Err(FederationError::CatchUpDigestMismatch {
                    index: entry.index.saturating_add(1),
                    expected: expected_order_digest,
                    found: entry.order_digest,
                });
            }
            expected_previous = entry.order_digest;
            expected_index = expected_index.saturating_add(1);
        }
        Ok(())
    }

    /// Create a compact catch-up response from an in-memory journal.
    #[must_use]
    pub fn from_journal(
        federation_id: FederationId,
        journal: &InMemoryFederationJournal,
        materialized_state_digest: FederationMaterializedStateDigest,
        request: &FederationJournalCatchUpRequest,
        default_limit: u16,
        max_limit: u16,
    ) -> Self {
        let mut entries = journal
            .entries_from(request.next_index)
            .iter()
            .map(FederationCatchUpOperation::from)
            .collect::<Vec<_>>();
        let limit = request.effective_limit(default_limit, max_limit);
        let complete = entries.len() <= limit;
        entries.truncate(limit);
        Self {
            version: FEDERATION_REST_API_VERSION,
            federation_id,
            from_index: request.next_index,
            target_checkpoint_id: request.target_checkpoint_id,
            entries,
            latest_index: journal.next_index().checked_sub(1),
            latest_order_digest: journal.latest_order_digest(),
            materialized_state_digest,
            aleph_bft_from_item_index: request.aleph_bft_next_item_index,
            aleph_bft_finalized_items: Vec::new(),
            aleph_bft_finalized_items_complete: true,
            complete,
        }
    }

    /// Bind this response to an exact checkpoint and discard journal bodies beyond it.
    pub fn bound_to_checkpoint(mut self, checkpoint: &FederationCheckpoint) -> Result<Self> {
        let checkpoint_id = checkpoint.id()?;
        if self.target_checkpoint_id != Some(checkpoint_id) {
            return Err(FederationCheckpointError::Invalid {
                reason: "catch-up target checkpoint binding mismatch",
            }
            .into());
        }
        let remaining = checkpoint
            .journal_next_index
            .checked_sub(self.from_index)
            .ok_or(FederationCheckpointError::Invalid {
                reason: "catch-up journal cursor is ahead of target checkpoint",
            })?;
        let remaining =
            usize::try_from(remaining).map_err(|_| FederationCheckpointError::Invalid {
                reason: "catch-up checkpoint range does not fit in memory",
            })?;
        self.entries.truncate(remaining);
        self.latest_index = checkpoint.journal_next_index.checked_sub(1);
        self.latest_order_digest = checkpoint.journal_order_digest;
        self.materialized_state_digest = checkpoint.materialized_state_digest;
        self.complete = self.entries.len() == remaining;
        Ok(self)
    }

    /// Validate that this page is bounded by the supplied quorum checkpoint.
    pub fn validate_checkpoint_binding(&self, checkpoint: &FederationCheckpoint) -> Result<()> {
        self.validate_entries()?;
        let checkpoint_id = checkpoint.id()?;
        if self.target_checkpoint_id != Some(checkpoint_id)
            || self.federation_id != checkpoint.federation_id
            || self.latest_index != checkpoint.journal_next_index.checked_sub(1)
            || self.latest_order_digest != checkpoint.journal_order_digest
            || self.materialized_state_digest != checkpoint.materialized_state_digest
        {
            return Err(FederationCheckpointError::Invalid {
                reason: "catch-up response does not match its target checkpoint",
            }
            .into());
        }
        let returned_next_index = self
            .from_index
            .checked_add(self.entries.len() as u64)
            .ok_or(FederationCheckpointError::Invalid {
                reason: "catch-up journal cursor overflow",
            })?;
        if returned_next_index > checkpoint.journal_next_index
            || self.complete != (returned_next_index == checkpoint.journal_next_index)
        {
            return Err(FederationCheckpointError::Invalid {
                reason: "catch-up response crosses or misstates its checkpoint boundary",
            }
            .into());
        }
        let mut expected_finalized_index = self.aleph_bft_from_item_index;
        for item in &self.aleph_bft_finalized_items {
            if item.accepted_item_index != expected_finalized_index {
                return Err(FederationCheckpointError::Invalid {
                    reason: "catch-up finalized items are not contiguous",
                }
                .into());
            }
            expected_finalized_index = expected_finalized_index.checked_add(1).ok_or({
                FederationCheckpointError::Invalid {
                    reason: "catch-up finalized-item cursor overflow",
                }
            })?;
        }
        if expected_finalized_index > checkpoint.finalized_next_item_index
            || self.aleph_bft_finalized_items_complete
                != (expected_finalized_index == checkpoint.finalized_next_item_index)
        {
            return Err(FederationCheckpointError::Invalid {
                reason: "catch-up finalized page crosses or misstates its checkpoint boundary",
            }
            .into());
        }
        Ok(())
    }

    /// Attach AlephBFT finalized items for adapter replay catch-up.
    #[must_use]
    pub fn with_aleph_bft_finalized_items(
        mut self,
        finalized_items: Vec<FederationAlephBftFinalizedItem>,
        complete: bool,
    ) -> Self {
        self.aleph_bft_finalized_items = finalized_items;
        self.aleph_bft_finalized_items_complete = complete;
        self
    }
}
