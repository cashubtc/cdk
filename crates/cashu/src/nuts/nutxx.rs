//! Draft NUT-XX primary mint advertisement and proof-state feed.

use serde::{Deserialize, Serialize};

use crate::{MintUrl, State};

/// Public NUT-XX settings for a primary mint.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PrimarySettings {
    /// Whether this mint supports NUT-XX.
    pub supported: bool,
    /// The reserve shared by the nominated delegates.
    pub reserves: [Reserve; 1],
    /// Nominated delegates in order of increasing delay.
    pub delegates: Vec<Delegate>,
    /// Proof-state feed endpoints.
    pub firehose: FirehoseUrls,
}

/// Public hints for the enrolled on-chain reserve.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Reserve {
    /// Reserve payment method.
    pub method: String,
    /// Optional watch-only output descriptor.
    pub descriptor: Option<String>,
    /// Optional reserve address.
    pub address: Option<String>,
}

/// A nominated delegate.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Delegate {
    /// URL of the delegate mint.
    pub mint_url: MintUrl,
    /// Lowercase hex x-only Taproot leaf key.
    pub pubkey: String,
    /// Relative timelock in blocks.
    pub delay: u16,
}

/// URLs for mirror replication.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FirehoseUrls {
    /// Server-Sent Events endpoint.
    pub sse: String,
    /// Batch catch-up endpoint.
    pub http: String,
}

/// A request for one or more sequence ranges or individual events.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct BatchRequest {
    /// Inclusive sequence ranges.
    #[serde(default)]
    pub ranges: Vec<SequenceRange>,
    /// Individual sequence numbers.
    #[serde(default)]
    pub indexes: Vec<i64>,
}

/// An inclusive sequence range.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
pub struct SequenceRange {
    /// First sequence number.
    pub from: i64,
    /// Last sequence number, or the current head when omitted.
    pub to: Option<i64>,
}

/// One committed transition in the issuer's proof-state feed.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProofStateEvent {
    /// Gap-free sequence number.
    pub seq: i64,
    /// Issuer-specific hash of the compressed proof identifier.
    pub proof_hash: String,
    /// New proof state.
    pub state: State,
}

/// A page of events and the head observed in the same read.
#[derive(Debug, Deserialize, Serialize)]
pub struct FirehoseResponse {
    /// An ascending prefix of the requested events.
    pub events: Vec<ProofStateEvent>,
    /// Highest committed sequence or -1 for an empty feed.
    pub latest: i64,
}
