//! Generic handlers for custom payment methods
//!
//! These handlers work for ANY custom payment method without requiring
//! method-specific validation or request parsing.
//!
//! Special handling for bolt11 and bolt12:
//! When the method parameter is "bolt11" or "bolt12", these handlers use the
//! specific Bolt11/Bolt12 request/response types instead of the generic custom types.

use axum::extract::{FromRequestParts, Json, Path, State};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use cdk::mint::{MintServer, QuoteId};
use cdk::nuts::nut00::KnownMethod;
use cdk::nuts::nut21::{Method, ProtectedEndpoint, RoutePath};
use cdk::nuts::{
    BatchCheckMintQuoteRequest, BatchMintRequest, MeltOnchainRequest, MeltQuoteBolt11Request,
    MeltQuoteBolt12Request, MeltQuoteCustomRequest, MeltQuoteOnchainRequest,
    MintQuoteBolt11Request, MintQuoteBolt11Response, MintQuoteBolt12Request,
    MintQuoteBolt12Response, MintQuoteCustomRequest, MintQuoteOnchainRequest,
    MintQuoteOnchainResponse, MintRequest, PaymentMethod,
};
use cdk::{MeltQuoteCreateResponse, MeltQuoteRequest, MeltQuoteResponse};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::instrument;

use crate::auth::AuthHeader;
use crate::cache::CacheLookup;
use crate::router_handlers::{into_response, uncached_error};
use crate::MintState;

const PREFER_HEADER_KEY: &str = "Prefer";

/// Header extractor for the Prefer header
///
/// This extractor checks for the `Prefer: respond-async` header
/// to determine if the client wants asynchronous processing
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreferHeader {
    pub respond_async: bool,
}

impl<S> FromRequestParts<S> for PreferHeader
where
    S: Send + Sync,
{
    type Rejection = (StatusCode, String);

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> anyhow::Result<Self, Self::Rejection> {
        // Check for Prefer header
        if let Some(prefer_value) = parts.headers.get(PREFER_HEADER_KEY) {
            let value = prefer_value.to_str().map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    "Invalid Prefer header value".to_string(),
                )
            })?;

            // Check if it contains "respond-async"
            let respond_async = value.to_lowercase().contains("respond-async");

            return Ok(PreferHeader { respond_async });
        }

        // No Prefer header found - default to synchronous processing
        Ok(PreferHeader {
            respond_async: false,
        })
    }
}

/// Serialize a `MeltQuoteResponse` into an HTTP JSON response that carries the
/// per-variant payload shape rather than the enum tag.
fn melt_quote_response_to_json_bytes(
    response: &MeltQuoteResponse<QuoteId>,
) -> Result<Vec<u8>, serde_json::Error> {
    match response {
        MeltQuoteResponse::Bolt11(r) => serde_json::to_vec(r),
        MeltQuoteResponse::Bolt12(r) => serde_json::to_vec(r),
        MeltQuoteResponse::Onchain(r) => serde_json::to_vec(r),
        MeltQuoteResponse::Custom((_, r)) => serde_json::to_vec(r),
    }
}

fn melt_quote_response_to_json(response: MeltQuoteResponse<QuoteId>) -> Response {
    match response {
        MeltQuoteResponse::Bolt11(r) => Json(r).into_response(),
        MeltQuoteResponse::Bolt12(r) => Json(r).into_response(),
        MeltQuoteResponse::Onchain(r) => Json(r).into_response(),
        MeltQuoteResponse::Custom((_, r)) => Json(r).into_response(),
    }
}

/// Serialize a `MeltQuoteCreateResponse` into an HTTP JSON response that
/// carries the per-variant payload shape rather than the enum tag.
fn melt_quote_create_response_to_json(response: MeltQuoteCreateResponse<QuoteId>) -> Response {
    match response {
        MeltQuoteCreateResponse::Bolt11(r) => Json(r).into_response(),
        MeltQuoteCreateResponse::Bolt12(r) => Json(r).into_response(),
        MeltQuoteCreateResponse::Onchain(r) => Json(r).into_response(),
        MeltQuoteCreateResponse::Custom((_, r)) => Json(r).into_response(),
    }
}

/// Generic handler for custom payment method mint quotes
///
/// This handler works for ANY custom payment method (e.g., paypal, venmo, cashapp, bolt11, bolt12).
/// For bolt11/bolt12, it handles the specific request/response types.
/// For other methods, it passes the request data directly to the payment processor.
#[instrument(skip_all, fields(method = ?method))]
pub async fn post_mint_custom_quote(
    auth: AuthHeader,
    State(state): State<MintState>,
    Path(method): Path<String>,
    Json(payload): Json<Value>,
) -> Result<Response, Response> {
    let payment_method = PaymentMethod::from(method.as_str());

    state
        .mint
        .verify_auth(
            auth.into(),
            &ProtectedEndpoint::new(
                Method::Post,
                RoutePath::MintQuote(payment_method.to_string()),
            ),
        )
        .await
        .map_err(into_response)?;

    match &payment_method {
        PaymentMethod::Known(KnownMethod::Bolt11) => {
            let bolt11_request: MintQuoteBolt11Request =
                serde_json::from_value(payload).map_err(|e| {
                    tracing::error!("Failed to parse bolt11 request: {}", e);
                    into_response(cdk::Error::InvalidPaymentMethod)
                })?;

            let quote = state
                .mint
                .post_mint_quote(bolt11_request.into())
                .await
                .map_err(into_response)?;

            let response: MintQuoteBolt11Response<QuoteId> =
                quote.try_into().map_err(into_response)?;
            Ok(Json(response).into_response())
        }
        PaymentMethod::Known(KnownMethod::Bolt12) => {
            if payload.get("pubkey").is_none_or(|v| v.is_null()) {
                return Err(into_response(cdk::Error::PubkeyRequired));
            }
            let bolt12_request: MintQuoteBolt12Request =
                serde_json::from_value(payload).map_err(|e| {
                    tracing::error!("Failed to parse bolt12 request: {}", e);
                    into_response(cdk::Error::InvalidPaymentMethod)
                })?;

            let quote = state
                .mint
                .post_mint_quote(bolt12_request.into())
                .await
                .map_err(into_response)?;

            let response: MintQuoteBolt12Response<QuoteId> =
                quote.try_into().map_err(into_response)?;
            Ok(Json(response).into_response())
        }
        PaymentMethod::Known(KnownMethod::Onchain) => {
            let onchain_request: MintQuoteOnchainRequest = serde_json::from_value(payload)
                .map_err(|e| {
                    tracing::error!("Failed to parse onchain request: {}", e);
                    if e.to_string().contains("missing field `pubkey`") {
                        into_response(cdk::Error::PubkeyRequired)
                    } else {
                        into_response(cdk::Error::InvalidPaymentMethod)
                    }
                })?;

            let quote = state
                .mint
                .post_mint_quote(onchain_request.into())
                .await
                .map_err(into_response)?;

            let response: MintQuoteOnchainResponse<QuoteId> =
                MintQuoteOnchainResponse::try_from(quote).map_err(into_response)?;
            Ok(Json(response).into_response())
        }
        PaymentMethod::Custom(_) => {
            let custom_request: MintQuoteCustomRequest =
                serde_json::from_value(payload).map_err(|e| {
                    tracing::error!("Failed to parse custom request: {}", e);
                    into_response(cdk::Error::InvalidPaymentMethod)
                })?;

            let quote_request = cdk::mint::MintQuoteRequest::Custom {
                method: payment_method,
                request: custom_request,
            };

            let response = state
                .mint
                .post_mint_quote(quote_request)
                .await
                .map_err(into_response)?;

            match response {
                cdk::mint::MintQuoteResponse::Custom { response, .. } => {
                    Ok(Json(response).into_response())
                }
                _ => Err(into_response(cdk::Error::InvalidPaymentMethod)),
            }
        }
    }
}

/// Get custom payment method mint quote status
#[instrument(skip_all, fields(method = ?method, quote_id = ?quote_id))]
pub async fn get_check_mint_custom_quote(
    auth: AuthHeader,
    State(state): State<MintState>,
    Path((method, quote_id)): Path<(String, QuoteId)>,
) -> Result<Response, Response> {
    let payment_method = PaymentMethod::from(method.as_str());

    state
        .mint
        .verify_auth(
            auth.into(),
            &ProtectedEndpoint::new(
                Method::Get,
                RoutePath::MintQuote(payment_method.to_string()),
            ),
        )
        .await
        .map_err(into_response)?;

    let quote_response = state
        .mint
        .get_mint_quote_status(&payment_method, &quote_id)
        .await
        .map_err(into_response)?;

    match &payment_method {
        PaymentMethod::Known(KnownMethod::Bolt11) => {
            let response: MintQuoteBolt11Response<QuoteId> =
                MintQuoteBolt11Response::try_from(quote_response).map_err(into_response)?;
            Ok(Json(response).into_response())
        }
        PaymentMethod::Known(KnownMethod::Bolt12) => {
            let response: MintQuoteBolt12Response<QuoteId> =
                MintQuoteBolt12Response::try_from(quote_response).map_err(into_response)?;
            Ok(Json(response).into_response())
        }
        PaymentMethod::Known(KnownMethod::Onchain) => {
            let response: MintQuoteOnchainResponse<QuoteId> =
                MintQuoteOnchainResponse::try_from(quote_response).map_err(into_response)?;
            Ok(Json(response).into_response())
        }
        PaymentMethod::Custom(_) => match quote_response {
            cdk::mint::MintQuoteResponse::Custom { response, .. } => {
                Ok(Json(response).into_response())
            }
            _ => Err(into_response(cdk::Error::InvalidPaymentMethod)),
        },
    }
}

/// Batch check mint quote status (NUT-29)
///
/// Runs the mint's batch bounds before the status call that follows, so an
/// oversized batch is rejected before any per-quote database work.
#[instrument(skip_all, fields(method = ?method))]
pub async fn post_batch_check_mint_quote(
    auth: AuthHeader,
    State(state): State<MintState>,
    Path(method): Path<String>,
    Json(payload): Json<BatchCheckMintQuoteRequest<QuoteId>>,
) -> Result<Response, Response> {
    let payment_method = PaymentMethod::from(method.as_str());

    state
        .mint
        .verify_auth(
            auth.into(),
            &ProtectedEndpoint::new(
                Method::Post,
                RoutePath::MintQuote(payment_method.to_string()),
            ),
        )
        .await
        .map_err(into_response)?;

    let responses = state
        .mint
        .post_batch_check_mint_quote_status(&payment_method, payload)
        .await
        .map_err(into_response)?;

    match &payment_method {
        PaymentMethod::Known(KnownMethod::Bolt11) => {
            let responses: Vec<MintQuoteBolt11Response<QuoteId>> = responses
                .into_iter()
                .map(MintQuoteBolt11Response::try_from)
                .collect::<Result<Vec<_>, _>>()
                .map_err(into_response)?;
            Ok(Json(responses).into_response())
        }
        PaymentMethod::Known(KnownMethod::Bolt12) => {
            let responses: Vec<MintQuoteBolt12Response<QuoteId>> = responses
                .into_iter()
                .map(MintQuoteBolt12Response::try_from)
                .collect::<Result<Vec<_>, _>>()
                .map_err(into_response)?;
            Ok(Json(responses).into_response())
        }
        PaymentMethod::Known(KnownMethod::Onchain) => {
            let responses: Vec<MintQuoteOnchainResponse<QuoteId>> = responses
                .into_iter()
                .map(MintQuoteOnchainResponse::try_from)
                .collect::<Result<Vec<_>, _>>()
                .map_err(into_response)?;
            Ok(Json(responses).into_response())
        }
        PaymentMethod::Custom(_) => {
            let responses: Vec<cdk::nuts::MintQuoteCustomResponse<QuoteId>> = responses
                .into_iter()
                .map(|r| match r {
                    cdk::mint::MintQuoteResponse::Custom { response, .. } => Ok(response),
                    _ => Err(cdk::Error::InvalidPaymentMethod),
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(into_response)?;
            Ok(Json(responses).into_response())
        }
    }
}

/// Request a melt quote for custom payment method
#[instrument(skip_all, fields(method = ?method))]
pub async fn post_melt_custom_quote(
    auth: AuthHeader,
    State(state): State<MintState>,
    Path(method): Path<String>,
    Json(payload): Json<Value>,
) -> Result<Response, Response> {
    let payment_method = PaymentMethod::from(method.as_str());

    state
        .mint
        .verify_auth(
            auth.into(),
            &ProtectedEndpoint::new(
                Method::Post,
                RoutePath::MeltQuote(payment_method.to_string()),
            ),
        )
        .await
        .map_err(into_response)?;

    let response = state
        .mint
        .post_melt_quote(
            &payment_method,
            parse_melt_quote_payload(&payment_method, payload)?,
        )
        .await
        .map_err(into_response)?;

    Ok(melt_quote_create_response_to_json(response))
}

/// Picks the request type the route's method implies, since a melt quote body
/// is only self-describing for a custom method.
#[allow(clippy::result_large_err)]
fn parse_melt_quote_payload(
    method: &PaymentMethod,
    payload: Value,
) -> Result<MeltQuoteRequest, Response> {
    let method_name = method.as_str();
    match method {
        PaymentMethod::Known(KnownMethod::Bolt11) => {
            parse_melt_quote_body::<MeltQuoteBolt11Request>(method_name, payload).map(Into::into)
        }
        PaymentMethod::Known(KnownMethod::Bolt12) => {
            parse_melt_quote_body::<MeltQuoteBolt12Request>(method_name, payload).map(Into::into)
        }
        PaymentMethod::Known(KnownMethod::Onchain) => {
            parse_melt_quote_body::<MeltQuoteOnchainRequest>(method_name, payload).map(Into::into)
        }
        PaymentMethod::Custom(_) => {
            parse_melt_quote_body::<MeltQuoteCustomRequest>(method_name, payload).map(Into::into)
        }
    }
}

#[allow(clippy::result_large_err)]
fn parse_melt_quote_body<T>(method: &str, payload: Value) -> Result<T, Response>
where
    T: DeserializeOwned,
{
    serde_json::from_value(payload).map_err(|err| {
        tracing::error!(method = %method, "failed to parse melt quote request body: {err}");
        into_response(cdk::Error::InvalidPaymentMethod)
    })
}

/// Get custom payment method melt quote status
#[instrument(skip_all, fields(method = ?method, quote_id = ?quote_id))]
pub async fn get_check_melt_custom_quote(
    auth: AuthHeader,
    State(state): State<MintState>,
    Path((method, quote_id)): Path<(String, QuoteId)>,
) -> Result<Response, Response> {
    let payment_method = PaymentMethod::from(method.as_str());

    state
        .mint
        .verify_auth(
            auth.into(),
            &ProtectedEndpoint::new(
                Method::Get,
                RoutePath::MeltQuote(payment_method.to_string()),
            ),
        )
        .await
        .map_err(into_response)?;

    let quote = state
        .mint
        .get_melt_quote_status(&payment_method, &quote_id)
        .await
        .map_err(into_response)?;

    Ok(melt_quote_response_to_json(quote))
}

/// Answers either with the pending response or with the settled one, a choice
/// only this transport can make: the `Prefer` header is an HTTP concern the
/// request body does not carry.
async fn process_melt_request(
    prefer: PreferHeader,
    state: &MintState,
    method: &PaymentMethod,
    payload: cdk::nuts::MeltRequest<QuoteId>,
) -> Result<MeltQuoteResponse<QuoteId>, cdk::Error> {
    let respond_async = prefer.respond_async || payload.is_prefer_async();
    let pending = state.mint.post_melt(method, payload).await?;

    if respond_async || pending.requires_async_response() {
        Ok(pending.into_pending_response())
    } else {
        pending.await
    }
}

// ============================================================================
// CACHED HANDLERS FOR NUT-19 SUPPORT
// ============================================================================

/// Cached version of post_mint_custom for NUT-19 caching support
///
/// The payment method is part of the cache key, so both authentication and the
/// mint's own scoping check can run behind the cache lookup: a replay of an
/// already-cached mint does not consume a new BAT, while a quote created for
/// another method keys elsewhere and cannot reach this entry.
#[instrument(skip_all, fields(method = ?method, quote_id = ?payload.quote))]
pub async fn cache_post_mint_custom(
    auth: AuthHeader,
    state: State<MintState>,
    method: Path<String>,
    payload: Json<MintRequest<QuoteId>>,
) -> Result<Response, Response> {
    let State(mint_state) = state;
    let payment_method = PaymentMethod::from(method.0.as_str());
    let payload = payload.0;

    let cache_key = mint_state
        .cache
        .calculate_key(&("mint", payment_method.as_str(), &payload));

    let lookup = match cache_key {
        Some(ref key) => mint_state.cache.lookup_raw(key).await,
        None => CacheLookup::Miss,
    };
    if let CacheLookup::Hit(cached_bytes) = lookup {
        return Ok(crate::router_handlers::json_bytes_response(cached_bytes));
    }
    let into_uncached_response = |err| uncached_error(&lookup, into_response(err));

    mint_state
        .mint
        .verify_auth(
            auth.into(),
            &ProtectedEndpoint::new(Method::Post, RoutePath::Mint(payment_method.to_string())),
        )
        .await
        .map_err(into_uncached_response)?;

    let result = mint_state
        .mint
        .post_mint(&payment_method, payload)
        .await
        .map_err(into_uncached_response)?;

    match cache_key {
        Some(cache_key) => match serde_json::to_vec(&result) {
            Ok(bytes) => {
                mint_state.cache.set_raw(cache_key, bytes.clone()).await;
                Ok(crate::router_handlers::json_bytes_response(bytes))
            }
            Err(err) => {
                tracing::warn!("Failed to serialize mint response for cache: {:?}", err);
                Ok(Json(result).into_response())
            }
        },
        None => Ok(Json(result).into_response()),
    }
}

/// Cached version of post_melt_custom for NUT-19 caching support
///
/// The cache key is computed from the parsed body and payment method alone,
/// never from the `Prefer` or auth headers, so retrying the same melt hits the
/// cache without consuming a new BAT and whichever way the client asked to be
/// answered.
#[instrument(skip_all, fields(method = ?method))]
pub async fn cache_post_melt_custom(
    auth: AuthHeader,
    prefer: PreferHeader,
    state: State<MintState>,
    method: Path<String>,
    payload: Json<Value>,
) -> Result<Response, Response> {
    let State(mint_state) = state;
    let payment_method = PaymentMethod::from(method.0.as_str());
    tracing::debug!(method = %payment_method, "melt request received");
    let parsed_payload = parse_melt_payload(&payment_method, payload.0)?;

    let cache_key =
        mint_state
            .cache
            .calculate_key(&("melt", payment_method.as_str(), &parsed_payload));

    let lookup = match cache_key {
        Some(ref key) => mint_state.cache.lookup_raw(key).await,
        None => CacheLookup::Miss,
    };
    if let CacheLookup::Hit(cached_bytes) = lookup {
        return Ok(crate::router_handlers::json_bytes_response(cached_bytes));
    }
    let into_uncached_response = |err| uncached_error(&lookup, into_response(err));

    mint_state
        .mint
        .verify_auth(
            auth.into(),
            &ProtectedEndpoint::new(Method::Post, RoutePath::Melt(payment_method.to_string())),
        )
        .await
        .map_err(into_uncached_response)?;

    let result = process_melt_request(prefer, &mint_state, &payment_method, parsed_payload)
        .await
        .map_err(into_uncached_response)?;

    match cache_key {
        Some(cache_key) => match melt_quote_response_to_json_bytes(&result) {
            Ok(bytes) => {
                mint_state.cache.set_raw(cache_key, bytes.clone()).await;
                Ok(crate::router_handlers::json_bytes_response(bytes))
            }
            Err(err) => {
                tracing::warn!("Failed to serialize melt response for cache: {:?}", err);
                Ok(melt_quote_response_to_json(result))
            }
        },
        None => Ok(melt_quote_response_to_json(result)),
    }
}

/// Reads the melt request body, which only the onchain method spells
/// differently.
#[allow(clippy::result_large_err)]
fn parse_melt_payload(
    method: &PaymentMethod,
    payload: Value,
) -> Result<cdk::nuts::MeltRequest<QuoteId>, Response> {
    if method.is_onchain() {
        let request: MeltOnchainRequest<QuoteId> =
            serde_json::from_value(payload).map_err(|e| {
                tracing::warn!(
                    method = %method,
                    "failed to parse onchain melt request body: {e}",
                );
                into_response(cdk::Error::InvalidPaymentRequest)
            })?;
        Ok(request.into())
    } else {
        serde_json::from_value(payload).map_err(|e| {
            tracing::warn!(
                method = %method,
                "failed to parse melt request body: {e}",
            );
            into_response(cdk::Error::InvalidPaymentRequest)
        })
    }
}

/// Cached version of post_batch_mint for NUT-19 caching support
///
/// The payment method is part of the cache key, so authentication, batch
/// bounds, and quote scoping can run behind the cache lookup: a replay of an
/// already-cached batch mint does not consume a new BAT, while a batch this
/// route should refuse keys elsewhere than one it already answered.
#[instrument(skip_all, fields(method = ?method))]
pub async fn cache_post_batch_mint(
    auth: AuthHeader,
    state: State<MintState>,
    method: Path<String>,
    payload: Json<BatchMintRequest<QuoteId>>,
) -> Result<Response, Response> {
    let State(mint_state) = state;
    let payment_method = PaymentMethod::from(method.0.as_str());
    let payload = payload.0;

    let cache_key =
        mint_state
            .cache
            .calculate_key(&("mint_batch", payment_method.as_str(), &payload));

    let lookup = match cache_key {
        Some(ref key) => mint_state.cache.lookup_raw(key).await,
        None => CacheLookup::Miss,
    };
    if let CacheLookup::Hit(cached_bytes) = lookup {
        return Ok(crate::router_handlers::json_bytes_response(cached_bytes));
    }
    let into_uncached_response = |err| uncached_error(&lookup, into_response(err));

    mint_state
        .mint
        .verify_auth(
            auth.into(),
            &ProtectedEndpoint::new(Method::Post, RoutePath::Mint(payment_method.to_string())),
        )
        .await
        .map_err(into_uncached_response)?;

    let result = mint_state
        .mint
        .post_batch_mint(&payment_method, payload)
        .await
        .map_err(into_uncached_response)?;

    match cache_key {
        Some(cache_key) => match serde_json::to_vec(&result) {
            Ok(bytes) => {
                mint_state.cache.set_raw(cache_key, bytes.clone()).await;
                Ok(crate::router_handlers::json_bytes_response(bytes))
            }
            Err(err) => {
                tracing::warn!(
                    "Failed to serialize batch mint response for cache: {:?}",
                    err
                );
                Ok(Json(result).into_response())
            }
        },
        None => Ok(Json(result).into_response()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;
    use std::time::Duration;

    use axum::http::{HeaderValue, Request, StatusCode};
    use bip39::Mnemonic;
    use cdk::mint::{MintBuilder, MintMeltLimits, MintQuoteResponse};
    use cdk::nuts::nut00::KnownMethod;
    use cdk::nuts::{BlindedMessage, CurrencyUnit, MintQuoteState, PaymentMethod, SecretKey};
    use cdk::types::{FeeReserve, QuoteTTL};
    use cdk::Amount;
    use cdk_fake_wallet::FakeWallet;

    use super::*;
    use crate::cache::{HttpCache, HttpCacheKey, HttpCacheStorage};
    use crate::ws::{WsConnectionLimiter, WsLimits};

    fn create_test_request(prefer_header: Option<&str>) -> Request<()> {
        let mut req = Request::builder()
            .method("POST")
            .uri("/test")
            .body(())
            .unwrap();

        if let Some(header_value) = prefer_header {
            req.headers_mut().insert(
                PREFER_HEADER_KEY,
                HeaderValue::from_str(header_value).unwrap(),
            );
        }

        req
    }

    fn create_test_request_with_bytes(bytes: &[u8]) -> Request<()> {
        let mut req = Request::builder()
            .method("POST")
            .uri("/test")
            .body(())
            .unwrap();

        req.headers_mut()
            .insert(PREFER_HEADER_KEY, HeaderValue::from_bytes(bytes).unwrap());

        req
    }

    async fn create_test_state() -> MintState {
        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(db.clone())
            .with_batch_minting(Some(10), Some(vec![KnownMethod::Bolt11.to_string()]));
        let fake = FakeWallet::new(
            FeeReserve {
                min_fee_reserve: 1.into(),
                percent_fee_reserve: 0.0,
            },
            HashMap::default(),
            HashSet::default(),
            0,
            CurrencyUnit::Sat,
        );
        builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Bolt11),
                MintMeltLimits::new(1, 10_000),
                Arc::new(fake),
            )
            .await
            .unwrap();

        let mnemonic = Mnemonic::generate(12).unwrap();
        let mint = builder
            .build_with_seed(db, &mnemonic.to_seed_normalized(""))
            .await
            .unwrap();
        mint.set_quote_ttl(QuoteTTL::new(10_000, 10_000))
            .await
            .unwrap();
        mint.start().await.unwrap();

        MintState {
            mint,
            cache: Arc::new(HttpCache::default()),
            ws_limiter: Arc::new(WsConnectionLimiter::new(WsLimits::default())),
        }
    }

    async fn create_test_state_with_custom_methods(methods: &[&str]) -> MintState {
        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(db.clone()).with_batch_minting(
            Some(10),
            Some(methods.iter().map(|method| method.to_string()).collect()),
        );

        let custom_methods = methods
            .iter()
            .map(|method| (method.to_string(), "{}".to_string()))
            .collect::<HashMap<_, _>>();

        for method in methods {
            let fake = FakeWallet::new(
                FeeReserve {
                    min_fee_reserve: 1.into(),
                    percent_fee_reserve: 0.0,
                },
                HashMap::default(),
                HashSet::default(),
                0,
                CurrencyUnit::Sat,
            )
            .with_custom_payment_methods(custom_methods.clone());

            builder
                .add_payment_processor(
                    CurrencyUnit::Sat,
                    PaymentMethod::Custom(method.to_string()),
                    MintMeltLimits::new(1, 10_000),
                    Arc::new(fake),
                )
                .await
                .unwrap();
        }

        let mnemonic = Mnemonic::generate(12).unwrap();
        let mint = builder
            .build_with_seed(db, &mnemonic.to_seed_normalized(""))
            .await
            .unwrap();
        mint.set_quote_ttl(QuoteTTL::new(10_000, 10_000))
            .await
            .unwrap();
        mint.start().await.unwrap();

        MintState {
            mint,
            cache: Arc::new(HttpCache::default()),
            ws_limiter: Arc::new(WsConnectionLimiter::new(WsLimits::default())),
        }
    }

    async fn create_custom_quote(state: &MintState, method: &str, amount: u64) -> QuoteId {
        let quote = state
            .mint
            .get_mint_quote(cdk::mint::MintQuoteRequest::Custom {
                method: PaymentMethod::Custom(method.to_string()),
                request: MintQuoteCustomRequest {
                    amount: Some(Amount::from(amount)),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                    extra: Value::Null,
                },
            })
            .await
            .unwrap();

        quote.quote().clone()
    }

    async fn create_paid_bolt11_quote(state: &MintState) -> QuoteId {
        let quote: MintQuoteBolt11Response<QuoteId> = state
            .mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(2u64),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        for _ in 0..100 {
            let check = state
                .mint
                .check_mint_quotes(std::slice::from_ref(&quote.quote), None)
                .await
                .unwrap();
            if let MintQuoteResponse::Bolt11(q) = &check[0] {
                if q.state == MintQuoteState::Paid {
                    return quote.quote;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        panic!("bolt11 quote was not paid by the fake wallet");
    }

    fn outputs_for_amount(state: &MintState, amount: u64) -> Vec<BlindedMessage> {
        let keyset_id = *state
            .mint
            .get_active_keysets()
            .get(&CurrencyUnit::Sat)
            .unwrap();

        vec![BlindedMessage::new(
            Amount::from(amount),
            keyset_id,
            SecretKey::generate().public_key(),
        )]
    }

    #[tokio::test]
    async fn test_prefer_header_respond_async() {
        let req = create_test_request(Some("respond-async"));
        let (mut parts, _) = req.into_parts();

        let result = PreferHeader::from_request_parts(&mut parts, &()).await;
        assert!(result.is_ok());
        assert!(result.unwrap().respond_async);
    }

    #[tokio::test]
    async fn test_prefer_header_respond_async_with_other_values() {
        let req = create_test_request(Some("respond-async; wait=10"));
        let (mut parts, _) = req.into_parts();

        let result = PreferHeader::from_request_parts(&mut parts, &()).await;
        assert!(result.is_ok());
        assert!(result.unwrap().respond_async);
    }

    #[tokio::test]
    async fn test_prefer_header_case_insensitive() {
        let req = create_test_request(Some("RESPOND-ASYNC"));
        let (mut parts, _) = req.into_parts();

        let result = PreferHeader::from_request_parts(&mut parts, &()).await;
        assert!(result.is_ok());
        assert!(result.unwrap().respond_async);
    }

    #[tokio::test]
    async fn test_prefer_header_no_respond_async() {
        let req = create_test_request(Some("wait=10"));
        let (mut parts, _) = req.into_parts();

        let result = PreferHeader::from_request_parts(&mut parts, &()).await;
        assert!(result.is_ok());
        assert!(!result.unwrap().respond_async);
    }

    #[tokio::test]
    async fn test_prefer_header_missing() {
        let req = create_test_request(None);
        let (mut parts, _) = req.into_parts();

        let result = PreferHeader::from_request_parts(&mut parts, &()).await;
        assert!(result.is_ok());
        assert!(!result.unwrap().respond_async);
    }

    #[tokio::test]
    async fn test_prefer_header_invalid_value() {
        let req = create_test_request_with_bytes(&[0xFF, 0xFE]);
        let (mut parts, _) = req.into_parts();

        let result = PreferHeader::from_request_parts(&mut parts, &()).await;
        assert!(result.is_err());
        let (status, message) = result.unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(message, "Invalid Prefer header value");
    }

    #[tokio::test]
    async fn test_prefer_header_empty_value() {
        let req = create_test_request(Some(""));
        let (mut parts, _) = req.into_parts();

        let result = PreferHeader::from_request_parts(&mut parts, &()).await;
        assert!(result.is_ok());
        assert!(!result.unwrap().respond_async);
    }

    /// Asserts a handler answered with exactly the NUT-00 body a given error
    /// renders to, so a test cannot pass on the wrong error.
    async fn assert_error_response(response: Response, expected: cdk::Error) {
        let expected = into_response(expected);

        assert_eq!(response.status(), expected.status());
        let expected_body = axum::body::to_bytes(expected.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body, expected_body);
    }

    #[tokio::test]
    async fn cache_post_mint_custom_rejects_cached_url_method_quote_method_mismatch() {
        let state = create_test_state().await;
        let quote_id = create_paid_bolt11_quote(&state).await;
        let mint_request = MintRequest {
            quote: quote_id,
            outputs: outputs_for_amount(&state, 2),
            signature: None,
        };

        let result = cache_post_mint_custom(
            AuthHeader::None,
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(mint_request.clone()),
        )
        .await;
        assert!(result.is_ok(), "bolt11 mint should populate the cache");

        let result = cache_post_mint_custom(
            AuthHeader::None,
            State(state),
            Path("bolt12".to_string()),
            Json(mint_request),
        )
        .await;

        assert_error_response(
            result.expect_err("cache_post_mint_custom must reject cross-method cached mint"),
            cdk::Error::InvalidPaymentMethod,
        )
        .await;
    }

    #[tokio::test]
    async fn cache_post_batch_mint_rejects_cached_url_method_quote_method_mismatch() {
        let state = create_test_state().await;
        let quote_id = create_paid_bolt11_quote(&state).await;
        let batch_request = BatchMintRequest {
            quotes: vec![quote_id],
            quote_amounts: None,
            outputs: outputs_for_amount(&state, 2),
            signatures: None,
        };

        let result = cache_post_batch_mint(
            AuthHeader::None,
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(batch_request.clone()),
        )
        .await;
        assert!(
            result.is_ok(),
            "bolt11 batch mint should populate the cache"
        );

        let result = cache_post_batch_mint(
            AuthHeader::None,
            State(state),
            Path("bolt12".to_string()),
            Json(batch_request),
        )
        .await;

        assert_error_response(
            result.expect_err("cache_post_batch_mint must reject cross-method cached mint"),
            cdk::Error::InvalidPaymentMethod,
        )
        .await;
    }

    #[tokio::test]
    async fn batch_routes_reject_invalid_bounds_before_loading_quotes() {
        let state = create_test_state().await;
        // These IDs do not exist. Any premature quote lookup would return UnknownQuote.
        let duplicate_id = QuoteId::new();
        for (quotes, expected) in [
            (
                vec![duplicate_id.clone(), duplicate_id],
                cdk::Error::DuplicateQuoteIds,
            ),
            (
                (0..11).map(|_| QuoteId::new()).collect(),
                cdk::Error::BatchSizeExceeded {
                    actual: 11,
                    max: 10,
                },
            ),
        ] {
            let status_error = post_batch_check_mint_quote(
                AuthHeader::None,
                State(state.clone()),
                Path("bolt11".to_string()),
                Json(BatchCheckMintQuoteRequest {
                    quotes: quotes.clone(),
                }),
            )
            .await
            .unwrap_err();
            let mint_error = cache_post_batch_mint(
                AuthHeader::None,
                State(state.clone()),
                Path("bolt11".to_string()),
                Json(BatchMintRequest {
                    quotes,
                    outputs: vec![],
                    quote_amounts: None,
                    signatures: None,
                }),
            )
            .await
            .unwrap_err();

            let expected = into_response(expected);
            let expected_status = expected.status();
            let expected_body = axum::body::to_bytes(expected.into_body(), usize::MAX)
                .await
                .unwrap();
            for response in [status_error, mint_error] {
                assert_eq!(response.status(), expected_status);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                assert_eq!(body, expected_body);
            }
        }
    }

    #[tokio::test]
    async fn batch_status_accepts_configured_limit() {
        let state = create_test_state().await;
        let mut quotes = Vec::new();
        for _ in 0..10 {
            quotes.push(create_paid_bolt11_quote(&state).await);
        }
        let response = post_batch_check_mint_quote(
            AuthHeader::None,
            State(state),
            Path("bolt11".to_string()),
            Json(BatchCheckMintQuoteRequest { quotes }),
        )
        .await
        .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let quotes: Vec<MintQuoteBolt11Response<QuoteId>> = serde_json::from_slice(&body).unwrap();
        assert_eq!(quotes.len(), 10);
    }

    #[tokio::test]
    async fn post_batch_check_mint_quote_rejects_url_method_quote_method_mismatch() {
        let state = create_test_state_with_custom_methods(&["paypal", "venmo"]).await;
        let quote_id = create_custom_quote(&state, "venmo", 2).await;

        let result = post_batch_check_mint_quote(
            AuthHeader::None,
            State(state),
            Path("paypal".to_string()),
            Json(BatchCheckMintQuoteRequest {
                quotes: vec![quote_id],
            }),
        )
        .await;

        assert!(
            result.is_err(),
            "post_batch_check_mint_quote must reject cross-method quote checks"
        );
    }

    #[tokio::test]
    async fn post_melt_custom_quote_rejects_url_method_request_body_mismatch() {
        let state = create_test_state_with_custom_methods(&["paypal", "venmo"]).await;

        let payload = serde_json::to_value(MeltQuoteCustomRequest {
            method: "venmo".to_string(),
            request: "test-payment-request".to_string(),
            unit: CurrencyUnit::Sat,
            amount: None,
            extra: Value::Null,
        })
        .unwrap();

        let result = post_melt_custom_quote(
            AuthHeader::None,
            State(state.clone()),
            Path("paypal".to_string()),
            Json(payload),
        )
        .await;

        assert!(
            result.is_err(),
            "post_melt_custom_quote must reject cross-method quote creation"
        );

        let venmo_quote_created = state
            .mint
            .melt_quotes()
            .await
            .unwrap()
            .into_iter()
            .any(|quote| quote.payment_method == PaymentMethod::Custom("venmo".to_string()));

        assert!(
            !venmo_quote_created,
            "request to the paypal melt-quote endpoint must not create a venmo-method quote"
        );
    }

    #[tokio::test]
    async fn post_melt_custom_quote_accepts_normalized_method_match() {
        let state = create_test_state_with_custom_methods(&["paypal"]).await;

        let payload = serde_json::to_value(MeltQuoteCustomRequest {
            method: "PayPal".to_string(),
            request: "test-payment-request".to_string(),
            unit: CurrencyUnit::Sat,
            amount: None,
            extra: Value::Null,
        })
        .unwrap();

        let result = post_melt_custom_quote(
            AuthHeader::None,
            State(state.clone()),
            Path("paypal".to_string()),
            Json(payload),
        )
        .await;

        assert!(
            result.is_ok(),
            "post_melt_custom_quote must accept path/body methods that normalize to the same value"
        );

        let paypal_quote_created = state
            .mint
            .melt_quotes()
            .await
            .unwrap()
            .into_iter()
            .any(|quote| quote.payment_method == PaymentMethod::Custom("paypal".to_string()));

        assert!(
            paypal_quote_created,
            "mixed-case body method should create a quote under the normalized payment method"
        );
    }

    async fn create_blind_auth_test_state() -> MintState {
        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let auth_db = Arc::new(
            cdk_sqlite::mint::MintSqliteAuthDatabase::new(cdk_sqlite::SqliteConfig::memory())
                .await
                .unwrap(),
        );
        let mut builder = MintBuilder::new(db.clone())
            .with_batch_minting(Some(10), Some(vec![KnownMethod::Bolt11.to_string()]));
        let fake = FakeWallet::new(
            FeeReserve {
                min_fee_reserve: 1.into(),
                percent_fee_reserve: 0.0,
            },
            HashMap::default(),
            HashSet::default(),
            0,
            CurrencyUnit::Sat,
        );
        builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Bolt11),
                MintMeltLimits::new(1, 10_000),
                Arc::new(fake),
            )
            .await
            .unwrap();

        let blind_endpoints = vec![
            ProtectedEndpoint::new(Method::Post, RoutePath::Mint("bolt11".to_string())),
            ProtectedEndpoint::new(Method::Post, RoutePath::Melt("bolt11".to_string())),
            ProtectedEndpoint::new(Method::Post, RoutePath::Swap),
        ];

        let mnemonic = Mnemonic::generate(12).unwrap();
        let mint = builder
            .with_auth(
                auth_db,
                "https://example.com/.well-known/openid-configuration".to_string(),
                "test-client".to_string(),
                vec![],
            )
            .with_blind_auth(50, blind_endpoints)
            .build_with_seed(db, &mnemonic.to_seed_normalized(""))
            .await
            .unwrap();
        mint.set_quote_ttl(QuoteTTL::new(10_000, 10_000))
            .await
            .unwrap();
        mint.start().await.unwrap();

        MintState {
            mint,
            cache: Arc::new(HttpCache::default()),
            ws_limiter: Arc::new(WsConnectionLimiter::new(WsLimits::default())),
        }
    }

    async fn create_paid_bolt11_quote_for_amount(state: &MintState, amount: u64) -> QuoteId {
        let quote: MintQuoteBolt11Response<QuoteId> = state
            .mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(amount),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        for _ in 0..100 {
            let check = state
                .mint
                .check_mint_quotes(std::slice::from_ref(&quote.quote), None)
                .await
                .unwrap();
            if let MintQuoteResponse::Bolt11(q) = &check[0] {
                if q.state == MintQuoteState::Paid {
                    return quote.quote;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        panic!("bolt11 quote was not paid by the fake wallet");
    }

    async fn issue_blind_auth_header(state: &MintState) -> AuthHeader {
        let auth_keyset_id = *state
            .mint
            .get_active_keysets()
            .get(&CurrencyUnit::Auth)
            .unwrap();
        let secret = cdk_common::secret::Secret::generate();
        let (blinded_secret, r) = cdk::dhke::blind_message(secret.as_bytes(), None).unwrap();
        let blinded_message = BlindedMessage::new(Amount::ONE, auth_keyset_id, blinded_secret);
        let signature = state.mint.auth_blind_sign(&blinded_message).await.unwrap();
        let auth_keys = state
            .mint
            .auth_pubkeys()
            .unwrap()
            .keysets
            .into_iter()
            .find(|keyset| keyset.id == auth_keyset_id)
            .unwrap()
            .keys;
        let proof = cdk::dhke::construct_proofs(vec![signature], vec![r], vec![secret], &auth_keys)
            .unwrap()
            .pop()
            .unwrap();

        AuthHeader::Blind(cdk::nuts::BlindAuthToken::new(proof.try_into().unwrap()))
    }

    async fn mint_sat_proofs(state: &MintState, amounts: &[u64]) -> Vec<cdk::nuts::Proof> {
        let total: u64 = amounts.iter().sum();
        let quote_id = create_paid_bolt11_quote_for_amount(state, total).await;
        let sat_keyset_id = *state
            .mint
            .get_active_keysets()
            .get(&CurrencyUnit::Sat)
            .unwrap();

        let mut secrets = Vec::with_capacity(amounts.len());
        let mut rs = Vec::with_capacity(amounts.len());
        let mut outputs = Vec::with_capacity(amounts.len());
        for &amount in amounts {
            let secret = cdk_common::secret::Secret::generate();
            let (blinded_secret, r) = cdk::dhke::blind_message(secret.as_bytes(), None).unwrap();
            outputs.push(BlindedMessage::new(
                Amount::from(amount),
                sat_keyset_id,
                blinded_secret,
            ));
            secrets.push(secret);
            rs.push(r);
        }

        let mint_response = state
            .mint
            .post_mint(
                &PaymentMethod::Known(KnownMethod::Bolt11),
                MintRequest {
                    quote: quote_id,
                    outputs,
                    signature: None,
                },
            )
            .await
            .unwrap();
        let sat_keys = state
            .mint
            .keyset_pubkeys(&sat_keyset_id)
            .unwrap()
            .keysets
            .into_iter()
            .find(|keyset| keyset.id == sat_keyset_id)
            .unwrap()
            .keys;

        cdk::dhke::construct_proofs(mint_response.signatures, rs, secrets, &sat_keys).unwrap()
    }

    #[tokio::test]
    async fn cache_post_mint_custom_replays_cached_response_without_new_bat() {
        let state = create_blind_auth_test_state().await;
        let quote_id = create_paid_bolt11_quote(&state).await;
        let mint_request = MintRequest {
            quote: quote_id,
            outputs: outputs_for_amount(&state, 2),
            signature: None,
        };

        let unauthed = cache_post_mint_custom(
            AuthHeader::None,
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(mint_request.clone()),
        )
        .await;
        assert_error_response(
            unauthed.expect_err("uncached mint without BAT must fail"),
            cdk::Error::BlindAuthRequired,
        )
        .await;

        let bat = issue_blind_auth_header(&state).await;
        let initial = cache_post_mint_custom(
            bat.clone(),
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(mint_request.clone()),
        )
        .await
        .expect("initial mint with valid BAT should succeed");
        assert_eq!(initial.status(), StatusCode::OK);
        let initial_body = axum::body::to_bytes(initial.into_body(), usize::MAX)
            .await
            .unwrap();

        // Replaying with the already-spent BAT (as HttpClient retry does) must hit the cache.
        let replay_same_bat = cache_post_mint_custom(
            bat.clone(),
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(mint_request.clone()),
        )
        .await
        .expect("cached mint replay with spent BAT should succeed without a new BAT");
        assert_eq!(replay_same_bat.status(), StatusCode::OK);
        let replay_same_bat_body = axum::body::to_bytes(replay_same_bat.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(replay_same_bat_body, initial_body);

        // Replaying without any BAT must also return the cached response.
        let replay_no_bat = cache_post_mint_custom(
            AuthHeader::None,
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(mint_request),
        )
        .await
        .expect("cached mint replay without BAT should succeed");
        assert_eq!(replay_no_bat.status(), StatusCode::OK);
        let replay_no_bat_body = axum::body::to_bytes(replay_no_bat.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(replay_no_bat_body, initial_body);

        // A cache miss with the already-spent BAT must still be rejected.
        let uncached_request = MintRequest {
            quote: create_paid_bolt11_quote(&state).await,
            outputs: outputs_for_amount(&state, 2),
            signature: None,
        };
        let spent_bat_miss = cache_post_mint_custom(
            bat,
            State(state),
            Path("bolt11".to_string()),
            Json(uncached_request),
        )
        .await;
        assert_error_response(
            spent_bat_miss.expect_err("uncached mint with spent BAT must fail"),
            cdk::Error::TokenAlreadySpent,
        )
        .await;
    }

    #[tokio::test]
    async fn cache_post_batch_mint_replays_cached_response_without_new_bat() {
        let state = create_blind_auth_test_state().await;
        let quote_id = create_paid_bolt11_quote(&state).await;
        let batch_request = BatchMintRequest {
            quotes: vec![quote_id],
            quote_amounts: None,
            outputs: outputs_for_amount(&state, 2),
            signatures: None,
        };

        let unauthed = cache_post_batch_mint(
            AuthHeader::None,
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(batch_request.clone()),
        )
        .await;
        assert_error_response(
            unauthed.expect_err("uncached batch mint without BAT must fail"),
            cdk::Error::BlindAuthRequired,
        )
        .await;

        let bat = issue_blind_auth_header(&state).await;
        let initial = cache_post_batch_mint(
            bat.clone(),
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(batch_request.clone()),
        )
        .await
        .expect("initial batch mint with valid BAT should succeed");
        assert_eq!(initial.status(), StatusCode::OK);
        let initial_body = axum::body::to_bytes(initial.into_body(), usize::MAX)
            .await
            .unwrap();

        let replay_same_bat = cache_post_batch_mint(
            bat.clone(),
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(batch_request.clone()),
        )
        .await
        .expect("cached batch mint replay with spent BAT should succeed without a new BAT");
        assert_eq!(replay_same_bat.status(), StatusCode::OK);
        let replay_same_bat_body = axum::body::to_bytes(replay_same_bat.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(replay_same_bat_body, initial_body);

        let replay_no_bat = cache_post_batch_mint(
            AuthHeader::None,
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(batch_request),
        )
        .await
        .expect("cached batch mint replay without BAT should succeed");
        assert_eq!(replay_no_bat.status(), StatusCode::OK);
        let replay_no_bat_body = axum::body::to_bytes(replay_no_bat.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(replay_no_bat_body, initial_body);

        let uncached_request = BatchMintRequest {
            quotes: vec![create_paid_bolt11_quote(&state).await],
            quote_amounts: None,
            outputs: outputs_for_amount(&state, 2),
            signatures: None,
        };
        let spent_bat_miss = cache_post_batch_mint(
            bat,
            State(state),
            Path("bolt11".to_string()),
            Json(uncached_request),
        )
        .await;
        assert_error_response(
            spent_bat_miss.expect_err("uncached batch mint with spent BAT must fail"),
            cdk::Error::TokenAlreadySpent,
        )
        .await;
    }

    #[tokio::test]
    async fn cache_post_melt_custom_replays_cached_response_without_new_bat() {
        let state = create_blind_auth_test_state().await;
        let proofs = mint_sat_proofs(&state, &[2, 1]).await;
        let invoice = cdk_fake_wallet::create_fake_invoice(2_000, String::new());
        let melt_quote = state
            .mint
            .post_melt_quote(
                &PaymentMethod::Known(KnownMethod::Bolt11),
                MeltQuoteBolt11Request {
                    request: invoice,
                    unit: CurrencyUnit::Sat,
                    options: None,
                }
                .into(),
            )
            .await
            .unwrap();
        let melt_request =
            cdk::nuts::MeltRequest::new(melt_quote.quote().cloned().unwrap(), proofs, None);
        let melt_payload = serde_json::to_value(&melt_request).unwrap();
        let sync_prefer = PreferHeader {
            respond_async: false,
        };

        let unauthed = cache_post_melt_custom(
            AuthHeader::None,
            sync_prefer,
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(melt_payload.clone()),
        )
        .await;
        assert_error_response(
            unauthed.expect_err("uncached melt without BAT must fail"),
            cdk::Error::BlindAuthRequired,
        )
        .await;

        let bat = issue_blind_auth_header(&state).await;
        let initial = cache_post_melt_custom(
            bat.clone(),
            sync_prefer,
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(melt_payload.clone()),
        )
        .await
        .expect("initial melt with valid BAT should succeed");
        assert_eq!(initial.status(), StatusCode::OK);
        let initial_body = axum::body::to_bytes(initial.into_body(), usize::MAX)
            .await
            .unwrap();

        // Replaying with the already-spent BAT must hit the cache without needing a new BAT.
        let replay_same_bat = cache_post_melt_custom(
            bat.clone(),
            sync_prefer,
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(melt_payload.clone()),
        )
        .await
        .expect("cached melt replay with spent BAT should succeed without a new BAT");
        assert_eq!(replay_same_bat.status(), StatusCode::OK);
        let replay_same_bat_body = axum::body::to_bytes(replay_same_bat.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(replay_same_bat_body, initial_body);

        // Replaying without any BAT must also return the cached response.
        let replay_no_bat = cache_post_melt_custom(
            AuthHeader::None,
            PreferHeader {
                respond_async: true,
            },
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(melt_payload),
        )
        .await
        .expect("cached melt replay without BAT should succeed");
        assert_eq!(replay_no_bat.status(), StatusCode::OK);
        let replay_no_bat_body = axum::body::to_bytes(replay_no_bat.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(replay_no_bat_body, initial_body);

        // A cache miss with the already-spent BAT must still be rejected.
        let other_proofs = mint_sat_proofs(&state, &[2, 1]).await;
        let other_invoice = cdk_fake_wallet::create_fake_invoice(2_000, String::new());
        let other_quote = state
            .mint
            .post_melt_quote(
                &PaymentMethod::Known(KnownMethod::Bolt11),
                MeltQuoteBolt11Request {
                    request: other_invoice,
                    unit: CurrencyUnit::Sat,
                    options: None,
                }
                .into(),
            )
            .await
            .unwrap();
        let uncached_melt_payload = serde_json::to_value(cdk::nuts::MeltRequest::new(
            other_quote.quote().cloned().unwrap(),
            other_proofs,
            None,
        ))
        .unwrap();
        let spent_bat_miss = cache_post_melt_custom(
            bat,
            sync_prefer,
            State(state),
            Path("bolt11".to_string()),
            Json(uncached_melt_payload),
        )
        .await;
        assert_error_response(
            spent_bat_miss.expect_err("uncached melt with spent BAT must fail"),
            cdk::Error::TokenAlreadySpent,
        )
        .await;
    }

    /// Cache storage that never answers.
    struct UnavailableCache;

    #[async_trait::async_trait]
    impl HttpCacheStorage for UnavailableCache {
        fn set_expiration_times(&mut self, _cache_ttl: Duration, _cache_tti: Duration) {}

        async fn get(&self, _key: &HttpCacheKey) -> Option<Vec<u8>> {
            None
        }

        async fn lookup(&self, _key: &HttpCacheKey) -> CacheLookup {
            CacheLookup::Unavailable
        }

        async fn set(&self, _key: HttpCacheKey, _value: Vec<u8>) {}
    }

    /// Asserts a replay was answered with an error clients retry, instead of
    /// one that makes them give up on outputs the mint has signed.
    async fn assert_retryable(response: Response) {
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let error: cdk::error::ErrorResponse = serde_json::from_slice(&body).unwrap();
        assert!(!cdk::Error::from(error).is_definitive_failure());
    }

    #[tokio::test]
    async fn replays_are_retryable_while_the_cache_is_unavailable() {
        let mut state = create_test_state().await;
        state.cache = Arc::new(HttpCache::new(
            Duration::from_secs(60),
            Duration::from_secs(60),
            Some(Box::new(UnavailableCache)),
        ));

        let mint_request = MintRequest {
            quote: create_paid_bolt11_quote(&state).await,
            outputs: outputs_for_amount(&state, 2),
            signature: None,
        };
        let mint = || {
            cache_post_mint_custom(
                AuthHeader::None,
                State(state.clone()),
                Path("bolt11".to_string()),
                Json(mint_request.clone()),
            )
        };
        mint().await.expect("a new mint runs without the cache");
        assert_retryable(mint().await.expect_err("the mint has been issued")).await;

        let swap_request = cdk::nuts::SwapRequest::new(
            mint_sat_proofs(&state, &[2]).await,
            outputs_for_amount(&state, 2),
        );
        let swap = || {
            crate::router_handlers::cache_post_swap(
                AuthHeader::None,
                State(state.clone()),
                Json(swap_request.clone()),
            )
        };
        swap().await.expect("a new swap runs without the cache");
        assert_retryable(swap().await.expect_err("the swap has committed")).await;

        // Other errors are final, whether or not the cache answers.
        let unpaid = cache_post_mint_custom(
            AuthHeader::None,
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(MintRequest {
                quote: QuoteId::new(),
                outputs: outputs_for_amount(&state, 2),
                signature: None,
            }),
        )
        .await;
        assert_error_response(
            unpaid.expect_err("the quote does not exist"),
            cdk::Error::UnknownQuote,
        )
        .await;
    }

    /// With a cache that answers, a double spend is still reported as such.
    #[tokio::test]
    async fn double_spend_is_final_when_the_cache_answers() {
        let state = create_test_state().await;
        let proofs = mint_sat_proofs(&state, &[2]).await;
        let swap = |outputs| {
            crate::router_handlers::cache_post_swap(
                AuthHeader::None,
                State(state.clone()),
                Json(cdk::nuts::SwapRequest::new(proofs.clone(), outputs)),
            )
        };
        swap(outputs_for_amount(&state, 2))
            .await
            .expect("the first swap");
        assert_error_response(
            swap(outputs_for_amount(&state, 2))
                .await
                .expect_err("the proofs are spent"),
            cdk::Error::TokenAlreadySpent,
        )
        .await;
    }

    const TEST_OIDC_JWKS_N: &str = "pp9-ak3nTZZg4fI8xWgO45QWT4A9q0d3K0zMfPieOnIQhJT2Jtncb-kvYymmVAkfmv66bjvc2wK3SM1GvHQphEIpV5iFBvXNQ2NTPnwB6sxt4l8zuyqssc8NtvcFB7ty2o9URBp5m-ssgLtWd5vsi1j0daVkBte_pCJB6M-UI9T2bQbA86BHgiJPU_8Ki18qvlsxptoYQlr9GgbOyj0OD7_g2bD4hO0bV-SD-nl8psqjTNIfk5fqvsaudGQgFkqQuT0KhPHK1yRXWkWhoOsQPrEP6VB_uv4e_zRH9acwv9H-zn0OxaulkRJ2w74OObRruNCgqTQgxNQjdiISUKjY0w";
    const TEST_CAT_JWT: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3QifQ.eyJpc3MiOiJodHRwczovL2V4YW1wbGUuY29tIiwiY2xpZW50X2lkIjoidGVzdC1jbGllbnQiLCJleHAiOjQxMDI0NDQ4MDB9.cKzTzB8Y-tnvoYhRY5SrUGQtzTgw_Cvhc_MOB6c23cv6FWafEK5hUuDPHF89lvc8HOfPZ9L519-S2bR_ibF6PW4_ntG5olPhfQj_YiOmek-mtHg8aiXtRRH1G077WEH_FvW9wxwkoL-MpupZSoqN3RHftLdO9O3kxJm6sa9ylHuvepC2CNkHnqrIwHoI90xMzzV8lyf1d3ybnXtG-Vcso58vlh-DbNIfUyRNHJ-hz18q1OuSNuvRh8wb5thX3So971hs-eVNt2dfuuYd3Kk3eIGhmLwZbjmgATt3NltRp3h-iCyuP2zRsxhrlxP23MCiHSjTewHDnTCA1gBdbo5m0Q";

    async fn start_mock_oidc_server() -> (String, tokio::task::JoinHandle<()>) {
        use axum::routing::get;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock OIDC server");
        let addr = listener.local_addr().expect("mock OIDC addr");
        let jwks_uri = format!("http://{addr}/jwks");
        let token_endpoint = format!("http://{addr}/token");
        let device_endpoint = format!("http://{addr}/device");

        let router = axum::Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || {
                    let jwks_uri = jwks_uri.clone();
                    let token_endpoint = token_endpoint.clone();
                    let device_endpoint = device_endpoint.clone();
                    async move {
                        Json(serde_json::json!({
                            "issuer": "https://example.com",
                            "jwks_uri": jwks_uri,
                            "token_endpoint": token_endpoint,
                            "device_authorization_endpoint": device_endpoint,
                        }))
                    }
                }),
            )
            .route(
                "/jwks",
                get(|| async {
                    Json(serde_json::json!({
                        "keys": [{
                            "kty": "RSA",
                            "kid": "test",
                            "alg": "RS256",
                            "n": TEST_OIDC_JWKS_N,
                            "e": "AQAB"
                        }]
                    }))
                }),
            );

        let handle = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve mock OIDC");
        });

        (
            format!("http://{addr}/.well-known/openid-configuration"),
            handle,
        )
    }

    struct RouterAuthHarness {
        state: MintState,
        router: axum::Router,
        oidc_handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for RouterAuthHarness {
        fn drop(&mut self) {
            self.oidc_handle.abort();
        }
    }

    impl RouterAuthHarness {
        async fn start(
            clear_endpoints: Vec<ProtectedEndpoint>,
            blind_endpoints: Vec<ProtectedEndpoint>,
        ) -> Self {
            let (discovery_url, oidc_handle) = start_mock_oidc_server().await;
            let db = Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
            let auth_db = Arc::new(
                cdk_sqlite::mint::MintSqliteAuthDatabase::new(cdk_sqlite::SqliteConfig::memory())
                    .await
                    .expect("auth db"),
            );

            let custom_methods = HashMap::from([("paypal".to_string(), "{}".to_string())]);
            let supported = vec![
                KnownMethod::Bolt11.to_string(),
                KnownMethod::Bolt12.to_string(),
                "paypal".to_string(),
            ];
            let mut builder =
                MintBuilder::new(db.clone()).with_batch_minting(Some(10), Some(supported.clone()));

            for method in [
                PaymentMethod::Known(KnownMethod::Bolt11),
                PaymentMethod::Known(KnownMethod::Bolt12),
                PaymentMethod::Custom("paypal".to_string()),
            ] {
                let fake = FakeWallet::new(
                    FeeReserve {
                        min_fee_reserve: 1.into(),
                        percent_fee_reserve: 0.0,
                    },
                    HashMap::default(),
                    HashSet::default(),
                    0,
                    CurrencyUnit::Sat,
                )
                .with_custom_payment_methods(custom_methods.clone());

                builder
                    .add_payment_processor(
                        CurrencyUnit::Sat,
                        method,
                        MintMeltLimits::new(1, 10_000),
                        Arc::new(fake),
                    )
                    .await
                    .expect("add payment processor");
            }

            let mnemonic = Mnemonic::generate(12).expect("mnemonic");
            let mint = builder
                .with_auth(
                    auth_db,
                    discovery_url,
                    "test-client".to_string(),
                    clear_endpoints,
                )
                .with_blind_auth(50, blind_endpoints)
                .build_with_seed(db, &mnemonic.to_seed_normalized(""))
                .await
                .expect("build mint");
            mint.set_quote_ttl(QuoteTTL::new(10_000, 10_000))
                .await
                .expect("set quote ttl");
            mint.start().await.expect("start mint");

            let state = MintState {
                mint: Arc::clone(&mint),
                cache: Arc::new(HttpCache::default()),
                ws_limiter: Arc::new(WsConnectionLimiter::new(WsLimits::default())),
            };
            let router = crate::create_mint_router(mint, supported)
                .await
                .expect("create mint router");

            Self {
                state,
                router,
                oidc_handle,
            }
        }

        async fn issue_bat(&self) -> String {
            match issue_blind_auth_header(&self.state).await {
                AuthHeader::Blind(token) => token.to_string(),
                other => panic!("expected blind auth header, got {other:?}"),
            }
        }

        async fn create_paid_mint_quote(&self, method: &PaymentMethod, amount: u64) -> QuoteId {
            match method {
                PaymentMethod::Known(KnownMethod::Bolt11) => {
                    create_paid_bolt11_quote_for_amount(&self.state, amount).await
                }
                PaymentMethod::Custom(_) => {
                    let quote_id = self
                        .state
                        .mint
                        .post_mint_quote(cdk::mint::MintQuoteRequest::Custom {
                            method: method.clone(),
                            request: MintQuoteCustomRequest {
                                amount: Some(Amount::from(amount)),
                                unit: CurrencyUnit::Sat,
                                description: None,
                                pubkey: None,
                                extra: Value::Null,
                            },
                        })
                        .await
                        .expect("create custom mint quote")
                        .quote()
                        .clone();

                    for _ in 0..100 {
                        let _ = self
                            .state
                            .mint
                            .check_mint_quotes(std::slice::from_ref(&quote_id), None)
                            .await
                            .expect("check custom mint quote");
                        if let Some(stored) = self
                            .state
                            .mint
                            .localstore()
                            .get_mint_quote(&quote_id)
                            .await
                            .expect("read custom mint quote")
                        {
                            if stored.state() == MintQuoteState::Paid {
                                return quote_id;
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }

                    panic!("custom mint quote for {method} did not become paid");
                }
                other => unreachable!("unexpected method in create_paid_mint_quote: {other}"),
            }
        }

        async fn create_melt_quote(&self, method: &PaymentMethod) -> QuoteId {
            let request = match method {
                PaymentMethod::Known(KnownMethod::Bolt11) => {
                    let invoice = cdk_fake_wallet::create_fake_invoice(2_000, String::new());
                    MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
                        request: invoice,
                        unit: CurrencyUnit::Sat,
                        options: None,
                    })
                }
                PaymentMethod::Custom(name) => MeltQuoteRequest::Custom(MeltQuoteCustomRequest {
                    method: name.clone(),
                    request: "paypal-recipient".to_string(),
                    unit: CurrencyUnit::Sat,
                    amount: Some(Amount::from(2u64)),
                    extra: Value::Null,
                }),
                other => unreachable!("unexpected method in create_melt_quote: {other}"),
            };

            self.state
                .mint
                .post_melt_quote(method, request)
                .await
                .expect("create melt quote")
                .quote()
                .cloned()
                .expect("melt quote id")
        }

        fn mint_quote_payload(method: &PaymentMethod) -> Value {
            match method {
                PaymentMethod::Known(KnownMethod::Bolt11) => {
                    serde_json::to_value(MintQuoteBolt11Request {
                        amount: Amount::from(2u64),
                        unit: CurrencyUnit::Sat,
                        description: None,
                        pubkey: None,
                    })
                    .unwrap()
                }
                PaymentMethod::Known(KnownMethod::Bolt12) => {
                    serde_json::to_value(MintQuoteBolt12Request {
                        amount: Some(Amount::from(2u64)),
                        unit: CurrencyUnit::Sat,
                        description: None,
                        pubkey: SecretKey::generate().public_key(),
                    })
                    .unwrap()
                }
                PaymentMethod::Custom(_) => serde_json::to_value(MintQuoteCustomRequest {
                    amount: Some(Amount::from(2u64)),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                    extra: Value::Null,
                })
                .unwrap(),
                PaymentMethod::Known(KnownMethod::Onchain) => unreachable!(),
            }
        }

        fn melt_quote_payload(method: &PaymentMethod, spelling: &str) -> Value {
            match method {
                PaymentMethod::Known(KnownMethod::Bolt11) => {
                    let invoice = cdk_fake_wallet::create_fake_invoice(2_000, String::new());
                    serde_json::to_value(MeltQuoteBolt11Request {
                        request: invoice,
                        unit: CurrencyUnit::Sat,
                        options: None,
                    })
                    .unwrap()
                }
                PaymentMethod::Custom(_) => serde_json::to_value(MeltQuoteCustomRequest {
                    method: spelling.to_string(),
                    request: "paypal-recipient".to_string(),
                    unit: CurrencyUnit::Sat,
                    amount: Some(Amount::from(2u64)),
                    extra: Value::Null,
                })
                .unwrap(),
                other => unreachable!("unexpected method in melt_quote_payload: {other}"),
            }
        }

        async fn send(
            &self,
            http_method: &str,
            path: &str,
            auth_header: Option<(&str, &str)>,
            body: Option<&Value>,
        ) -> Response {
            use axum::body::Body;
            use tower::ServiceExt;

            let mut builder = Request::builder().method(http_method).uri(path);
            if let Some((name, value)) = auth_header {
                builder = builder.header(name, value);
            }
            let request = match body {
                Some(payload) => builder
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(payload).expect("serialize request body"),
                    ))
                    .expect("build json request"),
                None => builder.body(Body::empty()).expect("build empty request"),
            };

            self.router
                .clone()
                .oneshot(request)
                .await
                .expect("router response")
        }

        async fn auth_headers(
            &self,
            expected_auth: cdk::nuts::AuthRequired,
        ) -> ((&'static str, String), (&'static str, String)) {
            match expected_auth {
                cdk::nuts::AuthRequired::Clear => (
                    ("Blind-auth", self.issue_bat().await),
                    ("Clear-auth", TEST_CAT_JWT.to_string()),
                ),
                cdk::nuts::AuthRequired::Blind => (
                    ("Clear-auth", TEST_CAT_JWT.to_string()),
                    ("Blind-auth", self.issue_bat().await),
                ),
            }
        }

        async fn assert_rejected_without_valid_auth(
            &self,
            expected_auth: cdk::nuts::AuthRequired,
            http_method: &str,
            path: &str,
            body: Option<&Value>,
        ) -> (&'static str, String) {
            let (wrong, valid) = self.auth_headers(expected_auth).await;
            for header in [None, Some((wrong.0, wrong.1.as_str()))] {
                let resp = self.send(http_method, path, header, body).await;
                assert_error_response(resp, expected_auth_error(expected_auth)).await;
            }
            valid
        }

        async fn assert_auth_enforced(
            &self,
            expected_auth: cdk::nuts::AuthRequired,
            http_method: &str,
            path: &str,
            body: Option<&Value>,
        ) {
            let valid = self
                .assert_rejected_without_valid_auth(expected_auth, http_method, path, body)
                .await;
            let resp = self
                .send(http_method, path, Some((valid.0, valid.1.as_str())), body)
                .await;
            assert_status_ok(resp, http_method, path).await;
        }
    }

    fn expected_auth_error(auth_required: cdk::nuts::AuthRequired) -> cdk::Error {
        match auth_required {
            cdk::nuts::AuthRequired::Clear => cdk::Error::ClearAuthRequired,
            cdk::nuts::AuthRequired::Blind => cdk::Error::BlindAuthRequired,
        }
    }

    async fn assert_status_ok(response: Response, http_method: &str, path: &str) {
        let status = response.status();
        if status != StatusCode::OK {
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            panic!(
                "expected 200 OK for {http_method} {path}, got {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
    }

    async fn exercise_method_lifecycle(
        harness: &RouterAuthHarness,
        auth_required: cdk::nuts::AuthRequired,
        method: &PaymentMethod,
        spelling: &str,
    ) {
        let mint = &harness.state.mint;

        // 1. POST /v1/mint/quote/{method}: rejected before creating any quote.
        let before_mint_quotes = mint.mint_quotes().await.unwrap().len();
        let mint_quote_body = RouterAuthHarness::mint_quote_payload(method);
        let mint_quote_path = format!("/v1/mint/quote/{spelling}");
        let valid = harness
            .assert_rejected_without_valid_auth(
                auth_required,
                "POST",
                &mint_quote_path,
                Some(&mint_quote_body),
            )
            .await;
        assert_eq!(mint.mint_quotes().await.unwrap().len(), before_mint_quotes);
        let resp = harness
            .send(
                "POST",
                &mint_quote_path,
                Some((valid.0, valid.1.as_str())),
                Some(&mint_quote_body),
            )
            .await;
        assert_status_ok(resp, "POST", &mint_quote_path).await;
        assert_eq!(
            mint.mint_quotes().await.unwrap().len(),
            before_mint_quotes + 1
        );

        // 2 & 3. GET /v1/mint/quote/{method}/{id} and POST /v1/mint/quote/{method}/check:
        // auth runs before quote lookup, and valid credentials succeed.
        let unknown_batch = serde_json::to_value(BatchCheckMintQuoteRequest {
            quotes: vec![QuoteId::new()],
        })
        .unwrap();
        for (http_method, path, body) in [
            (
                "GET",
                format!("/v1/mint/quote/{spelling}/{}", QuoteId::new()),
                None,
            ),
            (
                "POST",
                format!("/v1/mint/quote/{spelling}/check"),
                Some(&unknown_batch),
            ),
            (
                "GET",
                format!("/v1/melt/quote/{spelling}/{}", QuoteId::new()),
                None,
            ),
        ] {
            let resp = harness.send(http_method, &path, None, body).await;
            assert_error_response(resp, expected_auth_error(auth_required)).await;
        }

        let paid_quote_id = harness.create_paid_mint_quote(method, 2).await;
        harness
            .assert_auth_enforced(
                auth_required,
                "GET",
                &format!("/v1/mint/quote/{spelling}/{paid_quote_id}"),
                None,
            )
            .await;
        let batch_check_body = serde_json::to_value(BatchCheckMintQuoteRequest {
            quotes: vec![paid_quote_id.clone()],
        })
        .unwrap();
        harness
            .assert_auth_enforced(
                auth_required,
                "POST",
                &format!("/v1/mint/quote/{spelling}/check"),
                Some(&batch_check_body),
            )
            .await;

        // 4. POST /v1/mint/{method}: rejected before issuing tokens.
        let mint_body = serde_json::to_value(MintRequest {
            quote: paid_quote_id.clone(),
            outputs: outputs_for_amount(&harness.state, 2),
            signature: None,
        })
        .unwrap();
        let mint_path = format!("/v1/mint/{spelling}");
        let valid = harness
            .assert_rejected_without_valid_auth(auth_required, "POST", &mint_path, Some(&mint_body))
            .await;
        assert_eq!(
            mint.localstore()
                .get_mint_quote(&paid_quote_id)
                .await
                .unwrap()
                .unwrap()
                .state(),
            MintQuoteState::Paid
        );
        let resp = harness
            .send(
                "POST",
                &mint_path,
                Some((valid.0, valid.1.as_str())),
                Some(&mint_body),
            )
            .await;
        assert_status_ok(resp, "POST", &mint_path).await;

        // 5. POST /v1/mint/{method}/batch (NUT-29): rejected before issuing tokens.
        let batch_quote_id = harness.create_paid_mint_quote(method, 2).await;
        let batch_mint_body = serde_json::to_value(BatchMintRequest {
            quotes: vec![batch_quote_id.clone()],
            quote_amounts: None,
            outputs: outputs_for_amount(&harness.state, 2),
            signatures: None,
        })
        .unwrap();
        let batch_mint_path = format!("/v1/mint/{spelling}/batch");
        let valid = harness
            .assert_rejected_without_valid_auth(
                auth_required,
                "POST",
                &batch_mint_path,
                Some(&batch_mint_body),
            )
            .await;
        assert_eq!(
            mint.localstore()
                .get_mint_quote(&batch_quote_id)
                .await
                .unwrap()
                .unwrap()
                .state(),
            MintQuoteState::Paid
        );
        let resp = harness
            .send(
                "POST",
                &batch_mint_path,
                Some((valid.0, valid.1.as_str())),
                Some(&batch_mint_body),
            )
            .await;
        assert_status_ok(resp, "POST", &batch_mint_path).await;

        // 6. POST /v1/melt/quote/{method}: rejected before creating a melt quote.
        let before_melt_quotes = mint.melt_quotes().await.unwrap().len();
        let melt_quote_body = RouterAuthHarness::melt_quote_payload(method, spelling);
        let melt_quote_path = format!("/v1/melt/quote/{spelling}");
        let valid = harness
            .assert_rejected_without_valid_auth(
                auth_required,
                "POST",
                &melt_quote_path,
                Some(&melt_quote_body),
            )
            .await;
        assert_eq!(mint.melt_quotes().await.unwrap().len(), before_melt_quotes);
        let resp = harness
            .send(
                "POST",
                &melt_quote_path,
                Some((valid.0, valid.1.as_str())),
                Some(&melt_quote_body),
            )
            .await;
        assert_status_ok(resp, "POST", &melt_quote_path).await;
        assert_eq!(
            mint.melt_quotes().await.unwrap().len(),
            before_melt_quotes + 1
        );

        // 7 & 8. GET /v1/melt/quote/{method}/{id} and POST /v1/melt/{method}.
        let melt_quote_id = harness.create_melt_quote(method).await;
        harness
            .assert_auth_enforced(
                auth_required,
                "GET",
                &format!("/v1/melt/quote/{spelling}/{melt_quote_id}"),
                None,
            )
            .await;

        let proofs = mint_sat_proofs(&harness.state, &[2, 1]).await;
        let melt_body = serde_json::to_value(cdk::nuts::MeltRequest::new(
            melt_quote_id.clone(),
            proofs,
            None,
        ))
        .unwrap();
        let melt_path = format!("/v1/melt/{spelling}");
        let valid = harness
            .assert_rejected_without_valid_auth(auth_required, "POST", &melt_path, Some(&melt_body))
            .await;
        assert_eq!(
            mint.localstore()
                .get_melt_quote(&melt_quote_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            cdk::nuts::MeltQuoteState::Unpaid
        );
        let resp = harness
            .send(
                "POST",
                &melt_path,
                Some((valid.0, valid.1.as_str())),
                Some(&melt_body),
            )
            .await;
        assert_status_ok(resp, "POST", &melt_path).await;
    }

    #[tokio::test]
    async fn http_router_exact_rules_enforce_clear_and_blind_auth_across_case_variants() {
        let bolt11 = PaymentMethod::Known(KnownMethod::Bolt11);
        let paypal = PaymentMethod::Custom("paypal".to_string());

        for (auth_required, cases) in [
            (
                cdk::nuts::AuthRequired::Clear,
                [
                    (&bolt11, &["bolt11", "BOLT11"][..]),
                    (&paypal, &["paypal", "PayPal"][..]),
                ],
            ),
            (
                cdk::nuts::AuthRequired::Blind,
                [
                    (&bolt11, &["bolt11", "Bolt11"][..]),
                    (&paypal, &["paypal", "PAYPAL"][..]),
                ],
            ),
        ] {
            let mut endpoints = Vec::new();
            for (method, _) in &cases {
                let name = method.to_string();
                endpoints.extend([
                    ProtectedEndpoint::new(Method::Post, RoutePath::MintQuote(name.clone())),
                    ProtectedEndpoint::new(Method::Get, RoutePath::MintQuote(name.clone())),
                    ProtectedEndpoint::new(Method::Post, RoutePath::Mint(name.clone())),
                    ProtectedEndpoint::new(Method::Post, RoutePath::MeltQuote(name.clone())),
                    ProtectedEndpoint::new(Method::Get, RoutePath::MeltQuote(name.clone())),
                    ProtectedEndpoint::new(Method::Post, RoutePath::Melt(name)),
                ]);
            }

            let (clear_endpoints, blind_endpoints) = match auth_required {
                cdk::nuts::AuthRequired::Clear => (endpoints, Vec::new()),
                cdk::nuts::AuthRequired::Blind => (Vec::new(), endpoints),
            };
            let harness = RouterAuthHarness::start(clear_endpoints, blind_endpoints).await;

            for (method, spellings) in cases {
                for spelling in spellings {
                    exercise_method_lifecycle(&harness, auth_required, method, spelling).await;
                }
            }
        }
    }

    #[tokio::test]
    async fn http_router_wildcard_rules_enforce_auth_across_case_variants() {
        let clear_endpoints = vec![
            ProtectedEndpoint::new(
                Method::Post,
                RoutePath::Wildcard("/v1/mint/quote/bolt".to_string()),
            ),
            ProtectedEndpoint::new(
                Method::Get,
                RoutePath::Wildcard("/v1/mint/quote/PAY".to_string()),
            ),
            ProtectedEndpoint::new(
                Method::Post,
                RoutePath::Wildcard("/v1/melt/quote/".to_string()),
            ),
        ];
        let blind_endpoints = vec![
            ProtectedEndpoint::new(
                Method::Post,
                RoutePath::Wildcard("/v1/mint/quote/pay".to_string()),
            ),
            ProtectedEndpoint::new(
                Method::Get,
                RoutePath::Wildcard("/v1/mint/quote/BOLT".to_string()),
            ),
            ProtectedEndpoint::new(
                Method::Post,
                RoutePath::Wildcard("/v1/mint/PAY".to_string()),
            ),
            ProtectedEndpoint::new(
                Method::Get,
                RoutePath::Wildcard("/v1/melt/quote/".to_string()),
            ),
            ProtectedEndpoint::new(Method::Post, RoutePath::Wildcard("/v1/melt/".to_string())),
        ];

        let harness = RouterAuthHarness::start(clear_endpoints, blind_endpoints).await;
        let bolt11 = PaymentMethod::Known(KnownMethod::Bolt11);
        let paypal = PaymentMethod::Custom("paypal".to_string());

        for (method, spellings, post_auth, get_auth) in [
            (
                &bolt11,
                &["bolt11", "BOLT11"][..],
                cdk::nuts::AuthRequired::Clear,
                cdk::nuts::AuthRequired::Blind,
            ),
            (
                &paypal,
                &["paypal", "PayPal"][..],
                cdk::nuts::AuthRequired::Blind,
                cdk::nuts::AuthRequired::Clear,
            ),
        ] {
            for spelling in spellings {
                let body = RouterAuthHarness::mint_quote_payload(method);
                harness
                    .assert_auth_enforced(
                        post_auth,
                        "POST",
                        &format!("/v1/mint/quote/{spelling}"),
                        Some(&body),
                    )
                    .await;

                let quote_id = harness.create_paid_mint_quote(method, 2).await;
                harness
                    .assert_auth_enforced(
                        get_auth,
                        "GET",
                        &format!("/v1/mint/quote/{spelling}/{quote_id}"),
                        None,
                    )
                    .await;

                if method == &paypal {
                    let mint_body = serde_json::to_value(MintRequest {
                        quote: quote_id,
                        outputs: outputs_for_amount(&harness.state, 2),
                        signature: None,
                    })
                    .unwrap();
                    harness
                        .assert_auth_enforced(
                            cdk::nuts::AuthRequired::Blind,
                            "POST",
                            &format!("/v1/mint/{spelling}"),
                            Some(&mint_body),
                        )
                        .await;

                    let melt_quote_body = RouterAuthHarness::melt_quote_payload(&paypal, spelling);
                    harness
                        .assert_auth_enforced(
                            cdk::nuts::AuthRequired::Clear,
                            "POST",
                            &format!("/v1/melt/quote/{spelling}"),
                            Some(&melt_quote_body),
                        )
                        .await;

                    let melt_quote_id = harness.create_melt_quote(&paypal).await;
                    harness
                        .assert_auth_enforced(
                            cdk::nuts::AuthRequired::Blind,
                            "GET",
                            &format!("/v1/melt/quote/{spelling}/{melt_quote_id}"),
                            None,
                        )
                        .await;

                    let proofs = mint_sat_proofs(&harness.state, &[2, 1]).await;
                    let melt_body = serde_json::to_value(cdk::nuts::MeltRequest::new(
                        melt_quote_id,
                        proofs,
                        None,
                    ))
                    .unwrap();
                    harness
                        .assert_auth_enforced(
                            cdk::nuts::AuthRequired::Blind,
                            "POST",
                            &format!("/v1/melt/{spelling}"),
                            Some(&melt_body),
                        )
                        .await;
                }
            }
        }
    }

    #[tokio::test]
    async fn http_router_overlapping_rules_prefer_most_specific_and_allow_unprotected_control() {
        let clear_endpoints = vec![
            ProtectedEndpoint::new(Method::Post, RoutePath::Wildcard("/v1/".to_string())),
            ProtectedEndpoint::new(
                Method::Post,
                RoutePath::Wildcard("/v1/mint/quote/bolt".to_string()),
            ),
            ProtectedEndpoint::new(Method::Post, RoutePath::Mint("paypal".to_string())),
        ];
        let blind_endpoints = vec![
            ProtectedEndpoint::new(Method::Post, RoutePath::Wildcard("/v1/mint/".to_string())),
            ProtectedEndpoint::new(Method::Post, RoutePath::MintQuote("bolt11".to_string())),
        ];

        let harness = RouterAuthHarness::start(clear_endpoints, blind_endpoints).await;
        let bolt11 = PaymentMethod::Known(KnownMethod::Bolt11);
        let bolt12 = PaymentMethod::Known(KnownMethod::Bolt12);
        let paypal = PaymentMethod::Custom("paypal".to_string());

        // Exact > method-prefix wildcard > category wildcard > broad wildcard.
        for (method, spellings, expected_auth) in [
            (
                &bolt11,
                &["bolt11", "BOLT11", "Bolt11"][..],
                cdk::nuts::AuthRequired::Blind,
            ),
            (
                &bolt12,
                &["bolt12", "BOLT12"][..],
                cdk::nuts::AuthRequired::Clear,
            ),
            (
                &paypal,
                &["paypal", "PayPal"][..],
                cdk::nuts::AuthRequired::Blind,
            ),
        ] {
            for spelling in spellings {
                let body = RouterAuthHarness::mint_quote_payload(method);
                harness
                    .assert_auth_enforced(
                        expected_auth,
                        "POST",
                        &format!("/v1/mint/quote/{spelling}"),
                        Some(&body),
                    )
                    .await;
            }
        }

        // Exact POST /v1/mint/paypal (Clear) beats /v1/mint/* (Blind); rejected BAT is not burned.
        let preserved_bat = harness.issue_bat().await;
        for spelling in ["paypal", "PayPal"] {
            let quote_id = harness.create_paid_mint_quote(&paypal, 2).await;
            let body = serde_json::to_value(MintRequest {
                quote: quote_id,
                outputs: outputs_for_amount(&harness.state, 2),
                signature: None,
            })
            .unwrap();
            let path = format!("/v1/mint/{spelling}");

            let resp = harness
                .send(
                    "POST",
                    &path,
                    Some(("Blind-auth", preserved_bat.as_str())),
                    Some(&body),
                )
                .await;
            assert_error_response(resp, cdk::Error::ClearAuthRequired).await;
            harness
                .assert_auth_enforced(cdk::nuts::AuthRequired::Clear, "POST", &path, Some(&body))
                .await;
        }

        // The BAT rejected on the Clear-auth endpoint remains spendable on a Blind-auth endpoint.
        let bolt11_quote = harness.create_paid_mint_quote(&bolt11, 2).await;
        let bolt11_mint_body = serde_json::to_value(MintRequest {
            quote: bolt11_quote,
            outputs: outputs_for_amount(&harness.state, 2),
            signature: None,
        })
        .unwrap();
        let resp = harness
            .send(
                "POST",
                "/v1/mint/BOLT11",
                Some(("Blind-auth", preserved_bat.as_str())),
                Some(&bolt11_mint_body),
            )
            .await;
        assert_status_ok(resp, "POST", "/v1/mint/BOLT11").await;

        // Broad wildcard POST /v1/* (Clear) governs melt quotes; GET mint quote stays unprotected.
        for (method, spellings) in [
            (&bolt11, &["bolt11", "BOLT11"][..]),
            (&paypal, &["paypal", "PayPal"][..]),
        ] {
            let melt_body = RouterAuthHarness::melt_quote_payload(method, spellings[1]);
            harness
                .assert_auth_enforced(
                    cdk::nuts::AuthRequired::Clear,
                    "POST",
                    &format!("/v1/melt/quote/{}", spellings[1]),
                    Some(&melt_body),
                )
                .await;

            let quote_id = harness.create_paid_mint_quote(method, 2).await;
            for spelling in spellings {
                let path = format!("/v1/mint/quote/{spelling}/{quote_id}");
                let resp = harness.send("GET", &path, None, None).await;
                assert_status_ok(resp, "GET", &path).await;
            }
        }
    }

    #[tokio::test]
    async fn http_router_rejects_unsupported_payment_method_spellings() {
        let harness = RouterAuthHarness::start(
            vec![],
            vec![ProtectedEndpoint::new(
                Method::Post,
                RoutePath::Wildcard("/v1/mint/".to_string()),
            )],
        )
        .await;

        let bolt11 = PaymentMethod::Known(KnownMethod::Bolt11);
        let bolt11_quote_id = harness.create_paid_mint_quote(&bolt11, 2).await;
        let bolt11_melt_quote_id = harness.create_melt_quote(&bolt11).await;
        let before_mint_quotes = harness.state.mint.mint_quotes().await.unwrap().len();
        let before_melt_quotes = harness.state.mint.melt_quotes().await.unwrap().len();

        for unsupported in ["venmo", "VENMO", "onchain", "bolt11_unknown", "pay.pal"] {
            let mint_quote_body = serde_json::to_value(MintQuoteCustomRequest {
                amount: Some(Amount::from(2u64)),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
                extra: Value::Null,
            })
            .unwrap();
            let resp = harness
                .send(
                    "POST",
                    &format!("/v1/mint/quote/{unsupported}"),
                    None,
                    Some(&mint_quote_body),
                )
                .await;
            assert_error_response(resp, cdk::Error::BlindAuthRequired).await;

            let mint_body = serde_json::to_value(MintRequest {
                quote: bolt11_quote_id.clone(),
                outputs: outputs_for_amount(&harness.state, 2),
                signature: None,
            })
            .unwrap();
            let melt_quote_body = serde_json::to_value(MeltQuoteCustomRequest {
                method: unsupported.to_string(),
                request: "recipient".to_string(),
                unit: CurrencyUnit::Sat,
                amount: Some(Amount::from(2u64)),
                extra: Value::Null,
            })
            .unwrap();

            for (http_method, path, needs_bat, body) in [
                (
                    "POST",
                    format!("/v1/mint/quote/{unsupported}"),
                    true,
                    Some(&mint_quote_body),
                ),
                (
                    "GET",
                    format!("/v1/mint/quote/{unsupported}/{bolt11_quote_id}"),
                    false,
                    None,
                ),
                (
                    "POST",
                    format!("/v1/mint/{unsupported}"),
                    true,
                    Some(&mint_body),
                ),
                (
                    "POST",
                    format!("/v1/melt/quote/{unsupported}"),
                    false,
                    Some(&melt_quote_body),
                ),
                (
                    "GET",
                    format!("/v1/melt/quote/{unsupported}/{bolt11_melt_quote_id}"),
                    false,
                    None,
                ),
            ] {
                let bat = if needs_bat {
                    Some(harness.issue_bat().await)
                } else {
                    None
                };
                let header = bat.as_deref().map(|token| ("Blind-auth", token));
                let resp = harness.send(http_method, &path, header, body).await;
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            }
        }

        assert_eq!(
            harness.state.mint.mint_quotes().await.unwrap().len(),
            before_mint_quotes
        );
        assert_eq!(
            harness.state.mint.melt_quotes().await.unwrap().len(),
            before_melt_quotes
        );
        assert_eq!(
            harness
                .state
                .mint
                .localstore()
                .get_mint_quote(&bolt11_quote_id)
                .await
                .unwrap()
                .unwrap()
                .state(),
            MintQuoteState::Paid
        );
    }

    #[tokio::test]
    async fn cache_post_mint_custom_normalizes_cache_key_across_case_variants() {
        let state = create_blind_auth_test_state().await;
        let quote_id = create_paid_bolt11_quote(&state).await;
        let mint_request = MintRequest {
            quote: quote_id,
            outputs: outputs_for_amount(&state, 2),
            signature: None,
        };

        let unauthed = cache_post_mint_custom(
            AuthHeader::None,
            State(state.clone()),
            Path("BOLT11".to_string()),
            Json(mint_request.clone()),
        )
        .await;
        assert_error_response(
            unauthed.expect_err("uncached uppercase mint without BAT must fail"),
            cdk::Error::BlindAuthRequired,
        )
        .await;

        let bat = issue_blind_auth_header(&state).await;
        let initial = cache_post_mint_custom(
            bat.clone(),
            State(state.clone()),
            Path("bolt11".to_string()),
            Json(mint_request.clone()),
        )
        .await
        .expect("initial mint with valid BAT should succeed");
        let initial_body = axum::body::to_bytes(initial.into_body(), usize::MAX)
            .await
            .unwrap();

        let replay_upper = cache_post_mint_custom(
            AuthHeader::None,
            State(state),
            Path("BOLT11".to_string()),
            Json(mint_request),
        )
        .await
        .expect("cached replay under another case variant should hit the same cache entry");
        let replay_body = axum::body::to_bytes(replay_upper.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(replay_body, initial_body);
    }
}
