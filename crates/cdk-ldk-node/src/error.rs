//! LDK Node Errors

use thiserror::Error;

/// LDK Node Error
#[derive(Debug, Error)]
pub enum Error {
    /// LDK Node error
    #[error("LDK Node error: {0}")]
    LdkNode(#[from] ldk_node::NodeError),

    /// LDK Build error
    #[error("LDK Build error: {0}")]
    LdkBuild(#[from] ldk_node::BuildError),

    /// Failed to load or create the node seed
    #[error("LDK node entropy error: {0}")]
    Entropy(#[from] ldk_node::entropy::EntropyError),

    /// Legacy Electrum configuration
    #[error("LDK Node 0.8 no longer supports Electrum. Use Esplora or Bitcoin Core RPC.")]
    UnsupportedElectrum,

    /// Invalid description
    #[error("Invalid description")]
    InvalidDescription,

    /// Invalid payment hash
    #[error("Invalid payment hash")]
    InvalidPaymentHash,

    /// Invalid payment hash length
    #[error("Invalid payment hash length")]
    InvalidPaymentHashLength,

    /// Invalid payment ID length
    #[error("Invalid payment ID length")]
    InvalidPaymentIdLength,

    /// Invalid quote id
    #[error("Invalid quote id")]
    InvalidQuoteId,

    /// BOLT12 quote already has a dispatch claim or recorded payment id
    #[error("BOLT12 quote {quote_id} is already claimed")]
    Bolt12QuoteAlreadyClaimed {
        /// Quote id whose dispatch claim was rejected
        quote_id: String,
    },

    /// Database error
    #[error("Database error: {0}")]
    Database(String),

    /// Unknown invoice amount
    #[error("Unknown invoice amount")]
    UnknownInvoiceAmount,

    /// Could not send bolt11 payment
    #[error("Could not send bolt11 payment")]
    CouldNotSendBolt11,

    /// Could not send bolt11 without amount
    #[error("Could not send bolt11 without amount")]
    CouldNotSendBolt11WithoutAmount,

    /// Payment not found
    #[error("Payment not found")]
    PaymentNotFound,

    /// Could not get amount spent
    #[error("Could not get amount spent")]
    CouldNotGetAmountSpent,

    /// Could not get payment amount
    #[error("Could not get payment amount")]
    CouldNotGetPaymentAmount,

    /// Unexpected payment kind
    #[error("Unexpected payment kind")]
    UnexpectedPaymentKind,

    /// Unsupported payment identifier type
    #[error("Unsupported payment identifier type")]
    UnsupportedPaymentIdentifierType,

    /// Invalid payment direction
    #[error("Invalid payment direction")]
    InvalidPaymentDirection,

    /// Hex decode error
    #[error("Hex decode error: {0}")]
    HexDecode(#[from] cdk_common::util::hex::Error),

    /// JSON error
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Amount conversion error
    #[error("Amount conversion error: {0}")]
    AmountConversion(#[from] cdk_common::amount::Error),

    /// Invalid hex
    #[error("Invalid hex")]
    InvalidHex,
}

impl From<Error> for cdk_common::payment::Error {
    fn from(e: Error) -> Self {
        Self::Backend(Box::new(e))
    }
}
