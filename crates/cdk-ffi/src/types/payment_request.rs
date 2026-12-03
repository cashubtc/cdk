//! Payment Request FFI types (NUT-18)

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::amount::{Amount, CurrencyUnit};
use super::mint::MintUrl;
use super::proof::Proof;
use crate::error::FfiError;

/// Transport type for payment request delivery
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
pub enum TransportType {
    /// Nostr transport (privacy-preserving)
    Nostr,
    /// HTTP POST transport
    HttpPost,
}

impl From<cdk::nuts::TransportType> for TransportType {
    fn from(t: cdk::nuts::TransportType) -> Self {
        match t {
            cdk::nuts::TransportType::Nostr => Self::Nostr,
            cdk::nuts::TransportType::HttpPost => Self::HttpPost,
        }
    }
}

impl From<TransportType> for cdk::nuts::TransportType {
    fn from(t: TransportType) -> Self {
        match t {
            TransportType::Nostr => cdk::nuts::TransportType::Nostr,
            TransportType::HttpPost => cdk::nuts::TransportType::HttpPost,
        }
    }
}

/// Transport for payment request delivery
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct Transport {
    /// Transport type
    pub transport_type: TransportType,
    /// Target (e.g., nprofile for Nostr, URL for HTTP)
    pub target: String,
    /// Tags
    pub tags: Vec<Vec<String>>,
}

/// Supported payment method for a NUT-18 payment request
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct SupportedMethod {
    /// Payment method name, such as "bolt11", "bolt12", or "onchain"
    pub method: String,
    /// Additional fee for payments from non-preferred mints
    pub fee: Option<Amount>,
}

impl From<cdk::nuts::SupportedMethod> for SupportedMethod {
    fn from(method: cdk::nuts::SupportedMethod) -> Self {
        Self {
            method: method.method,
            fee: method.fee.map(Into::into),
        }
    }
}

impl From<SupportedMethod> for cdk::nuts::SupportedMethod {
    fn from(method: SupportedMethod) -> Self {
        Self {
            method: method.method,
            fee: method.fee.map(Into::into),
        }
    }
}

impl From<cdk::nuts::Transport> for Transport {
    fn from(t: cdk::nuts::Transport) -> Self {
        Self {
            transport_type: t._type.into(),
            target: t.target,
            tags: t.tags,
        }
    }
}

impl From<Transport> for cdk::nuts::Transport {
    fn from(t: Transport) -> Self {
        Self {
            _type: t.transport_type.into(),
            target: t.target,
            tags: t.tags,
        }
    }
}

/// An edit could not be applied safely to a payment request.
#[derive(Debug, thiserror::Error, uniffi::Error)]
#[uniffi(flat_error)]
pub enum PaymentRequestEditError {
    /// A fixed amount or supported payment methods require a currency unit.
    #[error(
        "A currency unit is required when the request specifies an amount or supported methods"
    )]
    UnitRequired,
    /// The decoder encountered fields that the request encoder cannot preserve.
    #[error("Editing this request would discard unsupported fields")]
    UnsupportedFields,
}

/// NUT-18 Payment Request
///
/// A payment request that can be shared to request Cashu tokens.
/// Encoded as a string with the `creqA` prefix.
#[derive(Debug, uniffi::Object)]
pub struct PaymentRequest {
    inner: cdk::nuts::PaymentRequest,
    has_ignored_fields: bool,
}

impl PaymentRequest {
    /// Get inner reference
    pub(crate) fn inner(&self) -> &cdk::nuts::PaymentRequest {
        &self.inner
    }

    /// Create from the inner CDK type
    pub(crate) fn from_inner(inner: cdk::nuts::PaymentRequest) -> Self {
        Self {
            inner,
            has_ignored_fields: false,
        }
    }

    fn edit<F>(&self, edit: F) -> Result<Arc<Self>, PaymentRequestEditError>
    where
        F: FnOnce(&mut cdk::nuts::PaymentRequest),
    {
        if self.has_ignored_fields {
            return Err(PaymentRequestEditError::UnsupportedFields);
        }

        let mut inner = self.inner.clone();
        edit(&mut inner);
        if inner.unit.is_none() && (inner.amount.is_some() || !inner.supported_methods.is_empty()) {
            return Err(PaymentRequestEditError::UnitRequired);
        }

        Ok(Arc::new(Self::from_inner(inner)))
    }
}

#[uniffi::export]
impl PaymentRequest {
    /// Parse a payment request from its encoded string representation
    #[uniffi::constructor]
    pub fn from_string(encoded: String) -> Result<Arc<Self>, FfiError> {
        let (inner, has_ignored_fields) =
            cdk::nuts::PaymentRequest::from_encoded_with_ignored_fields(&encoded)
                .map_err(FfiError::internal)?;
        Ok(Arc::new(Self {
            inner,
            has_ignored_fields,
        }))
    }

    /// Return a copy of this request with the given amount in its existing unit.
    ///
    /// The request must specify a unit. Returns
    /// [`PaymentRequestEditError::UnsupportedFields`] if [`Self::from_string`]
    /// skipped fields during decoding.
    pub fn with_amount(&self, amount: Amount) -> Result<Arc<Self>, PaymentRequestEditError> {
        self.edit(|request| request.amount = Some(amount.into()))
    }

    /// Return a copy of this request with all transports removed for in-band delivery.
    ///
    /// Returns [`PaymentRequestEditError::UnsupportedFields`] if [`Self::from_string`]
    /// skipped fields during decoding.
    pub fn without_transports(&self) -> Result<Arc<Self>, PaymentRequestEditError> {
        self.edit(|request| request.transports.clear())
    }

    /// Encode the payment request to a string
    pub fn to_string_encoded(&self) -> String {
        self.inner.to_string()
    }

    /// Encode the payment request to a NUT-26 bech32m string (creqB prefix)
    pub fn to_bech32_string(&self) -> Result<String, FfiError> {
        self.inner.to_bech32_string().map_err(FfiError::internal)
    }

    /// Convert this payment request to a BIP 321 `bitcoin:` URI string.
    ///
    /// The cashu payment request is encoded as a NUT-26 bech32m `CREQB1...`
    /// string in the `creq=` query parameter. Optionally include a BOLT11
    /// invoice (`lightning=`) and/or BOLT12 offer (`lno=`) as fallback
    /// payment methods for wallets that don't support cashu.
    ///
    /// ```text
    /// val request = PaymentRequest.fromString("CREQB1...")
    /// val uri = request.toBip321(
    ///     bolt11 = "lnbc100n1p...",
    ///     bolt12 = "lno1qgsq..."
    /// )
    /// // => "bitcoin:?creq=CREQB1...&lightning=lnbc100n1p...&lno=lno1qgsq..."
    /// ```
    pub fn to_bip321(
        &self,
        bolt11: Option<String>,
        bolt12: Option<String>,
    ) -> Result<String, FfiError> {
        use cdk::wallet::bip321::PaymentRequestBip321Ext;
        let builder = self.inner.to_bip321().map_err(FfiError::from)?;
        let builder = crate::bip321::apply_optional_lightning_methods(builder, bolt11, bolt12);
        Ok(builder.to_string())
    }

    /// Get the payment ID
    pub fn payment_id(&self) -> Option<String> {
        self.inner.payment_id.clone()
    }

    /// Get the requested amount
    pub fn amount(&self) -> Option<Amount> {
        self.inner.amount.map(|a| a.into())
    }

    /// Get the currency unit
    pub fn unit(&self) -> Option<CurrencyUnit> {
        self.inner.unit.clone().map(|u| u.into())
    }

    /// Get whether this is a single-use request
    pub fn single_use(&self) -> Option<bool> {
        self.inner.single_use
    }

    /// Get the list of acceptable mint URLs
    pub fn mints(&self) -> Vec<String> {
        self.inner.mints.iter().map(|m| m.to_string()).collect()
    }

    /// Get whether the mint list is preferred instead of strict.
    pub fn mint_preferred(&self) -> Option<bool> {
        self.inner.mint_preferred
    }

    /// Get the list of supported payment methods the mint must support
    pub fn supported_methods(&self) -> Vec<SupportedMethod> {
        self.inner
            .supported_methods
            .iter()
            .cloned()
            .map(Into::into)
            .collect()
    }

    /// Get the description
    pub fn description(&self) -> Option<String> {
        self.inner.description.clone()
    }

    /// Get the transports for delivering the payment
    pub fn transports(&self) -> Vec<Transport> {
        self.inner
            .transports
            .iter()
            .cloned()
            .map(|t| t.into())
            .collect()
    }
}

/// FFI-compatible prepared NUT-18 payment request.
#[derive(uniffi::Object)]
pub struct PreparedPaymentRequest {
    inner: std::sync::Mutex<Option<cdk::wallet::PreparedPaymentRequest>>,
    operation_id: String,
    mint_url: String,
    unit: CurrencyUnit,
    requested_amount: Amount,
    method: Option<String>,
    method_fee: Amount,
    payment_amount: Amount,
    input_fee: Amount,
    total_amount: Amount,
}

impl fmt::Debug for PreparedPaymentRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedPaymentRequest")
            .field("operation_id", &self.operation_id)
            .field("mint_url", &self.mint_url)
            .field("total_amount", &self.total_amount)
            .finish_non_exhaustive()
    }
}

impl PreparedPaymentRequest {
    /// Wrap a prepared CDK payment request for FFI callers.
    pub(crate) fn new(inner: cdk::wallet::PreparedPaymentRequest) -> Self {
        Self {
            operation_id: inner.operation_id().to_string(),
            mint_url: inner.mint_url().to_string(),
            unit: inner.unit().clone().into(),
            requested_amount: inner.requested_amount().into(),
            method: inner.method().map(str::to_owned),
            method_fee: inner.method_fee().into(),
            payment_amount: inner.payment_amount().into(),
            input_fee: inner.input_fee().into(),
            total_amount: inner.total_amount().into(),
            inner: std::sync::Mutex::new(Some(inner)),
        }
    }

    fn take(&self) -> Result<cdk::wallet::PreparedPaymentRequest, FfiError> {
        self.inner
            .lock()
            .map_err(|_| FfiError::internal("Prepared payment lock poisoned"))?
            .take()
            .ok_or_else(|| FfiError::internal("Prepared payment already completed or canceled"))
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl PreparedPaymentRequest {
    /// Operation ID of the reserved send.
    pub fn operation_id(&self) -> String {
        self.operation_id.clone()
    }

    /// Mint selected for the payment.
    pub fn mint_url(&self) -> String {
        self.mint_url.clone()
    }

    /// Currency unit of the payment.
    pub fn unit(&self) -> CurrencyUnit {
        self.unit.clone()
    }

    /// Amount requested before the receiver-selected method fee.
    pub fn requested_amount(&self) -> Amount {
        self.requested_amount
    }

    /// Selected payment method, when restricted by the request.
    pub fn method(&self) -> Option<String> {
        self.method.clone()
    }

    /// Applicable receiver-selected method fee (`mf`).
    pub fn method_fee(&self) -> Amount {
        self.method_fee
    }

    /// Requested amount plus the applicable method fee.
    pub fn payment_amount(&self) -> Amount {
        self.payment_amount
    }

    /// Total mint input fee.
    pub fn input_fee(&self) -> Amount {
        self.input_fee
    }

    /// Total wallet debit.
    pub fn total_amount(&self) -> Amount {
        self.total_amount
    }

    /// Confirm and deliver the prepared payment.
    ///
    /// If delivery fails after token creation, this returns
    /// `FfiError::PaymentRequestDeliveryFailed` with the pending operation ID.
    /// Do not prepare the payment again. Call `Wallet.revoke_send(operation_id)`
    /// to reclaim it if it remains unclaimed.
    pub async fn confirm(&self) -> Result<(), FfiError> {
        self.take()?.confirm().await?;
        Ok(())
    }

    /// Cancel the prepared payment and release reserved proofs.
    pub async fn cancel(&self) -> Result<(), FfiError> {
        self.take()?.cancel().await?;
        Ok(())
    }
}

/// Parameters for creating a NUT-18 payment request
#[derive(Clone, Serialize, Deserialize, uniffi::Record)]
pub struct CreateRequestParams {
    /// Optional amount to request (in smallest unit for the currency)
    pub amount: Option<u64>,
    /// Currency unit (e.g., "sat", "msat", "usd")
    pub unit: String,
    /// Optional description for the request
    pub description: Option<String>,
    /// Optional public keys for P2PK spending conditions (hex-encoded)
    pub pubkeys: Option<Vec<String>>,
    /// Required number of signatures for multisig (defaults to 1)
    pub num_sigs: u64,
    /// Optional HTLC hash (hex-encoded SHA-256)
    pub hash: Option<String>,
    /// Optional HTLC preimage (alternative to hash)
    pub preimage: Option<String>,
    /// Transport type: "nostr", "http", or "none"
    pub transport: String,
    /// HTTP URL for HTTP transport (required if transport is "http")
    pub http_url: Option<String>,
    /// Nostr relay URLs (required if transport is "nostr")
    pub nostr_relays: Option<Vec<String>>,
    /// Optional list of mint URLs the receiver accepts or prefers; `None` emits no mint list
    pub mints: Option<Vec<String>>,
    /// Whether the mint list is preferred rather than required
    pub mint_preferred: Option<bool>,
    /// Payment methods the payer's mint must support, with optional per-method fees
    #[serde(default)]
    pub supported_methods: Vec<SupportedMethod>,
    /// Caller-selected request ID. None omits the ID.
    #[serde(default)]
    #[uniffi(default = None)]
    pub payment_id: Option<String>,
    /// Public Nostr receiving key (hex or npub). None generates ephemeral keys.
    /// Used with nostr_relays; no private key is required or returned for this destination.
    #[serde(default)]
    #[uniffi(default = None)]
    pub nostr_pubkey: Option<String>,
}

impl fmt::Debug for CreateRequestParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateRequestParams")
            .field("payment_id", &self.payment_id)
            .field("nostr_pubkey", &self.nostr_pubkey)
            .field("amount", &self.amount)
            .field("unit", &self.unit)
            .field("description", &self.description)
            .field("pubkeys", &self.pubkeys)
            .field("num_sigs", &self.num_sigs)
            .field("hash", &self.hash)
            .field("preimage", &self.preimage.as_ref().map(|_| "[REDACTED]"))
            .field("transport", &self.transport)
            .field("http_url", &self.http_url)
            .field("nostr_relays", &self.nostr_relays)
            .field("mints", &self.mints)
            .field("mint_preferred", &self.mint_preferred)
            .field("supported_methods", &self.supported_methods)
            .finish()
    }
}

impl Default for CreateRequestParams {
    fn default() -> Self {
        cdk::wallet::payment_request::CreateRequestParams::default().into()
    }
}

impl From<CreateRequestParams> for cdk::wallet::payment_request::CreateRequestParams {
    fn from(params: CreateRequestParams) -> Self {
        Self {
            payment_id: params.payment_id,
            nostr_pubkey: params.nostr_pubkey,
            amount: params.amount,
            unit: params.unit,
            description: params.description,
            pubkeys: params.pubkeys,
            num_sigs: params.num_sigs,
            hash: params.hash,
            preimage: params.preimage,
            transport: params.transport,
            http_url: params.http_url,
            nostr_relays: params.nostr_relays,
            mints: params.mints,
            mint_preferred: params.mint_preferred,
            supported_methods: params
                .supported_methods
                .into_iter()
                .map(Into::into)
                .collect(),
        }
    }
}

impl From<cdk::wallet::payment_request::CreateRequestParams> for CreateRequestParams {
    fn from(params: cdk::wallet::payment_request::CreateRequestParams) -> Self {
        Self {
            payment_id: params.payment_id,
            nostr_pubkey: params.nostr_pubkey,
            amount: params.amount,
            unit: params.unit,
            description: params.description,
            pubkeys: params.pubkeys,
            num_sigs: params.num_sigs,
            hash: params.hash,
            preimage: params.preimage,
            transport: params.transport,
            http_url: params.http_url,
            nostr_relays: params.nostr_relays,
            mints: params.mints,
            mint_preferred: params.mint_preferred,
            supported_methods: params
                .supported_methods
                .into_iter()
                .map(Into::into)
                .collect(),
        }
    }
}

/// Decode a payment request from its encoded string representation
#[uniffi::export]
pub fn decode_payment_request(encoded: String) -> Result<Arc<PaymentRequest>, FfiError> {
    PaymentRequest::from_string(encoded)
}

/// Encode CreateRequestParams to JSON string
#[uniffi::export]
pub fn encode_create_request_params(params: CreateRequestParams) -> Result<String, FfiError> {
    Ok(serde_json::to_string(&params)?)
}

/// Decode CreateRequestParams from JSON string
#[uniffi::export]
pub fn decode_create_request_params(json: String) -> Result<CreateRequestParams, FfiError> {
    Ok(serde_json::from_str(&json)?)
}

/// Information needed to wait for an incoming Nostr payment
///
/// Returned by `create_request` for an ephemeral Nostr identity. Pass this to
/// `wait_for_nostr_payment` to connect, subscribe, and receive the incoming
/// payment on the specified relays.
#[derive(uniffi::Object)]
pub struct NostrWaitInfo {
    inner: cdk::wallet::payment_request::NostrWaitInfo,
}

impl NostrWaitInfo {
    /// Get inner reference
    #[allow(dead_code)]
    pub(crate) fn inner(&self) -> &cdk::wallet::payment_request::NostrWaitInfo {
        &self.inner
    }
}

#[uniffi::export]
impl NostrWaitInfo {
    /// Get the Nostr relays to connect to
    pub fn relays(&self) -> Vec<String> {
        self.inner.relays.clone()
    }

    /// Get the recipient public key as a hex string
    pub fn pubkey(&self) -> String {
        self.inner.pubkey.to_hex()
    }

    /// Get the mint URLs accepted or preferred by the original payment request
    pub fn mints(&self) -> Vec<String> {
        self.inner.mints.iter().map(|m| m.to_string()).collect()
    }

    /// Get whether the original request's mint list is preferred instead of strict
    pub fn mint_preferred(&self) -> Option<bool> {
        self.inner.mint_preferred
    }
}

/// Result of creating a payment request
///
/// Contains the payment request and optionally the Nostr wait info
/// for an ephemeral Nostr identity. An explicit public destination returns no wait info.
#[derive(uniffi::Record)]
pub struct CreateRequestResult {
    /// The payment request to share with the payer
    pub payment_request: Arc<PaymentRequest>,
    /// Nostr wait info (only for an ephemeral Nostr identity)
    pub nostr_wait_info: Option<Arc<NostrWaitInfo>>,
}

impl CreateRequestResult {
    pub(crate) fn from_inner(
        payment_request: cdk::nuts::PaymentRequest,
        nostr_wait_info: Option<cdk::wallet::payment_request::NostrWaitInfo>,
    ) -> Self {
        Self {
            payment_request: Arc::new(PaymentRequest::from_inner(payment_request)),
            nostr_wait_info: nostr_wait_info.map(|inner| Arc::new(NostrWaitInfo { inner })),
        }
    }
}

/// Payment Request Payload
///
/// Sent over Nostr or other transports.
#[derive(uniffi::Object)]
pub struct PaymentRequestPayload {
    inner: cdk::nuts::PaymentRequestPayload,
}

#[uniffi::export]
impl PaymentRequestPayload {
    /// Decode PaymentRequestPayload from JSON string
    #[uniffi::constructor]
    pub fn from_string(json: String) -> Result<Arc<PaymentRequestPayload>, FfiError> {
        let inner: cdk::nuts::PaymentRequestPayload = serde_json::from_str(&json)?;
        Ok(Arc::new(PaymentRequestPayload { inner }))
    }

    /// Get the ID
    pub fn id(&self) -> Option<String> {
        self.inner.id.clone()
    }

    /// Get the memo
    pub fn memo(&self) -> Option<String> {
        self.inner.memo.clone()
    }

    /// Get the mint URL
    pub fn mint(&self) -> MintUrl {
        self.inner.mint.clone().into()
    }

    /// Get the currency unit
    pub fn unit(&self) -> CurrencyUnit {
        self.inner.unit.clone().into()
    }

    /// Get the proofs
    pub fn proofs(&self) -> Vec<Proof> {
        self.inner.proofs.iter().map(|p| p.clone().into()).collect()
    }
}

impl core::fmt::Display for PaymentRequestPayload {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{}",
            serde_json::to_string(&self.inner).map_err(|_| core::fmt::Error)?
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_request_params_debug_redacts_preimage() {
        let secret = "htlc-preimage";
        let params = CreateRequestParams {
            preimage: Some(secret.to_string()),
            hash: Some("public-hash".to_string()),
            ..Default::default()
        };

        let debug = format!("{params:?}");

        assert!(debug.contains("public-hash"));
        assert!(!debug.contains(secret));
        assert!(debug.contains("preimage: Some(\"[REDACTED]\")"));
    }

    #[test]
    fn test_payment_request_payload() {
        use std::str::FromStr;
        // Create a sample payload using inner types
        let mint_url = cdk::mint_url::MintUrl::from_str("https://mint.example.com").unwrap();
        let unit = cdk::nuts::CurrencyUnit::Sat;
        let proofs = vec![];

        let inner = cdk::nuts::PaymentRequestPayload {
            id: Some("test-id".to_string()),
            memo: Some("test-memo".to_string()),
            mint: mint_url.clone(),
            unit: unit.clone(),
            proofs: proofs.clone(),
        };

        let payload = PaymentRequestPayload { inner };

        assert_eq!(payload.id(), Some("test-id".to_string()));
        assert_eq!(payload.memo(), Some("test-memo".to_string()));
        assert_eq!(payload.mint().url, "https://mint.example.com");
        assert!(matches!(payload.unit(), CurrencyUnit::Sat));
        assert!(payload.proofs().is_empty());
    }

    #[test]
    fn test_payment_request_payload_json() {
        use std::str::FromStr;
        let mint_url = cdk::mint_url::MintUrl::from_str("https://mint.example.com").unwrap();
        let unit = cdk::nuts::CurrencyUnit::Sat;

        let inner = cdk::nuts::PaymentRequestPayload {
            id: Some("test-id".to_string()),
            memo: Some("test-memo".to_string()),
            mint: mint_url,
            unit,
            proofs: vec![],
        };

        let payload = PaymentRequestPayload { inner };

        let json = payload.to_string();
        let decoded = PaymentRequestPayload::from_string(json).unwrap();

        assert_eq!(decoded.id(), payload.id());
        assert_eq!(decoded.memo(), payload.memo());
        assert_eq!(decoded.mint().url, payload.mint().url);
    }

    const PAYMENT_REQUEST: &str = "creqApWF0gaNhdGVub3N0cmFheKlucHJvZmlsZTFxeTI4d3VtbjhnaGo3dW45ZDNzaGp0bnl2OWtoMnVld2Q5aHN6OW1od2RlbjV0ZTB3ZmprY2N0ZTljdXJ4dmVuOWVlaHFjdHJ2NWhzenJ0aHdkZW41dGUwZGVoaHh0bnZkYWtxcWd5ZGFxeTdjdXJrNDM5eWtwdGt5c3Y3dWRoZGh1NjhzdWNtMjk1YWtxZWZkZWhrZjBkNDk1Y3d1bmw1YWeBgmFuYjE3YWloYjdhOTAxNzZhYQphdWNzYXRhbYF4Imh0dHBzOi8vbm9mZWVzLnRlc3RudXQuY2FzaHUuc3BhY2U=";

    #[test]
    fn test_decode_payment_request() {
        let req = PaymentRequest::from_string(PAYMENT_REQUEST.to_string()).unwrap();

        assert_eq!(req.payment_id().unwrap(), "b7a90176");
        assert_eq!(req.amount().unwrap().value, 10);
        assert!(matches!(req.unit().unwrap(), CurrencyUnit::Sat));

        let mints = req.mints();
        assert_eq!(mints.len(), 1);
        assert_eq!(mints[0], "https://nofees.testnut.cashu.space");

        let transports = req.transports();
        assert_eq!(transports.len(), 1);
        assert!(matches!(transports[0].transport_type, TransportType::Nostr));
    }

    #[test]
    fn test_roundtrip_payment_request() {
        let req = PaymentRequest::from_string(PAYMENT_REQUEST.to_string()).unwrap();
        let encoded = req.to_string_encoded();
        let decoded = PaymentRequest::from_string(encoded).unwrap();

        assert_eq!(req.payment_id(), decoded.payment_id());
        assert_eq!(
            req.amount().map(|a| a.value),
            decoded.amount().map(|a| a.value)
        );
    }

    #[test]
    fn edits_round_trip_without_changing_other_fields() {
        let original = cdk::nuts::PaymentRequest::builder()
            .payment_id("checkout")
            .unit(cdk::nuts::CurrencyUnit::Sat)
            .single_use(true)
            .add_mint("https://mint.example.com".parse().unwrap())
            .mint_preferred(true)
            .add_supported_method(cdk::nuts::SupportedMethod::with_fee("arkoor", 2))
            .description("Coffee")
            .add_transport(cdk::nuts::Transport {
                _type: cdk::nuts::TransportType::HttpPost,
                target: "https://shop.example.com/pay".to_string(),
                tags: vec![vec!["k".to_string(), "v".to_string()]],
            })
            .nut10(cdk::nuts::Nut10SecretRequest {
                kind: cdk::nuts::Kind::P2PK,
                data: "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
                    .to_string(),
                tags: None,
            })
            .build();

        let mut with_amount = original.clone();
        with_amount.amount = Some(cdk::Amount::from(42));
        let mut without_transports = with_amount.clone();
        without_transports.transports.clear();

        for wire in [original.to_string(), original.to_bech32_string().unwrap()] {
            let request = PaymentRequest::from_string(wire).unwrap();
            let priced = request.with_amount(Amount::new(42)).unwrap();
            let in_band = priced.without_transports().unwrap();

            assert_eq!(request.inner(), &original);
            assert_eq!(priced.inner(), &with_amount);
            for encoded in [
                in_band.to_string_encoded(),
                in_band.to_bech32_string().unwrap(),
            ] {
                let decoded = PaymentRequest::from_string(encoded).unwrap();
                assert_eq!(decoded.inner(), &without_transports);
            }
        }
    }

    #[test]
    fn edits_validate_the_currency_unit() {
        let request = cdk::nuts::PaymentRequest::builder().build();
        let request = PaymentRequest::from_string(request.to_string()).unwrap();
        assert!(matches!(
            request.with_amount(Amount::new(42)),
            Err(PaymentRequestEditError::UnitRequired)
        ));
        assert!(request.without_transports().is_ok());

        let request = cdk::nuts::PaymentRequest::builder()
            .add_supported_method(cdk::nuts::SupportedMethod::new("bolt11"))
            .build();
        let request = PaymentRequest::from_string(request.to_string()).unwrap();
        assert!(matches!(
            request.without_transports(),
            Err(PaymentRequestEditError::UnitRequired)
        ));
    }

    #[test]
    fn edits_reject_ignored_fields() {
        // { "u": "sat", "future": 1 }
        let request = PaymentRequest::from_string("creqAomF1Y3NhdGZmdXR1cmUB".to_string()).unwrap();
        assert_eq!(request.unit(), Some(CurrencyUnit::Sat));
        assert!(matches!(
            request.with_amount(Amount::new(42)),
            Err(PaymentRequestEditError::UnsupportedFields)
        ));
        assert!(matches!(
            request.without_transports(),
            Err(PaymentRequestEditError::UnsupportedFields)
        ));
    }

    #[test]
    fn test_to_bech32_string() {
        let req = PaymentRequest::from_string(PAYMENT_REQUEST.to_string()).unwrap();
        let bech32 = req.to_bech32_string().unwrap();

        // NUT-26 bech32m strings use the CREQB prefix (uppercase for QR compat)
        assert!(
            bech32.starts_with("CREQB1"),
            "Expected bech32 string to start with CREQB1, got: {}",
            &bech32[..10.min(bech32.len())]
        );

        // Round-trip: decode the bech32m string and verify fields match
        let decoded = PaymentRequest::from_string(bech32).unwrap();
        assert_eq!(req.payment_id(), decoded.payment_id());
        assert_eq!(
            req.amount().map(|a| a.value),
            decoded.amount().map(|a| a.value)
        );
        assert_eq!(req.mints(), decoded.mints());
        assert_eq!(req.single_use(), decoded.single_use());
        assert_eq!(req.description(), decoded.description());
    }

    #[test]
    fn payment_request_delivery_failure_exposes_revoke_operation_id() {
        let operation_id = uuid::Uuid::new_v4();
        let error = FfiError::from(cdk::Error::PaymentRequestDeliveryFailed {
            operation_id,
            source: Box::new(cdk::Error::Custom("transport failed".to_string())),
        });

        assert_eq!(
            error.to_string(),
            FfiError::PaymentRequestDeliveryFailed {
                operation_id: operation_id.to_string(),
                error_message: "`transport failed`".to_string(),
            }
            .to_string()
        );
    }

    #[test]
    fn test_transport_conversion() {
        let ffi_transport = Transport {
            transport_type: TransportType::Nostr,
            target: "nprofile1...".to_string(),
            tags: vec![vec!["n".to_string(), "17".to_string()]],
        };

        let cdk_transport: cdk::nuts::Transport = ffi_transport.clone().into();
        let back: Transport = cdk_transport.into();

        assert_eq!(ffi_transport.transport_type, back.transport_type);
        assert_eq!(ffi_transport.target, back.target);
        assert_eq!(ffi_transport.tags, back.tags);
    }

    #[test]
    fn test_create_request_params_default() {
        let params = CreateRequestParams::default();

        assert_eq!(params.unit, "sat");
        assert_eq!(params.num_sigs, 1);
        assert_eq!(params.transport, "none");
        assert!(params.amount.is_none());
        assert!(params.mint_preferred.is_none());
        assert!(params.supported_methods.is_empty());
    }

    #[test]
    fn test_create_request_params_serialization() {
        let params = CreateRequestParams {
            amount: Some(100),
            unit: "sat".to_string(),
            description: Some("Test payment".to_string()),
            transport: "http".to_string(),
            http_url: Some("https://example.com/callback".to_string()),
            mint_preferred: Some(true),
            supported_methods: vec![SupportedMethod {
                method: "bolt11".to_string(),
                fee: Some(Amount::new(5)),
            }],
            ..Default::default()
        };

        let json = encode_create_request_params(params.clone()).unwrap();
        let decoded = decode_create_request_params(json).unwrap();

        assert_eq!(params.amount, decoded.amount);
        assert_eq!(params.unit, decoded.unit);
        assert_eq!(params.description, decoded.description);
        assert_eq!(params.mint_preferred, decoded.mint_preferred);
        assert_eq!(params.supported_methods.len(), 1);
        assert_eq!(params.supported_methods[0].fee, Some(Amount::new(5)));

        let cdk_params: cdk::wallet::payment_request::CreateRequestParams = decoded.into();
        let ffi_params: CreateRequestParams = cdk_params.into();
        assert_eq!(ffi_params.mint_preferred, Some(true));
        assert_eq!(ffi_params.supported_methods, params.supported_methods);
    }
}
