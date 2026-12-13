//! HTTP Mint client with pluggable transport
use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, RwLock as StdRwLock};

use async_trait::async_trait;
use cdk_common::auth::oidc::{OidcHttpResponse, OidcHttpTransport};
use cdk_common::{
    nut19, MeltQuoteCreateResponse, MeltQuoteRequest, MeltQuoteResponse, Method,
    MintQuoteBolt11Response, MintQuoteBolt12Response, MintQuoteCustomResponse,
    MintQuoteOnchainResponse, MintQuoteRequest, MintQuoteResponse, PaymentRequestPayload,
    ProtectedEndpoint, RoutePath,
};
use cdk_http_client::{HttpError, RawResponse};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::RwLock;
use tokio::time::{sleep, timeout};
use tracing::instrument;
use url::Url;
use web_time::{Duration, Instant};

use super::transport::Transport;
use super::{Error, MintConnector};
use crate::error::ErrorResponse;
use crate::mint_url::MintUrl;
use crate::nuts::nut00::{KnownMethod, PaymentMethod};
use crate::nuts::nut22::MintAuthRequest;
use crate::nuts::{
    AuthToken, BatchCheckMintQuoteRequest, BatchMintRequest, CheckStateRequest, CheckStateResponse,
    Id, KeySet, KeysResponse, KeysetResponse, MeltOnchainRequest, MeltRequest, MintInfo,
    MintRequest, MintResponse, RestoreRequest, RestoreResponse, SwapRequest, SwapResponse,
};
use crate::wallet::auth::{AuthMintConnector, AuthWallet};
use crate::OidcClient;

type Cache = (u64, HashSet<(nut19::Method, nut19::Path)>);

/// Delay before the first replay of a failed request.
const HTTP_RETRY_INITIAL_BACKOFF: Duration = Duration::from_millis(50);

/// Upper bound for the exponential backoff between replays.
const HTTP_RETRY_MAX_BACKOFF: Duration = Duration::from_secs(1);

fn payment_method_path_segment(method: &PaymentMethod) -> Result<&str, Error> {
    match method {
        PaymentMethod::Known(known) => Ok(known.as_str()),
        PaymentMethod::Custom(method) if PaymentMethod::is_valid_custom_method_name(method) => {
            Ok(method)
        }
        PaymentMethod::Custom(_) => Err(Error::InvalidPaymentMethod),
    }
}

/// Pick the keyset the wallet asked for out of a keys response.
///
/// Returns [`Error::UnknownKeySet`] for an empty response and an incorrect
/// keyset ID error when the response does not contain the requested keyset.
fn select_requested_keyset(keysets: Vec<KeySet>, keyset_id: Id) -> Result<KeySet, Error> {
    if keysets.is_empty() {
        return Err(Error::UnknownKeySet);
    }

    keysets
        .into_iter()
        .find(|keyset| keyset.id == keyset_id)
        .ok_or(Error::NUT02(crate::nuts::nut02::Error::IncorrectKeysetId))
}

fn fill_response_method(value: &mut serde_json::Value, method: &PaymentMethod) {
    if let serde_json::Value::Object(object) = value {
        object
            .entry("method".to_string())
            .or_insert_with(|| serde_json::Value::String(method.to_string()));
    }
}

fn fill_response_methods(value: &mut serde_json::Value, method: &PaymentMethod) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                fill_response_method(item, method);
            }
        }
        _ => fill_response_method(value, method),
    }
}

fn deserialize_with_route_method<R>(
    mut value: serde_json::Value,
    method: &PaymentMethod,
) -> Result<R, Error>
where
    R: DeserializeOwned,
{
    fill_response_methods(&mut value, method);
    serde_json::from_value(value).map_err(|e| Error::Custom(e.to_string()))
}

/// Http Client
#[derive(Clone)]
pub struct HttpClient<T>
where
    T: Transport + Send + Sync + 'static,
{
    transport: Arc<T>,
    mint_url: MintUrl,
    cache_support: Arc<StdRwLock<Cache>>,
    auth_wallet: Arc<RwLock<Option<AuthWallet>>>,
    /// Set when this client configured the transport with certificate
    /// verification off, so delivery to a third-party receiver can refuse to
    /// run over it. A transport handed in pre-configured is asked directly
    /// instead.
    tls_verification_disabled: bool,
}

impl<T> fmt::Debug for HttpClient<T>
where
    T: Transport + Send + Sync + 'static,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClient")
            .field("transport", &core::any::type_name::<T>())
            .field("mint_url", &self.mint_url)
            .field("cache_support", &"[INTERNAL]")
            .field("auth_wallet", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone)]
struct OidcTransportClient<T>
where
    T: Transport + Send + Sync + 'static,
{
    transport: Arc<T>,
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl<T> OidcHttpTransport for OidcTransportClient<T>
where
    T: Transport + Send + Sync + 'static,
{
    async fn get(&self, url: &str) -> Result<OidcHttpResponse, HttpError> {
        let url = Url::parse(url).map_err(|e| HttpError::Other(e.to_string()))?;
        let response = self.transport.http_get(url, None).await?;
        let status = response.status();
        let body = response.bytes().await?;
        Ok(OidcHttpResponse::new(status, body))
    }

    async fn post_form(
        &self,
        url: &str,
        params: Vec<(String, String)>,
    ) -> Result<OidcHttpResponse, HttpError> {
        let url = Url::parse(url).map_err(|e| HttpError::Other(e.to_string()))?;
        let response = self.transport.http_post_form(url, None, &params).await?;
        let status = response.status();
        let body = response.bytes().await?;
        Ok(OidcHttpResponse::new(status, body))
    }
}

impl<T> HttpClient<T>
where
    T: Transport + Send + Sync + 'static,
{
    fn map_http_error(err: HttpError) -> Error {
        match err {
            HttpError::Status { status, message } => {
                match serde_json::from_str::<ErrorResponse>(&message) {
                    Ok(err_response) => err_response.into(),
                    Err(_) => Error::HttpError(Some(status), message),
                }
            }
            HttpError::Timeout => Error::Timeout,
            error @ HttpError::ResponseTooLarge { .. } => Error::HttpError(None, error.to_string()),
            HttpError::Redirect(message)
            | HttpError::Connection(message)
            | HttpError::Serialization(message)
            | HttpError::Proxy(message)
            | HttpError::Build(message)
            | HttpError::Other(message) => Error::HttpError(None, message),
        }
    }

    /// Whether proofs would leave over a connection with no verified
    /// certificate.
    ///
    /// The client's own flag only covers a transport it configured itself. One
    /// passed to [`HttpClient::with_transport`] may already have verification
    /// off and is the only thing that knows, so both are consulted.
    fn tls_verification_disabled(&self) -> bool {
        self.tls_verification_disabled || self.transport.tls_verification_disabled()
    }

    /// Refuse a third-party endpoint when the transport verifies no
    /// certificate.
    ///
    /// The mint is the embedder's own choice; an LNURL service or a NUT-18
    /// receiver is not, and a MITM there swaps the invoice or redeems the
    /// proofs.
    fn ensure_verified_tls(&self, url: &Url) -> Result<(), Error> {
        if !self.tls_verification_disabled() || url.scheme() != "https" {
            return Ok(());
        }

        let host = url
            .host_str()
            .ok_or_else(|| Error::Custom("Endpoint must include a host".to_string()))?;

        Err(Error::UnverifiedTlsEndpoint {
            host: host.to_string(),
        })
    }

    async fn transport_http_get<R>(&self, url: Url, auth: Option<AuthToken>) -> Result<R, Error>
    where
        R: DeserializeOwned,
    {
        let auth = authorize_request(&self.mint_url, auth, "GET", &url, &[])?;
        self.transport
            .http_get(url, auth)
            .await
            .and_then(RawResponse::json_or_status_error)
            .map_err(Self::map_http_error)
    }

    async fn transport_http_post<P, R>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
        payload: &P,
    ) -> Result<R, Error>
    where
        P: Serialize + Send + Sync,
        R: DeserializeOwned,
    {
        let auth = authorize_post(&self.mint_url, auth, &url, payload)?;
        self.transport
            .http_post(url, auth, payload)
            .await
            .and_then(RawResponse::json_or_status_error)
            .map_err(Self::map_http_error)
    }

    /// Create new [`HttpClient`] with a provided transport implementation.
    pub fn with_transport(
        mint_url: MintUrl,
        transport: T,
        auth_wallet: Option<AuthWallet>,
    ) -> Self {
        Self::with_shared_transport(mint_url, Arc::new(transport), auth_wallet)
    }

    /// Create new [`HttpClient`] sharing an existing transport instance.
    ///
    /// Lets several clients (for example the main and blind-auth clients) reuse
    /// one transport, and so its connection pool and any rate limiter it wraps.
    pub fn with_shared_transport(
        mint_url: MintUrl,
        transport: Arc<T>,
        auth_wallet: Option<AuthWallet>,
    ) -> Self {
        Self {
            transport,
            mint_url,
            auth_wallet: Arc::new(RwLock::new(auth_wallet)),
            cache_support: Default::default(),
            tls_verification_disabled: false,
        }
    }

    /// Create new [`HttpClient`]
    pub fn new(mint_url: MintUrl, auth_wallet: Option<AuthWallet>) -> Self
    where
        T: Default,
    {
        Self {
            transport: T::default().into(),
            mint_url,
            auth_wallet: Arc::new(RwLock::new(auth_wallet)),
            cache_support: Default::default(),
            tls_verification_disabled: false,
        }
    }

    /// Get auth token for a protected endpoint
    #[instrument(skip(self))]
    pub async fn get_auth_token(
        &self,
        method: Method,
        path: RoutePath,
    ) -> Result<Option<AuthToken>, Error> {
        let auth_wallet = self.auth_wallet.read().await;
        match auth_wallet.as_ref() {
            Some(auth_wallet) => {
                let endpoint = ProtectedEndpoint::new(method, path);
                auth_wallet.get_auth_for_request(&endpoint).await
            }
            None => Ok(None),
        }
    }

    /// Create new [`HttpClient`] with a proxy for specific TLDs.
    /// Specifying `None` for `host_matcher` will use the proxy for all
    /// requests.
    pub fn with_proxy(
        mint_url: MintUrl,
        proxy: Url,
        host_matcher: Option<&str>,
        accept_invalid_certs: bool,
    ) -> Result<Self, Error>
    where
        T: Default,
    {
        let mut transport = T::default();
        transport
            .with_proxy(proxy, host_matcher, accept_invalid_certs)
            .map_err(Self::map_http_error)?;

        Ok(Self {
            transport: transport.into(),
            mint_url,
            auth_wallet: Arc::new(RwLock::new(None)),
            cache_support: Default::default(),
            tls_verification_disabled: accept_invalid_certs,
        })
    }

    /// Generic implementation of a retriable http request
    ///
    /// The retry only happens if the mint supports replay through the Caching of NUT-19.
    #[inline(always)]
    async fn retriable_http_request<P, R>(
        &self,
        method: nut19::Method,
        path: nut19::Path,
        auth_token: Option<AuthToken>,
        payload: &P,
    ) -> Result<R, Error>
    where
        P: Serialize + Send + Sync,
        R: DeserializeOwned,
    {
        let started = Instant::now();

        let retriable_window = self
            .cache_support
            .read()
            .map(|cache_support| {
                cache_support
                    .1
                    .get(&(method, path.clone()))
                    .map(|_| cache_support.0)
            })
            .unwrap_or_default()
            .map(Duration::from_secs)
            .unwrap_or_default();

        let transport = self.transport.clone();
        let mut retry_delay = HTTP_RETRY_INITIAL_BACKOFF;
        let request_url = |path: &nut19::Path| -> Result<Url, Error> {
            Ok(match path {
                nut19::Path::Swap => self.mint_url.join_paths(&["v1", "swap"])?,
                nut19::Path::Custom(custom_path) => {
                    // Custom paths should be in the format "/v1/mint/{method}" or "/v1/melt/{method}"
                    // Remove leading slash if present
                    let path_str = custom_path.trim_start_matches('/');
                    let parts: Vec<&str> = path_str.split('/').collect();
                    self.mint_url.join_paths(&parts)?
                }
            })
        };
        // A v3 BAT signs the request once; a replay sends the same bytes.
        let mut auth_token = {
            let url = request_url(&path)?;
            match method {
                nut19::Method::Get => {
                    authorize_request(&self.mint_url, auth_token, "GET", &url, &[])?
                }
                nut19::Method::Post => authorize_post(&self.mint_url, auth_token, &url, payload)?,
            }
        };
        let mut had_replay_safe_failure = false;
        let mut refreshed_bat_once = false;
        loop {
            let url = request_url(&path)?;

            let request = async {
                match method {
                    nut19::Method::Get => transport
                        .http_get(url.clone(), auth_token.clone())
                        .await
                        .and_then(RawResponse::json_or_status_error),
                    nut19::Method::Post => transport
                        .http_post(url.clone(), auth_token.clone(), payload)
                        .await
                        .and_then(RawResponse::json_or_status_error),
                }
            };
            let result = if retriable_window.is_zero() {
                request.await
            } else {
                let remaining = retriable_window.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(Error::Timeout);
                }

                match timeout(remaining, request).await {
                    Ok(result) => result,
                    Err(_) => return Err(Error::Timeout),
                }
            };

            match result {
                Ok(response) => return Ok(response),
                Err(http_error) => {
                    let replay_safe = http_error.is_replay_safe();
                    let error = Self::map_http_error(http_error);
                    let elapsed = started.elapsed();

                    // If a prior attempt lost its response after the mint
                    // consumed a v3 BAT and cached the NUT-19 response,
                    // replaying with that spent v3 BAT returns
                    // `BlindAuthFailed` (31002), distinct from a spent swap
                    // input (`TokenAlreadySpent`, 11001). Acquire and sign one
                    // fresh BAT for the exact same request bytes so the cached
                    // response can be retrieved without wasting BATs on spent
                    // swap inputs.
                    if !replay_safe
                        && had_replay_safe_failure
                        && !refreshed_bat_once
                        && elapsed < retriable_window
                        && matches!(
                            &auth_token,
                            Some(AuthToken::BlindAuth(bat))
                                if bat.auth_proof.keyset_id.get_version()
                                    == cdk_common::nut02::KeySetVersion::Version02
                        )
                        && matches!(error, Error::BlindAuthFailed)
                    {
                        if let Some((auth_method, auth_route)) =
                            protected_endpoint_for_retriable(method, &path)
                        {
                            if let Ok(Some(fresh)) =
                                self.get_auth_token(auth_method, auth_route).await
                            {
                                auth_token = match method {
                                    nut19::Method::Get => authorize_request(
                                        &self.mint_url,
                                        Some(fresh),
                                        "GET",
                                        &url,
                                        &[],
                                    )?,
                                    nut19::Method::Post => {
                                        authorize_post(&self.mint_url, Some(fresh), &url, payload)?
                                    }
                                };
                                refreshed_bat_once = true;
                                tracing::info!(
                                    "Retrying NUT-19 cached endpoint with a fresh blind auth token after lost response"
                                );
                                continue;
                            }
                        }
                    }

                    if !replay_safe || elapsed >= retriable_window {
                        return Err(error);
                    }

                    had_replay_safe_failure = true;
                    tracing::warn!(error = %error, "Replay-safe HTTP request failed");

                    // Back off before replaying so a struggling mint is not hammered,
                    // without ever sleeping past the end of the replay window.
                    let remaining = retriable_window.saturating_sub(elapsed);
                    sleep(retry_delay.min(remaining)).await;
                    if started.elapsed() >= retriable_window {
                        return Err(error);
                    }
                    retry_delay = retry_delay.saturating_mul(2).min(HTTP_RETRY_MAX_BACKOFF);
                }
            }
        }
    }
}

/// Map a NUT-19 retriable `(method, path)` back to its NUT-21/22 protected
/// endpoint so a lost-response retry can request a fresh blind auth token.
fn protected_endpoint_for_retriable(
    method: nut19::Method,
    path: &nut19::Path,
) -> Option<(Method, RoutePath)> {
    let auth_method = match method {
        nut19::Method::Get => Method::Get,
        nut19::Method::Post => Method::Post,
    };
    let route = match path {
        nut19::Path::Swap => RoutePath::Swap,
        nut19::Path::Custom(custom) => {
            let trimmed = custom.trim_start_matches('/');
            let rest = trimmed.strip_prefix("v1/")?;
            if let Some(after_mint) = rest.strip_prefix("mint/") {
                let payment_method = after_mint.strip_suffix("/batch").unwrap_or(after_mint);
                RoutePath::Mint(payment_method.to_string())
            } else {
                let after_melt = rest.strip_prefix("melt/")?;
                RoutePath::Melt(after_melt.to_string())
            }
        }
    };
    Some((auth_method, route))
}

/// The target a v3 BAT signs: the path relative to the mint URL plus any
/// query, as sent (NUT-22)
fn request_target(mint_url: &MintUrl, url: &Url) -> Result<String, Error> {
    let base = mint_url.join_paths(&[])?;
    let base_path = base.path().trim_end_matches('/');
    let path = url.path();
    let relative = path.strip_prefix(base_path).unwrap_or(path);
    let mut target = match relative.starts_with('/') {
        true => relative.to_string(),
        false => format!("/{relative}"),
    };
    if let Some(query) = url.query() {
        target.push('?');
        target.push_str(query);
    }
    Ok(target)
}

/// Sign a v3 BAT over the request it is sent with
///
/// `body` must be the exact bytes the transport sends. Other tokens pass
/// through unchanged.
pub(crate) fn authorize_request(
    mint_url: &MintUrl,
    auth: Option<AuthToken>,
    method: &str,
    url: &Url,
    body: &[u8],
) -> Result<Option<AuthToken>, Error> {
    match auth {
        Some(AuthToken::BlindAuth(mut token)) if token.signing_key.is_some() => {
            let request = cdk_common::nuts::nut22::AuthorizedRequest::new(
                method,
                &request_target(mint_url, url)?,
                body,
            );
            token
                .authorize(&request)
                .map_err(|e| Error::Custom(format!("Could not sign blind auth: {e}")))?;
            Ok(Some(AuthToken::BlindAuth(token)))
        }
        other => Ok(other),
    }
}

/// [`authorize_request`] for a JSON POST. Transports send exactly
/// `serde_json::to_vec(payload)`, which is what the BAT signs.
fn authorize_post<P>(
    mint_url: &MintUrl,
    auth: Option<AuthToken>,
    url: &Url,
    payload: &P,
) -> Result<Option<AuthToken>, Error>
where
    P: Serialize,
{
    match &auth {
        Some(AuthToken::BlindAuth(token)) if token.signing_key.is_some() => {
            let body = serde_json::to_vec(payload)?;
            authorize_request(mint_url, auth, "POST", url, &body)
        }
        _ => Ok(auth),
    }
}

fn parse_lnurl_callback_url(url: &str) -> Result<Url, Error> {
    let parsed_url = Url::parse(url).map_err(|e| Error::Custom(format!("Invalid URL: {}", e)))?;

    if parsed_url.scheme() != "https" {
        return Err(Error::Custom(
            "LNURL callback URL must use HTTPS".to_string(),
        ));
    }

    if !parsed_url.username().is_empty() || parsed_url.password().is_some() {
        return Err(Error::Custom(
            "LNURL callback URL must not include credentials".to_string(),
        ));
    }

    if parsed_url.fragment().is_some() {
        return Err(Error::Custom(
            "LNURL callback URL must not include a fragment".to_string(),
        ));
    }

    match parsed_url.host() {
        Some(url::Host::Domain(host)) if host != "localhost" => Ok(parsed_url),
        Some(_) => Err(Error::Custom(
            "LNURL callback URL must use a public DNS host".to_string(),
        )),
        None => Err(Error::Custom(
            "LNURL callback URL must include a host".to_string(),
        )),
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl<T> MintConnector for HttpClient<T>
where
    T: Transport + Send + Sync + 'static,
{
    fn auth_connector(
        &self,
        mint_url: MintUrl,
        cat: Option<AuthToken>,
    ) -> Arc<dyn AuthMintConnector + Send + Sync> {
        Arc::new(AuthHttpClient::with_transport(
            mint_url,
            self.transport.as_ref().clone(),
            cat,
        ))
    }

    fn oidc_client(&self, openid_discovery: String, client_id: Option<String>) -> OidcClient {
        OidcClient::with_transport(
            openid_discovery,
            client_id,
            Arc::new(OidcTransportClient {
                transport: self.transport.clone(),
            }),
        )
    }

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
        self.transport.ws_connect(url, headers).await
    }

    #[cfg(all(feature = "bip353", not(target_arch = "wasm32")))]
    #[instrument(skip(self), fields(mint_url = %self.mint_url))]
    async fn resolve_dns_txt(&self, domain: &str) -> Result<Vec<String>, Error> {
        self.transport
            .as_ref()
            .resolve_dns_txt(domain)
            .await
            .map_err(Self::map_http_error)
    }

    /// Fetch Lightning address pay request data
    #[instrument(skip(self))]
    async fn fetch_lnurl_pay_request(
        &self,
        url: &str,
    ) -> Result<crate::lightning_address::LnurlPayResponse, Error> {
        let parsed_url =
            url::Url::parse(url).map_err(|e| Error::Custom(format!("Invalid URL: {}", e)))?;
        self.ensure_verified_tls(&parsed_url)?;
        self.transport_http_get(parsed_url, None).await
    }

    /// Fetch invoice from Lightning address callback
    #[instrument(skip(self))]
    async fn fetch_lnurl_invoice(
        &self,
        url: &str,
    ) -> Result<crate::lightning_address::LnurlPayInvoiceResponse, Error> {
        let parsed_url = parse_lnurl_callback_url(url)?;
        self.ensure_verified_tls(&parsed_url)?;
        self.transport_http_get(parsed_url, None).await
    }

    /// NUT-18 leaves `Transport.target` free-form, but this connector can only
    /// reach a receiver over http(s), so any other scheme is a refusal the
    /// wallet can make before it swaps.
    fn ensure_payment_request_deliverable(&self, url: &str) -> Result<(), Error> {
        let url = Url::parse(url)?;

        if !matches!(url.scheme(), "http" | "https") {
            return Err(Error::Custom(format!(
                "Payment request target scheme {} cannot be reached over HTTP",
                url.scheme()
            )));
        }

        self.ensure_verified_tls(&url)
    }

    /// Deliver a NUT-18 payment request payload to the receiver
    ///
    /// The payload carries proofs, so it is never recorded in the span. NUT-18
    /// defines no response body, so any 2xx counts as delivered.
    #[instrument(skip_all)]
    async fn post_payment_request_payload(
        &self,
        url: &str,
        payload: &PaymentRequestPayload,
    ) -> Result<(), Error> {
        self.ensure_payment_request_deliverable(url)?;
        let url = Url::parse(url)?;

        let response =
            self.transport
                .http_post(url, None, payload)
                .await
                .map_err(|err| match err {
                    HttpError::Redirect(_) => {
                        Error::PaymentRequestDeliveryRedirected { status: None }
                    }
                    HttpError::Status { status, message } => {
                        Error::HttpError(Some(status), message)
                    }
                    other => Self::map_http_error(other),
                })?;

        if response.is_success() {
            return Ok(());
        }

        let status = response.status();
        if (300..400).contains(&status) {
            return Err(Error::PaymentRequestDeliveryRedirected {
                status: Some(status),
            });
        }

        Err(Error::HttpError(Some(status), response.body_lossy()))
    }

    /// Get Active Mint Keys [NUT-01]
    #[instrument(skip(self), fields(mint_url = %self.mint_url))]
    async fn get_mint_keys(&self) -> Result<Vec<KeySet>, Error> {
        let url = self.mint_url.join_paths(&["v1", "keys"])?;

        Ok(self
            .transport_http_get::<KeysResponse>(url, None)
            .await?
            .keysets)
    }

    /// Get Keyset Keys [NUT-01]
    #[instrument(skip(self), fields(mint_url = %self.mint_url))]
    async fn get_mint_keyset(&self, keyset_id: Id) -> Result<KeySet, Error> {
        let url = self
            .mint_url
            .join_paths(&["v1", "keys", &keyset_id.to_string()])?;

        let keys_response = self.transport_http_get::<KeysResponse>(url, None).await?;

        select_requested_keyset(keys_response.keysets, keyset_id)
    }

    /// Get Keysets [NUT-02]
    #[instrument(skip(self), fields(mint_url = %self.mint_url))]
    async fn get_mint_keysets(&self) -> Result<KeysetResponse, Error> {
        let url = self.mint_url.join_paths(&["v1", "keysets"])?;
        self.transport_http_get(url, None).await
    }

    /// Mint Quote [NUT-04, NUT-23, NUT-25]
    #[instrument(skip(self, request), fields(mint_url = %self.mint_url))]
    async fn post_mint_quote(
        &self,
        request: MintQuoteRequest,
    ) -> Result<MintQuoteResponse<String>, Error> {
        let method = request.method();
        let method_name = payment_method_path_segment(&method)?;

        let url = self
            .mint_url
            .join_paths(&["v1", "mint", "quote", method_name])?;

        let auth_token = self
            .get_auth_token(Method::Post, RoutePath::MintQuote(method.to_string()))
            .await?;

        match &request {
            MintQuoteRequest::Bolt11(req) => {
                let response: cdk_common::nut23::MintQuoteBolt11Response<String> =
                    self.transport_http_post(url, auth_token, req).await?;
                Ok(MintQuoteResponse::Bolt11(response))
            }
            MintQuoteRequest::Bolt12(req) => {
                let response: cdk_common::nut25::MintQuoteBolt12Response<String> =
                    self.transport_http_post(url, auth_token, req).await?;
                Ok(MintQuoteResponse::Bolt12(response))
            }
            MintQuoteRequest::Onchain(req) => {
                let response: cdk_common::nut30::MintQuoteOnchainResponse<String> =
                    self.transport_http_post(url, auth_token, req).await?;
                Ok(MintQuoteResponse::Onchain(response))
            }
            MintQuoteRequest::Custom { request: req, .. } => {
                let value: serde_json::Value =
                    self.transport_http_post(url, auth_token, req).await?;
                let response: cdk_common::nut04::MintQuoteCustomResponse<String> =
                    deserialize_with_route_method(value, &method)?;
                Ok(MintQuoteResponse::Custom { method, response })
            }
        }
    }

    /// Mint Quote status with payment method
    #[instrument(skip(self), fields(mint_url = %self.mint_url))]
    async fn get_mint_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MintQuoteResponse<String>, Error> {
        match &method {
            PaymentMethod::Known(KnownMethod::Bolt11) => {
                let url = self
                    .mint_url
                    .join_paths(&["v1", "mint", "quote", "bolt11", quote_id])?;

                let auth_token = self
                    .get_auth_token(
                        Method::Get,
                        RoutePath::MintQuote(PaymentMethod::Known(KnownMethod::Bolt11).to_string()),
                    )
                    .await?;

                let response: MintQuoteBolt11Response<String> =
                    self.transport_http_get(url, auth_token).await?;

                Ok(MintQuoteResponse::Bolt11(response))
            }
            PaymentMethod::Known(KnownMethod::Bolt12) => {
                let url = self
                    .mint_url
                    .join_paths(&["v1", "mint", "quote", "bolt12", quote_id])?;

                let auth_token = self
                    .get_auth_token(
                        Method::Get,
                        RoutePath::MintQuote(PaymentMethod::Known(KnownMethod::Bolt12).to_string()),
                    )
                    .await?;

                let response: MintQuoteBolt12Response<String> =
                    self.transport_http_get(url, auth_token).await?;

                Ok(MintQuoteResponse::Bolt12(response))
            }
            PaymentMethod::Known(KnownMethod::Onchain) => {
                let url = self
                    .mint_url
                    .join_paths(&["v1", "mint", "quote", "onchain", quote_id])?;

                let auth_token = self
                    .get_auth_token(
                        Method::Get,
                        RoutePath::MintQuote(
                            PaymentMethod::Known(KnownMethod::Onchain).to_string(),
                        ),
                    )
                    .await?;

                let response: MintQuoteOnchainResponse<String> =
                    self.transport_http_get(url, auth_token).await?;

                Ok(MintQuoteResponse::Onchain(response))
            }
            PaymentMethod::Custom(_) => {
                let method_name = payment_method_path_segment(&method)?;
                let url =
                    self.mint_url
                        .join_paths(&["v1", "mint", "quote", method_name, quote_id])?;

                let auth_token = self
                    .get_auth_token(Method::Get, RoutePath::MintQuote(method_name.to_string()))
                    .await?;

                let value: serde_json::Value = self.transport_http_get(url, auth_token).await?;
                let response: MintQuoteCustomResponse<String> =
                    deserialize_with_route_method(value, &method)?;

                Ok(MintQuoteResponse::Custom { method, response })
            }
        }
    }

    /// Mint Tokens [NUT-04]
    #[instrument(skip(self, request), fields(mint_url = %self.mint_url))]
    async fn post_mint(
        &self,
        method: &PaymentMethod,
        request: MintRequest<String>,
    ) -> Result<MintResponse, Error> {
        let method_name = payment_method_path_segment(method)?;
        let auth_token = self
            .get_auth_token(Method::Post, RoutePath::Mint(method.to_string()))
            .await?;

        let path = match method {
            PaymentMethod::Known(KnownMethod::Bolt11) => {
                nut19::Path::Custom("/v1/mint/bolt11".to_string())
            }
            PaymentMethod::Known(KnownMethod::Bolt12) => {
                nut19::Path::Custom("/v1/mint/bolt12".to_string())
            }
            PaymentMethod::Custom(_) => nut19::Path::custom_mint(method_name),
            PaymentMethod::Known(KnownMethod::Onchain) => {
                nut19::Path::Custom("/v1/mint/onchain".to_string())
            }
        };

        self.retriable_http_request(nut19::Method::Post, path, auth_token, &request)
            .await
    }

    /// Batch check mint quote status [NUT-29]
    #[instrument(skip(self, request), fields(mint_url = %self.mint_url))]
    async fn post_batch_check_mint_quote_status(
        &self,
        method: &PaymentMethod,
        request: BatchCheckMintQuoteRequest<String>,
    ) -> Result<Vec<MintQuoteResponse<String>>, Error> {
        let method_name = payment_method_path_segment(method)?;
        let url = self
            .mint_url
            .join_paths(&["v1", "mint", "quote", method_name, "check"])?;

        let auth_token = self
            .get_auth_token(Method::Post, RoutePath::MintQuote(method_name.to_string()))
            .await?;

        match method {
            PaymentMethod::Known(KnownMethod::Bolt11) => {
                let responses: Vec<MintQuoteBolt11Response<String>> =
                    self.transport_http_post(url, auth_token, &request).await?;
                Ok(responses
                    .into_iter()
                    .map(MintQuoteResponse::Bolt11)
                    .collect())
            }
            PaymentMethod::Known(KnownMethod::Bolt12) => {
                let responses: Vec<MintQuoteBolt12Response<String>> =
                    self.transport_http_post(url, auth_token, &request).await?;
                Ok(responses
                    .into_iter()
                    .map(MintQuoteResponse::Bolt12)
                    .collect())
            }
            PaymentMethod::Known(KnownMethod::Onchain) => {
                let responses: Vec<MintQuoteOnchainResponse<String>> =
                    self.transport_http_post(url, auth_token, &request).await?;
                Ok(responses
                    .into_iter()
                    .map(MintQuoteResponse::Onchain)
                    .collect())
            }
            PaymentMethod::Custom(method_name) => {
                let value: serde_json::Value =
                    self.transport_http_post(url, auth_token, &request).await?;
                let responses: Vec<MintQuoteCustomResponse<String>> =
                    deserialize_with_route_method(value, method)?;
                Ok(responses
                    .into_iter()
                    .map(|response| MintQuoteResponse::Custom {
                        method: PaymentMethod::Custom(method_name.clone()),
                        response,
                    })
                    .collect())
            }
        }
    }

    /// Batch mint tokens [NUT-29]
    #[instrument(skip(self, request), fields(mint_url = %self.mint_url))]
    async fn post_batch_mint(
        &self,
        method: &PaymentMethod,
        request: BatchMintRequest<String>,
    ) -> Result<MintResponse, Error> {
        let method_name = payment_method_path_segment(method)?;
        let auth_token = self
            .get_auth_token(Method::Post, RoutePath::Mint(method.to_string()))
            .await?;

        let path = nut19::Path::Custom(format!("/v1/mint/{method_name}/batch"));

        self.retriable_http_request(nut19::Method::Post, path, auth_token, &request)
            .await
    }

    /// Melt Quote [NUT-05]
    #[instrument(skip(self, request), fields(mint_url = %self.mint_url))]
    async fn post_melt_quote(
        &self,
        request: MeltQuoteRequest,
    ) -> Result<MeltQuoteCreateResponse<String>, Error> {
        let method = request.method();
        let method_name = payment_method_path_segment(&method)?;

        let url = self
            .mint_url
            .join_paths(&["v1", "melt", "quote", method_name])?;
        let auth_token = self
            .get_auth_token(Method::Post, RoutePath::MeltQuote(method.to_string()))
            .await?;

        match &request {
            MeltQuoteRequest::Bolt11(req) => {
                let response: cdk_common::nut23::MeltQuoteBolt11Response<String> =
                    self.transport_http_post(url, auth_token, req).await?;
                Ok(MeltQuoteCreateResponse::Bolt11(response))
            }
            MeltQuoteRequest::Bolt12(req) => {
                let response: cdk_common::nut25::MeltQuoteBolt12Response<String> =
                    self.transport_http_post(url, auth_token, req).await?;
                Ok(MeltQuoteCreateResponse::Bolt12(response))
            }
            MeltQuoteRequest::Onchain(req) => {
                let response: cdk_common::nut30::MeltQuoteOnchainResponse<String> =
                    self.transport_http_post(url, auth_token, req).await?;
                Ok(MeltQuoteCreateResponse::Onchain(response))
            }
            MeltQuoteRequest::Custom(req) => {
                let value: serde_json::Value =
                    self.transport_http_post(url, auth_token, req).await?;
                let response: cdk_common::nut05::MeltQuoteCustomResponse<String> =
                    deserialize_with_route_method(value, &method)?;
                Ok(MeltQuoteCreateResponse::Custom((method, response)))
            }
        }
    }

    /// Melt Quote Status
    #[instrument(skip(self), fields(mint_url = %self.mint_url))]
    async fn get_melt_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        match &method {
            PaymentMethod::Known(KnownMethod::Bolt11) => {
                let url = self
                    .mint_url
                    .join_paths(&["v1", "melt", "quote", "bolt11", quote_id])?;

                let auth_token = self
                    .get_auth_token(
                        Method::Get,
                        RoutePath::MeltQuote(PaymentMethod::Known(KnownMethod::Bolt11).to_string()),
                    )
                    .await?;

                let response: cdk_common::nut23::MeltQuoteBolt11Response<String> =
                    self.transport_http_get(url, auth_token).await?;

                Ok(MeltQuoteResponse::Bolt11(response))
            }
            PaymentMethod::Known(KnownMethod::Bolt12) => {
                let url = self
                    .mint_url
                    .join_paths(&["v1", "melt", "quote", "bolt12", quote_id])?;

                let auth_token = self
                    .get_auth_token(
                        Method::Get,
                        RoutePath::MeltQuote(PaymentMethod::Known(KnownMethod::Bolt12).to_string()),
                    )
                    .await?;

                let response: cdk_common::nut25::MeltQuoteBolt12Response<String> =
                    self.transport_http_get(url, auth_token).await?;

                Ok(MeltQuoteResponse::Bolt12(response))
            }
            PaymentMethod::Known(KnownMethod::Onchain) => {
                let url = self
                    .mint_url
                    .join_paths(&["v1", "melt", "quote", "onchain", quote_id])?;

                let auth_token = self
                    .get_auth_token(
                        Method::Get,
                        RoutePath::MeltQuote(
                            PaymentMethod::Known(KnownMethod::Onchain).to_string(),
                        ),
                    )
                    .await?;

                let response: cdk_common::nut30::MeltQuoteOnchainResponse<String> =
                    self.transport_http_get(url, auth_token).await?;

                Ok(MeltQuoteResponse::Onchain(response))
            }
            PaymentMethod::Custom(_) => {
                let method_name = payment_method_path_segment(&method)?;
                let url =
                    self.mint_url
                        .join_paths(&["v1", "melt", "quote", method_name, quote_id])?;

                let auth_token = self
                    .get_auth_token(Method::Get, RoutePath::MeltQuote(method_name.to_string()))
                    .await?;

                let value: serde_json::Value = self.transport_http_get(url, auth_token).await?;
                let response: cdk_common::nut05::MeltQuoteCustomResponse<String> =
                    deserialize_with_route_method(value, &method)?;

                Ok(MeltQuoteResponse::Custom((method.clone(), response)))
            }
        }
    }

    /// Melt [NUT-05]
    /// [Nut-08] Lightning fee return if outputs defined
    #[instrument(skip(self, request), fields(mint_url = %self.mint_url))]
    async fn post_melt(
        &self,
        method: &PaymentMethod,
        request: MeltRequest<String>,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        let method_name = payment_method_path_segment(method)?;
        let auth_token = self
            .get_auth_token(Method::Post, RoutePath::Melt(method.to_string()))
            .await?;

        let path = match method {
            PaymentMethod::Known(KnownMethod::Bolt11) => {
                nut19::Path::Custom("/v1/melt/bolt11".to_string())
            }
            PaymentMethod::Known(KnownMethod::Bolt12) => {
                nut19::Path::Custom("/v1/melt/bolt12".to_string())
            }
            PaymentMethod::Custom(_) => nut19::Path::custom_melt(method_name),
            PaymentMethod::Known(KnownMethod::Onchain) => {
                nut19::Path::Custom("/v1/melt/onchain".to_string())
            }
        };

        match method {
            PaymentMethod::Known(KnownMethod::Bolt11) => {
                let res: cdk_common::nuts::MeltQuoteBolt11Response<String> = self
                    .retriable_http_request(nut19::Method::Post, path, auth_token, &request)
                    .await?;
                Ok(MeltQuoteResponse::Bolt11(res))
            }
            PaymentMethod::Known(KnownMethod::Bolt12) => {
                let res: cdk_common::nuts::MeltQuoteBolt12Response<String> = self
                    .retriable_http_request(nut19::Method::Post, path, auth_token, &request)
                    .await?;
                Ok(MeltQuoteResponse::Bolt12(res))
            }
            PaymentMethod::Known(KnownMethod::Onchain) => {
                let request = MeltOnchainRequest {
                    quote: request.quote_id().clone(),
                    fee_index: request
                        .selected_fee_index()
                        .ok_or(Error::InvalidPaymentRequest)?,
                    inputs: request.inputs().clone(),
                    outputs: request.outputs().clone(),
                };
                let res: cdk_common::nuts::MeltQuoteOnchainResponse<String> = self
                    .retriable_http_request(nut19::Method::Post, path, auth_token, &request)
                    .await?;
                Ok(MeltQuoteResponse::Onchain(res))
            }
            PaymentMethod::Custom(_) => {
                let value: serde_json::Value = self
                    .retriable_http_request(nut19::Method::Post, path, auth_token, &request)
                    .await?;
                let res: cdk_common::nuts::MeltQuoteCustomResponse<String> =
                    deserialize_with_route_method(value, method)?;
                Ok(MeltQuoteResponse::Custom((method.clone(), res)))
            }
        }
    }

    /// Swap Token [NUT-03]
    #[instrument(skip(self, swap_request), fields(mint_url = %self.mint_url))]
    async fn post_swap(&self, swap_request: SwapRequest) -> Result<SwapResponse, Error> {
        let auth_token = self.get_auth_token(Method::Post, RoutePath::Swap).await?;

        self.retriable_http_request(
            nut19::Method::Post,
            nut19::Path::Swap,
            auth_token,
            &swap_request,
        )
        .await
    }

    /// Helper to get mint info
    async fn get_mint_info(&self) -> Result<MintInfo, Error> {
        let url = self.mint_url.join_paths(&["v1", "info"])?;
        let info: MintInfo = self.transport_http_get(url, None).await?;

        if let Ok(mut cache_support) = self.cache_support.write() {
            *cache_support = (
                info.nuts.nut19.ttl.unwrap_or(300),
                info.nuts
                    .nut19
                    .cached_endpoints
                    .clone()
                    .into_iter()
                    .map(|cached_endpoint| (cached_endpoint.method, cached_endpoint.path))
                    .collect(),
            );
        }

        Ok(info)
    }

    async fn get_auth_wallet(&self) -> Option<AuthWallet> {
        self.auth_wallet.read().await.clone()
    }

    async fn set_auth_wallet(&self, wallet: Option<AuthWallet>) {
        *self.auth_wallet.write().await = wallet;
    }

    /// Spendable check [NUT-07]
    #[instrument(skip(self, request), fields(mint_url = %self.mint_url))]
    async fn post_check_state(
        &self,
        request: CheckStateRequest,
    ) -> Result<CheckStateResponse, Error> {
        let url = self.mint_url.join_paths(&["v1", "checkstate"])?;
        let auth_token = self
            .get_auth_token(Method::Post, RoutePath::Checkstate)
            .await?;

        self.transport_http_post(url, auth_token, &request).await
    }

    /// Restore request [NUT-13]
    #[instrument(skip(self, request), fields(mint_url = %self.mint_url))]
    async fn post_restore(&self, request: RestoreRequest) -> Result<RestoreResponse, Error> {
        let url = self.mint_url.join_paths(&["v1", "restore"])?;
        let auth_token = self
            .get_auth_token(Method::Post, RoutePath::Restore)
            .await?;

        self.transport_http_post(url, auth_token, &request).await
    }
}

/// Http Client

#[derive(Debug, Clone)]
pub struct AuthHttpClient<T>
where
    T: Transport + Send + Sync + 'static,
{
    transport: Arc<T>,
    mint_url: MintUrl,
    cat: Arc<RwLock<AuthToken>>,
}

impl<T> AuthHttpClient<T>
where
    T: Transport + Send + Sync + 'static,
{
    async fn transport_http_get<R>(&self, url: Url, auth: Option<AuthToken>) -> Result<R, Error>
    where
        R: DeserializeOwned,
    {
        self.transport
            .http_get(url, auth)
            .await
            .and_then(RawResponse::json_or_status_error)
            .map_err(HttpClient::<T>::map_http_error)
    }

    async fn transport_http_post<P, R>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
        payload: &P,
    ) -> Result<R, Error>
    where
        P: Serialize + Send + Sync,
        R: DeserializeOwned,
    {
        self.transport
            .http_post(url, auth, payload)
            .await
            .and_then(RawResponse::json_or_status_error)
            .map_err(HttpClient::<T>::map_http_error)
    }

    /// Create new [`AuthHttpClient`]
    pub fn new(mint_url: MintUrl, cat: Option<AuthToken>) -> Self
    where
        T: Default,
    {
        Self {
            transport: T::default().into(),
            mint_url,
            cat: Arc::new(RwLock::new(
                cat.unwrap_or(AuthToken::ClearAuth("".to_string())),
            )),
        }
    }
    /// Create new [`AuthHttpClient`] with a provided transport implementation.
    pub fn with_transport(mint_url: MintUrl, transport: T, cat: Option<AuthToken>) -> Self {
        Self::with_shared_transport(mint_url, Arc::new(transport), cat)
    }

    /// Create new [`AuthHttpClient`] sharing an existing transport instance, so
    /// it reuses the transport's connection pool and any rate limiter it wraps.
    pub fn with_shared_transport(
        mint_url: MintUrl,
        transport: Arc<T>,
        cat: Option<AuthToken>,
    ) -> Self {
        Self {
            transport,
            mint_url,
            cat: Arc::new(RwLock::new(
                cat.unwrap_or(AuthToken::ClearAuth("".to_string())),
            )),
        }
    }

    /// Create new [`AuthHttpClient`] with a proxy for specific TLDs.
    /// Specifying `None` for `host_matcher` will use the proxy for all
    /// requests.
    pub fn with_proxy(
        mint_url: MintUrl,
        proxy: Url,
        host_matcher: Option<&str>,
        accept_invalid_certs: bool,
        cat: Option<AuthToken>,
    ) -> Result<Self, Error>
    where
        T: Default,
    {
        let mut transport = T::default();
        transport
            .with_proxy(proxy, host_matcher, accept_invalid_certs)
            .map_err(HttpClient::<T>::map_http_error)?;

        Ok(Self::with_transport(mint_url, transport, cat))
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl<T> AuthMintConnector for AuthHttpClient<T>
where
    T: Transport + Send + Sync + 'static,
{
    async fn get_auth_token(&self) -> Result<AuthToken, Error> {
        Ok(self.cat.read().await.clone())
    }

    async fn set_auth_token(&self, token: AuthToken) -> Result<(), Error> {
        *self.cat.write().await = token;
        Ok(())
    }

    /// Get Mint Info [NUT-06]
    async fn get_mint_info(&self) -> Result<MintInfo, Error> {
        let url = self.mint_url.join_paths(&["v1", "info"])?;
        let mint_info: MintInfo = self.transport_http_get::<MintInfo>(url, None).await?;

        Ok(mint_info)
    }

    /// Get Auth Keyset Keys [NUT-22]
    #[instrument(skip(self), fields(mint_url = %self.mint_url))]
    async fn get_mint_blind_auth_keyset(&self, keyset_id: Id) -> Result<KeySet, Error> {
        let url =
            self.mint_url
                .join_paths(&["v1", "auth", "blind", "keys", &keyset_id.to_string()])?;

        let keys_response = self.transport_http_get::<KeysResponse>(url, None).await?;

        select_requested_keyset(keys_response.keysets, keyset_id)
    }

    /// Get Auth Keysets [NUT-22]
    #[instrument(skip(self), fields(mint_url = %self.mint_url))]
    async fn get_mint_blind_auth_keysets(&self) -> Result<KeysetResponse, Error> {
        let url = self
            .mint_url
            .join_paths(&["v1", "auth", "blind", "keysets"])?;

        self.transport_http_get(url, None).await
    }

    /// Mint Tokens [NUT-22]
    #[instrument(skip(self, request), fields(mint_url = %self.mint_url))]
    async fn post_mint_blind_auth(&self, request: MintAuthRequest) -> Result<MintResponse, Error> {
        let url = self.mint_url.join_paths(&["v1", "auth", "blind", "mint"])?;
        self.transport_http_post(url, Some(self.cat.read().await.clone()), &request)
            .await
    }
}

#[cfg(test)]
mod request_target_tests {
    use std::str::FromStr;

    use super::*;

    /// tests/22-tests.md: a mint served under a path signs the target
    /// relative to its mint URL
    #[test]
    fn target_is_relative_to_the_mint_url() {
        for (mint, url, target) in [
            (
                "https://mint.example",
                "https://mint.example/v1/swap",
                "/v1/swap",
            ),
            (
                "https://mint.example/Bitcoin",
                "https://mint.example/Bitcoin/v1/swap",
                "/v1/swap",
            ),
            (
                "https://mint.example",
                "https://mint.example/v1/mint/quote/bolt11/quote123?b=2&a=1&q=a%20b",
                "/v1/mint/quote/bolt11/quote123?b=2&a=1&q=a%20b",
            ),
        ] {
            let mint_url = MintUrl::from_str(mint).unwrap();
            assert_eq!(
                request_target(&mint_url, &Url::parse(url).unwrap()).unwrap(),
                target
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fmt;
    use std::str::FromStr;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use cdk_common::{CurrencyUnit, MintQuoteState};
    use cdk_http_client::{HttpError, RawResponse};

    use super::*;
    use crate::nuts::nut04::MintQuoteCustomRequest;
    use crate::nuts::nut05::MeltQuoteCustomRequest;
    use crate::wallet::mint_connector::transport::{
        RateLimitConfig, RateLimitedTransport, RateLimiterManager,
    };

    #[test]
    fn select_requested_keyset_returns_matching_keyset() {
        let requested = crate::wallet::test_utils::test_keyset();
        let other = crate::wallet::test_utils::make_inactive_keyset();

        let keyset = select_requested_keyset(vec![other, requested.clone()], requested.id)
            .expect("requested keyset");

        assert_eq!(keyset, requested);
    }

    #[test]
    fn select_requested_keyset_rejects_other_keyset() {
        let requested = crate::wallet::test_utils::test_keyset();
        let other = crate::wallet::test_utils::make_inactive_keyset();

        let result = select_requested_keyset(vec![other], requested.id);

        assert!(matches!(
            result,
            Err(Error::NUT02(crate::nuts::nut02::Error::IncorrectKeysetId))
        ));
    }

    #[test]
    fn select_requested_keyset_rejects_empty_response() {
        let requested = crate::wallet::test_utils::test_keyset();

        let result = select_requested_keyset(Vec::new(), requested.id);

        assert!(matches!(result, Err(Error::UnknownKeySet)));
    }

    /// Transport double for recipient delivery.
    ///
    /// Records every JSON POST together with the proxy configured on the same
    /// instance, so tests can prove delivery rode the configured transport and
    /// carried no mint credentials.
    #[derive(Clone, Default)]
    struct RecordingPostTransport {
        proxy: Arc<Mutex<Option<String>>>,
        accept_invalid_certs: Arc<Mutex<bool>>,
        calls: Arc<Mutex<Vec<RecordedPost>>>,
        response: Arc<Mutex<Option<(u16, String)>>>,
        error: Arc<Mutex<Option<HttpError>>>,
    }

    #[derive(Clone, Debug)]
    struct RecordedPost {
        url: String,
        had_auth: bool,
        payload: serde_json::Value,
    }

    impl fmt::Debug for RecordingPostTransport {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("RecordingPostTransport").finish()
        }
    }

    impl RecordingPostTransport {
        fn with_response(status: u16, body: &str) -> Self {
            let transport = Self::default();
            *transport.response.lock().expect("lock") = Some((status, body.to_string()));
            transport
        }

        fn with_error(error: HttpError) -> Self {
            let transport = Self::default();
            *transport.error.lock().expect("lock") = Some(error);
            transport
        }

        fn calls(&self) -> Vec<RecordedPost> {
            self.calls.lock().expect("lock").clone()
        }

        fn proxy(&self) -> Option<String> {
            self.proxy.lock().expect("lock").clone()
        }

        fn unexpected() -> HttpError {
            HttpError::Other("unexpected call".to_string())
        }
    }

    #[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
    #[cfg_attr(not(target_arch = "wasm32"), async_trait)]
    impl Transport for RecordingPostTransport {
        fn with_proxy(
            &mut self,
            proxy: Url,
            _host_matcher: Option<&str>,
            accept_invalid_certs: bool,
        ) -> Result<(), HttpError> {
            *self.proxy.lock().expect("lock") = Some(proxy.to_string());
            *self.accept_invalid_certs.lock().expect("lock") = accept_invalid_certs;
            Ok(())
        }

        fn tls_verification_disabled(&self) -> bool {
            *self.accept_invalid_certs.lock().expect("lock")
        }

        #[cfg(all(feature = "bip353", not(target_arch = "wasm32")))]
        async fn resolve_dns_txt(&self, _domain: &str) -> Result<Vec<String>, HttpError> {
            Err(Self::unexpected())
        }

        async fn http_get(
            &self,
            _url: Url,
            _auth: Option<AuthToken>,
        ) -> Result<RawResponse, HttpError> {
            Err(Self::unexpected())
        }

        async fn http_post<P>(
            &self,
            url: Url,
            auth_token: Option<AuthToken>,
            payload: &P,
        ) -> Result<RawResponse, HttpError>
        where
            P: serde::Serialize + Send + Sync,
        {
            let payload = serde_json::to_value(payload)
                .map_err(|e| HttpError::Serialization(e.to_string()))?;
            self.calls.lock().expect("lock").push(RecordedPost {
                url: url.to_string(),
                had_auth: auth_token.is_some(),
                payload,
            });

            if let Some(error) = self.error.lock().expect("lock").take() {
                return Err(error);
            }

            let (status, body) = self
                .response
                .lock()
                .expect("lock")
                .clone()
                .ok_or_else(Self::unexpected)?;

            Ok(RawResponse::new(status, body.into_bytes()))
        }

        async fn http_post_form<P>(
            &self,
            _url: Url,
            _auth_token: Option<AuthToken>,
            _payload: &P,
        ) -> Result<RawResponse, HttpError>
        where
            P: serde::Serialize + Send + Sync,
        {
            Err(Self::unexpected())
        }
    }

    /// A mock transport that captures the serialized POST payload and returns
    /// a canned JSON response. Follows the same canned-response pattern as
    /// `MockMintConnector` in `wallet/test_utils.rs`.
    #[derive(Clone, Default)]
    struct MockTransport {
        /// The last payload serialized by `http_post`, captured as JSON.
        captured_payload: Arc<Mutex<Option<serde_json::Value>>>,
        /// Canned JSON string returned by `http_post`.
        post_response: Arc<Mutex<Option<String>>>,
        /// Canned JSON string returned by `http_get`.
        get_response: Arc<Mutex<Option<String>>>,
        /// URLs passed to `http_get`.
        get_urls: Arc<Mutex<Vec<String>>>,
        /// URLs passed to `http_post`.
        post_urls: Arc<Mutex<Vec<String>>>,
        /// Errors returned by `http_post` before its canned success response.
        post_errors: Arc<Mutex<VecDeque<HttpError>>>,
        /// Artificial delay applied to each `http_post` call.
        post_delay: Option<Duration>,
        /// Whether `with_proxy` was told to accept invalid certificates.
        accept_invalid_certs: Arc<Mutex<bool>>,
    }

    impl fmt::Debug for MockTransport {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("MockTransport").finish()
        }
    }

    #[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
    #[cfg_attr(not(target_arch = "wasm32"), async_trait)]
    impl Transport for MockTransport {
        fn with_proxy(
            &mut self,
            _proxy: Url,
            _host_matcher: Option<&str>,
            accept_invalid_certs: bool,
        ) -> Result<(), HttpError> {
            *self.accept_invalid_certs.lock().expect("lock") = accept_invalid_certs;
            Ok(())
        }

        fn tls_verification_disabled(&self) -> bool {
            *self.accept_invalid_certs.lock().expect("lock")
        }

        #[cfg(all(feature = "bip353", not(target_arch = "wasm32")))]
        async fn resolve_dns_txt(&self, _domain: &str) -> Result<Vec<String>, HttpError> {
            Ok(vec![])
        }

        async fn http_get(
            &self,
            url: Url,
            _auth: Option<AuthToken>,
        ) -> Result<RawResponse, HttpError> {
            self.get_urls.lock().expect("lock").push(url.to_string());
            let json = self
                .get_response
                .lock()
                .expect("lock")
                .clone()
                .expect("no mock response set");
            Ok(RawResponse::new(200, json.into_bytes()))
        }

        async fn http_post<P>(
            &self,
            url: Url,
            _auth_token: Option<AuthToken>,
            payload: &P,
        ) -> Result<RawResponse, HttpError>
        where
            P: serde::Serialize + Send + Sync,
        {
            self.post_urls.lock().expect("lock").push(url.to_string());
            let value = serde_json::to_value(payload)
                .map_err(|e| HttpError::Serialization(e.to_string()))?;
            *self.captured_payload.lock().expect("lock") = Some(value);

            if let Some(delay) = self.post_delay {
                tokio::time::sleep(delay).await;
            }

            if let Some(error) = self.post_errors.lock().expect("lock").pop_front() {
                return Err(error);
            }

            let json = self
                .post_response
                .lock()
                .expect("lock")
                .clone()
                .expect("no mock response set");
            Ok(RawResponse::new(200, json.into_bytes()))
        }

        async fn http_post_form<P>(
            &self,
            url: Url,
            _auth_token: Option<AuthToken>,
            payload: &P,
        ) -> Result<RawResponse, HttpError>
        where
            P: serde::Serialize + Send + Sync,
        {
            self.post_urls.lock().expect("lock").push(url.to_string());
            let value = serde_json::to_value(payload)
                .map_err(|e| HttpError::Serialization(e.to_string()))?;
            *self.captured_payload.lock().expect("lock") = Some(value);

            let json = self
                .post_response
                .lock()
                .expect("lock")
                .clone()
                .expect("no mock response set");
            Ok(RawResponse::new(200, json.into_bytes()))
        }
    }

    fn receiver_url() -> &'static str {
        "https://receiver.example.com/pay"
    }

    fn delivery_payload() -> PaymentRequestPayload {
        PaymentRequestPayload {
            id: Some("payment-id".to_string()),
            memo: None,
            mint: MintUrl::from_str("https://mint.example.com").expect("parse url"),
            unit: CurrencyUnit::Sat,
            proofs: Vec::new(),
        }
    }

    fn delivery_client<T: Transport>(transport: T) -> HttpClient<T> {
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        HttpClient::with_transport(mint_url, transport, None)
    }

    fn unverified_tls_delivery_client(
        transport: RecordingPostTransport,
    ) -> HttpClient<RecordingPostTransport> {
        let mut client = delivery_client(transport);
        client.tls_verification_disabled = true;
        client
    }

    #[tokio::test]
    async fn post_payment_request_payload_uses_configured_proxy_transport() {
        let mut transport = RecordingPostTransport::with_response(200, "{}");
        let proxy = Url::parse("http://127.0.0.1:9050").expect("parse proxy url");
        transport
            .with_proxy(proxy.clone(), None, false)
            .expect("configure proxy");
        let client = delivery_client(transport.clone());
        let payload = delivery_payload();

        client
            .post_payment_request_payload(receiver_url(), &payload)
            .await
            .expect("delivery should succeed");

        assert_eq!(transport.proxy(), Some(proxy.to_string()));
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].url, receiver_url());
        assert_eq!(
            calls[0].payload,
            serde_json::to_value(&payload).expect("serialize payload")
        );
    }

    #[tokio::test]
    async fn post_payment_request_payload_sends_no_mint_credentials() {
        let transport = RecordingPostTransport::with_response(200, "{}");
        let client = delivery_client(transport.clone());

        client
            .post_payment_request_payload(receiver_url(), &delivery_payload())
            .await
            .expect("delivery should succeed");

        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert!(
            !calls[0].had_auth,
            "recipient request must not carry mint credentials"
        );
        assert!(
            !calls[0].url.contains("mint.example.com"),
            "delivery must target the receiver, not the mint"
        );
    }

    #[tokio::test]
    async fn post_payment_request_payload_maps_a_transport_status_error() {
        let transport = RecordingPostTransport::with_error(HttpError::Status {
            status: 402,
            message: "payment required".to_string(),
        });
        let client = delivery_client(transport.clone());

        let error = client
            .post_payment_request_payload(receiver_url(), &delivery_payload())
            .await
            .expect_err("delivery should fail");

        match error {
            Error::HttpError(status, body) => {
                assert_eq!(status, Some(402));
                assert_eq!(body, "payment required");
            }
            error => panic!("unexpected error: {error:?}"),
        }
    }

    /// NUT-18 defines no response body, and receivers commonly answer an empty
    /// 200. Reporting that as a failure would send the payer to `revoke_send`
    /// for proofs the receiver already holds.
    #[tokio::test]
    async fn post_payment_request_payload_accepts_success_without_a_body() {
        let transport = RecordingPostTransport::with_response(200, "");
        let client = delivery_client(transport.clone());

        client
            .post_payment_request_payload(receiver_url(), &delivery_payload())
            .await
            .expect("empty success body is a delivered payment");

        assert_eq!(transport.calls().len(), 1);
    }

    #[tokio::test]
    async fn post_payment_request_payload_accepts_a_non_json_success_body() {
        let transport = RecordingPostTransport::with_response(200, "ok");
        let client = delivery_client(transport.clone());

        client
            .post_payment_request_payload(receiver_url(), &delivery_payload())
            .await
            .expect("plain text success body is a delivered payment");

        assert_eq!(transport.calls().len(), 1);
    }

    #[tokio::test]
    async fn post_payment_request_payload_reports_a_redirect_response() {
        let transport = RecordingPostTransport::with_response(302, "Found");
        let client = delivery_client(transport.clone());

        let error = client
            .post_payment_request_payload(receiver_url(), &delivery_payload())
            .await
            .expect_err("delivery should fail");

        assert!(
            matches!(
                error,
                Error::PaymentRequestDeliveryRedirected { status: Some(302) }
            ),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn post_payment_request_payload_reports_a_blocked_redirect() {
        let transport = RecordingPostTransport::with_error(HttpError::Redirect(
            "too many redirections".to_string(),
        ));
        let client = delivery_client(transport.clone());

        let error = client
            .post_payment_request_payload(receiver_url(), &delivery_payload())
            .await
            .expect_err("delivery should fail");

        assert!(
            matches!(
                error,
                Error::PaymentRequestDeliveryRedirected { status: None }
            ),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn post_payment_request_payload_reports_the_receiver_status() {
        let transport = RecordingPostTransport::with_response(402, "payment required");
        let client = delivery_client(transport.clone());

        let error = client
            .post_payment_request_payload(receiver_url(), &delivery_payload())
            .await
            .expect_err("delivery should fail");

        match error {
            Error::HttpError(status, body) => {
                assert_eq!(status, Some(402));
                assert_eq!(body, "payment required");
            }
            error => panic!("unexpected error: {error:?}"),
        }
    }

    /// `--danger-accept-invalid-certs` is configured for the mint, so proofs
    /// must not ride it to a receiver URL the payment request picked.
    #[tokio::test]
    async fn post_payment_request_payload_refuses_https_without_certificate_verification() {
        let transport = RecordingPostTransport::with_response(200, "");
        let client = unverified_tls_delivery_client(transport.clone());

        let error = client
            .post_payment_request_payload(receiver_url(), &delivery_payload())
            .await
            .expect_err("delivery should fail");

        match error {
            Error::UnverifiedTlsEndpoint { host } => {
                assert_eq!(host, "receiver.example.com");
            }
            error => panic!("unexpected error: {error:?}"),
        }
        assert!(
            transport.calls().is_empty(),
            "nothing may be sent before the refusal"
        );
    }

    #[tokio::test]
    async fn post_payment_request_payload_allows_http_without_certificate_verification() {
        let transport = RecordingPostTransport::with_response(200, "");
        let client = unverified_tls_delivery_client(transport.clone());

        client
            .post_payment_request_payload("http://receiver.example.com/pay", &delivery_payload())
            .await
            .expect("plain http has no certificate to verify");

        assert_eq!(transport.calls().len(), 1);
    }

    #[test]
    fn proxy_client_records_disabled_certificate_verification() {
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let proxy = Url::parse("http://127.0.0.1:9050").expect("parse proxy url");

        let verified = HttpClient::<RecordingPostTransport>::with_proxy(
            mint_url.clone(),
            proxy.clone(),
            None,
            false,
        )
        .expect("build proxy client");
        let unverified =
            HttpClient::<RecordingPostTransport>::with_proxy(mint_url, proxy, None, true)
                .expect("build proxy client");

        assert!(!verified.tls_verification_disabled);
        assert!(unverified.tls_verification_disabled);
    }

    /// A transport configured before the client wraps it is the only thing
    /// that knows verification is off, so the client has to ask rather than
    /// trust its own flag. `with_transport` cannot set that flag, and proofs
    /// are bearer funds: an unverified https receiver is a MITM's to redeem.
    #[test]
    fn ensure_payment_request_deliverable_refuses_a_pre_configured_unverified_transport() {
        let mut transport = RecordingPostTransport::with_response(200, "{}");
        let proxy = Url::parse("http://127.0.0.1:9050").expect("parse proxy url");
        transport
            .with_proxy(proxy, None, true)
            .expect("configure proxy");
        let client = delivery_client(transport);

        assert!(
            !client.tls_verification_disabled,
            "with_transport cannot know how the transport was built"
        );

        let error = client
            .ensure_payment_request_deliverable(receiver_url())
            .expect_err("delivery should refuse an unverified connection");

        assert!(
            matches!(error, Error::UnverifiedTlsEndpoint { .. }),
            "unexpected error: {error:?}"
        );
    }

    /// The wallet's default transport is rate limited, so the refusal has to
    /// survive decoration: a wrapper that answers for its inner transport
    /// without asking it would report a verified connection that is not one.
    #[test]
    fn ensure_payment_request_deliverable_refuses_a_wrapped_unverified_transport() {
        let mut inner = RecordingPostTransport::with_response(200, "{}");
        let proxy = Url::parse("http://127.0.0.1:9050").expect("parse proxy url");
        inner
            .with_proxy(proxy, None, true)
            .expect("configure proxy");
        let transport = RateLimitedTransport::with_manager(
            inner,
            RateLimiterManager::new(RateLimitConfig::default(), None),
        );
        let client = delivery_client(transport);

        let error = client
            .ensure_payment_request_deliverable(receiver_url())
            .expect_err("delivery should refuse an unverified connection");

        assert!(
            matches!(error, Error::UnverifiedTlsEndpoint { .. }),
            "unexpected error: {error:?}"
        );
    }

    /// The wallet asks before it swaps, so a target it can never post to has to
    /// fail here rather than after the payer has paid the input fee.
    #[test]
    fn ensure_payment_request_deliverable_rejects_an_unparsable_url() {
        let client = delivery_client(RecordingPostTransport::with_response(200, ""));

        client
            .ensure_payment_request_deliverable("receiver.example.com/pay")
            .expect_err("a target without a scheme is not a receiver URL");
    }

    /// The url crate parses any scheme, so a target this transport has no verb
    /// for still reaches the swap unless the scheme itself is checked.
    #[test]
    fn ensure_payment_request_deliverable_rejects_a_non_http_scheme() {
        let client = delivery_client(RecordingPostTransport::with_response(200, ""));

        client
            .ensure_payment_request_deliverable("ftp://receiver.example.com/pay")
            .expect_err("an http transport cannot post to an ftp target");
    }

    #[test]
    fn ensure_payment_request_deliverable_allows_plain_http_without_certificate_verification() {
        let client = unverified_tls_delivery_client(RecordingPostTransport::with_response(200, ""));

        client
            .ensure_payment_request_deliverable("http://receiver.example.com/pay")
            .expect("plain http has no certificate to verify");
    }

    #[tokio::test]
    async fn post_payment_request_payload_does_not_retry_after_transport_error() {
        let transport =
            RecordingPostTransport::with_error(HttpError::Connection("refused".to_string()));
        let client = delivery_client(transport.clone());

        let error = client
            .post_payment_request_payload(receiver_url(), &delivery_payload())
            .await
            .expect_err("delivery should fail");

        assert!(matches!(error, Error::HttpError(None, _)), "{error:?}");
        assert_eq!(transport.calls().len(), 1);
    }

    #[test]
    fn http_client_debug_does_not_traverse_auth_wallet() {
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, MockTransport::default(), None);

        let debug = format!("{client:?}");

        assert!(debug.contains("https://mint.example.com"));
        assert!(debug.contains("auth_wallet: \"[REDACTED]\""));
    }

    /// Regression test: `post_mint_quote` must send only the
    /// `MintQuoteCustomRequest` as the JSON body for custom payment methods,
    /// not the `(PaymentMethod, MintQuoteCustomRequest)` tuple which
    /// serializes as a JSON array.
    #[tokio::test]
    async fn test_post_mint_quote_custom_sends_request_object() {
        let canned_json = serde_json::json!({
            "quote": "test-quote-id",
            "request": "paypal://pay?id=123",
            "amount": 1000,
            "amount_paid": 0,
            "amount_issued": 0,
            "updated_at": 0,
            "unit": "sat",
            "expiry": 9999999
        })
        .to_string();

        let transport = MockTransport {
            captured_payload: Arc::new(Mutex::new(None)),
            post_response: Arc::new(Mutex::new(Some(canned_json))),
            get_response: Arc::new(Mutex::new(None)),
            get_urls: Arc::new(Mutex::new(Vec::new())),
            post_urls: Arc::new(Mutex::new(Vec::new())),
            post_errors: Arc::new(Mutex::new(VecDeque::new())),
            post_delay: None,
            accept_invalid_certs: Arc::new(Mutex::new(false)),
        };
        let captured = transport.captured_payload.clone();

        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);

        let request = MintQuoteRequest::Custom {
            method: PaymentMethod::Custom("paypal".to_string()),
            request: MintQuoteCustomRequest {
                amount: Some(cdk_common::Amount::from(1000)),
                unit: cdk_common::CurrencyUnit::Sat,
                description: None,
                pubkey: None,
                extra: serde_json::Value::Null,
            },
        };

        let response = client
            .post_mint_quote(request)
            .await
            .expect("post_mint_quote should succeed");

        match response {
            MintQuoteResponse::Custom { method, response } => {
                assert_eq!(method, PaymentMethod::Custom("paypal".to_string()));
                assert_eq!(response.method, PaymentMethod::Custom("paypal".to_string()));
            }
            _ => panic!("expected custom response"),
        }

        // Verify the payload sent to the transport was a JSON object (not an array)
        let payload = captured
            .lock()
            .expect("lock")
            .clone()
            .expect("payload was captured");
        assert!(
            payload.is_object(),
            "Custom mint quote body sent to transport must be a JSON object, got: {payload}"
        );

        // Verify the payload deserializes as MintQuoteCustomRequest
        let parsed: Result<MintQuoteCustomRequest, _> = serde_json::from_value(payload.clone());
        assert!(
            parsed.is_ok(),
            "Transport payload must deserialize as MintQuoteCustomRequest: {:?}",
            parsed.err()
        );

        // Verify the actual field values round-tripped correctly
        let parsed = parsed.expect("already checked");
        assert_eq!(parsed.amount, Some(cdk_common::Amount::from(1000)));
        assert_eq!(parsed.unit, cdk_common::CurrencyUnit::Sat);
    }

    #[tokio::test]
    async fn retriable_request_retries_transient_transport_error() {
        let transport = MockTransport {
            post_response: Arc::new(Mutex::new(Some(
                serde_json::json!({ "ok": true }).to_string(),
            ))),
            post_errors: Arc::new(Mutex::new(VecDeque::from([HttpError::Connection(
                "connection reset".to_string(),
            )]))),
            ..Default::default()
        };
        let post_urls = transport.post_urls.clone();
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);
        *client.cache_support.write().expect("cache lock") =
            (1, HashSet::from([(nut19::Method::Post, nut19::Path::Swap)]));

        let started = Instant::now();
        let response: serde_json::Value = client
            .retriable_http_request(
                nut19::Method::Post,
                nut19::Path::Swap,
                None,
                &serde_json::json!({}),
            )
            .await
            .expect("transient failure should be retried");

        assert_eq!(response, serde_json::json!({ "ok": true }));
        assert_eq!(post_urls.lock().expect("lock").len(), 2);
        assert!(started.elapsed() >= HTTP_RETRY_INITIAL_BACKOFF);
    }

    #[tokio::test]
    async fn retriable_request_does_not_replay_http_status_response() {
        let transport = MockTransport {
            post_response: Arc::new(Mutex::new(Some(
                serde_json::json!({ "ok": true }).to_string(),
            ))),
            post_errors: Arc::new(Mutex::new(VecDeque::from([HttpError::Status {
                status: 503,
                message: "unavailable".to_string(),
            }]))),
            ..Default::default()
        };
        let post_urls = transport.post_urls.clone();
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);
        *client.cache_support.write().expect("cache lock") =
            (1, HashSet::from([(nut19::Method::Post, nut19::Path::Swap)]));

        let result: Result<serde_json::Value, Error> = client
            .retriable_http_request(
                nut19::Method::Post,
                nut19::Path::Swap,
                None,
                &serde_json::json!({}),
            )
            .await;

        assert!(matches!(result, Err(Error::HttpError(Some(503), _))));
        assert_eq!(post_urls.lock().expect("lock").len(), 1);
    }

    #[tokio::test]
    async fn retriable_request_is_bounded_by_nut19_window() {
        let transport = MockTransport {
            post_response: Arc::new(Mutex::new(Some(
                serde_json::json!({ "ok": true }).to_string(),
            ))),
            post_delay: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let post_urls = transport.post_urls.clone();
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);
        *client.cache_support.write().expect("cache lock") =
            (1, HashSet::from([(nut19::Method::Post, nut19::Path::Swap)]));

        let started = Instant::now();
        let result: Result<serde_json::Value, Error> = client
            .retriable_http_request(
                nut19::Method::Post,
                nut19::Path::Swap,
                None,
                &serde_json::json!({}),
            )
            .await;

        assert!(matches!(result, Err(Error::Timeout)));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(post_urls.lock().expect("lock").len(), 1);
    }

    #[tokio::test]
    async fn retriable_request_does_not_retry_terminal_transport_error() {
        let transport = MockTransport {
            post_response: Arc::new(Mutex::new(Some(
                serde_json::json!({ "ok": true }).to_string(),
            ))),
            post_errors: Arc::new(Mutex::new(VecDeque::from([HttpError::Other(
                "attestation failed".to_string(),
            )]))),
            ..Default::default()
        };
        let post_urls = transport.post_urls.clone();
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);
        *client.cache_support.write().expect("cache lock") =
            (1, HashSet::from([(nut19::Method::Post, nut19::Path::Swap)]));

        let result: Result<serde_json::Value, Error> = client
            .retriable_http_request(
                nut19::Method::Post,
                nut19::Path::Swap,
                None,
                &serde_json::json!({}),
            )
            .await;

        assert!(matches!(result, Err(Error::HttpError(None, _))));
        assert_eq!(post_urls.lock().expect("lock").len(), 1);
    }

    #[tokio::test]
    async fn retriable_request_does_not_replay_without_nut19_cache_support() {
        let transport = MockTransport {
            post_response: Arc::new(Mutex::new(Some(
                serde_json::json!({ "ok": true }).to_string(),
            ))),
            post_errors: Arc::new(Mutex::new(VecDeque::from([HttpError::Connection(
                "connection reset".to_string(),
            )]))),
            ..Default::default()
        };
        let post_urls = transport.post_urls.clone();
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);

        let result: Result<serde_json::Value, Error> = client
            .retriable_http_request(
                nut19::Method::Post,
                nut19::Path::Swap,
                None,
                &serde_json::json!({}),
            )
            .await;

        assert!(matches!(result, Err(Error::HttpError(None, _))));
        assert_eq!(post_urls.lock().expect("lock").len(), 1);
    }

    #[tokio::test]
    async fn test_invalid_custom_method_is_rejected_before_transport() {
        let transport = MockTransport::default();
        let get_urls = transport.get_urls.clone();
        let post_urls = transport.post_urls.clone();
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);
        let invalid_method = PaymentMethod::Custom("../../v1/swap".to_string());

        let result = client
            .post_mint_quote(MintQuoteRequest::Custom {
                method: invalid_method.clone(),
                request: MintQuoteCustomRequest {
                    amount: Some(cdk_common::Amount::from(1000)),
                    unit: cdk_common::CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                    extra: serde_json::Value::Null,
                },
            })
            .await;
        assert!(matches!(result, Err(Error::InvalidPaymentMethod)));

        let result = client
            .get_mint_quote_status(invalid_method.clone(), "test-quote-id")
            .await;
        assert!(matches!(result, Err(Error::InvalidPaymentMethod)));

        let result = client
            .post_mint(
                &invalid_method,
                MintRequest {
                    quote: "test-quote-id".to_string(),
                    outputs: Vec::new(),
                    signature: None,
                },
            )
            .await;
        assert!(matches!(result, Err(Error::InvalidPaymentMethod)));

        let result = client
            .post_batch_check_mint_quote_status(
                &invalid_method,
                BatchCheckMintQuoteRequest {
                    quotes: vec!["test-quote-id".to_string()],
                },
            )
            .await;
        assert!(matches!(result, Err(Error::InvalidPaymentMethod)));

        let result = client
            .post_batch_mint(
                &invalid_method,
                BatchMintRequest {
                    quotes: vec!["test-quote-id".to_string()],
                    quote_amounts: None,
                    outputs: Vec::new(),
                    signatures: None,
                },
            )
            .await;
        assert!(matches!(result, Err(Error::InvalidPaymentMethod)));

        let result = client
            .post_melt_quote(MeltQuoteRequest::Custom(MeltQuoteCustomRequest {
                method: "../../v1/swap".to_string(),
                request: "custom-payment-request".to_string(),
                unit: cdk_common::CurrencyUnit::Sat,
                amount: None,
                extra: serde_json::Value::Null,
            }))
            .await;
        assert!(matches!(result, Err(Error::InvalidPaymentMethod)));

        let result = client
            .get_melt_quote_status(invalid_method.clone(), "test-quote-id")
            .await;
        assert!(matches!(result, Err(Error::InvalidPaymentMethod)));

        let result = client
            .post_melt(
                &invalid_method,
                MeltRequest::new("test-quote-id".to_string(), Vec::new(), None),
            )
            .await;
        assert!(matches!(result, Err(Error::InvalidPaymentMethod)));

        assert!(
            get_urls.lock().expect("lock").is_empty(),
            "invalid custom method must be rejected before GET transport"
        );
        assert!(
            post_urls.lock().expect("lock").is_empty(),
            "invalid custom method must be rejected before POST transport"
        );
    }

    #[tokio::test]
    async fn test_get_mint_quote_custom_derives_state_from_amounts() {
        let canned_json = serde_json::json!({
            "quote": "test-quote-id",
            "request": "paypal://pay?id=123",
            "amount": 1000,
            "amount_paid": 1000,
            "amount_issued": 0,
            "unit": "sat"
        })
        .to_string();

        let transport = MockTransport {
            get_response: Arc::new(Mutex::new(Some(canned_json))),
            ..Default::default()
        };
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);

        let response = client
            .get_mint_quote_status(PaymentMethod::Custom("paypal".to_string()), "test-quote-id")
            .await
            .expect("custom quote status");

        assert_eq!(response.state(), Some(MintQuoteState::Paid));
        match response {
            MintQuoteResponse::Custom { method, response } => {
                assert_eq!(method, PaymentMethod::Custom("paypal".to_string()));
                assert_eq!(response.method, PaymentMethod::Custom("paypal".to_string()));
                assert_eq!(response.amount_paid, cdk_common::Amount::from(1000));
                assert_eq!(response.amount_issued, cdk_common::Amount::ZERO);
            }
            _ => panic!("expected custom response"),
        }
    }

    #[tokio::test]
    async fn test_batch_check_mint_quote_custom_parses_custom_responses() {
        let canned_json = serde_json::json!([
            {
                "quote": "test-quote-id",
                "request": "paypal://pay?id=123",
                "amount": 1000,
                "amount_paid": 1000,
                "amount_issued": 1000,
                "unit": "sat"
            }
        ])
        .to_string();

        let transport = MockTransport {
            post_response: Arc::new(Mutex::new(Some(canned_json))),
            ..Default::default()
        };
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);

        let responses = client
            .post_batch_check_mint_quote_status(
                &PaymentMethod::Custom("paypal".to_string()),
                BatchCheckMintQuoteRequest {
                    quotes: vec!["test-quote-id".to_string()],
                },
            )
            .await
            .expect("custom batch quote status");

        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].state(), Some(MintQuoteState::Issued));
        match &responses[0] {
            MintQuoteResponse::Custom { method, response } => {
                assert_eq!(method, &PaymentMethod::Custom("paypal".to_string()));
                assert_eq!(response.method, PaymentMethod::Custom("paypal".to_string()));
            }
            _ => panic!("expected custom response"),
        }
    }

    #[tokio::test]
    async fn test_post_melt_quote_custom_derives_missing_method_from_route() {
        let canned_json = serde_json::json!({
            "quote": "test-melt-quote-id",
            "amount": 1000,
            "fee_reserve": 10,
            "state": "UNPAID",
            "expiry": 9999999,
            "request": "paypal://pay?id=123",
            "unit": "sat"
        })
        .to_string();

        let transport = MockTransport {
            post_response: Arc::new(Mutex::new(Some(canned_json))),
            ..Default::default()
        };
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);

        let response = client
            .post_melt_quote(MeltQuoteRequest::Custom(MeltQuoteCustomRequest {
                method: "paypal".to_string(),
                request: "paypal://pay?id=123".to_string(),
                unit: cdk_common::CurrencyUnit::Sat,
                amount: None,
                extra: serde_json::Value::Null,
            }))
            .await
            .expect("custom melt quote");

        match response {
            MeltQuoteCreateResponse::Custom((method, response)) => {
                assert_eq!(method, PaymentMethod::Custom("paypal".to_string()));
                assert_eq!(response.method, PaymentMethod::Custom("paypal".to_string()));
            }
            _ => panic!("expected custom response"),
        }
    }

    /// An LNURL service is not the mint the embedder chose to trust, and the
    /// invoice it returns is what the wallet melts to. On an unverified
    /// connection a MITM substitutes their own and is paid directly.
    #[tokio::test]
    async fn fetch_lnurl_pay_request_refuses_an_unverified_transport() {
        let mut transport = MockTransport::default();
        let get_urls = transport.get_urls.clone();
        let proxy = Url::parse("http://127.0.0.1:9050").expect("parse proxy url");
        transport
            .with_proxy(proxy, None, true)
            .expect("configure proxy");
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);

        let error = client
            .fetch_lnurl_pay_request("https://service.example.com/.well-known/lnurlp/alice")
            .await
            .expect_err("unverified connection should be refused");

        assert!(
            matches!(error, Error::UnverifiedTlsEndpoint { .. }),
            "unexpected error: {error:?}"
        );
        assert!(
            get_urls.lock().expect("lock").is_empty(),
            "must be refused before the transport"
        );
    }

    #[tokio::test]
    async fn fetch_lnurl_invoice_refuses_an_unverified_transport() {
        let mut transport = MockTransport::default();
        let get_urls = transport.get_urls.clone();
        let proxy = Url::parse("http://127.0.0.1:9050").expect("parse proxy url");
        transport
            .with_proxy(proxy, None, true)
            .expect("configure proxy");
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);

        let error = client
            .fetch_lnurl_invoice("https://service.example.com/callback?amount=1000")
            .await
            .expect_err("unverified connection should be refused");

        assert!(
            matches!(error, Error::UnverifiedTlsEndpoint { .. }),
            "unexpected error: {error:?}"
        );
        assert!(
            get_urls.lock().expect("lock").is_empty(),
            "must be refused before the transport"
        );
    }

    #[tokio::test]
    async fn test_fetch_lnurl_invoice_rejects_loopback_url_before_transport() {
        let transport = MockTransport::default();
        let get_urls = transport.get_urls.clone();
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("parse url");
        let client = HttpClient::with_transport(mint_url, transport, None);

        let result = client
            .fetch_lnurl_invoice("http://127.0.0.1:8332/?amount=1000")
            .await;

        assert!(
            result.is_err(),
            "fetch_lnurl_invoice must reject loopback URLs to prevent SSRF"
        );
        assert!(
            get_urls.lock().expect("lock").is_empty(),
            "invalid LNURL callback must be rejected before transport"
        );
    }

    /// On a blind-auth-protected NUT-19 endpoint, if the first request's
    /// response is lost after the mint consumes BAT #1 and caches the response,
    /// the replay with BAT #1 gets `BlindAuthFailed` (31002).
    /// `retriable_http_request` must acquire and sign one fresh v3 BAT over the
    /// exact same payload and recover the cached response.
    #[tokio::test]
    async fn retriable_request_refreshes_v3_bat_after_lost_response_blind_auth_failed() {
        use std::collections::HashMap;

        use cdk_common::database::WalletDatabase;
        use cdk_common::error::ErrorResponse;
        use cdk_common::nuts::nut01::BlsG1PublicKey;
        use cdk_common::nuts::nut22::AuthorizedRequest;
        use cdk_common::nuts::{CurrencyUnit, Id, Proof, State};
        use cdk_common::secret::Secret;
        use cdk_common::wallet::ProofInfo;
        use cdk_common::{Amount, AuthRequired, Method, ProtectedEndpoint, RoutePath};

        #[derive(Clone, Debug, Default)]
        struct AuthCaptureTransport {
            responses: Arc<Mutex<VecDeque<Result<RawResponse, HttpError>>>>,
            captured_auths: Arc<Mutex<Vec<Option<AuthToken>>>>,
        }

        #[async_trait]
        impl Transport for AuthCaptureTransport {
            fn with_proxy(
                &mut self,
                _proxy: Url,
                _host_matcher: Option<&str>,
                _accept_invalid_certs: bool,
            ) -> Result<(), HttpError> {
                Ok(())
            }

            async fn http_get(
                &self,
                _url: Url,
                _auth: Option<AuthToken>,
            ) -> Result<RawResponse, HttpError> {
                unreachable!()
            }

            async fn http_post<P>(
                &self,
                _url: Url,
                auth: Option<AuthToken>,
                _payload: &P,
            ) -> Result<RawResponse, HttpError>
            where
                P: Serialize + ?Sized + Send + Sync,
            {
                self.captured_auths.lock().expect("lock").push(auth);
                self.responses
                    .lock()
                    .expect("lock")
                    .pop_front()
                    .expect("queued response")
            }
        }

        let mint_url = MintUrl::from_str("https://mint.example.com").expect("mint url");
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
        let make_v3_bat = |label: &[u8]| {
            let (secret, spend_key) = Secret::generate_v3();
            let mut proof = Proof::new(
                Amount::from(1),
                Id::from_str("020000000000000000000000000000000000000000000000000000000000000001")
                    .unwrap(),
                secret,
                BlsG1PublicKey::hash_to_curve(label),
            );
            proof.spend_info = Some(cdk_common::nut00::SpendInfo::bearer(spend_key));
            ProofInfo::new(proof, mint_url.clone(), State::Unspent, CurrencyUnit::Auth).unwrap()
        };
        localstore
            .update_proofs(vec![make_v3_bat(b"bat-1"), make_v3_bat(b"bat-2")], vec![])
            .await
            .unwrap();

        let mut protected = HashMap::new();
        protected.insert(
            ProtectedEndpoint::new(Method::Post, RoutePath::Swap),
            AuthRequired::Blind,
        );
        let auth_wallet = AuthWallet::new(
            mint_url.clone(),
            None,
            localstore,
            Arc::new(crate::wallet::MintMetadataCache::new(mint_url.clone())),
            protected,
            None,
        );

        let spent_bat_body = serde_json::to_vec(&ErrorResponse::from(Error::BlindAuthFailed))
            .expect("serialize error");
        let transport = AuthCaptureTransport {
            responses: Arc::new(Mutex::new(VecDeque::from([
                // 1. Original attempt: mint consumes v3 BAT #1 & caches response, network drops reply.
                Err(HttpError::Connection("connection reset".to_string())),
                // 2. Retry with v3 BAT #1: mint rejects already-spent v3 BAT with BlindAuthFailed (31002).
                Ok(RawResponse::new(400, spent_bat_body)),
                // 3. Retry with fresh v3 BAT #2: mint returns cached swap response.
                Ok(RawResponse::new(200, br#"{"ok":true}"#.to_vec())),
            ]))),
            captured_auths: Arc::new(Mutex::new(Vec::new())),
        };
        let captured_auths = transport.captured_auths.clone();

        let client = HttpClient::with_transport(mint_url.clone(), transport, Some(auth_wallet));
        *client.cache_support.write().expect("cache lock") = (
            10,
            HashSet::from([(nut19::Method::Post, nut19::Path::Swap)]),
        );

        let initial_auth = client
            .get_auth_token(Method::Post, RoutePath::Swap)
            .await
            .expect("first BAT");
        let payload = serde_json::json!({"inputs": [], "outputs": []});
        let response: serde_json::Value = client
            .retriable_http_request(
                nut19::Method::Post,
                nut19::Path::Swap,
                initial_auth,
                &payload,
            )
            .await
            .expect("lost-response replay with fresh BAT must recover cached response");
        assert_eq!(response, serde_json::json!({"ok": true}));

        {
            let sent = captured_auths.lock().expect("lock");
            assert_eq!(sent.len(), 3);
            let expected_req = AuthorizedRequest::new(
                "POST",
                "/v1/swap",
                &serde_json::to_vec(&payload).expect("payload bytes"),
            );
            // Attempt 1 and 2 carried BAT #1; attempt 3 carried a distinct, validly signed v3 BAT #2.
            let bat1 = match &sent[0] {
                Some(AuthToken::BlindAuth(b)) => b,
                other => panic!("expected blind auth #1, got {other:?}"),
            };
            let bat1_retry = match &sent[1] {
                Some(AuthToken::BlindAuth(b)) => b,
                other => panic!("expected blind auth #1 retry, got {other:?}"),
            };
            let bat2 = match &sent[2] {
                Some(AuthToken::BlindAuth(b)) => b,
                other => panic!("expected blind auth #2, got {other:?}"),
            };
            assert_eq!(bat1.auth_proof.secret, bat1_retry.auth_proof.secret);
            assert_ne!(bat1.auth_proof.secret, bat2.auth_proof.secret);
            bat1.auth_proof
                .verify_request(&expected_req)
                .expect("BAT #1 witness verifies");
            bat2.auth_proof
                .verify_request(&expected_req)
                .expect("fresh BAT #2 witness verifies over exact same request");
        }

        // Contrast (R2-4): if the retry reaches the mint and the SWAP INPUT is
        // already spent (`TokenAlreadySpent`, 11001), do NOT consume a spare BAT.
        let localstore2 = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
        localstore2
            .update_proofs(vec![make_v3_bat(b"bat-3"), make_v3_bat(b"bat-4")], vec![])
            .await
            .unwrap();
        let mut protected2 = HashMap::new();
        protected2.insert(
            ProtectedEndpoint::new(Method::Post, RoutePath::Swap),
            AuthRequired::Blind,
        );
        let auth_wallet2 = AuthWallet::new(
            MintUrl::from_str("https://mint.example.com").expect("mint url"),
            None,
            localstore2,
            Arc::new(crate::wallet::MintMetadataCache::new(
                MintUrl::from_str("https://mint.example.com").expect("mint url"),
            )),
            protected2,
            None,
        );
        let spent_input_body = serde_json::to_vec(&ErrorResponse::from(Error::TokenAlreadySpent))
            .expect("serialize error");
        let transport2 = AuthCaptureTransport {
            responses: Arc::new(Mutex::new(VecDeque::from([
                Err(HttpError::Connection("connect refused".to_string())),
                Ok(RawResponse::new(400, spent_input_body)),
            ]))),
            captured_auths: Arc::new(Mutex::new(Vec::new())),
        };
        let captured2 = transport2.captured_auths.clone();
        let client2 = HttpClient::with_transport(
            MintUrl::from_str("https://mint.example.com").expect("mint url"),
            transport2,
            Some(auth_wallet2.clone()),
        );
        *client2.cache_support.write().expect("cache lock") = (
            10,
            HashSet::from([(nut19::Method::Post, nut19::Path::Swap)]),
        );
        let initial_auth2 = client2
            .get_auth_token(Method::Post, RoutePath::Swap)
            .await
            .expect("first BAT");
        let err = client2
            .retriable_http_request::<_, serde_json::Value>(
                nut19::Method::Post,
                nut19::Path::Swap,
                initial_auth2,
                &payload,
            )
            .await
            .expect_err("spent swap input must fail immediately");
        assert!(matches!(err, Error::TokenAlreadySpent), "{err:?}");
        assert_eq!(captured2.lock().expect("lock").len(), 2);
        assert_eq!(
            auth_wallet2.total_blind_auth_balance().await.unwrap(),
            Amount::from(1),
            "spare BAT must remain unspent when swap input is already spent"
        );

        // Contrast (R3-3): for legacy pre-v3 BATs, `BlindAuthFailed` (31002)
        // is a general auth failure and must NOT consume a spare BAT on retry.
        let localstore3 = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
        let make_v1_bat = |secret_str: &str| {
            let proof = Proof::new(
                Amount::from(1),
                Id::from_str("009a1f293253e41e").unwrap(),
                Secret::new(secret_str),
                crate::nuts::SecretKey::generate().public_key(),
            );
            ProofInfo::new(proof, mint_url.clone(), State::Unspent, CurrencyUnit::Auth).unwrap()
        };
        localstore3
            .update_proofs(
                vec![make_v1_bat("v1-bat-1"), make_v1_bat("v1-bat-2")],
                vec![],
            )
            .await
            .unwrap();
        let mut protected3 = HashMap::new();
        protected3.insert(
            ProtectedEndpoint::new(Method::Post, RoutePath::Swap),
            AuthRequired::Blind,
        );
        let auth_wallet3 = AuthWallet::new(
            mint_url.clone(),
            None,
            localstore3,
            Arc::new(crate::wallet::MintMetadataCache::new(mint_url.clone())),
            protected3,
            None,
        );
        let blind_auth_failed_body =
            serde_json::to_vec(&ErrorResponse::from(Error::BlindAuthFailed))
                .expect("serialize error");
        let transport3 = AuthCaptureTransport {
            responses: Arc::new(Mutex::new(VecDeque::from([
                Err(HttpError::Connection("connect refused".to_string())),
                Ok(RawResponse::new(400, blind_auth_failed_body)),
            ]))),
            captured_auths: Arc::new(Mutex::new(Vec::new())),
        };
        let captured3 = transport3.captured_auths.clone();
        let client3 = HttpClient::with_transport(mint_url, transport3, Some(auth_wallet3.clone()));
        *client3.cache_support.write().expect("cache lock") = (
            10,
            HashSet::from([(nut19::Method::Post, nut19::Path::Swap)]),
        );
        let initial_auth3 = client3
            .get_auth_token(Method::Post, RoutePath::Swap)
            .await
            .expect("first v1 BAT");
        let err3 = client3
            .retriable_http_request::<_, serde_json::Value>(
                nut19::Method::Post,
                nut19::Path::Swap,
                initial_auth3,
                &payload,
            )
            .await
            .expect_err("legacy pre-v3 BlindAuthFailed must not spend spare BAT");
        assert!(matches!(err3, Error::BlindAuthFailed), "{err3:?}");
        assert_eq!(captured3.lock().expect("lock").len(), 2);
        assert_eq!(
            auth_wallet3.total_blind_auth_balance().await.unwrap(),
            Amount::from(1),
            "spare pre-v3 BAT must remain unspent on BlindAuthFailed"
        );
    }
}
