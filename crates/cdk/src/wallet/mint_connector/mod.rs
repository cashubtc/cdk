//! Wallet client

use std::fmt::Debug;
use std::sync::Arc;

use async_trait::async_trait;
use cdk_common::{
    AuthToken, MeltQuoteCreateResponse, MeltQuoteRequest, MeltQuoteResponse, MintQuoteRequest,
    MintQuoteResponse, PaymentRequestPayload,
};

use super::Error;
// Re-export Lightning address types for trait implementers
pub use crate::lightning_address::{LnurlPayInvoiceResponse, LnurlPayResponse};
use crate::nuts::{
    BatchCheckMintQuoteRequest, BatchMintRequest, CheckStateRequest, CheckStateResponse, Id,
    KeySet, KeysetResponse, MeltRequest, MintInfo, MintRequest, MintResponse, PaymentMethod,
    RestoreRequest, RestoreResponse, SwapRequest, SwapResponse,
};
use crate::wallet::{AuthMintConnector, AuthWallet};
use crate::OidcClient;

pub mod http_client;
#[cfg(all(test, feature = "iroh", not(target_arch = "wasm32")))]
mod iroh_tests;
pub mod transport;

use transport::RateLimitedTransport;
pub use transport::{RateLimitConfig, RateLimiterManager, TokenBucket};

/// Auth HTTP Client with hybrid HTTP(S)/Iroh transport.
#[cfg(all(feature = "iroh", not(target_arch = "wasm32")))]
pub type AuthHttpClient = http_client::AuthHttpClient<transport::IrohTransport<transport::Async>>;
/// Auth HTTP Client with async HTTP(S) transport.
#[cfg(not(all(feature = "iroh", not(target_arch = "wasm32"))))]
pub type AuthHttpClient = http_client::AuthHttpClient<transport::Async>;
/// Default HTTP client with hybrid HTTP(S)/Iroh transport.
#[cfg(all(feature = "iroh", not(target_arch = "wasm32")))]
pub type HttpClient = http_client::HttpClient<transport::IrohTransport<transport::Async>>;
/// Default HTTP client with async HTTP(S) transport (non-Tor).
#[cfg(not(all(feature = "iroh", not(target_arch = "wasm32"))))]
pub type HttpClient = http_client::HttpClient<transport::Async>;
/// Default transport, including Iroh when enabled.
#[cfg(all(feature = "iroh", not(target_arch = "wasm32")))]
pub type DefaultTransport = transport::IrohTransport<transport::Async>;
/// Default HTTP transport.
#[cfg(not(all(feature = "iroh", not(target_arch = "wasm32"))))]
pub type DefaultTransport = transport::Async;
/// Rate-limited HTTP client with the default transport.
pub type RateLimitedHttpClient = http_client::HttpClient<RateLimitedTransport<DefaultTransport>>;
/// Rate-limited authentication client with the default transport.
pub type RateLimitedAuthHttpClient =
    http_client::AuthHttpClient<RateLimitedTransport<DefaultTransport>>;
/// Tor Auth HTTP Client with async transport (only when `tor` feature is enabled and not on wasm32)
#[cfg(all(feature = "tor", not(target_arch = "wasm32")))]
pub type TorAuthHttpClient = http_client::AuthHttpClient<transport::TorAsync>;
/// Tor Http Client with async transport (only when `tor` feature is enabled and not on wasm32)
#[cfg(all(feature = "tor", not(target_arch = "wasm32")))]
pub type TorHttpClient = http_client::HttpClient<transport::TorAsync>;
/// Rate-limited Tor Auth HTTP Client with async transport (only when `tor` feature is enabled and not on wasm32)
#[cfg(all(feature = "tor", not(target_arch = "wasm32")))]
pub type RateLimitedTorAuthHttpClient =
    http_client::AuthHttpClient<RateLimitedTransport<transport::TorAsync>>;
/// Rate-limited Tor Http Client with async transport (only when `tor` feature is enabled and not on wasm32)
#[cfg(all(feature = "tor", not(target_arch = "wasm32")))]
pub type RateLimitedTorHttpClient =
    http_client::HttpClient<RateLimitedTransport<transport::TorAsync>>;

/// Interface that connects a wallet to a mint. Typically represents an [HttpClient].
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
pub trait MintConnector: Debug {
    /// Whether a paid WebSocket melt notification must be confirmed through
    /// the connector's authoritative melt-status endpoint before finalizing.
    ///
    /// A connector should return `true` when a WebSocket notification can be
    /// emitted by a source that is less authoritative than its status
    /// response. For example, a federation member can notify before the
    /// connector has collected and aggregated threshold signature shares.
    fn confirm_paid_melt_notification(&self) -> bool {
        false
    }

    /// Whether this connector speaks the federated threshold-share protocol
    /// (aggregating member shares and verifying against a registered federation
    /// config). Plain single-mint connectors return `false` so wallets fail
    /// fast instead of sending state-mutating requests directly to one member.
    fn supports_federation(&self) -> bool {
        false
    }

    /// Create an auth connector using the same underlying transport when possible.
    fn auth_connector(
        &self,
        mint_url: crate::mint_url::MintUrl,
        cat: Option<AuthToken>,
    ) -> Arc<dyn AuthMintConnector + Send + Sync> {
        Arc::new(AuthHttpClient::new(mint_url, cat))
    }

    /// Create an OIDC client using the same underlying transport when possible.
    fn oidc_client(&self, openid_discovery: String, client_id: Option<String>) -> OidcClient {
        OidcClient::new(openid_discovery, client_id)
    }

    /// Connect to a WebSocket endpoint using the connector's transport.
    async fn connect_websocket(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<
        (
            cdk_common::ws_client::WsSender,
            cdk_common::ws_client::WsReceiver,
        ),
        cdk_common::ws_client::WsError,
    > {
        cdk_common::ws_client::connect(url, headers).await
    }

    #[cfg(all(feature = "bip353", not(target_arch = "wasm32")))]
    /// Resolve the DNS record getting the TXT value
    async fn resolve_dns_txt(&self, _domain: &str) -> Result<Vec<String>, Error>;

    /// Fetch Lightning address pay request data
    async fn fetch_lnurl_pay_request(
        &self,
        url: &str,
    ) -> Result<crate::lightning_address::LnurlPayResponse, Error>;

    /// Fetch invoice from Lightning address callback
    async fn fetch_lnurl_invoice(
        &self,
        url: &str,
    ) -> Result<crate::lightning_address::LnurlPayInvoiceResponse, Error>;

    /// Whether NUT-18 proofs can be handed to this receiver URL over this
    /// connector's transport.
    ///
    /// The wallet calls this before reserving any proofs, so every refusal
    /// knowable up front (no delivery support, an unusable URL, a transport
    /// that verifies no certificate) fails with nothing to revoke. An
    /// implementor that overrides
    /// [`MintConnector::post_payment_request_payload`] overrides this too.
    fn ensure_payment_request_deliverable(&self, _url: &str) -> Result<(), Error> {
        Err(Error::PaymentRequestDeliveryUnsupported)
    }

    /// Deliver a NUT-18 payment request payload to a receiver's HTTP endpoint
    /// using this connector's transport.
    ///
    /// Delivery rides the wallet's configured transport so proxy and Tor
    /// settings also cover the recipient request. The default fails instead of
    /// falling back to a direct request, which would leak the payer's egress
    /// address. NUT-18 defines no response body, so any 2xx counts as
    /// delivered whatever the receiver answers with. Implementors override
    /// [`MintConnector::ensure_payment_request_deliverable`] alongside this, so
    /// the wallet can refuse the payment before it locks the payer's proofs.
    async fn post_payment_request_payload(
        &self,
        _url: &str,
        _payload: &PaymentRequestPayload,
    ) -> Result<(), Error> {
        Err(Error::PaymentRequestDeliveryUnsupported)
    }

    /// Get Active Mint Keys [NUT-01]
    async fn get_mint_keys(&self) -> Result<Vec<KeySet>, Error>;
    /// Get Keyset Keys [NUT-01]
    async fn get_mint_keyset(&self, keyset_id: Id) -> Result<KeySet, Error>;
    /// Get Keysets [NUT-02]
    async fn get_mint_keysets(&self) -> Result<KeysetResponse, Error>;
    /// Mint Quote [NUT-04, NUT-23, NUT-25]
    async fn post_mint_quote(
        &self,
        request: MintQuoteRequest,
    ) -> Result<MintQuoteResponse<String>, Error>;
    /// Mint Tokens [NUT-04]
    async fn post_mint(
        &self,
        method: &PaymentMethod,
        request: MintRequest<String>,
    ) -> Result<MintResponse, Error>;

    /// Batch check mint quote status [NUT-29]
    ///
    /// Checks the status of multiple mint quotes in a single request.
    async fn post_batch_check_mint_quote_status(
        &self,
        method: &PaymentMethod,
        request: BatchCheckMintQuoteRequest<String>,
    ) -> Result<Vec<MintQuoteResponse<String>>, Error>;

    /// Batch mint tokens [NUT-29]
    ///
    /// Mints tokens for multiple quotes in a single atomic request.
    async fn post_batch_mint(
        &self,
        method: &PaymentMethod,
        request: BatchMintRequest<String>,
    ) -> Result<MintResponse, Error>;

    /// Melt Quote [NUT-05]
    async fn post_melt_quote(
        &self,
        request: MeltQuoteRequest,
    ) -> Result<MeltQuoteCreateResponse<String>, Error>;
    /// Mint Quote status with payment method
    async fn get_mint_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MintQuoteResponse<String>, Error>;

    /// Melt [NUT-05]
    /// Melt Quote Status
    async fn get_melt_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MeltQuoteResponse<String>, Error>;

    /// [Nut-08] Lightning fee return if outputs defined
    async fn post_melt(
        &self,
        method: &PaymentMethod,
        request: MeltRequest<String>,
    ) -> Result<MeltQuoteResponse<String>, Error>;

    /// Split Token [NUT-06]
    async fn post_swap(&self, request: SwapRequest) -> Result<SwapResponse, Error>;
    /// Get Mint Info [NUT-06]
    async fn get_mint_info(&self) -> Result<MintInfo, Error>;
    /// Spendable check [NUT-07]
    async fn post_check_state(
        &self,
        request: CheckStateRequest,
    ) -> Result<CheckStateResponse, Error>;
    /// Restore request [NUT-13]
    async fn post_restore(&self, request: RestoreRequest) -> Result<RestoreResponse, Error>;

    /// Get the auth wallet for the client
    async fn get_auth_wallet(&self) -> Option<AuthWallet>;

    /// Set auth wallet on client
    async fn set_auth_wallet(&self, wallet: Option<AuthWallet>);
}
