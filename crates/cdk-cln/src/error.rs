//! CLN Errors

use thiserror::Error;

/// CLN Error
#[derive(Debug, Error)]
pub enum Error {
    /// Invoice amount not defined
    #[error("Unknown invoice amount")]
    UnknownInvoiceAmount,
    /// Wrong CLN response
    #[error("Wrong CLN response")]
    WrongClnResponse,
    /// Unknown invoice
    #[error("Unknown invoice")]
    UnknownInvoice,
    /// Fetched BOLT12 invoice does not match the requested amount
    #[error("BOLT12 invoice amount mismatch: requested {requested_msat} msat, invoice {invoice_msat} msat")]
    Bolt12InvoiceAmountMismatch {
        /// Amount sent in the invoice request
        requested_msat: u64,
        /// Amount the returned invoice asks for
        invoice_msat: u64,
    },
    /// Invalid payment hash
    #[error("Invalid hash")]
    InvalidHash,
    /// Invalid quote id
    #[error("Invalid quote id")]
    InvalidQuoteId,
    /// BOLT12 quote is already bound to a different payment hash
    #[error("BOLT12 quote {quote_id} is already bound to a different payment hash")]
    Bolt12QuoteBindingConflict {
        /// Quote id whose binding was rejected
        quote_id: String,
    },
    /// Cln Error
    #[error(transparent)]
    Cln(#[from] cln_rpc::Error),
    /// Cln Rpc Error
    #[error(transparent)]
    ClnRpc(#[from] cln_rpc::RpcError),
    /// Amount Error
    #[error(transparent)]
    Amount(#[from] cdk_common::amount::Error),
    /// UTF-8 Error
    #[error(transparent)]
    Utf8(#[from] std::string::FromUtf8Error),
    /// Bolt12 Error
    #[error("Bolt12 error: {0}")]
    Bolt12(String),
    /// Database Error
    #[error("Database error: {0}")]
    Database(String),
    /// Serde JSON Error
    #[error(transparent)]
    SerdeJson(#[from] serde_json::Error),
}

impl From<Error> for cdk_common::payment::Error {
    fn from(e: Error) -> Self {
        Self::Backend(Box::new(e))
    }
}
