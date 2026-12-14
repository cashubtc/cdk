//! Deterministic federation journal.
//!
//! This in-memory journal models consensus-accepted operation order, duplicate
//! handling, conflict detection, status updates, order digests, and catch-up
//! ranges. Durable storage backends persist the same entry shape.

use core::fmt;
use std::collections::{BTreeMap, HashMap};

use bitcoin::hashes::sha256::Hash as Sha256Hash;
use bitcoin::hashes::Hash;
use serde::{Deserialize, Serialize};

use super::canonical::append_hash_bytes;
use super::canonical::impl_fixed_bytes;
use super::{
    federation_operation_guards_session, FederatedKeyset, FederationCheckpointError,
    FederationError, FederationOperation, FederationOperationConflictKey,
    FederationOperationEnvelope, FederationOperationId, MemberId, Result,
};
use crate::error::ErrorResponse;
use crate::PublicKey;

const FEDERATION_JOURNAL_GENESIS_VERSION: &[u8] = b"cdk-federation-journal-genesis-v1";
const FEDERATION_JOURNAL_ENTRY_VERSION: &[u8] = b"cdk-federation-journal-entry-v1";
const FEDERATION_MATERIALIZED_STATE_GENESIS_VERSION: &[u8] = b"cdk-federation-state-genesis-v1";
const FEDERATION_MATERIALIZED_STATE_ROW_VERSION: &[u8] =
    b"cdk-federation-materialized-state-row-v1";
const FEDERATION_MATERIALIZED_STATE_ROW_KEY_FINGERPRINT_VERSION: &[u8] =
    b"cdk-federation-materialized-state-row-key-fingerprint-v1";
const FEDERATION_MATERIALIZED_STATE_ROW_FINGERPRINT_VERSION: &[u8] =
    b"cdk-federation-materialized-state-row-fingerprint-v1";

/// Digest of the accepted federation operation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FederationJournalDigest([u8; 32]);

impl_fixed_bytes!(FederationJournalDigest, 32, "federation journal digest");

impl FederationJournalDigest {
    /// Return the empty-journal digest.
    #[must_use]
    pub fn genesis() -> Self {
        Self(Sha256Hash::hash(FEDERATION_JOURNAL_GENESIS_VERSION).to_byte_array())
    }

    pub(crate) fn append(self, index: u64, operation_id: FederationOperationId) -> Self {
        let mut transcript = Vec::new();
        append_hash_bytes(&mut transcript, FEDERATION_JOURNAL_ENTRY_VERSION);
        append_hash_bytes(&mut transcript, &self.to_bytes());
        transcript.extend_from_slice(&index.to_be_bytes());
        append_hash_bytes(&mut transcript, &operation_id.to_bytes());
        Self(Sha256Hash::hash(&transcript).to_byte_array())
    }
}

/// Digest of the deterministic materialized federation database state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FederationMaterializedStateDigest([u8; 32]);

impl_fixed_bytes!(
    FederationMaterializedStateDigest,
    32,
    "federation materialized-state digest"
);

impl FederationMaterializedStateDigest {
    /// Return the empty materialized-state digest.
    #[must_use]
    pub fn genesis() -> Self {
        Self(Sha256Hash::hash(FEDERATION_MATERIALIZED_STATE_GENESIS_VERSION).to_byte_array())
    }

    /// Fold one canonical materialized-state row into this rolling digest.
    pub fn append_materialized_row(self, row: &FederationMaterializedStateRow) -> Result<Self> {
        let row = serde_json::to_vec(row)?;
        let mut transcript = Vec::new();
        append_hash_bytes(&mut transcript, FEDERATION_MATERIALIZED_STATE_ROW_VERSION);
        append_hash_bytes(&mut transcript, &self.to_bytes());
        append_hash_bytes(&mut transcript, &row);
        Ok(Self(Sha256Hash::hash(&transcript).to_byte_array()))
    }
}

/// One deterministic row included in a materialized federation state digest.
///
/// The row intentionally stores string fields instead of backend-specific Rust
/// structs. Database adapters can map mint quotes, melt quotes, proof states,
/// and blind signatures into this stable shape without making the digest depend
/// on SQL column order or debug formatting.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FederationMaterializedStateRow {
    /// Logical table or state collection name.
    pub table: String,
    /// Stable row key inside the table.
    pub key: String,
    /// Deterministic row fields as string values.
    pub fields: BTreeMap<String, String>,
}

impl FederationMaterializedStateRow {
    /// Create a materialized state row.
    pub fn new<T, K>(table: T, key: K) -> Self
    where
        T: Into<String>,
        K: Into<String>,
    {
        Self {
            table: table.into(),
            key: key.into(),
            fields: BTreeMap::new(),
        }
    }

    /// Add one deterministic field and return the row.
    #[must_use]
    pub fn with_field<N, V>(mut self, name: N, value: V) -> Self
    where
        N: Into<String>,
        V: Into<String>,
    {
        self.insert_field(name, value);
        self
    }

    /// Insert or replace one deterministic field.
    pub fn insert_field<N, V>(&mut self, name: N, value: V)
    where
        N: Into<String>,
        V: Into<String>,
    {
        self.fields.insert(name.into(), value.into());
    }

    /// Return a compact fingerprint for operator-side row diffing.
    ///
    /// The fingerprint exposes the logical table name plus digests of the row
    /// key and the complete row. It intentionally does not expose the key or
    /// field values, because those may contain invoices, payment proofs, proof
    /// identifiers, or blinded messages.
    pub fn fingerprint(&self) -> Result<FederationMaterializedStateRowFingerprint> {
        let mut key_transcript = Vec::new();
        append_hash_bytes(
            &mut key_transcript,
            FEDERATION_MATERIALIZED_STATE_ROW_KEY_FINGERPRINT_VERSION,
        );
        append_hash_bytes(&mut key_transcript, self.table.as_bytes());
        append_hash_bytes(&mut key_transcript, self.key.as_bytes());

        let row = serde_json::to_vec(self)?;
        let mut row_transcript = Vec::new();
        append_hash_bytes(
            &mut row_transcript,
            FEDERATION_MATERIALIZED_STATE_ROW_FINGERPRINT_VERSION,
        );
        append_hash_bytes(&mut row_transcript, &row);

        Ok(FederationMaterializedStateRowFingerprint {
            table: self.table.clone(),
            key_digest: FederationMaterializedStateDigest::from_bytes(
                Sha256Hash::hash(&key_transcript).to_byte_array(),
            ),
            row_digest: FederationMaterializedStateDigest::from_bytes(
                Sha256Hash::hash(&row_transcript).to_byte_array(),
            ),
        })
    }
}

/// Redacted fingerprint for one materialized-state row.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FederationMaterializedStateRowFingerprint {
    /// Logical table or state collection name.
    pub table: String,
    /// Digest of the row table and key.
    pub key_digest: FederationMaterializedStateDigest,
    /// Digest of the complete deterministic row.
    pub row_digest: FederationMaterializedStateDigest,
}

/// Deterministic materialized-state snapshot used for federation convergence checks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederationMaterializedStateSnapshot {
    rows: Vec<FederationMaterializedStateRow>,
}

impl FederationMaterializedStateSnapshot {
    /// Create an empty materialized-state snapshot.
    #[must_use]
    pub fn new() -> Self {
        Self { rows: Vec::new() }
    }

    /// Create a snapshot from rows. Rows are sorted during digest calculation.
    #[must_use]
    pub fn from_rows<I>(rows: I) -> Self
    where
        I: IntoIterator<Item = FederationMaterializedStateRow>,
    {
        Self {
            rows: rows.into_iter().collect(),
        }
    }

    /// Add one row to the snapshot.
    pub fn push(&mut self, row: FederationMaterializedStateRow) {
        self.rows.push(row);
    }

    /// Return snapshot rows in insertion order.
    #[must_use]
    pub fn rows(&self) -> &[FederationMaterializedStateRow] {
        &self.rows
    }

    /// Return compact fingerprints for all rows in deterministic order.
    pub fn row_fingerprints(&self) -> Result<Vec<FederationMaterializedStateRowFingerprint>> {
        let mut rows = self.rows.clone();
        rows.sort();
        rows.iter()
            .map(FederationMaterializedStateRow::fingerprint)
            .collect()
    }

    /// Compute a deterministic digest over all materialized rows.
    ///
    /// Rows are sorted by table, key, and field content before hashing, so
    /// backend iteration order cannot affect the digest. Duplicate rows remain
    /// visible to the digest because every sorted row is appended.
    pub fn digest(&self) -> Result<FederationMaterializedStateDigest> {
        let mut rows = self.rows.clone();
        rows.sort();
        let mut digest = FederationMaterializedStateDigest::genesis();
        for row in &rows {
            digest = digest.append_materialized_row(row)?;
        }
        Ok(digest)
    }
}

/// One consensus-authoritative SQL row key discovered when an operation is applied.
///
/// These keys are persisted transactionally with the operation's business
/// writes and terminal application state. Full-state audits enumerate this
/// compact registry and the referenced current rows instead of replaying the
/// historical operation journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FederationMaterializedStateKey {
    /// Mint quote identified by its public quote ID.
    MintQuote {
        /// Quote ID.
        quote: String,
    },
    /// Melt quote identified by its public quote ID.
    MeltQuote {
        /// Quote ID.
        quote: String,
    },
    /// Completed value operation identified by its federation operation ID.
    CompletedOperation,
    /// Durable proof state identified by the proof's public Y.
    ProofState {
        /// Proof Y.
        y: PublicKey,
    },
    /// Aggregate blind signature identified by its blinded message.
    BlindSignature {
        /// Blinded message.
        blinded_message: PublicKey,
    },
    /// Applied public keyset rotation, including its complete deterministic payload.
    KeysetRotation {
        /// Rotated federated keyset.
        keyset: FederatedKeyset,
    },
    /// Application-owned materialized row identified by opaque canonical keys.
    Application {
        /// Registered application that owns the row.
        application_id: super::FederationFrostApplicationId,
        /// Stable application-owned collection.
        collection: String,
        /// Stable key within the collection.
        key: String,
    },
}

/// Storage kind of a materialized-state key, the registry's leading key
/// column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FederationMaterializedStateKind {
    /// Mint quotes.
    MintQuote,
    /// Melt quotes.
    MeltQuote,
    /// Completed value operations.
    CompletedOperation,
    /// Proof states.
    ProofState,
    /// Aggregate blind signatures.
    BlindSignature,
    /// Applied keyset rotations.
    KeysetRotation,
    /// Application-owned rows.
    Application,
}

impl FederationMaterializedStateKind {
    /// Stable storage kind label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::MintQuote => "mint_quote",
            Self::MeltQuote => "melt_quote",
            Self::CompletedOperation => "completed_operation",
            Self::ProofState => "proof_state",
            Self::BlindSignature => "blind_signature",
            Self::KeysetRotation => "keyset_rotation",
            Self::Application => "application",
        }
    }
}

impl FederationMaterializedStateKey {
    /// Storage kind of this key.
    #[must_use]
    pub const fn kind(&self) -> FederationMaterializedStateKind {
        match self {
            Self::MintQuote { .. } => FederationMaterializedStateKind::MintQuote,
            Self::MeltQuote { .. } => FederationMaterializedStateKind::MeltQuote,
            Self::CompletedOperation => FederationMaterializedStateKind::CompletedOperation,
            Self::ProofState { .. } => FederationMaterializedStateKind::ProofState,
            Self::BlindSignature { .. } => FederationMaterializedStateKind::BlindSignature,
            Self::KeysetRotation { .. } => FederationMaterializedStateKind::KeysetRotation,
            Self::Application { .. } => FederationMaterializedStateKind::Application,
        }
    }

    /// Stable storage kind label.
    #[must_use]
    pub const fn kind_label(&self) -> &'static str {
        self.kind().label()
    }

    /// Stable logical row key within this storage kind.
    #[must_use]
    pub fn row_key(&self, operation_id: FederationOperationId) -> String {
        match self {
            Self::MintQuote { quote } | Self::MeltQuote { quote } => quote.clone(),
            Self::CompletedOperation => operation_id.to_string(),
            Self::ProofState { y } => y.to_hex(),
            Self::BlindSignature { blinded_message } => blinded_message.to_hex(),
            Self::KeysetRotation { keyset } => keyset.id.to_string(),
            Self::Application {
                application_id,
                collection,
                key,
            } => {
                let key = if key == super::FEDERATION_APPLICATION_OPERATION_ID_STATE_KEY {
                    operation_id.to_string()
                } else {
                    key.clone()
                };
                format!("{application_id}:{collection}:{key}")
            }
        }
    }
}

/// Durable reference to one consensus-authoritative materialized row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationMaterializedStateKeyRecord {
    /// Accepted-operation index that most recently wrote this logical row.
    pub operation_index: u64,
    /// Accepted operation that most recently wrote this logical row.
    pub operation_id: FederationOperationId,
    /// Typed logical row key or applied config transition.
    pub key: FederationMaterializedStateKey,
}

impl FederationMaterializedStateKeyRecord {
    /// Stable storage kind label.
    #[must_use]
    pub fn kind_label(&self) -> &str {
        self.key.kind_label()
    }

    /// Stable logical row key within this storage kind.
    #[must_use]
    pub fn row_key(&self) -> String {
        self.key.row_key(self.operation_id)
    }
}

/// Local application status for an accepted operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationOperationStatus {
    /// Operation has been accepted into the consensus order.
    Accepted,
    /// Local member applied the operation successfully.
    Applied,
    /// Local member rejected the operation during deterministic validation.
    Rejected,
    /// Local member failed while applying the operation and needs recovery.
    Failed,
}

impl FederationOperationStatus {
    /// Stable lowercase label for operator output and error messages.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Applied => "applied",
            Self::Rejected => "rejected",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for FederationOperationStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Legal post-consensus application state for one ordered operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum FederationApplicationState {
    /// Operation is accepted and waiting for local application.
    Accepted {},
    /// Operation was applied successfully.
    Applied {},
    /// Operation failed for a retryable or ambiguous reason.
    Failed {},
    /// Consensus ordered a conflicting operation that cannot be applied locally.
    ConsensusRejected {},
    /// Operation was deterministically rejected with its standard Cashu error.
    Rejected {
        /// Standard Cashu response returned on replay and wallet fanout.
        response: ErrorResponse,
    },
}

impl FederationApplicationState {
    /// Construct a legal state from its durable SQL columns.
    pub fn from_parts(
        index: u64,
        status: FederationOperationStatus,
        rejection: Option<ErrorResponse>,
    ) -> Result<Self> {
        match (status, rejection) {
            (FederationOperationStatus::Accepted, None) => Ok(Self::Accepted {}),
            (FederationOperationStatus::Applied, None) => Ok(Self::Applied {}),
            (FederationOperationStatus::Failed, None) => Ok(Self::Failed {}),
            (FederationOperationStatus::Rejected, None) => Ok(Self::ConsensusRejected {}),
            (FederationOperationStatus::Rejected, Some(response)) => {
                Ok(Self::Rejected { response })
            }
            _ => Err(FederationError::JournalRejectionStateMismatch { index }),
        }
    }

    /// Construct a state that carries no deterministic business rejection.
    #[must_use]
    pub fn from_status(status: FederationOperationStatus) -> Self {
        match status {
            FederationOperationStatus::Accepted => Self::Accepted {},
            FederationOperationStatus::Applied => Self::Applied {},
            FederationOperationStatus::Rejected => Self::ConsensusRejected {},
            FederationOperationStatus::Failed => Self::Failed {},
        }
    }

    /// Stable status label represented by this state.
    #[must_use]
    pub fn status(&self) -> FederationOperationStatus {
        match self {
            Self::Accepted {} => FederationOperationStatus::Accepted,
            Self::Applied {} => FederationOperationStatus::Applied,
            Self::Failed {} => FederationOperationStatus::Failed,
            Self::ConsensusRejected {} | Self::Rejected { .. } => {
                FederationOperationStatus::Rejected
            }
        }
    }

    /// Standard Cashu rejection carried by this state, when rejected.
    #[must_use]
    pub fn rejection(&self) -> Option<&ErrorResponse> {
        match self {
            Self::Rejected { response } => Some(response),
            _ => None,
        }
    }

    /// Return whether this state is a durable terminal application result.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Applied {} | Self::ConsensusRejected {} | Self::Rejected { .. }
        )
    }
}

/// Consensus evidence attached to a journal entry accepted from an ordering backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FederationJournalConsensusEvidence {
    /// Consensus session that finalized the item.
    pub session: u64,
    /// Global accepted item index assigned by the ordering backend.
    pub item_index: u64,
    /// Unit position in finalized order within the session.
    pub unit_finalization_index: u64,
    /// Member that submitted the finalized unit carrying this item.
    pub unit_submitting_member: MemberId,
    /// Submitting member's unit index within the session.
    pub unit_index: u64,
}

impl FederationJournalConsensusEvidence {
    /// Create accepted-item consensus evidence.
    #[must_use]
    pub fn new(
        session: u64,
        item_index: u64,
        unit_finalization_index: u64,
        unit_submitting_member: MemberId,
        unit_index: u64,
    ) -> Self {
        Self {
            session,
            item_index,
            unit_finalization_index,
            unit_submitting_member,
            unit_index,
        }
    }
}

/// One accepted federation operation journal entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederationJournalEntry {
    /// Zero-based consensus order index.
    pub index: u64,
    /// Stable operation ID.
    pub operation_id: FederationOperationId,
    /// Versioned operation envelope.
    pub envelope: FederationOperationEnvelope,
    /// All quote-scoped conflict keys touched by the operation.
    pub conflict_keys: Vec<FederationOperationConflictKey>,
    /// Digest before this operation was appended.
    pub previous_order_digest: FederationJournalDigest,
    /// Digest after this operation was appended.
    pub order_digest: FederationJournalDigest,
    /// Ordering-backend evidence for this accepted operation, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consensus_evidence: Option<FederationJournalConsensusEvidence>,
    /// Mutable post-consensus application state, excluded from accepted-order hashing.
    pub application: FederationApplicationState,
}

/// Scalar metadata for the latest durable federation journal entry.
///
/// Storage backends expose this separately so peer order checks do not need to
/// load and deserialize the full accepted operation history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FederationJournalTip {
    /// Zero-based index of the latest accepted operation.
    pub index: u64,
    /// Accepted-order digest after the latest operation.
    pub order_digest: FederationJournalDigest,
    /// Local application status of the latest accepted operation.
    pub status: FederationOperationStatus,
}

impl FederationJournalEntry {
    /// Local application status.
    #[must_use]
    pub fn status(&self) -> FederationOperationStatus {
        self.application.status()
    }

    /// Standard Cashu deterministic rejection, when present.
    #[must_use]
    pub fn rejection(&self) -> Option<&ErrorResponse> {
        self.application.rejection()
    }

    /// Return whether this entry reserves its semantic conflict keys.
    #[must_use]
    pub fn reserves_conflict_keys(&self) -> bool {
        application_reserves_conflict_keys(&self.application)
    }

    /// AlephBFT session that ordered this entry, when it carries consensus evidence.
    #[must_use]
    pub fn ordered_session(&self) -> Option<u64> {
        self.consensus_evidence.map(|evidence| evidence.session)
    }

    /// Whether this entry still guards duplicates and conflicts for a unit
    /// finalized in `session`.
    ///
    /// See [`federation_operation_guards_session`]: only operations ordered in
    /// the validity window before `session` count, on every member.
    #[must_use]
    pub fn guards_session(&self, session: u64) -> bool {
        federation_operation_guards_session(self.ordered_session(), session)
    }

    /// Derive the bounded set of authoritative materialized row keys written by this operation.
    ///
    /// Storage calls this only when the operation reaches `Applied`, in the
    /// same transaction as its business writes and terminal digest frontier.
    pub fn materialized_state_keys(&self) -> Result<Vec<FederationMaterializedStateKeyRecord>> {
        let mut keys = BTreeMap::new();
        let mut insert = |key: FederationMaterializedStateKey| {
            keys.insert(
                (key.kind_label().to_string(), key.row_key(self.operation_id)),
                key,
            );
        };

        match &self.envelope.operation {
            FederationOperation::AddressAllocation(_)
            | FederationOperation::ChainObservation(_)
            | FederationOperation::TransactionProposal(_)
            | FederationOperation::TransactionSigned(_)
            | FederationOperation::TransactionBroadcastIntent(_)
            | FederationOperation::TransactionBroadcastObservation(_) => {}
            FederationOperation::Application(operation) => {
                for state_key in &operation.state_keys {
                    insert(FederationMaterializedStateKey::Application {
                        application_id: operation.application_id,
                        collection: state_key.collection.clone(),
                        key: state_key.key.clone(),
                    });
                }
            }
            FederationOperation::MintQuote(operation) => {
                insert(FederationMaterializedStateKey::MintQuote {
                    quote: operation.quote.clone(),
                });
            }
            FederationOperation::MintQuotePayment(observation) => {
                insert(FederationMaterializedStateKey::MintQuote {
                    quote: observation.quote.clone(),
                });
            }
            FederationOperation::Mint(operation) => {
                insert(FederationMaterializedStateKey::CompletedOperation);
                for quote in operation.request.quote_ids() {
                    insert(FederationMaterializedStateKey::MintQuote {
                        quote: quote.to_string(),
                    });
                }
                match &operation.request {
                    super::FederationMintRequest::Single(request) => {
                        for output in &request.outputs {
                            insert(FederationMaterializedStateKey::BlindSignature {
                                blinded_message: output.blinded_secret,
                            });
                        }
                    }
                    super::FederationMintRequest::Batch(request) => {
                        for output in &request.outputs {
                            insert(FederationMaterializedStateKey::BlindSignature {
                                blinded_message: output.blinded_secret,
                            });
                        }
                    }
                }
            }
            FederationOperation::MeltQuote(operation) => {
                insert(FederationMaterializedStateKey::MeltQuote {
                    quote: operation.quote.clone(),
                });
            }
            FederationOperation::MeltQuotePayment(observation) => {
                insert(FederationMaterializedStateKey::MeltQuote {
                    quote: observation.quote.clone(),
                });
            }
            FederationOperation::Melt(operation) => {
                insert(FederationMaterializedStateKey::CompletedOperation);
                insert(FederationMaterializedStateKey::MeltQuote {
                    quote: operation.request.quote().to_string(),
                });
                for proof in operation.request.inputs() {
                    insert(FederationMaterializedStateKey::ProofState { y: proof.y()? });
                }
                if let Some(outputs) = operation.request.outputs() {
                    for output in outputs {
                        insert(FederationMaterializedStateKey::BlindSignature {
                            blinded_message: output.blinded_secret,
                        });
                    }
                }
            }
            FederationOperation::Swap(operation) => {
                insert(FederationMaterializedStateKey::CompletedOperation);
                for proof in operation.request.inputs() {
                    insert(FederationMaterializedStateKey::ProofState { y: proof.y()? });
                }
                for output in operation.request.outputs() {
                    insert(FederationMaterializedStateKey::BlindSignature {
                        blinded_message: output.blinded_secret,
                    });
                }
            }
            FederationOperation::KeysetRotation(operation) => {
                insert(FederationMaterializedStateKey::KeysetRotation {
                    keyset: operation.keyset.clone(),
                });
            }
        }

        Ok(keys
            .into_values()
            .map(|key| FederationMaterializedStateKeyRecord {
                operation_index: self.index,
                operation_id: self.operation_id,
                key,
            })
            .collect())
    }
}

/// Outcome of appending an operation envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "entry", rename_all = "snake_case")]
pub enum FederationJournalAppendOutcome {
    /// The operation was newly appended.
    Appended(FederationJournalEntry),
    /// The operation was already present and was returned idempotently.
    Duplicate(FederationJournalEntry),
}

/// Journal changes prepared from one finalized consensus delta.
///
/// The retained journal remains unchanged until this value is committed after
/// durable persistence succeeds.
#[derive(Debug)]
pub(crate) struct PreparedFederationJournalFinalization {
    pub(crate) outcomes: Vec<FederationJournalAppendOutcome>,
    pub(crate) appended_entries: Vec<FederationJournalEntry>,
}

impl FederationJournalAppendOutcome {
    /// Return the journal entry for either outcome.
    #[must_use]
    pub fn entry(&self) -> &FederationJournalEntry {
        match self {
            Self::Appended(entry) | Self::Duplicate(entry) => entry,
        }
    }
}

/// Latest journal entry that reserved one conflict key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FederationConflictKeyHolder {
    operation_id: FederationOperationId,
    index: u64,
    ordered_session: Option<u64>,
}

impl FederationConflictKeyHolder {
    fn for_entry(entry: &FederationJournalEntry) -> Self {
        Self {
            operation_id: entry.operation_id,
            index: entry.index,
            ordered_session: entry.ordered_session(),
        }
    }

    /// Whether this holder guards an operation ordered in `session`; `None`
    /// means the session is unknown and every holder guards.
    fn guards(&self, session: Option<u64>) -> bool {
        session.is_none_or(|session| {
            federation_operation_guards_session(self.ordered_session, session)
        })
    }
}

/// Deterministic in-memory journal used until durable storage is wired.
///
/// Duplicate and conflict decisions for finalized operations consider only
/// entries ordered within the validity window before the deciding unit's
/// session (see [`federation_operation_guards_session`]), so they do not
/// depend on how much older history a member still holds. An operation id or
/// conflict key may therefore appear again once its earlier entry has left
/// the window; lookups return the latest entry.
#[derive(Debug, Clone)]
pub struct InMemoryFederationJournal {
    base_next_index: u64,
    entries: Vec<FederationJournalEntry>,
    operation_indices: BTreeMap<FederationOperationId, usize>,
    historical_entries: BTreeMap<FederationOperationId, FederationJournalEntry>,
    conflict_keys: HashMap<FederationOperationConflictKey, FederationConflictKeyHolder>,
    latest_order_digest: FederationJournalDigest,
}

impl Default for InMemoryFederationJournal {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryFederationJournal {
    /// Create an empty in-memory journal.
    #[must_use]
    pub fn new() -> Self {
        Self {
            base_next_index: 0,
            entries: Vec::new(),
            operation_indices: BTreeMap::new(),
            historical_entries: BTreeMap::new(),
            conflict_keys: HashMap::new(),
            latest_order_digest: FederationJournalDigest::genesis(),
        }
    }

    /// Create an empty retained suffix rooted at a trusted journal frontier.
    #[must_use]
    pub fn from_base(next_index: u64, order_digest: FederationJournalDigest) -> Self {
        Self {
            base_next_index: next_index,
            entries: Vec::new(),
            operation_indices: BTreeMap::new(),
            historical_entries: BTreeMap::new(),
            conflict_keys: HashMap::new(),
            latest_order_digest: order_digest,
        }
    }

    /// Number of retained accepted-operation entries after the trusted base.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Total accepted-operation count including the trusted base.
    #[must_use]
    pub fn operation_count(&self) -> u64 {
        self.next_index()
    }

    /// Return true when the logical journal has no accepted operations.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.next_index() == 0
    }

    /// Return the latest order digest.
    #[must_use]
    pub fn latest_order_digest(&self) -> FederationJournalDigest {
        self.latest_order_digest
    }

    /// Return the next journal index that would be appended locally.
    #[must_use]
    pub fn next_index(&self) -> u64 {
        self.base_next_index
            .saturating_add(self.entries.len() as u64)
    }

    /// Return the digest after the entry immediately before `next_index`.
    #[must_use]
    pub fn order_digest_before(&self, next_index: u64) -> Option<FederationJournalDigest> {
        if next_index == self.base_next_index {
            return Some(if next_index == 0 {
                FederationJournalDigest::genesis()
            } else {
                self.entries
                    .first()
                    .map_or(self.latest_order_digest, |entry| {
                        entry.previous_order_digest
                    })
            });
        }
        if next_index < self.base_next_index {
            return None;
        }
        if next_index == 0 {
            return Some(FederationJournalDigest::genesis());
        }

        self.entries
            .get(next_index.saturating_sub(self.base_next_index + 1) as usize)
            .map(|entry| entry.order_digest)
    }

    /// Return all entries.
    #[must_use]
    pub fn entries(&self) -> &[FederationJournalEntry] {
        &self.entries
    }

    /// Return entries whose index is greater than or equal to `next_index`.
    #[must_use]
    pub fn entries_from(&self, next_index: u64) -> Vec<FederationJournalEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.index >= next_index)
            .cloned()
            .collect()
    }

    /// Rebuild a journal from persisted entries after validating the digest chain.
    #[cfg(any(test, feature = "test"))]
    pub fn from_entries(entries: Vec<FederationJournalEntry>) -> Result<Self> {
        Self::from_base_and_entries(0, FederationJournalDigest::genesis(), entries)
    }

    /// Rebuild a retained suffix after a trusted journal frontier.
    pub fn from_base_and_entries(
        base_next_index: u64,
        base_order_digest: FederationJournalDigest,
        entries: Vec<FederationJournalEntry>,
    ) -> Result<Self> {
        let mut journal = Self::from_base(base_next_index, base_order_digest);

        for entry in entries {
            let expected_index = journal.next_index();
            if entry.index != expected_index {
                return Err(FederationError::CatchUpIndexMismatch {
                    expected: expected_index,
                    found: entry.index,
                });
            }

            let expected_operation_id = entry.envelope.operation_id()?;
            if expected_operation_id != entry.operation_id {
                return Err(FederationError::CatchUpOperationIdMismatch {
                    index: entry.index,
                    expected: expected_operation_id,
                    found: entry.operation_id,
                });
            }

            if entry.previous_order_digest != journal.latest_order_digest {
                return Err(FederationError::CatchUpDigestMismatch {
                    index: entry.index,
                    expected: journal.latest_order_digest,
                    found: entry.previous_order_digest,
                });
            }

            let expected_order_digest = journal
                .latest_order_digest
                .append(entry.index, entry.operation_id);
            if entry.order_digest != expected_order_digest {
                return Err(FederationError::CatchUpDigestMismatch {
                    index: entry.index.saturating_add(1),
                    expected: expected_order_digest,
                    found: entry.order_digest,
                });
            }

            let conflict_keys = entry.envelope.operation.conflict_keys();
            if entry.conflict_keys != conflict_keys {
                return Err(FederationError::JournalConflictKeysMismatch { index: entry.index });
            }

            let entry_session = entry.ordered_session();
            if journal
                .guarding_entry_by_operation_id(entry.operation_id, entry_session)
                .is_some()
            {
                return Err(FederationError::ConflictingOperation {
                    conflict_key: format!("operation_id:{}", entry.operation_id),
                    existing_operation_id: entry.operation_id.to_string(),
                    attempted_operation_id: entry.operation_id.to_string(),
                });
            }

            if application_reserves_conflict_keys(&entry.application) {
                for conflict_key in &conflict_keys {
                    let holder = journal.guarding_conflict_key_holder(conflict_key, entry_session);
                    if let Some(existing_operation_id) = holder {
                        let finalized_mint_conflict = entry.consensus_evidence.is_some()
                            && matches!(&entry.envelope.operation, FederationOperation::Mint(_));
                        if !finalized_mint_conflict {
                            return Err(FederationError::ConflictingOperation {
                                conflict_key: serde_json::to_string(conflict_key)?,
                                existing_operation_id: existing_operation_id.to_string(),
                                attempted_operation_id: entry.operation_id.to_string(),
                            });
                        }
                    }
                }
            } else if journal.base_next_index == 0 {
                let has_held_conflict_key = conflict_keys.iter().any(|conflict_key| {
                    journal
                        .guarding_conflict_key_holder(conflict_key, entry_session)
                        .is_some()
                });
                if !has_held_conflict_key {
                    let conflict_key = match conflict_keys.first() {
                        Some(conflict_key) => serde_json::to_string(conflict_key)?,
                        None => "none".to_string(),
                    };
                    return Err(FederationError::ConflictingOperation {
                        conflict_key,
                        existing_operation_id: "none".to_string(),
                        attempted_operation_id: entry.operation_id.to_string(),
                    });
                }
            }

            journal
                .operation_indices
                .insert(entry.operation_id, journal.entries.len());
            if application_reserves_conflict_keys(&entry.application) {
                journal.reserve_conflict_keys(&entry);
            }
            journal.latest_order_digest = entry.order_digest;
            journal.entries.push(entry);
        }

        Ok(journal)
    }

    /// Return the latest entry with an operation ID.
    #[must_use]
    pub fn entry_by_operation_id(
        &self,
        operation_id: FederationOperationId,
    ) -> Option<&FederationJournalEntry> {
        self.operation_indices
            .get(&operation_id)
            .and_then(|index| self.entries.get(*index))
            .or_else(|| self.historical_entries.get(&operation_id))
    }

    /// Return the latest entry with an operation ID if it still guards
    /// duplicates for an operation ordered in `session` (`None`: any entry).
    fn guarding_entry_by_operation_id(
        &self,
        operation_id: FederationOperationId,
        session: Option<u64>,
    ) -> Option<&FederationJournalEntry> {
        self.entry_by_operation_id(operation_id)
            .filter(|entry| session.is_none_or(|session| entry.guards_session(session)))
    }

    /// Return the operation holding `conflict_key` if it still guards an
    /// operation ordered in `session` (`None`: any holder).
    fn guarding_conflict_key_holder(
        &self,
        conflict_key: &FederationOperationConflictKey,
        session: Option<u64>,
    ) -> Option<FederationOperationId> {
        self.conflict_keys
            .get(conflict_key)
            .filter(|holder| holder.guards(session))
            .map(|holder| holder.operation_id)
    }

    /// Record `entry` as the latest holder of each of its conflict keys.
    fn reserve_conflict_keys(&mut self, entry: &FederationJournalEntry) {
        let holder = FederationConflictKeyHolder::for_entry(entry);
        for conflict_key in &entry.conflict_keys {
            match self.conflict_keys.get(conflict_key) {
                Some(existing) if existing.index >= holder.index => {}
                _ => {
                    self.conflict_keys.insert(conflict_key.clone(), holder);
                }
            }
        }
    }

    /// Forget hydrated historical entries and conflict holders that no longer
    /// guard any unit finalized in `session` or later.
    ///
    /// Retained suffix entries stay: they carry order digests and catch-up
    /// history.
    pub fn forget_guards_before_session(&mut self, session: u64) {
        self.historical_entries
            .retain(|_, entry| entry.guards_session(session));
        self.conflict_keys
            .retain(|_, holder| holder.guards(Some(session)));
    }

    /// Register one indexed durable entry before the trusted retained suffix.
    ///
    /// This hydrates only duplicate and semantic-conflict decisions. It does
    /// not retain or recount the historical prefix.
    pub fn register_historical_entry(&mut self, entry: FederationJournalEntry) -> Result<()> {
        let expected_operation_id = entry.envelope.operation_id()?;
        if expected_operation_id != entry.operation_id {
            return Err(FederationError::CatchUpOperationIdMismatch {
                index: entry.index,
                expected: expected_operation_id,
                found: entry.operation_id,
            });
        }
        if entry.conflict_keys != entry.envelope.operation.conflict_keys() {
            return Err(FederationError::JournalConflictKeysMismatch { index: entry.index });
        }
        if let Some(existing) = self.entry_by_operation_id(entry.operation_id) {
            if existing.index == entry.index {
                if serde_json::to_vec(existing)? == serde_json::to_vec(&entry)? {
                    return Ok(());
                }
                return Err(FederationCheckpointError::RetainedOperationMismatch {
                    operation_id: entry.operation_id,
                }
                .into());
            }
        }
        if entry.index >= self.base_next_index {
            return Err(FederationCheckpointError::RetainedOperationMissing {
                operation_id: entry.operation_id,
                index: entry.index,
            }
            .into());
        }

        if entry.reserves_conflict_keys() {
            self.reserve_conflict_keys(&entry);
        }
        // An operation id may repeat once its earlier entry left the validity
        // window; only the latest entry can still guard.
        match self.historical_entries.get(&entry.operation_id) {
            Some(existing) if existing.index > entry.index => {}
            _ => {
                self.historical_entries.insert(entry.operation_id, entry);
            }
        }
        Ok(())
    }

    /// Append an accepted operation envelope or return an idempotent duplicate.
    #[cfg(any(test, feature = "test"))]
    pub fn append(
        &mut self,
        envelope: FederationOperationEnvelope,
    ) -> Result<FederationJournalAppendOutcome> {
        self.append_inner(envelope, None)
    }

    /// Append an accepted operation envelope with consensus evidence.
    #[cfg(any(test, feature = "test"))]
    pub fn append_with_consensus_evidence(
        &mut self,
        envelope: FederationOperationEnvelope,
        evidence: FederationJournalConsensusEvidence,
    ) -> Result<FederationJournalAppendOutcome> {
        self.append_inner(envelope, Some(evidence))
    }

    /// Append one finalized operation envelope with consensus evidence.
    ///
    /// Unlike public admission, finalized ordering must be replayable even when
    /// a later operation conflicts with a previously accepted one. Such
    /// conflicts are persisted as deterministic rejected entries instead of
    /// aborting journal replay.
    #[cfg(any(test, feature = "test"))]
    pub fn append_finalized_with_consensus_evidence(
        &mut self,
        envelope: FederationOperationEnvelope,
        evidence: FederationJournalConsensusEvidence,
    ) -> Result<FederationJournalAppendOutcome> {
        self.append_finalized_inner(envelope, evidence)
    }

    /// Validate a finalized operation delta without mutating retained history.
    pub(crate) fn prepare_finalized_appends<I>(
        &self,
        operations: I,
    ) -> Result<PreparedFederationJournalFinalization>
    where
        I: IntoIterator<
            Item = (
                FederationOperationEnvelope,
                FederationJournalConsensusEvidence,
            ),
        >,
    {
        let mut outcomes = Vec::new();
        let mut appended_entries = Vec::new();
        let mut prepared_entries = BTreeMap::new();
        let mut prepared_conflict_keys = HashMap::new();
        let mut latest_order_digest = self.latest_order_digest;

        for (envelope, consensus_evidence) in operations {
            let operation_id = envelope.operation_id()?;
            let session = Some(consensus_evidence.session);
            if let Some(entry) = prepared_entries
                .get(&operation_id)
                .or_else(|| self.guarding_entry_by_operation_id(operation_id, session))
                .cloned()
            {
                outcomes.push(FederationJournalAppendOutcome::Duplicate(entry));
                continue;
            }

            envelope.operation.balance_audit()?;
            let conflict_keys = envelope.operation.conflict_keys();
            let has_conflict = conflict_keys.iter().any(|conflict_key| {
                self.guarding_conflict_key_holder(conflict_key, session)
                    .is_some()
                    || prepared_conflict_keys.contains_key(conflict_key)
            });
            let mint_operation = matches!(&envelope.operation, FederationOperation::Mint(_));
            let status = if has_conflict && !mint_operation {
                FederationOperationStatus::Rejected
            } else {
                FederationOperationStatus::Accepted
            };
            let index = self.next_index().saturating_add(
                u64::try_from(appended_entries.len()).expect("journal delta length fits in u64"),
            );
            let previous_order_digest = latest_order_digest;
            let order_digest = previous_order_digest.append(index, operation_id);
            let application = FederationApplicationState::from_status(status);
            let entry = FederationJournalEntry {
                index,
                operation_id,
                envelope,
                conflict_keys: conflict_keys.clone(),
                previous_order_digest,
                order_digest,
                consensus_evidence: Some(consensus_evidence),
                application: application.clone(),
            };

            if application_reserves_conflict_keys(&application) {
                for conflict_key in conflict_keys {
                    prepared_conflict_keys
                        .entry(conflict_key)
                        .or_insert(operation_id);
                }
            }
            latest_order_digest = order_digest;
            prepared_entries.insert(operation_id, entry.clone());
            appended_entries.push(entry.clone());
            outcomes.push(FederationJournalAppendOutcome::Appended(entry));
        }

        Ok(PreparedFederationJournalFinalization {
            outcomes,
            appended_entries,
        })
    }

    /// Commit a previously validated finalized-operation delta.
    pub(crate) fn commit_prepared_finalized_appends(
        &mut self,
        prepared: PreparedFederationJournalFinalization,
    ) {
        for entry in prepared.appended_entries {
            debug_assert_eq!(entry.index, self.next_index());
            debug_assert_eq!(entry.previous_order_digest, self.latest_order_digest);
            let retained_index = self.entries.len();
            if application_reserves_conflict_keys(&entry.application) {
                self.reserve_conflict_keys(&entry);
            }
            self.operation_indices
                .insert(entry.operation_id, retained_index);
            self.latest_order_digest = entry.order_digest;
            self.entries.push(entry);
        }
    }

    #[cfg(any(test, feature = "test"))]
    fn append_inner(
        &mut self,
        envelope: FederationOperationEnvelope,
        consensus_evidence: Option<FederationJournalConsensusEvidence>,
    ) -> Result<FederationJournalAppendOutcome> {
        let operation_id = envelope.operation_id()?;
        if let Some(entry) = self.entry_by_operation_id(operation_id).cloned() {
            return Ok(FederationJournalAppendOutcome::Duplicate(entry));
        }

        envelope.operation.balance_audit()?;
        let conflict_keys = envelope.operation.conflict_keys();

        for conflict_key in &conflict_keys {
            if let Some(existing_operation_id) =
                self.guarding_conflict_key_holder(conflict_key, None)
            {
                return Err(FederationError::ConflictingOperation {
                    conflict_key: serde_json::to_string(conflict_key)?,
                    existing_operation_id: existing_operation_id.to_string(),
                    attempted_operation_id: operation_id.to_string(),
                });
            }
        }

        let entry = self.push_entry(
            envelope,
            operation_id,
            conflict_keys,
            consensus_evidence,
            FederationOperationStatus::Accepted,
        );

        Ok(FederationJournalAppendOutcome::Appended(entry))
    }

    #[cfg(any(test, feature = "test"))]
    fn append_finalized_inner(
        &mut self,
        envelope: FederationOperationEnvelope,
        consensus_evidence: FederationJournalConsensusEvidence,
    ) -> Result<FederationJournalAppendOutcome> {
        let operation_id = envelope.operation_id()?;
        let session = Some(consensus_evidence.session);
        if let Some(entry) = self
            .guarding_entry_by_operation_id(operation_id, session)
            .cloned()
        {
            return Ok(FederationJournalAppendOutcome::Duplicate(entry));
        }

        envelope.operation.balance_audit()?;
        let conflict_keys = envelope.operation.conflict_keys();
        let has_conflict = conflict_keys.iter().any(|conflict_key| {
            self.guarding_conflict_key_holder(conflict_key, session)
                .is_some()
        });
        let mint_operation = matches!(&envelope.operation, FederationOperation::Mint(_));
        let status = if has_conflict && !mint_operation {
            FederationOperationStatus::Rejected
        } else {
            FederationOperationStatus::Accepted
        };

        let entry = self.push_entry(
            envelope,
            operation_id,
            conflict_keys,
            Some(consensus_evidence),
            status,
        );

        Ok(FederationJournalAppendOutcome::Appended(entry))
    }

    #[cfg(any(test, feature = "test"))]
    fn push_entry(
        &mut self,
        envelope: FederationOperationEnvelope,
        operation_id: FederationOperationId,
        conflict_keys: Vec<FederationOperationConflictKey>,
        consensus_evidence: Option<FederationJournalConsensusEvidence>,
        status: FederationOperationStatus,
    ) -> FederationJournalEntry {
        let index = self.next_index();
        let retained_index = self.entries.len();
        let previous_order_digest = self.latest_order_digest;
        let order_digest = previous_order_digest.append(index, operation_id);
        let application = FederationApplicationState::from_status(status);
        let entry = FederationJournalEntry {
            index,
            operation_id,
            envelope,
            conflict_keys: conflict_keys.clone(),
            previous_order_digest,
            order_digest,
            consensus_evidence,
            application: application.clone(),
        };

        self.entries.push(entry.clone());
        self.operation_indices.insert(operation_id, retained_index);
        if application_reserves_conflict_keys(&application) {
            self.reserve_conflict_keys(&entry);
        }
        self.latest_order_digest = order_digest;
        entry
    }

    /// Update local application status for an accepted operation.
    pub fn update_status(
        &mut self,
        operation_id: FederationOperationId,
        status: FederationOperationStatus,
    ) -> Result<FederationJournalEntry> {
        self.update_application_state(
            operation_id,
            FederationApplicationState::from_status(status),
        )
    }

    /// Update local post-consensus application state.
    ///
    /// # Panics
    ///
    /// Panics only if the journal's validated operation index points outside
    /// its entry collection.
    pub fn update_application_state(
        &mut self,
        operation_id: FederationOperationId,
        application: FederationApplicationState,
    ) -> Result<FederationJournalEntry> {
        let index = self.operation_indices.get(&operation_id).ok_or_else(|| {
            FederationError::UnknownOperation {
                operation_id: operation_id.to_string(),
            }
        })?;
        let entry = self
            .entries
            .get_mut(*index)
            .expect("operation index points to an entry");
        entry.application = application;
        Ok(entry.clone())
    }

    /// Update the persisted application state for the exact journal entry at
    /// `operation_index`, ensuring its `operation_id` matches so repeated
    /// operation IDs across validity windows never overwrite each other.
    pub fn update_application_state_at_index(
        &mut self,
        operation_index: u64,
        operation_id: FederationOperationId,
        application: FederationApplicationState,
    ) -> Result<FederationJournalEntry> {
        let local_index = operation_index
            .checked_sub(self.base_next_index)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or_else(|| FederationError::UnknownOperation {
                operation_id: operation_id.to_string(),
            })?;
        let entry = self
            .entries
            .get_mut(local_index)
            .filter(|entry| entry.index == operation_index && entry.operation_id == operation_id)
            .ok_or_else(|| FederationError::UnknownOperation {
                operation_id: operation_id.to_string(),
            })?;
        entry.application = application;
        Ok(entry.clone())
    }
}

fn application_reserves_conflict_keys(application: &FederationApplicationState) -> bool {
    !matches!(
        application,
        FederationApplicationState::ConsensusRejected {}
    )
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;
    use crate::{
        Amount, BlindedMessage, CurrencyUnit, Id, MeltQuoteCustomRequest, MintQuoteBolt11Request,
        MintQuoteBolt11Response, MintQuoteRequest, MintQuoteResponse, MintRequest, PaymentMethod,
        PublicKey,
    };

    fn federation_id() -> super::super::FederationId {
        super::super::FederationId::from_bytes([9; 32])
    }

    fn member_id() -> super::super::MemberId {
        super::super::MemberId::new(1).expect("member id")
    }

    fn keyset_id() -> Id {
        Id::from_str("00bfa73302d12ffd").expect("keyset id")
    }

    fn output(amount: u64, hex: &str) -> BlindedMessage {
        BlindedMessage::new(
            Amount::from(amount),
            keyset_id(),
            PublicKey::from_hex(hex).expect("public key"),
        )
    }

    fn mint_envelope(quote: &str, output_hex: &str) -> FederationOperationEnvelope {
        FederationOperationEnvelope::new(
            federation_id(),
            super::super::FederationOperation::Mint(super::super::FederationMintOperation {
                request: super::super::FederationMintRequest::Single(MintRequest {
                    quote: quote.to_string(),
                    outputs: vec![output(1, output_hex)],
                    signature: None,
                }),
            }),
        )
    }

    fn mint_quote_envelope(amount: u64) -> FederationOperationEnvelope {
        FederationOperationEnvelope::new(
            federation_id(),
            super::super::FederationOperation::MintQuote(
                super::super::FederationMintQuoteOperation {
                    quote: "quote-1".to_string(),
                    request_lookup_id: crate::payment::PaymentIdentifier::CustomId(
                        "quote-1".to_string(),
                    ),
                    request: MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
                        amount: Amount::from(amount),
                        unit: CurrencyUnit::Sat,
                        description: None,
                        pubkey: None,
                    }),
                    response: MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
                        quote: "quote-1".to_string(),
                        request: "invoice-quote-1".to_string(),
                        amount: Some(Amount::from(amount)),
                        unit: Some(CurrencyUnit::Sat),
                        method: PaymentMethod::BOLT11,
                        amount_paid: Amount::ZERO,
                        amount_issued: Amount::ZERO,
                        updated_at: 0,
                        state: crate::MintQuoteState::Unpaid,
                        expiry: None,
                        pubkey: None,
                    }),
                },
            ),
        )
    }

    #[test]
    fn journal_appends_operations_with_monotonic_indices_and_digest() {
        let first = mint_quote_envelope(1);
        let melt_quote_request = crate::MeltQuoteRequest::Custom(MeltQuoteCustomRequest {
            method: "custom".to_string(),
            request: "payreq".to_string(),
            unit: CurrencyUnit::Sat,
            amount: None,
            extra: serde_json::Value::Null,
        });
        let second = FederationOperationEnvelope::new(
            federation_id(),
            super::super::FederationOperation::MeltQuote(
                super::super::operation::test_melt_quote_operation(
                    "melt-quote",
                    melt_quote_request,
                ),
            ),
        );
        let mut journal = InMemoryFederationJournal::new();
        let genesis = journal.latest_order_digest();
        let first_entry = journal.append(first).expect("append first").entry().clone();
        let second_entry = journal
            .append(second)
            .expect("append second")
            .entry()
            .clone();

        assert_eq!(first_entry.index, 0);
        assert_eq!(first_entry.previous_order_digest, genesis);
        assert_eq!(second_entry.index, 1);
        assert_eq!(second_entry.previous_order_digest, first_entry.order_digest);
        assert_eq!(journal.latest_order_digest(), second_entry.order_digest);
        assert_eq!(
            journal.entries_from(1)[0].operation_id,
            second_entry.operation_id
        );
    }

    #[test]
    fn journal_continues_from_a_trusted_base_without_retaining_the_prefix() {
        let base_digest = FederationJournalDigest::from_bytes([42; 32]);
        let mut journal = InMemoryFederationJournal::from_base(100, base_digest);
        assert_eq!(journal.len(), 0);
        assert_eq!(journal.operation_count(), 100);
        assert_eq!(journal.next_index(), 100);
        assert_eq!(journal.order_digest_before(100), Some(base_digest));
        assert_eq!(journal.order_digest_before(99), None);

        let entry = journal
            .append(mint_quote_envelope(1))
            .expect("append suffix entry")
            .entry()
            .clone();
        assert_eq!(entry.index, 100);
        assert_eq!(entry.previous_order_digest, base_digest);
        assert_eq!(journal.operation_count(), 101);
        assert_eq!(
            journal
                .entry_by_operation_id(entry.operation_id)
                .map(|stored| stored.index),
            Some(100)
        );

        let rebuilt =
            InMemoryFederationJournal::from_base_and_entries(100, base_digest, vec![entry.clone()])
                .expect("rebuild retained suffix");
        assert_eq!(rebuilt.operation_count(), 101);
        assert_eq!(
            rebuilt
                .entry_by_operation_id(entry.operation_id)
                .map(|stored| stored.index),
            Some(100)
        );
    }

    #[test]
    fn checkpoint_journal_hydrates_only_indexed_historical_decisions() {
        let envelope = mint_quote_envelope(1);
        let evidence = FederationJournalConsensusEvidence::new(0, 0, 0, member_id(), 0);
        let mut prefix = InMemoryFederationJournal::new();
        let historical = prefix
            .append_with_consensus_evidence(envelope.clone(), evidence)
            .expect("append historical operation")
            .entry()
            .clone();
        let mut journal = InMemoryFederationJournal::from_base(1, historical.order_digest);
        journal
            .register_historical_entry(historical.clone())
            .expect("register indexed historical operation");

        let duplicate = journal
            .append_finalized_with_consensus_evidence(envelope, evidence)
            .expect("append historical duplicate");
        assert!(matches!(
            duplicate,
            FederationJournalAppendOutcome::Duplicate(entry)
                if entry.operation_id == historical.operation_id
        ));
        assert_eq!(journal.len(), 0);
        assert_eq!(journal.operation_count(), 1);

        let rejected_conflict = journal
            .append_finalized_with_consensus_evidence(mint_quote_envelope(2), evidence)
            .expect("append historical conflict")
            .entry()
            .clone();
        assert!(matches!(
            rejected_conflict.application,
            FederationApplicationState::ConsensusRejected {}
        ));
        assert!(!rejected_conflict.reserves_conflict_keys());
        assert_eq!(journal.operation_count(), 2);
    }

    #[test]
    fn journal_entry_json_requires_current_consensus_metadata() {
        let mut journal = InMemoryFederationJournal::new();
        let entry = journal
            .append(mint_quote_envelope(1))
            .expect("append")
            .entry()
            .clone();

        for field in ["conflict_keys", "previous_order_digest", "order_digest"] {
            let mut value = serde_json::to_value(&entry).expect("journal entry json");
            value
                .as_object_mut()
                .expect("journal entry object")
                .remove(field);
            assert!(serde_json::from_value::<FederationJournalEntry>(value).is_err());
        }
    }

    #[test]
    fn journal_rejects_conflicts_and_accepts_duplicates() {
        let mut journal = InMemoryFederationJournal::new();
        let first = mint_envelope(
            "quote-1",
            "0204bbffa045f28ec836117a29ea0a00d77f1d692e38cf94f72a5145bfda6d8f41",
        );
        let duplicate = first.clone();
        let conflict = mint_envelope(
            "quote-1",
            "025f0615ccba96f810582a6885ffdb04bd57c96dbc590f5aa560447b31258988d7",
        );
        let first_entry = journal.append(first).expect("append first").entry().clone();
        let duplicate_entry = journal
            .append(duplicate)
            .expect("append duplicate")
            .entry()
            .clone();

        assert_eq!(journal.len(), 1);
        assert_eq!(duplicate_entry.operation_id, first_entry.operation_id);
        assert!(matches!(
            journal.append(conflict),
            Err(FederationError::ConflictingOperation { .. })
        ));
        assert_eq!(journal.len(), 1);
    }

    #[test]
    fn journal_records_finalized_mint_conflicts_for_application() {
        let mut journal = InMemoryFederationJournal::new();
        let first = mint_envelope(
            "quote-1",
            "0204bbffa045f28ec836117a29ea0a00d77f1d692e38cf94f72a5145bfda6d8f41",
        );
        let conflict = mint_envelope(
            "quote-1",
            "025f0615ccba96f810582a6885ffdb04bd57c96dbc590f5aa560447b31258988d7",
        );
        let first_entry = journal
            .append_finalized_with_consensus_evidence(
                first,
                FederationJournalConsensusEvidence::new(0, 0, 0, member_id(), 0),
            )
            .expect("append first finalized")
            .entry()
            .clone();
        let conflicting_entry = journal
            .append_finalized_with_consensus_evidence(
                conflict.clone(),
                FederationJournalConsensusEvidence::new(0, 1, 1, member_id(), 1),
            )
            .expect("append finalized conflict")
            .entry()
            .clone();

        assert_eq!(journal.len(), 2);
        assert_eq!(first_entry.status(), FederationOperationStatus::Accepted);
        assert_eq!(
            conflicting_entry.status(),
            FederationOperationStatus::Accepted
        );
        assert_eq!(conflicting_entry.index, 1);
        let rejection = ErrorResponse::from(crate::Error::IssuedQuote);
        let rejected_entry = journal
            .update_application_state(
                conflicting_entry.operation_id,
                FederationApplicationState::Rejected {
                    response: rejection.clone(),
                },
            )
            .expect("persist mint application rejection");
        assert_eq!(rejected_entry.rejection(), Some(&rejection));
        assert_eq!(
            journal
                .append_finalized_with_consensus_evidence(
                    conflict,
                    FederationJournalConsensusEvidence::new(0, 2, 2, member_id(), 2),
                )
                .expect("duplicate rejected conflict")
                .entry()
                .index,
            rejected_entry.index
        );

        let rebuilt = InMemoryFederationJournal::from_entries(journal.entries().to_vec())
            .expect("rebuild journal with rejected conflict");
        assert_eq!(rebuilt.len(), 2);
        assert_eq!(
            rebuilt.entries()[1].status(),
            FederationOperationStatus::Rejected
        );
        assert_eq!(rebuilt.entries()[1].application, rejected_entry.application);
    }

    #[test]
    fn journal_keeps_non_mint_finalized_conflicts_rejected() {
        let mut journal = InMemoryFederationJournal::new();
        journal
            .append_finalized_with_consensus_evidence(
                mint_quote_envelope(1),
                FederationJournalConsensusEvidence::new(0, 0, 0, member_id(), 0),
            )
            .expect("append first finalized quote");
        let conflicting = journal
            .append_finalized_with_consensus_evidence(
                mint_quote_envelope(2),
                FederationJournalConsensusEvidence::new(0, 1, 1, member_id(), 1),
            )
            .expect("append conflicting finalized quote")
            .entry()
            .clone();

        assert_eq!(conflicting.status(), FederationOperationStatus::Rejected);
        assert_eq!(
            conflicting.application,
            FederationApplicationState::ConsensusRejected {}
        );
    }

    #[test]
    fn journal_updates_status_without_changing_order_digest() {
        let mut journal = InMemoryFederationJournal::new();
        let entry = journal
            .append(mint_quote_envelope(1))
            .expect("append")
            .entry()
            .clone();
        let digest = journal.latest_order_digest();
        let updated = journal
            .update_status(entry.operation_id, FederationOperationStatus::Applied)
            .expect("status update");

        assert_eq!(updated.status(), FederationOperationStatus::Applied);
        assert_eq!(journal.latest_order_digest(), digest);
        assert!(matches!(
            journal.update_status(
                FederationOperationId::from_bytes([42; 32]),
                FederationOperationStatus::Applied
            ),
            Err(FederationError::UnknownOperation { .. })
        ));
        assert!(matches!(
            FederationApplicationState::from_parts(
                entry.index,
                FederationOperationStatus::Applied,
                Some(ErrorResponse::from(crate::Error::TokenAlreadySpent)),
            ),
            Err(FederationError::JournalRejectionStateMismatch { .. })
        ));
    }

    #[test]
    fn business_rejection_keeps_consensus_conflict_reservation_after_replay() {
        let mut journal = InMemoryFederationJournal::new();
        let entry = journal
            .append(mint_quote_envelope(1))
            .expect("append accepted operation")
            .entry()
            .clone();
        journal
            .update_application_state(
                entry.operation_id,
                FederationApplicationState::Rejected {
                    response: ErrorResponse::from(crate::Error::IssuedQuote),
                },
            )
            .expect("record business rejection");

        assert!(matches!(
            journal.append(mint_quote_envelope(2)),
            Err(FederationError::ConflictingOperation { .. })
        ));

        let mut replayed = InMemoryFederationJournal::from_entries(journal.entries().to_vec())
            .expect("replay business rejection");
        assert!(matches!(
            replayed.append(mint_quote_envelope(2)),
            Err(FederationError::ConflictingOperation { .. })
        ));
    }

    #[test]
    fn application_state_serializes_every_legal_state_and_rejects_invalid_shapes() {
        let states = [
            FederationApplicationState::Accepted {},
            FederationApplicationState::Applied {},
            FederationApplicationState::Failed {},
            FederationApplicationState::ConsensusRejected {},
            FederationApplicationState::Rejected {
                response: ErrorResponse::from(crate::Error::TokenAlreadySpent),
            },
        ];

        for state in states {
            let encoded = serde_json::to_string(&state).expect("serialize application state");
            let decoded: FederationApplicationState =
                serde_json::from_str(&encoded).expect("deserialize application state");
            assert_eq!(decoded, state);
        }

        assert!(serde_json::from_str::<FederationApplicationState>(
            r#"{"state":"applied","response":{"code":11001,"detail":"spent"}}"#,
        )
        .is_err());
        assert!(
            serde_json::from_str::<FederationApplicationState>(r#"{"state":"rejected"}"#,).is_err()
        );
    }

    #[test]
    fn applied_operation_derives_direct_materialized_state_keys() {
        let mut journal = InMemoryFederationJournal::new();
        let entry = journal
            .append(mint_quote_envelope(1))
            .expect("append mint quote")
            .entry()
            .clone();

        let records = entry
            .materialized_state_keys()
            .expect("derive materialized-state keys");

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].operation_index, entry.index);
        assert_eq!(records[0].operation_id, entry.operation_id);
        assert_eq!(records[0].kind_label(), "mint_quote");
        assert_eq!(records[0].row_key(), "quote-1");
        assert!(matches!(
            &records[0].key,
            FederationMaterializedStateKey::MintQuote { quote } if quote == "quote-1"
        ));
    }

    #[test]
    fn materialized_state_digest_is_order_independent() {
        let first = FederationMaterializedStateSnapshot::from_rows([
            FederationMaterializedStateRow::new("proofs", "proof-y-1")
                .with_field("amount", "1")
                .with_field("state", "SPENT"),
            FederationMaterializedStateRow::new("mint_quotes", "quote-1")
                .with_field("amount", "1")
                .with_field("state", "ISSUED"),
        ]);
        let second = FederationMaterializedStateSnapshot::from_rows([
            FederationMaterializedStateRow::new("mint_quotes", "quote-1")
                .with_field("state", "ISSUED")
                .with_field("amount", "1"),
            FederationMaterializedStateRow::new("proofs", "proof-y-1")
                .with_field("state", "SPENT")
                .with_field("amount", "1"),
        ]);

        assert_eq!(
            first.digest().expect("first digest"),
            second.digest().expect("second digest")
        );
        assert_ne!(
            first.digest().expect("first digest"),
            FederationMaterializedStateDigest::genesis()
        );
    }

    #[test]
    fn materialized_state_row_fingerprints_are_redacted_and_ordered() {
        let snapshot = FederationMaterializedStateSnapshot::from_rows([
            FederationMaterializedStateRow::new("proof_states", "secret-proof-y")
                .with_field("state", "SPENT"),
            FederationMaterializedStateRow::new("mint_quotes", "secret-quote-id")
                .with_field("state", "ISSUED"),
        ]);

        let fingerprints = snapshot
            .row_fingerprints()
            .expect("materialized row fingerprints");
        let json = serde_json::to_string(&fingerprints).expect("fingerprint json");

        assert_eq!(fingerprints.len(), 2);
        assert_eq!(fingerprints[0].table, "mint_quotes");
        assert_eq!(fingerprints[1].table, "proof_states");
        assert!(!json.contains("secret-proof-y"));
        assert!(!json.contains("secret-quote-id"));
    }

    #[test]
    fn materialized_state_row_fingerprint_changes_when_field_changes() {
        let pending = FederationMaterializedStateRow::new("proof_states", "proof-y-1")
            .with_field("state", "PENDING")
            .fingerprint()
            .expect("pending fingerprint");
        let spent = FederationMaterializedStateRow::new("proof_states", "proof-y-1")
            .with_field("state", "SPENT")
            .fingerprint()
            .expect("spent fingerprint");

        assert_eq!(pending.table, spent.table);
        assert_eq!(pending.key_digest, spent.key_digest);
        assert_ne!(pending.row_digest, spent.row_digest);
    }

    #[test]
    fn materialized_state_digest_changes_when_row_field_changes() {
        let pending =
            FederationMaterializedStateSnapshot::from_rows([FederationMaterializedStateRow::new(
                "proofs",
                "proof-y-1",
            )
            .with_field("amount", "1")
            .with_field("state", "PENDING")]);
        let spent =
            FederationMaterializedStateSnapshot::from_rows([FederationMaterializedStateRow::new(
                "proofs",
                "proof-y-1",
            )
            .with_field("amount", "1")
            .with_field("state", "SPENT")]);

        assert_ne!(
            pending.digest().expect("pending digest"),
            spent.digest().expect("spent digest")
        );
    }

    #[test]
    fn materialized_state_digest_is_duplicate_sensitive() {
        let one =
            FederationMaterializedStateSnapshot::from_rows([FederationMaterializedStateRow::new(
                "blind_signatures",
                "b-1",
            )
            .with_field("amount", "1")]);
        let duplicated = FederationMaterializedStateSnapshot::from_rows([
            FederationMaterializedStateRow::new("blind_signatures", "b-1")
                .with_field("amount", "1"),
            FederationMaterializedStateRow::new("blind_signatures", "b-1")
                .with_field("amount", "1"),
        ]);

        assert_ne!(
            one.digest().expect("one digest"),
            duplicated.digest().expect("duplicated digest")
        );
    }

    #[test]
    fn journal_digest_serializes_as_hex() {
        let digest = FederationJournalDigest::genesis();
        let json = serde_json::to_string(&digest).expect("digest json");

        assert_eq!(json.len(), 66);
        assert_eq!(
            serde_json::from_str::<FederationJournalDigest>(&json).expect("digest from json"),
            digest
        );
        assert_eq!(
            FederationJournalDigest::from_slice(&digest.to_bytes()).expect("digest from bytes"),
            digest
        );
    }

    #[test]
    fn order_and_materialized_state_digest_golden_vectors() {
        let mut journal = InMemoryFederationJournal::new();
        let entry = journal
            .append(mint_quote_envelope(1))
            .expect("append vector operation")
            .entry()
            .clone();
        let snapshot = FederationMaterializedStateSnapshot::from_rows([
            FederationMaterializedStateRow::new("mint_quotes", "quote-1")
                .with_field("amount", "1")
                .with_field("state", "ISSUED"),
            FederationMaterializedStateRow::new("proofs", "proof-y-1")
                .with_field("amount", "1")
                .with_field("state", "SPENT"),
        ]);

        assert_eq!(
            FederationJournalDigest::genesis().to_hex(),
            "98719e56ebdf856720bdabe55f489300b0f8495dff738701b045c389a7f03c4e"
        );
        assert_eq!(
            entry.operation_id.to_string(),
            "38f4773d60f6466b4510f26029180b791d981a10594381efd673c69647b24995"
        );
        assert_eq!(
            entry.order_digest.to_hex(),
            "20ba1a34ebbbdf14941488c14db8dfd5516a5f845aa789ce902e32a51f7de392"
        );
        assert_eq!(
            FederationMaterializedStateDigest::genesis().to_hex(),
            "3bdc17a9cd55a76f38868a285dd337cadd9044db164ab2ec06e5c396e37dac16"
        );
        assert_eq!(
            snapshot.digest().expect("materialized digest").to_hex(),
            "05bb07bd3d72a521967c221d62f97e0cb6917926864c1f14b373386049501330"
        );
    }

    #[test]
    fn materialized_state_digest_serializes_as_hex() {
        let digest = FederationMaterializedStateDigest::genesis();
        let json = serde_json::to_string(&digest).expect("digest json");

        assert_eq!(json.len(), 66);
        assert_eq!(
            serde_json::from_str::<FederationMaterializedStateDigest>(&json)
                .expect("digest from json"),
            digest
        );
        assert_eq!(
            FederationMaterializedStateDigest::from_slice(&digest.to_bytes())
                .expect("digest from bytes"),
            digest
        );
    }

    #[test]
    fn journal_allows_same_quote_payment_state_only_when_identical() {
        let observation = FederationOperationEnvelope::new(
            federation_id(),
            super::super::FederationOperation::MeltQuotePayment(
                super::super::FederationMeltQuotePaymentObservation {
                    quote: "melt-quote".to_string(),
                    observer: super::super::MemberId::new(1).expect("member id"),
                    method: PaymentMethod::Custom("custom".to_string()),
                    state: crate::MeltQuoteState::Paid,
                    amount: Amount::from(10),
                    fee_reserve: Amount::from(1),
                    total_spent: Some(Amount::from(11)),
                    payment_id: None,
                    payment_proof: Some("preimage".to_string()),
                },
            ),
        );
        let mut changed_observation = observation.clone();
        if let super::super::FederationOperation::MeltQuotePayment(data) =
            &mut changed_observation.operation
        {
            data.payment_proof = Some("different-preimage".to_string());
        }

        let mut journal = InMemoryFederationJournal::new();
        journal.append(observation).expect("append observation");

        assert!(matches!(
            journal.append(changed_observation),
            Err(FederationError::ConflictingOperation { .. })
        ));
    }

    #[test]
    fn journal_allows_same_quote_payment_state_from_different_observers() {
        let observation = FederationOperationEnvelope::new(
            federation_id(),
            super::super::FederationOperation::MeltQuotePayment(
                super::super::FederationMeltQuotePaymentObservation {
                    quote: "melt-quote".to_string(),
                    observer: super::super::MemberId::new(1).expect("member id"),
                    method: PaymentMethod::Custom("custom".to_string()),
                    state: crate::MeltQuoteState::Paid,
                    amount: Amount::from(10),
                    fee_reserve: Amount::from(1),
                    total_spent: Some(Amount::from(11)),
                    payment_id: None,
                    payment_proof: Some("preimage".to_string()),
                },
            ),
        );
        let mut second_observer = observation.clone();
        if let super::super::FederationOperation::MeltQuotePayment(data) =
            &mut second_observer.operation
        {
            data.observer = super::super::MemberId::new(2).expect("member id");
        }

        let mut journal = InMemoryFederationJournal::new();
        journal
            .append(observation)
            .expect("append first observation");
        journal
            .append(second_observer)
            .expect("append second observer");

        assert_eq!(journal.entries().len(), 2);
    }

    #[test]
    fn from_base_and_entries_accepts_multi_key_consensus_rejected_at_base_zero_and_rejects_unheld()
    {
        use super::super::{
            FederationApplicationConflictKey, FederationApplicationOperation,
            FederationFrostApplicationId, FederationOperation,
        };

        let app_id = FederationFrostApplicationId::from_bytes([7; 32]).expect("app id");
        let make_app_env = |payload: &str, keys: &[&str]| {
            FederationOperationEnvelope::new(
                federation_id(),
                FederationOperation::Application(
                    FederationApplicationOperation::new(
                        app_id,
                        "multi_key_op",
                        &payload,
                        keys.iter()
                            .map(|key| {
                                FederationApplicationConflictKey::new("test", *key)
                                    .expect("conflict key")
                            })
                            .collect(),
                        Vec::new(),
                        None,
                        None,
                    )
                    .expect("application operation"),
                ),
            )
        };
        let evidence = |item_index: u64| {
            FederationJournalConsensusEvidence::new(
                0,
                item_index,
                0,
                super::super::MemberId::new(1).expect("member id"),
                0,
            )
        };

        // First op reserves ["shared-key", "unique-1"]; second op shares only "shared-key"
        // and has unheld "unique-2", so live finalization marks it ConsensusRejected.
        let op1 = make_app_env("op-1", &["shared-key", "unique-1"]);
        let op2 = make_app_env("op-2", &["shared-key", "unique-2"]);
        let mut live = InMemoryFederationJournal::new();
        live.append_finalized_inner(op1, evidence(0))
            .expect("finalize op1");
        live.append_finalized_inner(op2, evidence(1))
            .expect("finalize op2");
        assert_eq!(live.entries().len(), 2);
        assert_eq!(
            live.entries()[0].status(),
            FederationOperationStatus::Accepted
        );
        assert_eq!(
            live.entries()[1].application,
            FederationApplicationState::ConsensusRejected {}
        );

        // Reloading from base_next_index == 0 MUST succeed!
        let reloaded = InMemoryFederationJournal::from_base_and_entries(
            0,
            FederationJournalDigest::genesis(),
            live.entries().to_vec(),
        )
        .expect("reloading valid multi-key ConsensusRejected from base 0 must succeed");
        assert_eq!(reloaded.entries().len(), live.entries().len());
        assert_eq!(reloaded.latest_order_digest(), live.latest_order_digest());

        // A fabricated ConsensusRejected entry with ZERO held conflict keys must still be rejected.
        let unconflicted = make_app_env("op-3", &["unheld-1", "unheld-2"]);
        let mut bad_entries = live.entries().to_vec();
        let unconflicted_id = unconflicted.operation_id().expect("unconflicted op id");
        let prev_digest = bad_entries.last().expect("prev entry").order_digest;
        bad_entries.push(FederationJournalEntry {
            index: 2,
            operation_id: unconflicted_id,
            conflict_keys: unconflicted.operation.conflict_keys(),
            envelope: unconflicted,
            previous_order_digest: prev_digest,
            order_digest: prev_digest.append(2, unconflicted_id),
            consensus_evidence: Some(evidence(2)),
            application: FederationApplicationState::ConsensusRejected {},
        });
        assert!(matches!(
            InMemoryFederationJournal::from_base_and_entries(
                0,
                FederationJournalDigest::genesis(),
                bad_entries,
            ),
            Err(FederationError::ConflictingOperation { .. })
        ));
    }
}
