//! Quote-related FFI types

use core::fmt;

use serde::{Deserialize, Serialize};

use super::amount::{Amount, CurrencyUnit};
use super::codec::decode_json;
use super::mint::MintUrl;
use crate::error::FfiError;

/// FFI-compatible MintQuote
#[derive(Clone, Serialize, Deserialize, uniffi::Record)]
pub struct MintQuote {
    /// Quote ID
    pub id: String,
    /// Requested or fixed quote amount, when defined by the payment method.
    ///
    /// Variable-amount methods such as onchain leave this unset and track
    /// funds through `amount_paid` and `amount_issued`.
    pub amount: Option<Amount>,
    /// Currency unit
    pub unit: CurrencyUnit,
    /// Payment request
    pub request: String,
    /// Quote state
    pub state: QuoteState,
    /// Expiry timestamp
    pub expiry: u64,
    /// Mint URL
    pub mint_url: MintUrl,
    /// Amount issued
    pub amount_issued: Amount,
    /// Amount paid
    pub amount_paid: Amount,
    /// Last update timestamp
    #[serde(default)]
    pub updated_at: u64,
    /// Estimated confirmation target in blocks for onchain quotes
    pub estimated_blocks: Option<u32>,
    /// Payment method
    pub payment_method: PaymentMethod,
    /// Secret key (optional, hex-encoded)
    pub secret_key: Option<String>,
    /// Operation ID that reserved this quote
    pub used_by_operation: Option<String>,
    /// Version for optimistic locking
    #[serde(default)]
    pub version: u32,
}

impl fmt::Debug for MintQuote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MintQuote")
            .field("id", &self.id)
            .field("amount", &self.amount)
            .field("unit", &self.unit)
            .field("request", &self.request)
            .field("state", &self.state)
            .field("expiry", &self.expiry)
            .field("mint_url", &self.mint_url)
            .field("amount_issued", &self.amount_issued)
            .field("amount_paid", &self.amount_paid)
            .field("updated_at", &self.updated_at)
            .field("estimated_blocks", &self.estimated_blocks)
            .field("payment_method", &self.payment_method)
            .field(
                "secret_key",
                &self.secret_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("used_by_operation", &self.used_by_operation)
            .field("version", &self.version)
            .finish()
    }
}

impl From<cdk::wallet::MintQuote> for MintQuote {
    fn from(quote: cdk::wallet::MintQuote) -> Self {
        Self {
            id: quote.id,
            amount: quote.amount.map(Into::into),
            unit: quote.unit.into(),
            request: quote.request,
            state: quote.state.into(),
            expiry: quote.expiry,
            mint_url: quote.mint_url.into(),
            amount_issued: quote.amount_issued.into(),
            amount_paid: quote.amount_paid.into(),
            updated_at: quote.updated_at,
            estimated_blocks: quote.estimated_blocks,
            payment_method: quote.payment_method.into(),
            secret_key: quote.secret_key.map(|sk| sk.to_secret_hex()),
            used_by_operation: quote.used_by_operation.map(|id| id.to_string()),
            version: quote.version,
        }
    }
}

impl TryFrom<MintQuote> for cdk::wallet::MintQuote {
    type Error = FfiError;

    fn try_from(quote: MintQuote) -> Result<Self, Self::Error> {
        let secret_key = quote
            .secret_key
            .map(|hex| cdk::nuts::SecretKey::from_hex(&hex))
            .transpose()
            .map_err(|e| FfiError::internal(format!("Invalid secret key: {}", e)))?;

        Ok(Self {
            id: quote.id,
            amount: quote.amount.map(Into::into),
            unit: quote.unit.into(),
            request: quote.request,
            state: quote.state.into(),
            expiry: quote.expiry,
            mint_url: quote.mint_url.try_into()?,
            amount_issued: quote.amount_issued.into(),
            amount_paid: quote.amount_paid.into(),
            updated_at: quote.updated_at,
            estimated_blocks: quote.estimated_blocks,
            payment_method: quote.payment_method.into(),
            secret_key,
            used_by_operation: quote.used_by_operation,
            version: quote.version,
        })
    }
}

/// FFI-compatible quote for a maximum cross-mint Lightning transfer.
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct CrossMintTransferQuote {
    /// Quote used to receive the Lightning payment at the destination mint.
    pub mint_quote: MintQuote,
    /// Quote used to pay the destination invoice from the source mint.
    pub melt_quote: MeltQuote,
    /// Input fee for spending all currently unspent source proofs.
    pub input_fee: Amount,
}

impl From<cdk::wallet::CrossMintTransferQuote> for CrossMintTransferQuote {
    fn from(quote: cdk::wallet::CrossMintTransferQuote) -> Self {
        Self {
            mint_quote: quote.mint_quote.into(),
            melt_quote: quote.melt_quote.into(),
            input_fee: quote.input_fee.into(),
        }
    }
}

/// Get total amount for a mint quote (amount paid)
#[uniffi::export]
pub fn mint_quote_total_amount(quote: &MintQuote) -> Result<Amount, FfiError> {
    let cdk_quote: cdk::wallet::MintQuote = quote.clone().try_into()?;
    Ok(cdk_quote.total_amount().into())
}

/// Check if mint quote is expired
#[uniffi::export]
pub fn mint_quote_is_expired(quote: &MintQuote, current_time: u64) -> Result<bool, FfiError> {
    let cdk_quote: cdk::wallet::MintQuote = quote.clone().try_into()?;
    Ok(cdk_quote.is_expired(current_time))
}

/// Get amount that can be minted from a mint quote
#[uniffi::export]
pub fn mint_quote_amount_mintable(quote: &MintQuote) -> Result<Amount, FfiError> {
    let cdk_quote: cdk::wallet::MintQuote = quote.clone().try_into()?;
    Ok(cdk_quote.amount_mintable().into())
}

/// Decode MintQuote from JSON string
///
/// Accepts both the native encoding and what [`encode_mint_quote`] writes,
/// which is this record's derived serde and differs in the spelling of the
/// unit and the state.
#[uniffi::export]
pub fn decode_mint_quote(json: String) -> Result<MintQuote, FfiError> {
    decode_json::<cdk::wallet::MintQuote, _>(&json)
}

/// Encode MintQuote to JSON string
#[uniffi::export]
pub fn encode_mint_quote(quote: MintQuote) -> Result<String, FfiError> {
    Ok(serde_json::to_string(&quote)?)
}

/// FFI-compatible MintQuoteBolt11Response
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct MintQuoteBolt11Response {
    /// Quote ID
    pub quote: String,
    /// Request string
    pub request: String,
    /// Payment method
    pub method: PaymentMethod,
    /// State of the quote
    pub state: QuoteState,
    /// Expiry timestamp (optional)
    pub expiry: Option<u64>,
    /// Amount (optional)
    pub amount: Option<Amount>,
    /// Unit (optional)
    pub unit: Option<CurrencyUnit>,
    /// Amount paid
    pub amount_paid: Amount,
    /// Amount issued
    pub amount_issued: Amount,
    /// Last update timestamp
    pub updated_at: u64,
    /// Pubkey (optional)
    pub pubkey: Option<String>,
}

impl From<cdk::nuts::MintQuoteBolt11Response<String>> for MintQuoteBolt11Response {
    fn from(response: cdk::nuts::MintQuoteBolt11Response<String>) -> Self {
        Self {
            quote: response.quote,
            request: response.request,
            method: response.method.into(),
            state: response.state.into(),
            expiry: response.expiry,
            amount: response.amount.map(Into::into),
            unit: response.unit.map(Into::into),
            amount_paid: response.amount_paid.into(),
            amount_issued: response.amount_issued.into(),
            updated_at: response.updated_at,
            pubkey: response.pubkey.map(|p| p.to_string()),
        }
    }
}

impl From<cdk::wallet::MintQuote> for MintQuoteBolt11Response {
    fn from(quote: cdk::wallet::MintQuote) -> Self {
        Self {
            quote: quote.id,
            request: quote.request,
            method: quote.payment_method.into(),
            state: quote.state.into(),
            expiry: Some(quote.expiry),
            amount: quote.amount.map(Into::into),
            unit: Some(quote.unit.into()),
            amount_paid: quote.amount_paid.into(),
            amount_issued: quote.amount_issued.into(),
            updated_at: quote.updated_at,
            pubkey: quote.secret_key.map(|sk| sk.public_key().to_string()),
        }
    }
}

/// FFI-compatible MintQuoteCustomResponse
///
/// This is a unified response type for custom payment methods that includes
/// extra fields for method-specific data (e.g., ehash share).
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct MintQuoteCustomResponse {
    /// Quote ID
    pub quote: String,
    /// Request string
    pub request: String,
    /// Payment method
    pub method: PaymentMethod,
    /// Expiry timestamp (optional)
    pub expiry: Option<u64>,
    /// Amount (optional)
    pub amount: Option<Amount>,
    /// Amount paid
    pub amount_paid: Amount,
    /// Amount issued
    pub amount_issued: Amount,
    /// Last update timestamp
    pub updated_at: u64,
    /// Unit (optional)
    pub unit: Option<CurrencyUnit>,
    /// Pubkey (optional)
    pub pubkey: Option<String>,
    /// Extra payment-method-specific fields as JSON string
    ///
    /// These fields are flattened into the JSON representation, allowing
    /// custom payment methods to include additional data without nesting.
    pub extra: Option<String>,
}

impl From<cdk::nuts::MintQuoteCustomResponse<String>> for MintQuoteCustomResponse {
    fn from(response: cdk::nuts::MintQuoteCustomResponse<String>) -> Self {
        let extra = if response.extra.is_null() {
            None
        } else {
            Some(response.extra.to_string())
        };

        Self {
            quote: response.quote,
            request: response.request,
            method: response.method.into(),
            expiry: response.expiry,
            amount: response.amount.map(Into::into),
            amount_paid: response.amount_paid.into(),
            amount_issued: response.amount_issued.into(),
            updated_at: response.updated_at,
            unit: response.unit.map(Into::into),
            pubkey: response.pubkey.map(|p| p.to_string()),
            extra,
        }
    }
}

/// FFI-compatible MeltQuoteBolt11Response
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct MeltQuoteBolt11Response {
    /// Quote ID
    pub quote: String,
    /// Payment method
    pub method: PaymentMethod,
    /// Amount
    pub amount: Amount,
    /// Fee reserve
    pub fee_reserve: Amount,
    /// State of the quote
    pub state: QuoteState,
    /// Expiry timestamp
    pub expiry: u64,
    /// Payment proof (optional)
    pub payment_proof: Option<String>,
    /// Request string (optional)
    pub request: Option<String>,
    /// Unit (optional)
    pub unit: Option<CurrencyUnit>,
}

impl From<cdk::nuts::MeltQuoteBolt11Response<String>> for MeltQuoteBolt11Response {
    fn from(response: cdk::nuts::MeltQuoteBolt11Response<String>) -> Self {
        Self {
            quote: response.quote,
            method: response.method.into(),
            amount: response.amount.into(),
            fee_reserve: response.fee_reserve.into(),
            state: response.state.into(),
            expiry: response.expiry,
            payment_proof: response.payment_preimage,
            request: response.request,
            unit: response.unit.map(Into::into),
        }
    }
}

/// FFI-compatible MeltQuoteCustomResponse
///
/// This is a unified response type for custom payment methods that includes
/// extra fields for method-specific data.
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct MeltQuoteCustomResponse {
    /// Quote ID
    pub quote: String,
    /// Payment method
    pub method: PaymentMethod,
    /// Amount
    pub amount: Amount,
    /// Fee reserve
    pub fee_reserve: Option<Amount>,
    /// State of the quote
    pub state: QuoteState,
    /// Expiry timestamp
    pub expiry: u64,
    /// Payment proof (optional)
    pub payment_proof: Option<String>,
    /// Request string (optional)
    pub request: Option<String>,
    /// Unit (optional)
    pub unit: Option<CurrencyUnit>,
    /// Extra payment-method-specific fields as JSON string
    ///
    /// These fields are flattened into the JSON representation, allowing
    /// custom payment methods to include additional data without nesting.
    pub extra: Option<String>,
}

impl From<cdk::nuts::MeltQuoteCustomResponse<String>> for MeltQuoteCustomResponse {
    fn from(response: cdk::nuts::MeltQuoteCustomResponse<String>) -> Self {
        let extra = if response.extra.is_null() {
            None
        } else {
            Some(response.extra.to_string())
        };

        Self {
            quote: response.quote,
            method: response.method.into(),
            amount: response.amount.into(),
            fee_reserve: response.fee_reserve.map(Into::into),
            state: response.state.into(),
            expiry: response.expiry,
            payment_proof: response.payment_preimage,
            request: response.request,
            unit: response.unit.map(Into::into),
            extra,
        }
    }
}

/// FFI-compatible PaymentMethod
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
pub enum PaymentMethod {
    /// Bolt11 payment type
    Bolt11,
    /// Bolt12 payment type
    Bolt12,
    /// Onchain Bitcoin payment type
    Onchain,
    /// Custom payment type
    Custom { method: String },
}

impl From<cdk::nuts::PaymentMethod> for PaymentMethod {
    fn from(method: cdk::nuts::PaymentMethod) -> Self {
        match method.as_str() {
            "bolt11" => Self::Bolt11,
            "bolt12" => Self::Bolt12,
            "onchain" => Self::Onchain,
            s => Self::Custom {
                method: s.to_string(),
            },
        }
    }
}

impl From<PaymentMethod> for cdk::nuts::PaymentMethod {
    fn from(method: PaymentMethod) -> Self {
        match method {
            PaymentMethod::Bolt11 => Self::from("bolt11"),
            PaymentMethod::Bolt12 => Self::from("bolt12"),
            PaymentMethod::Onchain => Self::from("onchain"),
            PaymentMethod::Custom { method } => Self::from(method),
        }
    }
}

/// FFI-compatible MintQuoteOnchainResponse.
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct MintQuoteOnchainResponse {
    /// Quote ID
    pub quote: String,
    /// Bitcoin address to pay
    pub request: String,
    /// Payment method
    pub method: PaymentMethod,
    /// Unit
    pub unit: CurrencyUnit,
    /// Expiry timestamp
    pub expiry: Option<u64>,
    /// NUT-20 public key
    pub pubkey: String,
    /// Total confirmed amount paid to the onchain address
    pub amount_paid: Amount,
    /// Amount already issued for this quote
    pub amount_issued: Amount,
    /// Last update timestamp
    pub updated_at: u64,
}

impl From<cdk::nuts::MintQuoteOnchainResponse<String>> for MintQuoteOnchainResponse {
    fn from(response: cdk::nuts::MintQuoteOnchainResponse<String>) -> Self {
        Self {
            quote: response.quote,
            request: response.request,
            method: response.method.into(),
            unit: response.unit.into(),
            expiry: response.expiry,
            pubkey: response.pubkey.to_string(),
            amount_paid: response.amount_paid.into(),
            amount_issued: response.amount_issued.into(),
            updated_at: response.updated_at,
        }
    }
}

/// Fee option for an onchain melt quote.
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct MeltQuoteOnchainFeeOption {
    /// Server-assigned identifier the wallet echoes back to select this option
    pub fee_index: u32,
    /// Maximum onchain transaction fee the mint may charge
    pub fee_reserve: Amount,
    /// Estimated confirmation target in blocks
    pub estimated_blocks: u32,
}

impl From<cdk::nuts::nut30::MeltQuoteOnchainFeeOption> for MeltQuoteOnchainFeeOption {
    fn from(option: cdk::nuts::nut30::MeltQuoteOnchainFeeOption) -> Self {
        Self {
            fee_index: option.fee_index,
            fee_reserve: option.fee_reserve.into(),
            estimated_blocks: option.estimated_blocks,
        }
    }
}

/// FFI-compatible MeltQuoteOnchainResponse.
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct MeltQuoteOnchainResponse {
    /// Quote ID
    pub quote: String,
    /// Payment method
    pub method: PaymentMethod,
    /// Amount being paid to the onchain address
    pub amount: Amount,
    /// Unit
    pub unit: CurrencyUnit,
    /// Quote state
    pub state: QuoteState,
    /// Expiry timestamp
    pub expiry: u64,
    /// Bitcoin address to pay
    pub request: String,
    /// Available onchain fee options
    pub fee_options: Vec<MeltQuoteOnchainFeeOption>,
    /// Selected fee option index, once execution has started
    pub selected_fee_index: Option<u32>,
    /// Broadcast outpoint (`txid:vout`), once available
    pub outpoint: Option<String>,
    /// Change blind signatures as JSON, when the mint returns change
    pub change: Option<String>,
}

impl From<cdk::nuts::MeltQuoteOnchainResponse<String>> for MeltQuoteOnchainResponse {
    fn from(response: cdk::nuts::MeltQuoteOnchainResponse<String>) -> Self {
        let change = response
            .change
            .as_ref()
            .and_then(|change| serde_json::to_string(change).ok());

        Self {
            quote: response.quote,
            method: response.method.into(),
            amount: response.amount.into(),
            unit: response.unit.into(),
            state: response.state.into(),
            expiry: response.expiry,
            request: response.request,
            fee_options: response.fee_options.into_iter().map(Into::into).collect(),
            selected_fee_index: response.selected_fee_index,
            outpoint: response.outpoint,
            change,
        }
    }
}

/// FFI-compatible MeltQuote
#[derive(Clone, Serialize, Deserialize, uniffi::Record)]
pub struct MeltQuote {
    /// Quote ID
    pub id: String,
    /// Mint URL
    pub mint_url: Option<MintUrl>,
    /// Quote amount
    pub amount: Amount,
    /// Currency unit
    pub unit: CurrencyUnit,
    /// Payment request
    pub request: String,
    /// Fee reserve
    pub fee_reserve: Amount,
    /// Quote state
    pub state: QuoteState,
    /// Expiry timestamp
    pub expiry: u64,
    /// Payment proof (e.g. Lightning preimage or onchain outpoint)
    ///
    /// The alias reads the name this field had before it covered onchain
    /// outpoints, so the fallback decoder keeps the proof of a quote a host
    /// persisted then.
    #[serde(alias = "payment_preimage")]
    pub payment_proof: Option<String>,
    /// Estimated confirmation target in blocks for onchain quotes
    pub estimated_blocks: Option<u32>,
    /// Selected fee option index for onchain quotes
    pub fee_index: Option<u32>,
    /// Payment method
    pub payment_method: PaymentMethod,
    /// Operation ID that reserved this quote
    pub used_by_operation: Option<String>,
    /// Version for optimistic locking
    #[serde(default)]
    pub version: u32,
}

impl fmt::Debug for MeltQuote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeltQuote")
            .field("id", &self.id)
            .field("mint_url", &self.mint_url)
            .field("amount", &self.amount)
            .field("unit", &self.unit)
            .field("request", &self.request)
            .field("fee_reserve", &self.fee_reserve)
            .field("state", &self.state)
            .field("expiry", &self.expiry)
            .field(
                "payment_proof",
                &self.payment_proof.as_ref().map(|_| "[REDACTED]"),
            )
            .field("estimated_blocks", &self.estimated_blocks)
            .field("fee_index", &self.fee_index)
            .field("payment_method", &self.payment_method)
            .field("used_by_operation", &self.used_by_operation)
            .field("version", &self.version)
            .finish()
    }
}

impl From<cdk::wallet::MeltQuote> for MeltQuote {
    fn from(quote: cdk::wallet::MeltQuote) -> Self {
        Self {
            id: quote.id.clone(),
            mint_url: quote.mint_url.map(Into::into),
            amount: quote.amount.into(),
            unit: quote.unit.clone().into(),
            request: quote.request.clone(),
            fee_reserve: quote.fee_reserve.into(),
            state: quote.state.into(),
            expiry: quote.expiry,
            payment_proof: quote.payment_proof.clone(),
            estimated_blocks: quote.estimated_blocks,
            fee_index: quote.fee_index,
            payment_method: quote.payment_method.into(),
            used_by_operation: quote.used_by_operation.map(|id| id.to_string()),
            version: quote.version,
        }
    }
}

impl TryFrom<MeltQuote> for cdk::wallet::MeltQuote {
    type Error = FfiError;

    fn try_from(quote: MeltQuote) -> Result<Self, Self::Error> {
        Ok(Self {
            id: quote.id,
            mint_url: quote.mint_url.map(|m| m.try_into()).transpose()?,
            amount: quote.amount.into(),
            unit: quote.unit.into(),
            request: quote.request,
            fee_reserve: quote.fee_reserve.into(),
            state: quote.state.into(),
            expiry: quote.expiry,
            payment_proof: quote.payment_proof,
            estimated_blocks: quote.estimated_blocks,
            fee_index: quote.fee_index,
            payment_method: quote.payment_method.into(),
            used_by_operation: quote.used_by_operation,
            version: quote.version,
        })
    }
}

impl MeltQuote {
    /// Convert MeltQuote to JSON string
    pub fn to_json(&self) -> Result<String, FfiError> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Decode MeltQuote from JSON string
///
/// Accepts both the native encoding and what [`encode_melt_quote`] writes,
/// which is this record's derived serde and differs in the spelling of the
/// unit and the state.
#[uniffi::export]
pub fn decode_melt_quote(json: String) -> Result<MeltQuote, FfiError> {
    decode_json::<cdk::wallet::MeltQuote, _>(&json)
}

/// Encode MeltQuote to JSON string
#[uniffi::export]
pub fn encode_melt_quote(quote: MeltQuote) -> Result<String, FfiError> {
    Ok(serde_json::to_string(&quote)?)
}

/// FFI-compatible QuoteState
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
pub enum QuoteState {
    Unpaid,
    Paid,
    Pending,
    Issued,
    /// Melt quote whose payment outcome is not known yet
    Unknown,
    /// Melt quote whose payment failed
    Failed,
}

impl From<cdk::nuts::nut05::QuoteState> for QuoteState {
    fn from(state: cdk::nuts::nut05::QuoteState) -> Self {
        match state {
            cdk::nuts::nut05::QuoteState::Unpaid => QuoteState::Unpaid,
            cdk::nuts::nut05::QuoteState::Paid => QuoteState::Paid,
            cdk::nuts::nut05::QuoteState::Pending => QuoteState::Pending,
            cdk::nuts::nut05::QuoteState::Unknown => QuoteState::Unknown,
            cdk::nuts::nut05::QuoteState::Failed => QuoteState::Failed,
        }
    }
}

impl From<QuoteState> for cdk::nuts::nut05::QuoteState {
    fn from(state: QuoteState) -> Self {
        match state {
            QuoteState::Unpaid => cdk::nuts::nut05::QuoteState::Unpaid,
            QuoteState::Paid => cdk::nuts::nut05::QuoteState::Paid,
            QuoteState::Pending => cdk::nuts::nut05::QuoteState::Pending,
            QuoteState::Issued => cdk::nuts::nut05::QuoteState::Paid, // Map issued to paid for melt quotes
            QuoteState::Unknown => cdk::nuts::nut05::QuoteState::Unknown,
            QuoteState::Failed => cdk::nuts::nut05::QuoteState::Failed,
        }
    }
}

impl From<cdk::nuts::MintQuoteState> for QuoteState {
    fn from(state: cdk::nuts::MintQuoteState) -> Self {
        match state {
            cdk::nuts::MintQuoteState::Unpaid => QuoteState::Unpaid,
            cdk::nuts::MintQuoteState::Paid => QuoteState::Paid,
            cdk::nuts::MintQuoteState::Issued => QuoteState::Issued,
        }
    }
}

impl From<QuoteState> for cdk::nuts::MintQuoteState {
    fn from(state: QuoteState) -> Self {
        match state {
            QuoteState::Unpaid => cdk::nuts::MintQuoteState::Unpaid,
            QuoteState::Paid => cdk::nuts::MintQuoteState::Paid,
            QuoteState::Issued => cdk::nuts::MintQuoteState::Issued,
            QuoteState::Pending => cdk::nuts::MintQuoteState::Unpaid,
            // Melt-only states, a mint quote is never in them
            QuoteState::Unknown | QuoteState::Failed => cdk::nuts::MintQuoteState::Unpaid,
        }
    }
}

// Note: MeltQuoteState is the same as nut05::QuoteState, so we don't need a separate impl

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mint_quote_conversion_preserves_persisted_state() {
        let mut quote = cdk::wallet::MintQuote::new(
            "quote-id".to_string(),
            "https://mint.example.com".parse().unwrap(),
            cdk::nuts::PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Onchain),
            None,
            cdk::nuts::CurrencyUnit::Sat,
            "address".to_string(),
            1_000,
            None,
        );
        quote.version = 7;
        quote.used_by_operation = Some("operation-id".to_string());
        quote.amount_paid = 1_000.into();
        quote.amount_issued = 250.into();
        quote.updated_at = 123;
        quote.update_state_from_amounts();

        let ffi = MintQuote::from(quote.clone());
        let round_trip = cdk::wallet::MintQuote::try_from(ffi).unwrap();
        assert_eq!(round_trip, quote);
    }

    #[test]
    fn mint_quote_debug_redacts_secret_key_and_keeps_quote_id() {
        let secret = "mint-quote-secret-key";
        let quote = MintQuote {
            id: "public-quote-id".to_string(),
            amount: Some(Amount::new(100)),
            unit: CurrencyUnit::Sat,
            request: "payment-request".to_string(),
            state: QuoteState::Paid,
            expiry: 1_000,
            mint_url: MintUrl {
                url: "https://mint.example.com".to_string(),
            },
            amount_issued: Amount::zero(),
            amount_paid: Amount::new(100),
            updated_at: 500,
            estimated_blocks: None,
            payment_method: PaymentMethod::Bolt11,
            secret_key: Some(secret.to_string()),
            used_by_operation: Some("operation-id".to_string()),
            version: 1,
        };

        let debug = format!("{quote:?}");

        assert!(debug.contains("public-quote-id"));
        assert!(!debug.contains(secret));
        assert!(debug.contains("secret_key: Some(\"[REDACTED]\")"));
    }

    #[test]
    fn melt_quote_debug_redacts_payment_proof_and_keeps_quote_id() {
        let secret = "ffi-melt-payment-preimage";
        let quote = MeltQuote {
            id: "public-melt-quote-id".to_string(),
            mint_url: None,
            amount: Amount::new(100),
            unit: CurrencyUnit::Sat,
            request: "public-payment-request".to_string(),
            fee_reserve: Amount::new(1),
            state: QuoteState::Paid,
            expiry: 1_000,
            payment_proof: Some(secret.to_string()),
            estimated_blocks: None,
            fee_index: None,
            payment_method: PaymentMethod::Bolt11,
            used_by_operation: None,
            version: 0,
        };

        let debug = format!("{quote:?}");

        assert!(debug.contains("public-melt-quote-id"));
        assert!(debug.contains("payment_proof: Some(\"[REDACTED]\")"));
        assert!(!debug.contains(secret));
    }

    /// `encode_mint_quote` writes this record's derived serde, which spells the
    /// unit and the state differently from the native type the decoder reads,
    /// so a quote a host persisted has to decode through the fallback.
    #[test]
    fn a_mint_quote_encoded_by_this_crate_still_decodes() {
        let quote = MintQuote {
            id: "quote-id".to_string(),
            amount: Some(Amount::new(100)),
            unit: CurrencyUnit::Custom {
                unit: "usdt".to_string(),
            },
            request: "payment-request".to_string(),
            state: QuoteState::Issued,
            expiry: 1_000,
            mint_url: MintUrl {
                url: "https://mint.example.com".to_string(),
            },
            amount_issued: Amount::new(100),
            amount_paid: Amount::new(100),
            updated_at: 500,
            estimated_blocks: None,
            payment_method: PaymentMethod::Bolt11,
            secret_key: None,
            used_by_operation: Some("operation-id".to_string()),
            version: 1,
        };

        let json = encode_mint_quote(quote.clone()).unwrap();
        let decoded = decode_mint_quote(json.clone()).unwrap();

        assert_eq!(decoded.unit, quote.unit);
        assert_eq!(decoded.state, quote.state);
        assert_eq!(encode_mint_quote(decoded).unwrap(), json);
    }

    /// A failed or unknown melt payment must not come back as unpaid, either
    /// to the app or through an FFI wallet database.
    #[test]
    fn melt_quote_keeps_failed_and_unknown_states() {
        let ffi_quote = MeltQuote {
            id: "quote-id".to_string(),
            mint_url: Some(MintUrl {
                url: "https://mint.example.com".to_string(),
            }),
            amount: Amount::new(100),
            unit: CurrencyUnit::Sat,
            request: "payment-request".to_string(),
            fee_reserve: Amount::new(1),
            state: QuoteState::Unpaid,
            expiry: 1_000,
            payment_proof: None,
            estimated_blocks: None,
            fee_index: None,
            payment_method: PaymentMethod::Bolt11,
            used_by_operation: None,
            version: 0,
        };
        let mut quote = cdk::wallet::MeltQuote::try_from(ffi_quote).unwrap();

        for state in [
            cdk::nuts::nut05::QuoteState::Failed,
            cdk::nuts::nut05::QuoteState::Unknown,
        ] {
            assert_eq!(
                cdk::nuts::nut05::QuoteState::from(QuoteState::from(state)),
                state
            );

            quote.state = state;
            let ffi = MeltQuote::from(quote.clone());
            assert_ne!(ffi.state, QuoteState::Unpaid);
            let round_trip = cdk::wallet::MeltQuote::try_from(ffi).unwrap();
            assert_eq!(round_trip.state, state);
        }
    }

    #[test]
    fn a_melt_quote_encoded_by_this_crate_still_decodes() {
        let quote = MeltQuote {
            id: "quote-id".to_string(),
            mint_url: Some(MintUrl {
                url: "https://mint.example.com".to_string(),
            }),
            amount: Amount::new(100),
            unit: CurrencyUnit::Custom {
                unit: "usdt".to_string(),
            },
            request: "payment-request".to_string(),
            fee_reserve: Amount::new(1),
            state: QuoteState::Paid,
            expiry: 1_000,
            payment_proof: None,
            estimated_blocks: None,
            fee_index: None,
            payment_method: PaymentMethod::Bolt11,
            used_by_operation: None,
            version: 0,
        };

        let json = encode_melt_quote(quote.clone()).unwrap();
        let decoded = decode_melt_quote(json.clone()).unwrap();

        assert_eq!(decoded.unit, quote.unit);
        assert_eq!(decoded.state, quote.state);
        assert_eq!(encode_melt_quote(decoded).unwrap(), json);
    }

    /// A paid quote written before the proof rename carries the preimage under
    /// its old name, and its state spelling sends it down the fallback arm,
    /// where only this record's serde decides whether the proof survives.
    #[test]
    fn a_melt_quote_encoded_before_the_proof_rename_keeps_its_proof() {
        let preimage = "5f2b1c8e4a7d0936bb15c4e2f80a6d731c9e4b028da5f36194c7e0b82d41a6f3";
        let json = format!(
            r#"{{"id":"quote-id","mint_url":"https://mint.example.com","amount":100,"unit":"Sat","request":"payment-request","fee_reserve":1,"state":"Paid","expiry":1000,"payment_preimage":"{preimage}","payment_method":"Bolt11","used_by_operation":null,"version":0}}"#
        );

        let decoded = decode_melt_quote(json).unwrap();

        assert_eq!(decoded.payment_proof.as_deref(), Some(preimage));
        assert_eq!(decoded.state, QuoteState::Paid);
        assert!(encode_melt_quote(decoded).unwrap().contains(preimage));
    }
}

/// Options for inspecting or importing locked mint quotes.
#[derive(Debug, uniffi::Record)]
pub struct QuoteRecoveryRequest {
    /// Payment method to query.
    pub method: PaymentMethod,
    /// Inclusive starting counter.
    pub from_counter: u64,
    /// Exclusive ending counter.
    pub to_counter: u64,
    /// Historical compressed identity for NUT-13 type 0x04. Omit for NUT-20 BIP32.
    pub historical_mint_identity: Option<String>,
    /// Maximum number of keys per request.
    pub batch_size: Option<u64>,
    /// Maximum number of quotes per response.
    pub page_size: Option<u64>,
    /// Filter out quotes with no remaining paid value.
    pub only_mintable: bool,
    /// Save verified quotes with their recovered keys.
    pub import: bool,
}

impl TryFrom<QuoteRecoveryRequest> for cdk::wallet::quote_recovery::QuoteRecoveryRequest {
    type Error = FfiError;

    fn try_from(request: QuoteRecoveryRequest) -> Result<Self, Self::Error> {
        use cdk::wallet::quote_recovery::QuoteKeyDerivation;
        let nonzero = |value: Option<u64>| {
            value
                .map(|value| {
                    std::num::NonZeroU64::new(value)
                        .ok_or_else(|| FfiError::internal("Quote recovery limits must be positive"))
                })
                .transpose()
        };
        let derivation = match request.historical_mint_identity {
            Some(identity) => QuoteKeyDerivation::Nut13(
                cdk::nuts::PublicKey::from_hex(&identity).map_err(FfiError::internal)?,
            ),
            None => QuoteKeyDerivation::Nut20,
        };
        Ok(Self {
            method: request.method.into(),
            counters: request.from_counter..request.to_counter,
            derivation,
            batch_size: nonzero(request.batch_size)?,
            page_size: nonzero(request.page_size)?,
            only_mintable: request.only_mintable,
            import: request.import,
            cancellation: None,
        })
    }
}

/// One verified match in a quote recovery scan.
#[derive(Debug, uniffi::Record)]
pub struct RecoveredMintQuote {
    /// Mint quote ID.
    pub id: String,
    /// Counter corresponding to the quote lock.
    pub counter: u64,
    /// Paid amount.
    pub amount_paid: Amount,
    /// Issued amount.
    pub amount_issued: Amount,
    /// Timestamp of the reported accounting.
    pub updated_at: u64,
    /// Whether the match was imported.
    pub imported: bool,
}

/// Progress through the requested range and any verified matches.
#[derive(Debug, uniffi::Record)]
pub struct QuoteRecoveryReport {
    /// Scan's original starting counter.
    pub from_counter: u64,
    /// First counter whose full page traversal is incomplete.
    pub next_counter: u64,
    /// Scan's requested exclusive end.
    pub to_counter: u64,
    /// NUT-13 identity scope examined, if supplied.
    pub derivation_identity: Option<String>,
    /// Verified matches in the wallet's unit.
    pub quotes: Vec<RecoveredMintQuote>,
    /// Cause of incomplete traversal, if any.
    pub stopped: Option<String>,
}

impl From<cdk::wallet::quote_recovery::QuoteRecoveryReport> for QuoteRecoveryReport {
    fn from(report: cdk::wallet::quote_recovery::QuoteRecoveryReport) -> Self {
        Self {
            from_counter: report.from_counter,
            next_counter: report.next_counter,
            to_counter: report.to_counter,
            derivation_identity: report.derivation_identity.map(|key| key.to_string()),
            quotes: report
                .quotes
                .into_iter()
                .map(|quote| RecoveredMintQuote {
                    id: quote.id,
                    counter: quote.counter,
                    amount_paid: quote.amount_paid.into(),
                    amount_issued: quote.amount_issued.into(),
                    updated_at: quote.updated_at,
                    imported: quote.imported,
                })
                .collect(),
            stopped: report.stopped,
        }
    }
}
