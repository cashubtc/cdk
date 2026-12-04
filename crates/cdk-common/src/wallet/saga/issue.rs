//! Issue (mint) saga types

use core::fmt;

use cashu::nuts::SecretKey;
use cashu::secret::Secret;
use cashu::{Amount, BlindedMessage};
use serde::{Deserialize, Serialize};

use crate::Error;

/// Refusal state recorded when the mint rejected an issue request after it was
/// sent.
///
/// Once recorded, recovery settles via `/restore` rather than letting a later
/// replay limit error discard the saga or its recovery material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueRefusalState {
    /// Mint returned `IssuedQuote` or `TransactionUnbalanced`; an empty
    /// `/restore` response may still compensate the saga.
    Refused,
    /// Mint reported `BlindedMessageAlreadySigned` (NUT-00 11003); recovery
    /// keeps the saga pending even if `/restore` returns empty.
    OutputsAlreadySigned,
}

/// Unblinding material stored for non-deterministic issue outputs (such as
/// outputs with spending conditions whose secrets cannot be re-derived from
/// keyset counters).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueRecoverySecret {
    /// Blinded message sent to the mint
    pub blinded_message: BlindedMessage,
    /// Unblinded proof secret
    pub secret: Secret,
    /// Blinding factor used to create `blinded_message`
    pub r: SecretKey,
    /// Output amount
    pub amount: Amount,
}

impl fmt::Debug for IssueRecoverySecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssueRecoverySecret")
            .field("amount", &self.amount)
            .field("keyset_id", &self.blinded_message.keyset_id)
            .field("secret", &"[REDACTED]")
            .field("r", &"[REDACTED]")
            .finish()
    }
}

/// States specific to mint (issue) saga
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueSagaState {
    /// Pre-mint secrets created and counter incremented, ready to request signatures
    SecretsPrepared,
    /// Mint request sent to mint, awaiting signatures for new proofs
    MintRequested,
}

impl std::fmt::Display for IssueSagaState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IssueSagaState::SecretsPrepared => write!(f, "secrets_prepared"),
            IssueSagaState::MintRequested => write!(f, "mint_requested"),
        }
    }
}

impl std::str::FromStr for IssueSagaState {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "secrets_prepared" => Ok(IssueSagaState::SecretsPrepared),
            "mint_requested" => Ok(IssueSagaState::MintRequested),
            _ => Err(Error::InvalidOperationState),
        }
    }
}

/// Operation-specific data for Mint operations
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MintOperationData {
    /// Quote ID (for single mint, or first quote in batch)
    quote_id: String,
    /// Quote IDs for batch operations
    ///
    /// If present, this is a batch operation. The batch may have one or more quotes.
    /// For backward compatibility with existing sagas, check this field first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quote_ids: Option<Vec<String>>,
    /// Whether this is a batch operation
    ///
    /// True if this was created by batch_mint, false for single mint.
    /// Used to determine which endpoint to use for replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_batch: Option<bool>,
    /// Amount to mint (total for batch)
    pub amount: crate::Amount,
    /// Derivation counter start
    pub counter_start: Option<u32>,
    /// Derivation counter end
    pub counter_end: Option<u32>,
    /// Blinded messages for recovery
    ///
    /// Stored so that if a crash occurs after the mint accepts the request,
    /// we can use these to query the mint for signatures and reconstruct proofs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blinded_messages: Option<Vec<BlindedMessage>>,
    /// Number of consecutive blinded messages assigned to each batch quote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_output_counts: Option<Vec<usize>>,
    /// Amount issued for each batch quote, in quote order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_quote_amounts: Option<Vec<crate::Amount>>,
    /// Unblinding secrets for non-deterministic outputs (e.g. spending conditions).
    ///
    /// Deterministic counter-derived outputs leave this `None` and re-derive
    /// secrets from the wallet seed and counter range on recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_secrets: Option<Vec<IssueRecoverySecret>>,
    /// Refusal state recorded after the mint rejected a sent issue request.
    ///
    /// Once set, recovery settles via `/restore` without discarding the saga on
    /// later replay limit errors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_refusal: Option<IssueRefusalState>,
    /// NUT-20 signature(s) sent with the original mint request so replay sends
    /// an identical payload and can hit the mint's NUT-19 cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_signatures: Option<Vec<Option<String>>>,
    /// Legacy NUT-20 signature(s) sent on fallback retry after the primary
    /// signature format was rejected, so replay hits a warm NUT-19 cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_request_signatures: Option<Vec<Option<String>>>,
    /// Per-quote `amount_issued` observed before the mint request was sent, in
    /// quote order, used to distinguish issuance of this quote from reuse of
    /// outputs signed for an earlier quote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_amount_issued_before: Option<Vec<crate::Amount>>,
}

impl MintOperationData {
    /// Create operation data for a single-quote mint operation.
    pub fn new_single(
        quote_id: String,
        amount: crate::Amount,
        counter_start: Option<u32>,
        counter_end: Option<u32>,
        blinded_messages: Option<Vec<BlindedMessage>>,
    ) -> Self {
        Self {
            quote_ids: Some(vec![quote_id.clone()]),
            quote_id,
            is_batch: Some(false),
            amount,
            counter_start,
            counter_end,
            blinded_messages,
            batch_output_counts: None,
            batch_quote_amounts: None,
            recovery_secrets: None,
            pending_refusal: None,
            request_signatures: None,
            legacy_request_signatures: None,
            quote_amount_issued_before: None,
        }
    }

    /// Create operation data for a batch mint operation.
    pub fn new_batch(
        quote_ids: Vec<String>,
        amount: crate::Amount,
        counter_start: Option<u32>,
        counter_end: Option<u32>,
        blinded_messages: Option<Vec<BlindedMessage>>,
    ) -> Self {
        let quote_id = quote_ids.first().cloned().unwrap_or_default();

        Self {
            quote_id,
            quote_ids: Some(quote_ids),
            is_batch: Some(true),
            amount,
            counter_start,
            counter_end,
            blinded_messages,
            batch_output_counts: None,
            batch_quote_amounts: None,
            recovery_secrets: None,
            pending_refusal: None,
            request_signatures: None,
            legacy_request_signatures: None,
            quote_amount_issued_before: None,
        }
    }

    /// Create operation data for a partitioned batch mint operation.
    pub fn new_partitioned_batch(
        quote_ids: Vec<String>,
        amount: crate::Amount,
        counter_start: Option<u32>,
        counter_end: Option<u32>,
        blinded_messages: Option<Vec<BlindedMessage>>,
        batch_output_counts: Vec<usize>,
        batch_quote_amounts: Vec<crate::Amount>,
    ) -> Self {
        let quote_id = quote_ids.first().cloned().unwrap_or_default();

        Self {
            quote_id,
            quote_ids: Some(quote_ids),
            is_batch: Some(true),
            amount,
            counter_start,
            counter_end,
            blinded_messages,
            batch_output_counts: Some(batch_output_counts),
            batch_quote_amounts: Some(batch_quote_amounts),
            recovery_secrets: None,
            pending_refusal: None,
            request_signatures: None,
            legacy_request_signatures: None,
            quote_amount_issued_before: None,
        }
    }

    /// Get the representative quote ID for this operation.
    pub fn primary_quote_id(&self) -> &str {
        &self.quote_id
    }

    /// Get all quote IDs for this operation.
    ///
    /// Returns quote_ids if this is a batch, otherwise wraps quote_id in a vec.
    pub fn quote_ids(&self) -> Vec<String> {
        if let Some(ref ids) = self.quote_ids {
            ids.clone()
        } else {
            vec![self.quote_id.clone()]
        }
    }

    /// Check if this is a batch operation.
    pub fn is_batch(&self) -> bool {
        self.is_batch.unwrap_or(false)
    }
}
