//! FFI Error types

use cdk::Error as CdkError;
use cdk_common::database::Error as CdkDatabaseError;
use cdk_common::error::ErrorCode;

/// Typed FFI error enum for cross-language consumers (Swift, Kotlin, Python, Go, Dart).
///
/// Every variant carries structured fields relevant to that failure along with a
/// human-readable `error_message` for logging, and a Cashu NUT-00 `code` when one
/// applies. Consumers should match on the enum variants rather than inspecting
/// `error_message` text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    // -------------------------------------------------------------------------
    // Funds
    // -------------------------------------------------------------------------
    /// The wallet does not have enough spendable funds for the requested operation.
    #[error("{error_message}")]
    InsufficientFunds {
        /// Spendable amount available in the wallet's unit, when the failure is a balance shortfall.
        available: Option<u64>,
        /// Amount required to complete the operation (including applicable fees), when known.
        needed: Option<u64>,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The required fee exceeds the caller's configured maximum fee.
    #[error("{error_message}")]
    MaxFeeExceeded {
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Transaction inputs and outputs (plus fees) are not balanced (NUT-00 code 11005).
    #[error("[{code}] {error_message}")]
    TransactionUnbalanced {
        /// Total input amount reported by the mint, when known.
        inputs: Option<u64>,
        /// Total output amount reported by the mint, when known.
        outputs: Option<u64>,
        /// Expected fee reported by the mint, when known.
        expected_fee: Option<u64>,
        /// Cashu protocol error code (11005).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    // -------------------------------------------------------------------------
    // Quotes
    // -------------------------------------------------------------------------
    /// The mint or melt quote has expired (NUT-00 code 20007).
    #[error("[{code}] {error_message}")]
    QuoteExpired {
        /// Quote expiry Unix timestamp, when known.
        expired_at: Option<u64>,
        /// Mint or wallet Unix timestamp at failure time, when known.
        current_time: Option<u64>,
        /// Cashu protocol error code (20007).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The mint quote has not been paid yet (NUT-00 code 20001).
    #[error("[{code}] {error_message}")]
    QuoteNotPaid {
        /// Cashu protocol error code (20001).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The quote or payment is currently pending settlement (NUT-00 code 20005).
    #[error("[{code}] {error_message}")]
    QuotePending {
        /// Cashu protocol error code (20005).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Tokens for this mint quote have already been issued (NUT-00 code 20002).
    #[error("[{code}] {error_message}")]
    QuoteAlreadyIssued {
        /// Cashu protocol error code (20002).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The invoice or quote has already been paid (NUT-00 code 20006).
    #[error("[{code}] {error_message}")]
    QuoteAlreadyPaid {
        /// Cashu protocol error code (20006).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The quote is already locked or being processed by a concurrent operation.
    #[error("{error_message}")]
    QuoteAlreadyInUse {
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The requested amount does not match the quote or invoice amount (NUT-00 code 11012).
    #[error("[{code}] {error_message}")]
    QuoteAmountMismatch {
        /// Cashu protocol error code (11012).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// An on-chain deposit has not been credited by the mint yet.
    #[error("{error_message}")]
    OnchainDepositNotCredited {
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The requested quote ID was not found locally or at the mint.
    #[error("{error_message}")]
    UnknownQuote {
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The underlying Lightning or payment backend failed to settle the payment (NUT-00 code 20004).
    #[error("[{code}] {error_message}")]
    PaymentFailed {
        /// Cashu protocol error code (20004).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    // -------------------------------------------------------------------------
    // Proofs and tokens
    // -------------------------------------------------------------------------
    /// One or more proofs in the token have already been spent (NUT-00 code 11001).
    #[error("[{code}] {error_message}")]
    TokenAlreadySpent {
        /// Cashu protocol error code (11001).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// One or more proofs or outputs are currently pending (NUT-00 code 11002 or 11004).
    #[error("[{code}] {error_message}")]
    TokenPending {
        /// Cashu protocol error code (11002 for pending proofs, 11004 for pending outputs).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// A blinded message was already signed by the mint (NUT-00 code 11003).
    #[error("[{code}] {error_message}")]
    BlindedMessageAlreadySigned {
        /// Cashu protocol error code (11003).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Duplicate inputs were supplied in the request (NUT-00 code 11007).
    #[error("[{code}] {error_message}")]
    DuplicateInputs {
        /// Cashu protocol error code (11007).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Duplicate outputs were supplied in the request (NUT-00 code 11008).
    #[error("[{code}] {error_message}")]
    DuplicateOutputs {
        /// Cashu protocol error code (11008).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// DLEQ, proof, or spending-condition verification failed.
    #[error("{error_message}")]
    ProofVerificationFailed {
        /// Cashu protocol error code when applicable (e.g. 10001 for token verification, 20008 for witness/signature).
        code: Option<u32>,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The token is malformed, unsupported, empty, or does not belong to this mint.
    #[error("{error_message}")]
    InvalidToken {
        /// Human-readable error message for logs.
        error_message: String,
    },

    // -------------------------------------------------------------------------
    // Keysets
    // -------------------------------------------------------------------------
    /// The referenced keyset is unknown to the wallet or mint (NUT-00 code 12001).
    #[error("[{code}] {error_message}")]
    UnknownKeyset {
        /// Keyset ID hex string, when known.
        keyset_id: Option<String>,
        /// Cashu protocol error code (12001).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The keyset is inactive or expired and cannot sign new outputs (NUT-00 code 12002 or 12003).
    #[error("[{code}] {error_message}")]
    KeysetInactive {
        /// Cashu protocol error code (12002 for inactive, 12003 for expired).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The mint has no active keyset for the wallet's currency unit.
    #[error("{error_message}")]
    NoActiveKeyset {
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The keyset does not contain a public key for the requested denomination amount.
    #[error("{error_message}")]
    NoKeyForAmount {
        /// Human-readable error message for logs.
        error_message: String,
    },

    // -------------------------------------------------------------------------
    // Mint capabilities and limits
    // -------------------------------------------------------------------------
    /// The currency unit is unsupported, mismatched, or multiple units were mixed.
    #[error("[{code}] {error_message}")]
    UnsupportedUnit {
        /// Cashu protocol error code (11013 unsupported, 11010 mismatch, 11009 multiple units).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The requested payment method is unsupported, invalid, or missing.
    #[error("{error_message}")]
    UnsupportedPaymentMethod {
        /// Currency unit involved, when known.
        unit: Option<String>,
        /// Payment method name involved, when known.
        payment_method: Option<String>,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Amountless invoices are not supported for this mint, unit, or method (NUT-00 code 11011).
    #[error("[{code}] {error_message}")]
    AmountlessInvoiceNotSupported {
        /// Currency unit involved, when known.
        unit: Option<String>,
        /// Payment method name involved, when known.
        payment_method: Option<String>,
        /// Cashu protocol error code (11011).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The requested amount is outside the mint's configured minimum/maximum limits (NUT-00 code 11006).
    #[error("[{code}] {error_message}")]
    AmountOutOfLimits {
        /// Requested amount, when known.
        amount: Option<u64>,
        /// Minimum allowed amount, when known.
        min: Option<u64>,
        /// Maximum allowed amount, when known.
        max: Option<u64>,
        /// Cashu protocol error code (11006).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Minting is disabled on the mint (NUT-00 code 20003).
    #[error("[{code}] {error_message}")]
    MintingDisabled {
        /// Cashu protocol error code (20003).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Melting is disabled on the mint (NUT-00 code 20003).
    #[error("[{code}] {error_message}")]
    MeltingDisabled {
        /// Cashu protocol error code (20003).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The mint returned an on-chain melt quote with no selectable fee options.
    #[error("{error_message}")]
    NoOnchainMeltFeeOptions {
        /// Human-readable error message for logs.
        error_message: String,
    },

    // -------------------------------------------------------------------------
    // Auth
    // -------------------------------------------------------------------------
    /// Clear authentication (NUT-21 CAT) is required or not configured.
    #[error("{error_message}")]
    ClearAuthRequired {
        /// Cashu protocol error code (30001) when returned by the mint.
        code: Option<u32>,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Clear authentication (NUT-21) failed (NUT-00 code 30002).
    #[error("[{code}] {error_message}")]
    ClearAuthFailed {
        /// Cashu protocol error code (30002).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Blind authentication (NUT-22 BAT) is required or the wallet has insufficient blind auth tokens.
    #[error("{error_message}")]
    BlindAuthRequired {
        /// Cashu protocol error code (31001) when returned by the mint.
        code: Option<u32>,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Blind authentication (NUT-22) failed (NUT-00 code 31002).
    #[error("[{code}] {error_message}")]
    BlindAuthFailed {
        /// Cashu protocol error code (31002).
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    // -------------------------------------------------------------------------
    // Input and parsing
    // -------------------------------------------------------------------------
    /// Failed to parse or validate a BOLT11 invoice or BOLT12 offer.
    #[error("{error_message}")]
    InvalidInvoice {
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Failed to parse, encode, or validate a Cashu (NUT-18) or BIP-321 payment request.
    #[error("{error_message}")]
    InvalidPaymentRequest {
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Failed to parse or validate a BIP-353 or Lightning address.
    #[error("{error_message}")]
    InvalidAddress {
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Failed to parse an input value into the expected type.
    #[error("Failed to parse {target}: {error_message}")]
    Parse {
        /// Short identifier for what failed to parse (e.g. `"url"`, `"mnemonic"`, `"keyset_id"`, `"json"`).
        target: String,
        /// Human-readable error message for logs.
        error_message: String,
    },

    // -------------------------------------------------------------------------
    // Transport
    // -------------------------------------------------------------------------
    /// The mint or remote endpoint was unreachable or the network connection failed.
    #[error("{error_message}")]
    Connection {
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The network request or wallet operation timed out.
    #[error("{error_message}")]
    Timeout {
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// The mint or remote endpoint returned a non-success HTTP status.
    #[error("HTTP {status}: {error_message}")]
    HttpStatus {
        /// HTTP status code (e.g. 404, 429, 500, 502, 503).
        status: u16,
        /// Cashu protocol error code parsed from the JSON response body, if present.
        cashu_code: Option<u32>,
        /// Human-readable error message or response body for logs.
        error_message: String,
    },

    /// A payment token was created but transport delivery failed.
    ///
    /// The token remains pending. Pass `operation_id` to `Wallet.revoke_send`
    /// to reclaim it if the receiver has not already claimed it.
    #[error(
        "Payment token created but delivery failed for operation {operation_id}: {error_message}"
    )]
    PaymentRequestDeliveryFailed {
        /// Pending send operation that can be passed to `Wallet.revoke_send`.
        operation_id: String,
        /// Transport delivery failure message.
        error_message: String,
    },

    // -------------------------------------------------------------------------
    // Local and fallback variants
    // -------------------------------------------------------------------------
    /// A local or remote wallet database error occurred.
    #[error("{error_message}")]
    Database {
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Mint protocol error (NUT-00) not modelled by a more specific variant.
    #[error("[{code}] {error_message}")]
    Protocol {
        /// Error code from the Cashu protocol specification or mint response.
        code: u32,
        /// Human-readable error message for logs.
        error_message: String,
    },

    /// Internal or unexpected error not covered by a more specific variant.
    #[error("{error_message}")]
    Internal {
        /// Human-readable error message for logs.
        error_message: String,
    },
}

impl FfiError {
    /// Create an internal error from any type that implements [`ToString`].
    pub fn internal(msg: impl ToString) -> Self {
        Self::Internal {
            error_message: msg.to_string(),
        }
    }

    /// Create a database error from any type that implements [`ToString`].
    pub fn database(msg: impl ToString) -> Self {
        Self::Database {
            error_message: msg.to_string(),
        }
    }

    /// Create a parse error describing what failed to parse.
    pub fn parse_error(target: impl Into<String>, msg: impl ToString) -> Self {
        Self::Parse {
            target: target.into(),
            error_message: msg.to_string(),
        }
    }

    /// Create an invalid token error.
    pub fn invalid_token(msg: impl ToString) -> Self {
        Self::InvalidToken {
            error_message: msg.to_string(),
        }
    }

    /// Create an invalid payment request error.
    pub fn invalid_payment_request(msg: impl ToString) -> Self {
        Self::InvalidPaymentRequest {
            error_message: msg.to_string(),
        }
    }
}

impl From<CdkDatabaseError> for FfiError {
    fn from(err: CdkDatabaseError) -> Self {
        let error_message = err.to_string();
        match err {
            CdkDatabaseError::QuoteAlreadyInUse | CdkDatabaseError::ConcurrentUpdate => {
                Self::QuoteAlreadyInUse { error_message }
            }
            CdkDatabaseError::UnknownQuote | CdkDatabaseError::QuoteNotFound => {
                Self::UnknownQuote { error_message }
            }
            CdkDatabaseError::InvalidKeysetId => Self::UnknownKeyset {
                keyset_id: None,
                code: u32::from(ErrorCode::KeysetNotFound.to_code()),
                error_message,
            },
            CdkDatabaseError::AttemptRemoveSpentProof
            | CdkDatabaseError::AttemptUpdateSpentProof => Self::TokenAlreadySpent {
                code: u32::from(ErrorCode::TokenAlreadySpent.to_code()),
                error_message,
            },
            CdkDatabaseError::BlindedMessagePending => Self::TokenPending {
                code: u32::from(ErrorCode::OutputsPending.to_code()),
                error_message,
            },
            CdkDatabaseError::Duplicate => Self::QuoteAlreadyPaid {
                code: u32::from(ErrorCode::InvoiceAlreadyPaid.to_code()),
                error_message,
            },
            CdkDatabaseError::KVStoreInvalidKey(_) => {
                Self::parse_error("kvstore_key", error_message)
            }
            CdkDatabaseError::InvalidUuid(_) => Self::parse_error("uuid", error_message),
            CdkDatabaseError::Database(_)
            | CdkDatabaseError::Locked
            | CdkDatabaseError::AmountOverflow
            | CdkDatabaseError::AmountZero
            | CdkDatabaseError::DHKE(_)
            | CdkDatabaseError::NUT00(_)
            | CdkDatabaseError::NUT01(_)
            | CdkDatabaseError::NUT02(_)
            | CdkDatabaseError::NUT22(_)
            | CdkDatabaseError::NUT04(_)
            | CdkDatabaseError::Serde(_)
            | CdkDatabaseError::ProofNotFound
            | CdkDatabaseError::ProofNotUnspent
            | CdkDatabaseError::InvalidConnectionSettings(_)
            | CdkDatabaseError::InvalidDbResponse
            | CdkDatabaseError::Internal(_)
            | CdkDatabaseError::Conversion(_)
            | CdkDatabaseError::MissingPlaceholder(_)
            | CdkDatabaseError::ValueOutOfRange(_)
            | CdkDatabaseError::EmptyInClause(_)
            | CdkDatabaseError::UnknownQuoteTTL
            | CdkDatabaseError::QuoteId(_)
            | CdkDatabaseError::InvalidStateTransition(_) => Self::Database { error_message },
        }
    }
}

impl From<CdkError> for FfiError {
    fn from(err: CdkError) -> Self {
        let error_message = err.to_string();
        match err {
            // -----------------------------------------------------------------
            // Funds
            // -----------------------------------------------------------------
            CdkError::InsufficientFunds { available, needed } => Self::InsufficientFunds {
                available: available.map(u64::from),
                needed: needed.map(u64::from),
                error_message,
            },
            CdkError::MaxFeeExceeded => Self::MaxFeeExceeded { error_message },
            CdkError::TransactionUnbalanced(inputs, outputs, expected_fee) => {
                let has_values = inputs != 0 || outputs != 0 || expected_fee != 0;
                Self::TransactionUnbalanced {
                    inputs: has_values.then_some(inputs),
                    outputs: has_values.then_some(outputs),
                    expected_fee: has_values.then_some(expected_fee),
                    code: u32::from(ErrorCode::TransactionUnbalanced.to_code()),
                    error_message: if has_values {
                        error_message
                    } else {
                        "Transaction unbalanced".to_string()
                    },
                }
            }

            // -----------------------------------------------------------------
            // Quotes
            // -----------------------------------------------------------------
            CdkError::ExpiredQuote(expired_at, current_time) => {
                let has_timestamps = expired_at != 0 || current_time != 0;
                Self::QuoteExpired {
                    expired_at: has_timestamps.then_some(expired_at),
                    current_time: has_timestamps.then_some(current_time),
                    code: u32::from(ErrorCode::QuoteExpired.to_code()),
                    error_message: if has_timestamps {
                        error_message
                    } else {
                        "Quote expired".to_string()
                    },
                }
            }
            CdkError::UnpaidQuote => Self::QuoteNotPaid {
                code: u32::from(ErrorCode::QuoteNotPaid.to_code()),
                error_message,
            },
            CdkError::PendingQuote
            | CdkError::PaymentPending
            | CdkError::PendingMeltTimeout { .. } => Self::QuotePending {
                code: u32::from(ErrorCode::QuotePending.to_code()),
                error_message,
            },
            CdkError::IssuedQuote => Self::QuoteAlreadyIssued {
                code: u32::from(ErrorCode::TokensAlreadyIssued.to_code()),
                error_message,
            },
            CdkError::PaidQuote | CdkError::RequestAlreadyPaid | CdkError::DuplicatePaymentId => {
                Self::QuoteAlreadyPaid {
                    code: u32::from(ErrorCode::InvoiceAlreadyPaid.to_code()),
                    error_message,
                }
            }
            CdkError::MeltQuoteLocked | CdkError::ConcurrentUpdate => {
                Self::QuoteAlreadyInUse { error_message }
            }
            CdkError::IncorrectQuoteAmount => Self::QuoteAmountMismatch {
                code: u32::from(ErrorCode::IncorrectQuoteAmount.to_code()),
                error_message,
            },
            CdkError::OnchainDepositNotCredited => {
                Self::OnchainDepositNotCredited { error_message }
            }
            CdkError::UnknownQuote => Self::UnknownQuote { error_message },
            CdkError::PaymentFailed => Self::PaymentFailed {
                code: u32::from(ErrorCode::LightningError.to_code()),
                error_message,
            },

            // -----------------------------------------------------------------
            // Proofs and tokens
            // -----------------------------------------------------------------
            CdkError::TokenAlreadySpent => Self::TokenAlreadySpent {
                code: u32::from(ErrorCode::TokenAlreadySpent.to_code()),
                error_message,
            },
            CdkError::TokenPending => Self::TokenPending {
                code: u32::from(ErrorCode::TokenPending.to_code()),
                error_message,
            },
            CdkError::OutputsPending => Self::TokenPending {
                code: u32::from(ErrorCode::OutputsPending.to_code()),
                error_message,
            },
            CdkError::BlindedMessageAlreadySigned => Self::BlindedMessageAlreadySigned {
                code: u32::from(ErrorCode::BlindedMessageAlreadySigned.to_code()),
                error_message,
            },
            CdkError::DuplicateOutputs => Self::DuplicateOutputs {
                code: u32::from(ErrorCode::DuplicateOutputs.to_code()),
                error_message,
            },
            CdkError::DuplicateInputs => Self::DuplicateInputs {
                code: u32::from(ErrorCode::DuplicateInputs.to_code()),
                error_message,
            },
            CdkError::CouldNotVerifyDleq => Self::ProofVerificationFailed {
                code: Some(u32::from(ErrorCode::TokenNotVerified.to_code())),
                error_message,
            },
            CdkError::DleqProofNotProvided
            | CdkError::LocktimeNotProvided
            | CdkError::InvalidSpendConditions(_)
            | CdkError::PreimageNotProvided => Self::ProofVerificationFailed {
                code: None,
                error_message,
            },
            CdkError::SignatureMissingOrInvalid
            | CdkError::DuplicateSignatureError
            | CdkError::SigAllUsedInMelt
            | CdkError::P2PKConditionsNotMet(_)
            | CdkError::NUT11(_)
            | CdkError::NUT14(_)
            | CdkError::NUT20(_) => Self::ProofVerificationFailed {
                code: Some(u32::from(ErrorCode::WitnessMissingOrInvalid.to_code())),
                error_message,
            },
            CdkError::DHKE(dhke_err) => match dhke_err {
                cdk::dhke::Error::TokenNotVerified => Self::ProofVerificationFailed {
                    code: Some(u32::from(ErrorCode::TokenNotVerified.to_code())),
                    error_message,
                },
                cdk::dhke::Error::NoValidPoint
                | cdk::dhke::Error::Secp256k1(_)
                | cdk::dhke::Error::Custom(_) => Self::ProofVerificationFailed {
                    code: None,
                    error_message,
                },
            },
            CdkError::NUT12(nut12_err) => match nut12_err {
                cdk::nuts::nut12::Error::InvalidDleqProof => Self::ProofVerificationFailed {
                    code: Some(u32::from(ErrorCode::TokenNotVerified.to_code())),
                    error_message,
                },
                cdk::nuts::nut12::Error::MissingDleqProof
                | cdk::nuts::nut12::Error::IncompleteDleqProof
                | cdk::nuts::nut12::Error::CouldNotDeriveDleqNonce
                | cdk::nuts::nut12::Error::DHKE(_)
                | cdk::nuts::nut12::Error::NUT01(_)
                | cdk::nuts::nut12::Error::Secp256k1(_) => Self::ProofVerificationFailed {
                    code: None,
                    error_message,
                },
            },
            CdkError::IncorrectMint | CdkError::MultiMintTokenNotSupported => {
                Self::InvalidToken { error_message }
            }

            // -----------------------------------------------------------------
            // Keysets
            // -----------------------------------------------------------------
            CdkError::KeysetUnknown(id) => Self::UnknownKeyset {
                keyset_id: Some(id.to_string()),
                code: u32::from(ErrorCode::KeysetNotFound.to_code()),
                error_message,
            },
            CdkError::UnknownKeySet => Self::UnknownKeyset {
                keyset_id: None,
                code: u32::from(ErrorCode::KeysetNotFound.to_code()),
                error_message,
            },
            CdkError::InactiveKeyset => Self::KeysetInactive {
                code: u32::from(ErrorCode::KeysetInactive.to_code()),
                error_message,
            },
            CdkError::ExpiredKeyset => Self::KeysetInactive {
                code: u32::from(ErrorCode::KeysetExpired.to_code()),
                error_message,
            },
            CdkError::NoActiveKeyset => Self::NoActiveKeyset { error_message },
            CdkError::AmountKey => Self::NoKeyForAmount { error_message },

            // -----------------------------------------------------------------
            // Mint capabilities and limits
            // -----------------------------------------------------------------
            CdkError::UnsupportedUnit => Self::UnsupportedUnit {
                code: u32::from(ErrorCode::UnsupportedUnit.to_code()),
                error_message,
            },
            CdkError::UnitMismatch => Self::UnsupportedUnit {
                code: u32::from(ErrorCode::UnitMismatch.to_code()),
                error_message,
            },
            CdkError::MultipleUnits => Self::UnsupportedUnit {
                code: u32::from(ErrorCode::MultipleUnits.to_code()),
                error_message,
            },
            CdkError::UnsupportedPaymentMethod
            | CdkError::InvalidPaymentMethod
            | CdkError::PaymentMethodRequired
            | CdkError::InternalMultiPartMeltQuote => Self::UnsupportedPaymentMethod {
                unit: None,
                payment_method: None,
                error_message,
            },
            CdkError::MppUnitMethodNotSupported(unit, payment_method) => {
                Self::UnsupportedPaymentMethod {
                    unit: Some(unit.to_string()),
                    payment_method: Some(payment_method.to_string()),
                    error_message,
                }
            }
            CdkError::AmountLessNotAllowed | CdkError::InvoiceAmountUndefined => {
                Self::AmountlessInvoiceNotSupported {
                    unit: None,
                    payment_method: None,
                    code: u32::from(ErrorCode::AmountlessInvoiceNotSupported.to_code()),
                    error_message,
                }
            }
            CdkError::AmountlessInvoiceNotSupported(unit, payment_method) => {
                Self::AmountlessInvoiceNotSupported {
                    unit: Some(unit.to_string()),
                    payment_method: Some(payment_method.to_string()),
                    code: u32::from(ErrorCode::AmountlessInvoiceNotSupported.to_code()),
                    error_message,
                }
            }
            CdkError::AmountOutofLimitRange(min, max, amount) => {
                let min_val = min.to_u64();
                let max_val = max.to_u64();
                let amount_val = amount.to_u64();
                let has_values = min_val != 0 || max_val != 0 || amount_val != 0;
                Self::AmountOutOfLimits {
                    amount: has_values.then_some(amount_val),
                    min: has_values.then_some(min_val),
                    max: has_values.then_some(max_val),
                    code: u32::from(ErrorCode::AmountOutofLimitRange.to_code()),
                    error_message: if has_values {
                        error_message
                    } else {
                        "Amount outside allowed limits".to_string()
                    },
                }
            }
            CdkError::MintingDisabled => Self::MintingDisabled {
                code: u32::from(ErrorCode::MintingDisabled.to_code()),
                error_message,
            },
            CdkError::MeltingDisabled => Self::MeltingDisabled {
                code: u32::from(ErrorCode::MintingDisabled.to_code()),
                error_message,
            },
            CdkError::OnchainFeeOptionsEmpty => Self::NoOnchainMeltFeeOptions { error_message },

            // -----------------------------------------------------------------
            // Auth
            // -----------------------------------------------------------------
            CdkError::ClearAuthRequired => Self::ClearAuthRequired {
                code: Some(u32::from(ErrorCode::ClearAuthRequired.to_code())),
                error_message,
            },
            CdkError::CatNotSet
            | CdkError::AuthSettingsUndefined
            | CdkError::AuthLocalstoreUndefined
            | CdkError::OidcNotSet => Self::ClearAuthRequired {
                code: None,
                error_message,
            },
            CdkError::ClearAuthFailed => Self::ClearAuthFailed {
                code: u32::from(ErrorCode::ClearAuthFailed.to_code()),
                error_message,
            },
            CdkError::BlindAuthRequired => Self::BlindAuthRequired {
                code: Some(u32::from(ErrorCode::BlindAuthRequired.to_code())),
                error_message,
            },
            CdkError::InsufficientBlindAuthTokens => Self::BlindAuthRequired {
                code: None,
                error_message,
            },
            CdkError::BlindAuthFailed => Self::BlindAuthFailed {
                code: u32::from(ErrorCode::BlindAuthFailed.to_code()),
                error_message,
            },

            // -----------------------------------------------------------------
            // Input and parsing
            // -----------------------------------------------------------------
            CdkError::InvalidInvoice | CdkError::Bolt12parse | CdkError::Invoice(_) => {
                Self::InvalidInvoice { error_message }
            }
            CdkError::InvalidPaymentRequest
            | CdkError::NUT18(_)
            | CdkError::Bip321Parse(_)
            | CdkError::Bip321Encode(_) => Self::InvalidPaymentRequest { error_message },
            CdkError::Bip353Parse(_)
            | CdkError::Bip353NoBolt12Offer
            | CdkError::LightningAddressParse(_) => Self::InvalidAddress { error_message },
            CdkError::UrlParseError(_) | CdkError::CashuUrl(_) | CdkError::UrlPathSegments => {
                Self::parse_error("url", error_message)
            }
            CdkError::SerdeJsonError(_) => Self::parse_error("json", error_message),
            CdkError::HexError(_) => Self::parse_error("hex", error_message),
            CdkError::Base64Error(_) => Self::parse_error("base64", error_message),
            CdkError::Utf8ParseError(_) => Self::parse_error("utf8", error_message),
            CdkError::ParseInt(_) => Self::parse_error("integer", error_message),
            CdkError::TryFromSliceError(_) => Self::parse_error("bytes", error_message),
            CdkError::Secret(_) => Self::parse_error("secret", error_message),
            CdkError::NUT01(_) => Self::parse_error("key", error_message),
            CdkError::NUT02(nut02_err) => match nut02_err {
                cdk::nuts::nut02::Error::IncorrectKeysetId
                | cdk::nuts::nut02::Error::UnknownShortKeysetId
                | cdk::nuts::nut02::Error::AmbiguousShortKeysetId => Self::UnknownKeyset {
                    keyset_id: None,
                    code: u32::from(ErrorCode::KeysetNotFound.to_code()),
                    error_message,
                },
                cdk::nuts::nut02::Error::HexError(_)
                | cdk::nuts::nut02::Error::Length
                | cdk::nuts::nut02::Error::UnknownVersion
                | cdk::nuts::nut02::Error::MalformedShortKeysetId
                | cdk::nuts::nut02::Error::Slice(_) => {
                    Self::parse_error("keyset_id", error_message)
                }
            },
            CdkError::InvalidTransactionId => Self::parse_error("transaction_id", error_message),
            CdkError::InvalidTransactionDirection => {
                Self::parse_error("transaction_direction", error_message)
            }
            CdkError::InvalidTransactionStatus => {
                Self::parse_error("transaction_status", error_message)
            }
            CdkError::InvalidOperationKind => Self::parse_error("operation_kind", error_message),
            CdkError::InvalidOperationState => Self::parse_error("operation_state", error_message),
            CdkError::KVStoreInvalidKey(_) => Self::parse_error("kvstore_key", error_message),
            CdkError::InvalidNut13Options { field, .. } => {
                Self::parse_error(format!("nut13_{field}"), error_message)
            }
            CdkError::AmountError(amount_err) => Self::from(amount_err),
            CdkError::NUT00(nut00_err) => Self::from(nut00_err),
            CdkError::NUT05(nut05_err) => match nut05_err {
                cdk::nuts::nut05::Error::UnsupportedUnit => Self::UnsupportedUnit {
                    code: u32::from(ErrorCode::UnsupportedUnit.to_code()),
                    error_message,
                },
                cdk::nuts::nut05::Error::InvalidQuote => {
                    Self::parse_error("quote_id", error_message)
                }
                cdk::nuts::nut05::Error::UnknownState | cdk::nuts::nut05::Error::AmountOverflow => {
                    Self::Internal { error_message }
                }
            },

            // -----------------------------------------------------------------
            // Transport
            // -----------------------------------------------------------------
            CdkError::Connection(_)
            | CdkError::Bip353Resolve(_)
            | CdkError::LightningAddressRequest(_)
            | CdkError::NostrPublishFailed { .. } => Self::Connection { error_message },
            CdkError::Timeout | CdkError::TransferTimeout { .. } => Self::Timeout { error_message },
            CdkError::HttpError(Some(status), body) => Self::HttpStatus {
                status,
                cashu_code: None,
                error_message: body,
            },
            CdkError::HttpError(None, message) => Self::Internal {
                error_message: message,
            },
            CdkError::HttpErrorWithCode {
                status,
                code,
                detail,
            } => Self::HttpStatus {
                status,
                cashu_code: Some(u32::from(code)),
                error_message: detail,
            },
            CdkError::PaymentRequestDeliveryFailed {
                operation_id,
                source,
            } => Self::PaymentRequestDeliveryFailed {
                operation_id: operation_id.to_string(),
                error_message: source.to_string(),
            },
            CdkError::PaymentRequestDeliveryRedirected { status } => match status {
                Some(status) => Self::HttpStatus {
                    status,
                    cashu_code: None,
                    error_message,
                },
                None => Self::Connection { error_message },
            },

            // -----------------------------------------------------------------
            // Database
            // -----------------------------------------------------------------
            CdkError::Database(db_err) => Self::from(db_err),

            // -----------------------------------------------------------------
            // Protocol catch-all (NUT-00 codes without dedicated variants)
            // -----------------------------------------------------------------
            CdkError::UnknownErrorResponse { code, detail } => Self::Protocol {
                code: u32::from(code),
                error_message: detail,
            },
            CdkError::PubkeyRequired | CdkError::MissingPubkey => Self::Protocol {
                code: u32::from(ErrorCode::PubkeyRequired.to_code()),
                error_message,
            },
            CdkError::MaxInputsExceeded { .. } => Self::Protocol {
                code: u32::from(ErrorCode::MaxInputsExceeded.to_code()),
                error_message,
            },
            CdkError::MaxOutputsExceeded { .. } => Self::Protocol {
                code: u32::from(ErrorCode::MaxOutputsExceeded.to_code()),
                error_message,
            },
            CdkError::DuplicateQuoteIds => Self::Protocol {
                code: u32::from(ErrorCode::DuplicateQuoteIds.to_code()),
                error_message,
            },
            CdkError::BatchSizeExceeded { .. } => Self::Protocol {
                code: u32::from(ErrorCode::BatchSizeExceeded.to_code()),
                error_message,
            },
            CdkError::OverIssue => Self::Protocol {
                code: u32::from(ErrorCode::TransactionUnbalanced.to_code()),
                error_message,
            },

            // -----------------------------------------------------------------
            // Internal catch-all
            // -----------------------------------------------------------------
            CdkError::Internal
            | CdkError::Busy
            | CdkError::ShuttingDown
            | CdkError::UnknownPaymentState
            | CdkError::UnexpectedProofState
            | CdkError::CouldNotGetMintInfo
            | CdkError::InvalidMintResponse(_)
            | CdkError::SubscriptionError(_)
            | CdkError::SendError(_)
            | CdkError::RecvError(_)
            | CdkError::Bip32(_)
            | CdkError::MintTimeExceedsTolerance
            | CdkError::InvoiceDescriptionUnsupported
            | CdkError::IncorrectWallet(_)
            | CdkError::UnknownMint { .. }
            | CdkError::TransactionNotFound
            | CdkError::OperationNotFound
            | CdkError::ProofContentTooLarge { .. }
            | CdkError::RequestFieldTooLarge { .. }
            | CdkError::AmountUndefined
            | CdkError::AmountOverflow
            | CdkError::SplitValuesGreater
            | CdkError::UnitStringCollision(_)
            | CdkError::NUT03(_)
            | CdkError::NUT04(_)
            | CdkError::NUT10(_)
            | CdkError::NUT21(_)
            | CdkError::NUT22(_)
            | CdkError::NUT23(_)
            | CdkError::Custom(_)
            | CdkError::UnverifiedTlsEndpoint { .. }
            | CdkError::PaymentRequestDeliveryUnsupported
            | CdkError::UnknownWallet(_)
            | CdkError::NUT13(_)
            | CdkError::OnchainQuoteLookupIdMismatch { .. }
            | CdkError::OnchainFeeOptionsDuplicateIndex { .. }
            | CdkError::OnchainFeeIndexNotFound { .. }
            | CdkError::Payment(_) => Self::Internal { error_message },
            CdkError::Uuid(_) => Self::parse_error("uuid", error_message),
            CdkError::QuoteId(_) => Self::parse_error("quote_id", error_message),
        }
    }
}

impl From<cdk::amount::Error> for FfiError {
    fn from(err: cdk::amount::Error) -> Self {
        let error_message = err.to_string();
        match err {
            cdk::amount::Error::CannotConvertUnits => Self::UnsupportedUnit {
                code: u32::from(ErrorCode::UnsupportedUnit.to_code()),
                error_message,
            },
            cdk::amount::Error::UnitMismatch(_, _) => Self::UnsupportedUnit {
                code: u32::from(ErrorCode::UnitMismatch.to_code()),
                error_message,
            },
            cdk::amount::Error::InvalidAmount(_) => Self::parse_error("amount", error_message),
            cdk::amount::Error::Utf8ParseError(_) => Self::parse_error("utf8", error_message),
            cdk::amount::Error::SplitValuesGreater
            | cdk::amount::Error::AmountOverflow
            | cdk::amount::Error::AmountUndefined
            | cdk::amount::Error::CannotSplitAmount(_, _) => Self::Internal { error_message },
        }
    }
}

impl From<cdk::nuts::nut00::Error> for FfiError {
    fn from(err: cdk::nuts::nut00::Error) -> Self {
        let error_message = err.to_string();
        match err {
            cdk::nuts::nut00::Error::UnsupportedUnit => Self::UnsupportedUnit {
                code: u32::from(ErrorCode::UnsupportedUnit.to_code()),
                error_message,
            },
            cdk::nuts::nut00::Error::UnsupportedPaymentMethod => Self::UnsupportedPaymentMethod {
                unit: None,
                payment_method: None,
                error_message,
            },
            cdk::nuts::nut00::Error::DHKE(cdk::dhke::Error::TokenNotVerified) => {
                Self::ProofVerificationFailed {
                    code: Some(u32::from(ErrorCode::TokenNotVerified.to_code())),
                    error_message,
                }
            }
            cdk::nuts::nut00::Error::ProofsRequired
            | cdk::nuts::nut00::Error::UnsupportedToken
            | cdk::nuts::nut00::Error::DuplicateProofs
            | cdk::nuts::nut00::Error::SerdeJsonError(_)
            | cdk::nuts::nut00::Error::Utf8ParseError(_)
            | cdk::nuts::nut00::Error::Base64Error(_)
            | cdk::nuts::nut00::Error::CiboriumError(_)
            | cdk::nuts::nut00::Error::CiboriumSerError(_)
            | cdk::nuts::nut00::Error::Amount(_)
            | cdk::nuts::nut00::Error::Secret(_)
            | cdk::nuts::nut00::Error::DHKE(_)
            | cdk::nuts::nut00::Error::NUT10(_)
            | cdk::nuts::nut00::Error::NUT11(_)
            | cdk::nuts::nut00::Error::NUT02(_)
            | cdk::nuts::nut00::Error::NUT28(_) => Self::InvalidToken { error_message },
        }
    }
}

impl From<cdk::nuts::nut16::Error> for FfiError {
    fn from(err: cdk::nuts::nut16::Error) -> Self {
        Self::InvalidToken {
            error_message: err.to_string(),
        }
    }
}

impl From<serde_json::Error> for FfiError {
    fn from(err: serde_json::Error) -> Self {
        Self::parse_error("json", err)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::str::FromStr;
    use std::time::Duration;

    use cdk::nuts::{CurrencyUnit, Id, PaymentMethod};
    use cdk::wallet::MintConnector;
    use cdk::Amount;
    use cdk_common::database::Error as CdkDatabaseError;
    use cdk_common::error::{ErrorCode, ErrorResponse};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    // -------------------------------------------------------------------------
    // Funds
    // -------------------------------------------------------------------------

    #[test]
    fn maps_insufficient_funds_with_and_without_amounts() {
        let with_amounts = FfiError::from(CdkError::InsufficientFunds {
            available: Some(Amount::from(42)),
            needed: Some(Amount::from(100)),
        });
        assert!(matches!(
            with_amounts,
            FfiError::InsufficientFunds {
                available: Some(42),
                needed: Some(100),
                ref error_message,
            } if !error_message.is_empty()
        ));

        let offline_mismatch = FfiError::from(CdkError::InsufficientFunds {
            available: None,
            needed: None,
        });
        assert!(matches!(
            offline_mismatch,
            FfiError::InsufficientFunds {
                available: None,
                needed: None,
                ref error_message,
            } if error_message == "Insufficient funds"
        ));
    }

    #[test]
    fn maps_max_fee_exceeded() {
        let err = FfiError::from(CdkError::MaxFeeExceeded);
        assert!(matches!(err, FfiError::MaxFeeExceeded { .. }));
    }

    #[test]
    fn maps_transaction_unbalanced_with_and_without_fee_fields() {
        let detailed = FfiError::from(CdkError::TransactionUnbalanced(100, 99, 2));
        assert!(matches!(
            detailed,
            FfiError::TransactionUnbalanced {
                inputs: Some(100),
                outputs: Some(99),
                expected_fee: Some(2),
                code: 11005,
                ..
            }
        ));

        let from_wire = FfiError::from(CdkError::from(ErrorResponse {
            code: ErrorCode::TransactionUnbalanced,
            detail: "unbalanced".to_string(),
        }));
        assert!(matches!(
            from_wire,
            FfiError::TransactionUnbalanced {
                inputs: None,
                outputs: None,
                expected_fee: None,
                code: 11005,
                ref error_message,
            } if error_message == "Transaction unbalanced"
        ));
    }

    // -------------------------------------------------------------------------
    // Quotes
    // -------------------------------------------------------------------------

    #[test]
    fn maps_quote_expired_with_and_without_timestamps() {
        let with_ts = FfiError::from(CdkError::ExpiredQuote(1_700_000_000, 1_700_000_060));
        assert!(matches!(
            with_ts,
            FfiError::QuoteExpired {
                expired_at: Some(1_700_000_000),
                current_time: Some(1_700_000_060),
                code: 20007,
                ..
            }
        ));

        let from_wire = FfiError::from(CdkError::from(ErrorResponse {
            code: ErrorCode::QuoteExpired,
            detail: "Quote expired".to_string(),
        }));
        assert!(matches!(
            from_wire,
            FfiError::QuoteExpired {
                expired_at: None,
                current_time: None,
                code: 20007,
                ref error_message,
            } if error_message == "Quote expired"
        ));
    }

    #[test]
    fn maps_quote_not_paid() {
        let err = FfiError::from(CdkError::UnpaidQuote);
        assert!(matches!(err, FfiError::QuoteNotPaid { code: 20001, .. }));
    }

    #[test]
    fn maps_quote_pending_variants() {
        for source in [
            CdkError::PendingQuote,
            CdkError::PaymentPending,
            CdkError::PendingMeltTimeout {
                last_backend_error: Some("still routing".to_string()),
            },
        ] {
            let err = FfiError::from(source);
            assert!(matches!(err, FfiError::QuotePending { code: 20005, .. }));
        }
    }

    #[test]
    fn maps_quote_already_issued() {
        let err = FfiError::from(CdkError::IssuedQuote);
        assert!(matches!(
            err,
            FfiError::QuoteAlreadyIssued { code: 20002, .. }
        ));
    }

    #[test]
    fn maps_quote_already_paid_variants() {
        for source in [
            CdkError::PaidQuote,
            CdkError::RequestAlreadyPaid,
            CdkError::DuplicatePaymentId,
            CdkError::Database(CdkDatabaseError::Duplicate),
        ] {
            let err = FfiError::from(source);
            assert!(matches!(
                err,
                FfiError::QuoteAlreadyPaid { code: 20006, .. }
            ));
        }
    }

    #[test]
    fn maps_quote_already_in_use_variants() {
        for source in [
            CdkError::Database(CdkDatabaseError::QuoteAlreadyInUse),
            CdkError::MeltQuoteLocked,
            CdkError::ConcurrentUpdate,
        ] {
            let err = FfiError::from(source);
            assert!(matches!(err, FfiError::QuoteAlreadyInUse { .. }));
        }
    }

    #[test]
    fn maps_quote_amount_mismatch() {
        let err = FfiError::from(CdkError::IncorrectQuoteAmount);
        assert!(matches!(
            err,
            FfiError::QuoteAmountMismatch { code: 11012, .. }
        ));
    }

    #[test]
    fn maps_onchain_deposit_not_credited() {
        let err = FfiError::from(CdkError::OnchainDepositNotCredited);
        assert!(matches!(err, FfiError::OnchainDepositNotCredited { .. }));
    }

    #[test]
    fn maps_unknown_quote() {
        for source in [
            CdkError::UnknownQuote,
            CdkError::Database(CdkDatabaseError::UnknownQuote),
            CdkError::Database(CdkDatabaseError::QuoteNotFound),
        ] {
            let err = FfiError::from(source);
            assert!(matches!(err, FfiError::UnknownQuote { .. }));
        }
    }

    #[test]
    fn maps_payment_failed() {
        let err = FfiError::from(CdkError::PaymentFailed);
        assert!(matches!(err, FfiError::PaymentFailed { code: 20004, .. }));
    }

    // -------------------------------------------------------------------------
    // Proofs and tokens
    // -------------------------------------------------------------------------

    #[test]
    fn maps_token_already_spent() {
        for source in [
            CdkError::TokenAlreadySpent,
            CdkError::Database(CdkDatabaseError::AttemptRemoveSpentProof),
            CdkError::Database(CdkDatabaseError::AttemptUpdateSpentProof),
        ] {
            let err = FfiError::from(source);
            assert!(matches!(
                err,
                FfiError::TokenAlreadySpent { code: 11001, .. }
            ));
        }
    }

    #[test]
    fn maps_token_pending_and_outputs_pending() {
        let token_pending = FfiError::from(CdkError::TokenPending);
        assert!(matches!(
            token_pending,
            FfiError::TokenPending { code: 11002, .. }
        ));

        let outputs_pending = FfiError::from(CdkError::OutputsPending);
        assert!(matches!(
            outputs_pending,
            FfiError::TokenPending { code: 11004, .. }
        ));

        let db_pending =
            FfiError::from(CdkError::Database(CdkDatabaseError::BlindedMessagePending));
        assert!(matches!(
            db_pending,
            FfiError::TokenPending { code: 11004, .. }
        ));
    }

    #[test]
    fn maps_blinded_message_already_signed() {
        let err = FfiError::from(CdkError::BlindedMessageAlreadySigned);
        assert!(matches!(
            err,
            FfiError::BlindedMessageAlreadySigned { code: 11003, .. }
        ));
    }

    #[test]
    fn maps_duplicate_outputs_and_inputs() {
        let dup_out = FfiError::from(CdkError::DuplicateOutputs);
        assert!(matches!(
            dup_out,
            FfiError::DuplicateOutputs { code: 11008, .. }
        ));

        let dup_in = FfiError::from(CdkError::DuplicateInputs);
        assert!(matches!(
            dup_in,
            FfiError::DuplicateInputs { code: 11007, .. }
        ));
    }

    #[test]
    fn maps_proof_verification_failed_variants() {
        assert!(matches!(
            FfiError::from(CdkError::CouldNotVerifyDleq),
            FfiError::ProofVerificationFailed {
                code: Some(10001),
                ..
            }
        ));
        assert!(matches!(
            FfiError::from(CdkError::DleqProofNotProvided),
            FfiError::ProofVerificationFailed { code: None, .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::DHKE(cdk::dhke::Error::TokenNotVerified)),
            FfiError::ProofVerificationFailed {
                code: Some(10001),
                ..
            }
        ));
        assert!(matches!(
            FfiError::from(CdkError::NUT12(cdk::nuts::nut12::Error::InvalidDleqProof)),
            FfiError::ProofVerificationFailed {
                code: Some(10001),
                ..
            }
        ));
        assert!(matches!(
            FfiError::from(CdkError::SignatureMissingOrInvalid),
            FfiError::ProofVerificationFailed {
                code: Some(20008),
                ..
            }
        ));
        assert!(matches!(
            FfiError::from(CdkError::P2PKConditionsNotMet("missing sig".to_string())),
            FfiError::ProofVerificationFailed {
                code: Some(20008),
                ..
            }
        ));
    }

    #[test]
    fn maps_invalid_token_variants() {
        assert!(matches!(
            FfiError::from(CdkError::IncorrectMint),
            FfiError::InvalidToken { .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::MultiMintTokenNotSupported),
            FfiError::InvalidToken { .. }
        ));
        assert!(matches!(
            FfiError::from(cdk::nuts::nut00::Error::UnsupportedToken),
            FfiError::InvalidToken { .. }
        ));
        assert!(matches!(
            FfiError::from(cdk::nuts::nut16::Error::UnexpectedUrType(
                "other".to_string()
            )),
            FfiError::InvalidToken { .. }
        ));
        let token_err = crate::token::Token::from_string("not-a-cashu-token".to_string())
            .expect_err("invalid token string must fail");
        assert!(matches!(token_err, FfiError::InvalidToken { .. }));
    }

    // -------------------------------------------------------------------------
    // Keysets
    // -------------------------------------------------------------------------

    #[test]
    fn maps_unknown_keyset_with_and_without_id() {
        let id = Id::from_str("009a1f293253e41e").expect("valid keyset id");
        let with_id = FfiError::from(CdkError::KeysetUnknown(id));
        assert!(matches!(
            with_id,
            FfiError::UnknownKeyset {
                keyset_id: Some(ref kid),
                code: 12001,
                ..
            } if kid == "009a1f293253e41e"
        ));

        for source in [
            CdkError::UnknownKeySet,
            CdkError::NUT02(cdk::nuts::nut02::Error::IncorrectKeysetId),
            CdkError::Database(CdkDatabaseError::InvalidKeysetId),
        ] {
            assert!(matches!(
                FfiError::from(source),
                FfiError::UnknownKeyset {
                    keyset_id: None,
                    code: 12001,
                    ..
                }
            ));
        }
    }

    #[test]
    fn maps_keyset_inactive_and_expired() {
        assert!(matches!(
            FfiError::from(CdkError::InactiveKeyset),
            FfiError::KeysetInactive { code: 12002, .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::ExpiredKeyset),
            FfiError::KeysetInactive { code: 12003, .. }
        ));
    }

    #[test]
    fn maps_no_active_keyset() {
        assert!(matches!(
            FfiError::from(CdkError::NoActiveKeyset),
            FfiError::NoActiveKeyset { .. }
        ));
    }

    #[test]
    fn maps_no_key_for_amount() {
        assert!(matches!(
            FfiError::from(CdkError::AmountKey),
            FfiError::NoKeyForAmount { .. }
        ));
    }

    // -------------------------------------------------------------------------
    // Mint capabilities and limits
    // -------------------------------------------------------------------------

    #[test]
    fn maps_unsupported_unit_variants() {
        assert!(matches!(
            FfiError::from(CdkError::UnsupportedUnit),
            FfiError::UnsupportedUnit { code: 11013, .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::UnitMismatch),
            FfiError::UnsupportedUnit { code: 11010, .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::MultipleUnits),
            FfiError::UnsupportedUnit { code: 11009, .. }
        ));
        assert!(matches!(
            FfiError::from(cdk::nuts::nut00::Error::UnsupportedUnit),
            FfiError::UnsupportedUnit { code: 11013, .. }
        ));
        assert!(matches!(
            FfiError::from(cdk::amount::Error::CannotConvertUnits),
            FfiError::UnsupportedUnit { code: 11013, .. }
        ));
    }

    #[test]
    fn maps_unsupported_payment_method() {
        assert!(matches!(
            FfiError::from(CdkError::UnsupportedPaymentMethod),
            FfiError::UnsupportedPaymentMethod {
                unit: None,
                payment_method: None,
                ..
            }
        ));
        let mpp = FfiError::from(CdkError::MppUnitMethodNotSupported(
            CurrencyUnit::Sat,
            PaymentMethod::BOLT11,
        ));
        assert!(matches!(
            mpp,
            FfiError::UnsupportedPaymentMethod {
                unit: Some(ref u),
                payment_method: Some(ref m),
                ..
            } if u == "sat" && m == "bolt11"
        ));
        assert!(matches!(
            FfiError::from(cdk::nuts::nut00::Error::UnsupportedPaymentMethod),
            FfiError::UnsupportedPaymentMethod { .. }
        ));
    }

    #[test]
    fn maps_amountless_invoice_not_supported() {
        assert!(matches!(
            FfiError::from(CdkError::AmountLessNotAllowed),
            FfiError::AmountlessInvoiceNotSupported {
                unit: None,
                payment_method: None,
                code: 11011,
                ..
            }
        ));
        assert!(matches!(
            FfiError::from(CdkError::InvoiceAmountUndefined),
            FfiError::AmountlessInvoiceNotSupported { code: 11011, .. }
        ));
        let typed = FfiError::from(CdkError::AmountlessInvoiceNotSupported(
            CurrencyUnit::Sat,
            PaymentMethod::BOLT11,
        ));
        assert!(matches!(
            typed,
            FfiError::AmountlessInvoiceNotSupported {
                unit: Some(ref u),
                payment_method: Some(ref m),
                code: 11011,
                ..
            } if u == "sat" && m == "bolt11"
        ));
    }

    #[test]
    fn maps_amount_out_of_limits_with_and_without_bounds() {
        let bounded = FfiError::from(CdkError::AmountOutofLimitRange(
            Amount::from(10),
            Amount::from(1_000),
            Amount::from(5_000),
        ));
        assert!(matches!(
            bounded,
            FfiError::AmountOutOfLimits {
                amount: Some(5_000),
                min: Some(10),
                max: Some(1_000),
                code: 11006,
                ..
            }
        ));

        let wire = FfiError::from(CdkError::from(ErrorResponse {
            code: ErrorCode::AmountOutofLimitRange,
            detail: "Amount out of bounds".to_string(),
        }));
        assert!(matches!(
            wire,
            FfiError::AmountOutOfLimits {
                amount: None,
                min: None,
                max: None,
                code: 11006,
                ref error_message,
            } if error_message == "Amount outside allowed limits"
        ));
    }

    #[test]
    fn maps_minting_and_melting_disabled() {
        assert!(matches!(
            FfiError::from(CdkError::MintingDisabled),
            FfiError::MintingDisabled { code: 20003, .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::MeltingDisabled),
            FfiError::MeltingDisabled { code: 20003, .. }
        ));
    }

    #[test]
    fn maps_no_onchain_melt_fee_options() {
        assert!(matches!(
            FfiError::from(CdkError::OnchainFeeOptionsEmpty),
            FfiError::NoOnchainMeltFeeOptions { .. }
        ));
    }

    // -------------------------------------------------------------------------
    // Auth
    // -------------------------------------------------------------------------

    #[test]
    fn maps_clear_and_blind_auth_variants() {
        assert!(matches!(
            FfiError::from(CdkError::ClearAuthRequired),
            FfiError::ClearAuthRequired {
                code: Some(30001),
                ..
            }
        ));
        assert!(matches!(
            FfiError::from(CdkError::CatNotSet),
            FfiError::ClearAuthRequired { code: None, .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::ClearAuthFailed),
            FfiError::ClearAuthFailed { code: 30002, .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::BlindAuthRequired),
            FfiError::BlindAuthRequired {
                code: Some(31001),
                ..
            }
        ));
        assert!(matches!(
            FfiError::from(CdkError::InsufficientBlindAuthTokens),
            FfiError::BlindAuthRequired { code: None, .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::BlindAuthFailed),
            FfiError::BlindAuthFailed { code: 31002, .. }
        ));
    }

    // -------------------------------------------------------------------------
    // Input and parsing
    // -------------------------------------------------------------------------

    #[test]
    fn maps_invalid_invoice_payment_request_and_address() {
        assert!(matches!(
            FfiError::from(CdkError::InvalidInvoice),
            FfiError::InvalidInvoice { .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::Bolt12parse),
            FfiError::InvalidInvoice { .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::InvalidPaymentRequest),
            FfiError::InvalidPaymentRequest { .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::NUT18(cdk::nuts::nut18::Error::InvalidPrefix)),
            FfiError::InvalidPaymentRequest { .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::Bip321Parse("bad uri".to_string())),
            FfiError::InvalidPaymentRequest { .. }
        ));
        assert!(matches!(
            crate::types::payment_request::PaymentRequest::from_string("not-a-creq".to_string()),
            Err(FfiError::InvalidPaymentRequest { .. })
        ));
        assert!(matches!(
            FfiError::from(CdkError::Bip353Parse("bad addr".to_string())),
            FfiError::InvalidAddress { .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::Bip353NoBolt12Offer),
            FfiError::InvalidAddress { .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::LightningAddressParse("bad lnaddr".to_string())),
            FfiError::InvalidAddress { .. }
        ));
    }

    #[test]
    fn maps_parse_errors_with_target() {
        let url_err = FfiError::from(CdkError::UrlParseError(
            url::Url::parse("not a url").expect_err("invalid url"),
        ));
        assert!(matches!(
            url_err,
            FfiError::Parse { ref target, .. } if target == "url"
        ));

        let json_err = FfiError::from(
            serde_json::from_str::<serde_json::Value>("{bad").expect_err("invalid json"),
        );
        assert!(matches!(
            json_err,
            FfiError::Parse { ref target, .. } if target == "json"
        ));

        let int_err = FfiError::from(CdkError::ParseInt(
            "abc".parse::<u64>().expect_err("invalid int"),
        ));
        assert!(matches!(
            int_err,
            FfiError::Parse { ref target, .. } if target == "integer"
        ));

        let keyset_err = FfiError::from(CdkError::NUT02(cdk::nuts::nut02::Error::Length));
        assert!(matches!(
            keyset_err,
            FfiError::Parse { ref target, .. } if target == "keyset_id"
        ));

        let nut13_err = FfiError::from(CdkError::InvalidNut13Options {
            field: "batch_size",
            reason: "must be non-zero",
        });
        assert!(matches!(
            nut13_err,
            FfiError::Parse { ref target, .. } if target == "nut13_batch_size"
        ));

        let mnemonic_err = crate::wallet::mnemonic_to_entropy("not a valid mnemonic".to_string())
            .expect_err("invalid mnemonic");
        assert!(matches!(
            mnemonic_err,
            FfiError::Parse { ref target, .. } if target == "mnemonic"
        ));
    }

    // -------------------------------------------------------------------------
    // Transport, Database, Protocol, Internal
    // -------------------------------------------------------------------------

    #[test]
    fn maps_transport_variants_from_cdk_errors() {
        assert!(matches!(
            FfiError::from(CdkError::Connection("connection refused".to_string())),
            FfiError::Connection { .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::Timeout),
            FfiError::Timeout { .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::TransferTimeout {
                source_mint: "https://a.example".to_string(),
                target_mint: "https://b.example".to_string(),
                amount: Amount::from(100),
            }),
            FfiError::Timeout { .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::HttpError(Some(503), "Service Unavailable".to_string())),
            FfiError::HttpStatus {
                status: 503,
                cashu_code: None,
                ref error_message,
            } if error_message == "Service Unavailable"
        ));
        assert!(matches!(
            FfiError::from(CdkError::HttpErrorWithCode {
                status: 500,
                code: 50000,
                detail: "Database busy".to_string(),
            }),
            FfiError::HttpStatus {
                status: 500,
                cashu_code: Some(50000),
                ref error_message,
            } if error_message == "Database busy"
        ));
    }

    #[test]
    fn maps_database_protocol_and_internal_fallbacks() {
        assert!(matches!(
            FfiError::from(CdkError::Database(CdkDatabaseError::InvalidDbResponse)),
            FfiError::Database { .. }
        ));

        let unknown_proto = FfiError::from(CdkError::UnknownErrorResponse {
            code: 19999,
            detail: "Custom mint error".to_string(),
        });
        assert!(matches!(
            unknown_proto,
            FfiError::Protocol {
                code: 19999,
                ref error_message,
            } if error_message == "Custom mint error"
        ));

        let max_inputs = FfiError::from(CdkError::MaxInputsExceeded { actual: 10, max: 5 });
        assert!(matches!(max_inputs, FfiError::Protocol { code: 11014, .. }));

        assert!(matches!(
            FfiError::from(CdkError::Internal),
            FfiError::Internal { .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::UnverifiedTlsEndpoint {
                host: "receiver.example.com".to_string(),
            }),
            FfiError::Internal { .. }
        ));
        assert!(matches!(
            FfiError::from(CdkError::Custom("unexpected".to_string())),
            FfiError::Internal { ref error_message } if error_message.contains("unexpected")
        ));
    }

    // -------------------------------------------------------------------------
    // Live local stub HTTP server transport tests
    // -------------------------------------------------------------------------

    async fn spawn_stub_http_server(raw_response: impl Into<String>) -> String {
        let raw_response = raw_response.into();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local stub server");
        let addr = listener.local_addr().expect("stub local addr");

        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(raw_response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        format!("http://{addr}")
    }

    #[tokio::test]
    async fn transport_connect_failure_maps_to_connection() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        drop(listener);

        let mint_url = format!("http://{addr}").parse().expect("valid mint url");
        let client = cdk::wallet::HttpClient::new(mint_url, None);
        let err = FfiError::from(
            client
                .get_mint_info()
                .await
                .expect_err("closed port must fail to connect"),
        );

        assert!(
            matches!(err, FfiError::Connection { ref error_message } if !error_message.is_empty()),
            "expected Connection, got {err:?}"
        );
    }

    #[tokio::test]
    async fn transport_timeout_maps_to_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stalling stub server");
        let addr = listener.local_addr().expect("local addr");

        let server_task = tokio::spawn(async move {
            if let Ok((_socket, _)) = listener.accept().await {
                // Hold the socket open without writing a response so the client times out.
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });

        let transport =
            cdk_http_client::Async::with_timeout(Duration::from_secs(1)).expect("build transport");
        let mint_url = format!("http://{addr}").parse().expect("valid mint url");
        let client = cdk::wallet::HttpClient::with_transport(mint_url, transport, None);
        let err = FfiError::from(
            client
                .get_mint_info()
                .await
                .expect_err("stalling server must time out"),
        );

        server_task.abort();
        assert!(
            matches!(err, FfiError::Timeout { ref error_message } if !error_message.is_empty()),
            "expected Timeout, got {err:?}"
        );
    }

    #[tokio::test]
    async fn transport_5xx_maps_to_http_status() {
        let url = spawn_stub_http_server(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 19\r\nConnection: close\r\n\r\nService Unavailable",
        )
        .await;

        let client = cdk::wallet::HttpClient::new(url.parse().expect("valid url"), None);
        let err = FfiError::from(
            client
                .get_mint_info()
                .await
                .expect_err("503 response must error"),
        );

        assert!(
            matches!(
                err,
                FfiError::HttpStatus {
                    status: 503,
                    cashu_code: None,
                    ref error_message,
                } if error_message.contains("Service Unavailable")
            ),
            "expected HttpStatus(503), got {err:?}"
        );
    }

    #[tokio::test]
    async fn transport_5xx_with_unknown_cashu_body_preserves_status_and_code() {
        let body = r#"{"code":50000,"detail":"Mint database unavailable"}"#;
        let response = format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let url = spawn_stub_http_server(response).await;

        let client = cdk::wallet::HttpClient::new(url.parse().expect("valid url"), None);
        let err = FfiError::from(
            client
                .get_mint_info()
                .await
                .expect_err("500 response must error"),
        );

        assert!(
            matches!(
                err,
                FfiError::HttpStatus {
                    status: 500,
                    cashu_code: Some(50000),
                    ref error_message,
                } if error_message == "Mint database unavailable"
            ),
            "expected HttpStatus(500, Some(50000)), got {err:?}"
        );
    }

    #[tokio::test]
    async fn transport_400_with_known_cashu_body_decodes_typed_variant() {
        let body = r#"{"code":11001,"detail":"Token already spent"}"#;
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let url = spawn_stub_http_server(response).await;

        let client = cdk::wallet::HttpClient::new(url.parse().expect("valid url"), None);
        let err = FfiError::from(
            client
                .get_mint_info()
                .await
                .expect_err("400 response must error"),
        );

        assert!(
            matches!(err, FfiError::TokenAlreadySpent { code: 11001, .. }),
            "expected TokenAlreadySpent(11001), got {err:?}"
        );
    }

    #[tokio::test]
    async fn transport_400_with_unknown_cashu_body_decodes_protocol_variant() {
        let body = r#"{"code":19999,"detail":"Custom mint policy rejection"}"#;
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let url = spawn_stub_http_server(response).await;

        let client = cdk::wallet::HttpClient::new(url.parse().expect("valid url"), None);
        let err = FfiError::from(
            client
                .get_mint_info()
                .await
                .expect_err("400 response must error"),
        );

        assert!(
            matches!(
                err,
                FfiError::Protocol {
                    code: 19999,
                    ref error_message,
                } if error_message == "Custom mint policy rejection"
            ),
            "expected Protocol(19999), got {err:?}"
        );
    }

    // -------------------------------------------------------------------------
    // End-to-end FFI wallet & database bridge error tests
    // -------------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn wallet_prepare_send_insufficient_funds_exposes_available_and_needed() {
        use crate::database::{custom_wallet_store, WalletDatabase};
        use crate::sqlite::WalletSqliteDatabase;
        use crate::types::{
            Amount as FfiAmount, CurrencyUnit as FfiCurrencyUnit, KeySet, KeySetInfo, MintUrl,
            SendOptions,
        };
        use crate::wallet::{Wallet, WalletConfig};

        let db = WalletSqliteDatabase::new_in_memory().expect("in-memory sqlite db");
        let mint_url = MintUrl {
            url: "https://mint.example.com".to_string(),
        };
        let pubkey =
            "02a1633cafcc01ebfb6d78e39f687a1f0995c62fc95f51ead10a02ee0be551b5dc".to_string();
        let cdk_pubkey = cdk::nuts::PublicKey::from_str(&pubkey).expect("valid pubkey");
        let cdk_keys = cdk::nuts::Keys::new(std::collections::BTreeMap::from([(
            Amount::from(1),
            cdk_pubkey,
        )]));
        let keyset_id = Id::v1_from_keys(&cdk_keys).to_string();

        db.add_mint(mint_url.clone(), None)
            .await
            .expect("insert mint");

        db.add_mint_keysets(
            mint_url,
            vec![KeySetInfo {
                id: keyset_id.clone(),
                unit: FfiCurrencyUnit::Sat,
                active: true,
                input_fee_ppk: 0,
                final_expiry: None,
            }],
        )
        .await
        .expect("insert keyset info");

        let mut keys = HashMap::new();
        keys.insert(1, pubkey);

        db.add_keys(KeySet {
            id: keyset_id,
            unit: FfiCurrencyUnit::Sat,
            active: Some(true),
            input_fee_ppk: 0,
            keys,
            final_expiry: None,
        })
        .await
        .expect("insert keyset keys");

        let wallet = Wallet::new(
            "https://mint.example.com".to_string(),
            FfiCurrencyUnit::Sat,
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
                .to_string(),
            custom_wallet_store(db),
            WalletConfig {
                target_proof_count: None,
                rate_limit: None,
            },
        )
        .expect("create wallet");

        let err = match wallet
            .prepare_send(FfiAmount::new(100), SendOptions::default())
            .await
        {
            Ok(_) => panic!("empty wallet must fail with InsufficientFunds"),
            Err(err) => err,
        };

        assert!(
            matches!(
                err,
                FfiError::InsufficientFunds {
                    available: Some(0),
                    needed: Some(100),
                    ref error_message,
                } if !error_message.is_empty()
            ),
            "expected InsufficientFunds(available=Some(0), needed=Some(100)), got {err:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn database_bridge_preserves_quote_already_in_use() {
        use crate::database::{create_cdk_database_from_ffi, WalletDatabase};
        use crate::sqlite::WalletSqliteDatabase;
        use crate::types::{
            Amount as FfiAmount, CurrencyUnit as FfiCurrencyUnit, MintQuote, MintUrl,
            PaymentMethod as FfiPaymentMethod, QuoteState,
        };

        let db = WalletSqliteDatabase::new_in_memory().expect("in-memory sqlite db");
        db.add_mint_quote(MintQuote {
            id: "quote-concurrent".to_string(),
            mint_url: MintUrl {
                url: "https://mint.example.com".to_string(),
            },
            amount: Some(FfiAmount::new(100)),
            unit: FfiCurrencyUnit::Sat,
            request: "lnbc100...".to_string(),
            state: QuoteState::Paid,
            expiry: 4_000_000_000,
            secret_key: None,
            payment_method: FfiPaymentMethod::Bolt11,
            amount_issued: FfiAmount::zero(),
            amount_paid: FfiAmount::new(100),
            updated_at: 0,
            estimated_blocks: None,
            used_by_operation: None,
            version: 0,
        })
        .await
        .expect("insert mint quote");

        let bridge = create_cdk_database_from_ffi(db);
        let op1 = uuid::Uuid::new_v4();
        let op2 = uuid::Uuid::new_v4();

        bridge
            .reserve_mint_quote("quote-concurrent", &op1)
            .await
            .expect("first reservation should succeed");

        let second_err = bridge
            .reserve_mint_quote("quote-concurrent", &op2)
            .await
            .expect_err("second concurrent reservation must fail");

        assert!(
            matches!(second_err, CdkDatabaseError::QuoteAlreadyInUse),
            "expected QuoteAlreadyInUse across bridge, got {second_err:?}"
        );
        assert!(matches!(
            FfiError::from(CdkError::from(second_err)),
            FfiError::QuoteAlreadyInUse { .. }
        ));
    }
}
