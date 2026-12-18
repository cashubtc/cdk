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
use serde_json::value::RawValue;
use serde_json::Value;
use tracing::instrument;

use crate::auth::AuthHeader;
use crate::point_request::{decode, PointBatch};
use crate::router_handlers::into_response;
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
    state
        .verify_auth(
            auth,
            &ProtectedEndpoint::new(Method::Post, RoutePath::MintQuote(method.clone())),
        )
        .await?;

    match method.as_str() {
        "bolt11" => {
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
        "bolt12" => {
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
        "onchain" => {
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
        _ => {
            let custom_request: MintQuoteCustomRequest =
                serde_json::from_value(payload).map_err(|e| {
                    tracing::error!("Failed to parse custom request: {}", e);
                    into_response(cdk::Error::InvalidPaymentMethod)
                })?;

            let quote_request = cdk::mint::MintQuoteRequest::Custom {
                method: cdk::nuts::PaymentMethod::from(method.clone()),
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
    state
        .verify_auth(
            auth,
            &ProtectedEndpoint::new(Method::Get, RoutePath::MintQuote(method.clone())),
        )
        .await?;

    let quote_response = state
        .mint
        .get_mint_quote_status(&PaymentMethod::from(method.as_str()), &quote_id)
        .await
        .map_err(into_response)?;

    match method.as_str() {
        "bolt11" => {
            let response: MintQuoteBolt11Response<QuoteId> =
                MintQuoteBolt11Response::try_from(quote_response).map_err(into_response)?;
            Ok(Json(response).into_response())
        }
        "bolt12" => {
            let response: MintQuoteBolt12Response<QuoteId> =
                MintQuoteBolt12Response::try_from(quote_response).map_err(into_response)?;
            Ok(Json(response).into_response())
        }
        "onchain" => {
            let response: MintQuoteOnchainResponse<QuoteId> =
                MintQuoteOnchainResponse::try_from(quote_response).map_err(into_response)?;
            Ok(Json(response).into_response())
        }
        _ => match quote_response {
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
    state
        .verify_auth(
            auth,
            &ProtectedEndpoint::new(Method::Post, RoutePath::MintQuote(method.clone())),
        )
        .await?;

    let responses = state
        .mint
        .post_batch_check_mint_quote_status(&PaymentMethod::from(method.as_str()), payload)
        .await
        .map_err(into_response)?;

    match method.as_str() {
        "bolt11" => {
            let responses: Vec<MintQuoteBolt11Response<QuoteId>> = responses
                .into_iter()
                .map(MintQuoteBolt11Response::try_from)
                .collect::<Result<Vec<_>, _>>()
                .map_err(into_response)?;
            Ok(Json(responses).into_response())
        }
        "bolt12" => {
            let responses: Vec<MintQuoteBolt12Response<QuoteId>> = responses
                .into_iter()
                .map(MintQuoteBolt12Response::try_from)
                .collect::<Result<Vec<_>, _>>()
                .map_err(into_response)?;
            Ok(Json(responses).into_response())
        }
        "onchain" => {
            let responses: Vec<MintQuoteOnchainResponse<QuoteId>> = responses
                .into_iter()
                .map(MintQuoteOnchainResponse::try_from)
                .collect::<Result<Vec<_>, _>>()
                .map_err(into_response)?;
            Ok(Json(responses).into_response())
        }
        _ => {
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
    state
        .verify_auth(
            auth,
            &ProtectedEndpoint::new(Method::Post, RoutePath::MeltQuote(method.clone())),
        )
        .await?;

    let response = state
        .mint
        .post_melt_quote(
            &PaymentMethod::from(method.as_str()),
            parse_melt_quote_payload(&method, payload)?,
        )
        .await
        .map_err(into_response)?;

    Ok(melt_quote_create_response_to_json(response))
}

/// Picks the request type the route's method implies, since a melt quote body
/// is only self-describing for a custom method.
#[allow(clippy::result_large_err)]
fn parse_melt_quote_payload(method: &str, payload: Value) -> Result<MeltQuoteRequest, Response> {
    match method {
        "bolt11" => {
            parse_melt_quote_body::<MeltQuoteBolt11Request>(method, payload).map(Into::into)
        }
        "bolt12" => {
            parse_melt_quote_body::<MeltQuoteBolt12Request>(method, payload).map(Into::into)
        }
        "onchain" => {
            parse_melt_quote_body::<MeltQuoteOnchainRequest>(method, payload).map(Into::into)
        }
        _ => parse_melt_quote_body::<MeltQuoteCustomRequest>(method, payload).map(Into::into),
    }
}

#[allow(clippy::result_large_err)]
fn parse_melt_quote_body<T: DeserializeOwned>(method: &str, payload: Value) -> Result<T, Response> {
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
    state
        .verify_auth(
            auth,
            &ProtectedEndpoint::new(Method::Get, RoutePath::MeltQuote(method.clone())),
        )
        .await?;

    let quote = state
        .mint
        .get_melt_quote_status(&PaymentMethod::from(method.as_str()), &quote_id)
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
#[instrument(skip_all, fields(method = ?method))]
pub async fn cache_post_mint_custom(
    auth: AuthHeader,
    state: State<MintState>,
    method: Path<String>,
    Json(raw): Json<Box<RawValue>>,
) -> Result<Response, Response> {
    let State(mint_state) = state;
    let method = method.0;

    let cache_key = mint_state
        .cache
        .calculate_key(&("mint", method.as_str(), &raw));

    if let Some(ref key) = cache_key {
        if let Some(cached_bytes) = mint_state.cache.get_raw(key).await {
            return Ok(crate::router_handlers::json_bytes_response(cached_bytes));
        }
    }

    mint_state
        .verify_auth(
            auth,
            &ProtectedEndpoint::new(Method::Post, RoutePath::Mint(method.clone())),
        )
        .await?;

    let payload: MintRequest<QuoteId> = decode(
        &mint_state,
        raw,
        PointBatch::Outputs,
        IntoResponse::into_response,
    )
    .await?;

    let payment_method = PaymentMethod::from(method.as_str());
    let result = mint_state
        .mint
        .post_mint(&payment_method, payload)
        .await
        .map_err(into_response)?;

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
    Json(payload): Json<Box<RawValue>>,
) -> Result<Response, Response> {
    let State(mint_state) = state;
    let method = method.0;
    tracing::debug!(method = %method, "melt request received");

    let cache_key = mint_state
        .cache
        .calculate_key(&("melt", method.as_str(), &payload));

    if let Some(ref key) = cache_key {
        if let Some(cached_bytes) = mint_state.cache.get_raw(key).await {
            return Ok(crate::router_handlers::json_bytes_response(cached_bytes));
        }
    }

    mint_state
        .verify_auth(
            auth,
            &ProtectedEndpoint::new(Method::Post, RoutePath::Melt(method.clone())),
        )
        .await?;

    let invalid_melt = |_| into_response(cdk::Error::InvalidPaymentRequest);
    let parsed_payload = if method == "onchain" {
        decode::<MeltOnchainRequest<QuoteId>>(&mint_state, payload, PointBatch::Spend, invalid_melt)
            .await?
            .into()
    } else {
        decode::<cdk::nuts::MeltRequest<QuoteId>>(
            &mint_state,
            payload,
            PointBatch::Spend,
            invalid_melt,
        )
        .await?
    };

    let payment_method = PaymentMethod::from(method.as_str());
    let result = process_melt_request(prefer, &mint_state, &payment_method, parsed_payload)
        .await
        .map_err(into_response)?;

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
    Json(raw): Json<Box<RawValue>>,
) -> Result<Response, Response> {
    let State(mint_state) = state;
    let method = method.0;

    let cache_key = mint_state
        .cache
        .calculate_key(&("mint_batch", method.as_str(), &raw));

    if let Some(ref key) = cache_key {
        if let Some(cached_bytes) = mint_state.cache.get_raw(key).await {
            return Ok(crate::router_handlers::json_bytes_response(cached_bytes));
        }
    }

    mint_state
        .verify_auth(
            auth,
            &ProtectedEndpoint::new(Method::Post, RoutePath::Mint(method.clone())),
        )
        .await?;

    let payload: BatchMintRequest<QuoteId> = decode(
        &mint_state,
        raw,
        PointBatch::Outputs,
        IntoResponse::into_response,
    )
    .await?;

    let payment_method = PaymentMethod::from(method.as_str());
    let result = mint_state
        .mint
        .post_batch_mint(&payment_method, payload)
        .await
        .map_err(into_response)?;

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
    use crate::cache::HttpCache;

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
        create_test_state_with_limits(2000, 2000).await
    }

    async fn create_test_state_with_limits(inputs: usize, outputs: usize) -> MintState {
        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(db.clone())
            .with_limits(inputs, outputs)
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

        MintState::new(mint, Arc::new(HttpCache::default()))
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

        MintState::new(mint, Arc::new(HttpCache::default()))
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

    async fn post_json_with_header(
        router: &axum::Router,
        uri: &str,
        header: Option<(&str, &str)>,
        payload: Value,
    ) -> Response {
        use tower::ServiceExt;

        let mut builder =
            Request::post(uri).header(axum::http::header::CONTENT_TYPE, "application/json");
        if let Some((name, value)) = header {
            builder = builder.header(name, value);
        }

        router
            .clone()
            .oneshot(
                builder
                    .body(axum::body::Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn post_json(router: &axum::Router, uri: &str, payload: Value) -> Response {
        post_json_with_header(router, uri, None, payload).await
    }

    /// A pool with one slot held until the returned sender is dropped and no
    /// queue, so every bounded job fails immediately with [`cdk::Error::Busy`].
    async fn saturated_work_pool() -> (
        Arc<cdk_common::work_pool::WorkPool>,
        std::sync::mpsc::Sender<()>,
    ) {
        use std::num::NonZeroUsize;

        use cdk_common::work_pool::{Admission, WorkPool};

        let pool = Arc::new(WorkPool::new(NonZeroUsize::MIN, 0, Duration::ZERO));
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (started, running) = tokio::sync::oneshot::channel();
        tokio::spawn({
            let pool = pool.clone();
            async move {
                pool.run(Admission::Unbounded, move || {
                    let _ = started.send(());
                    let _ = held.recv();
                })
                .await
            }
        });
        running.await.expect("occupying job started");
        (pool, release)
    }

    async fn create_auth_test_mint(
        keyset_version: cdk::nuts::KeySetVersion,
        blind_endpoints: Vec<ProtectedEndpoint>,
    ) -> Arc<cdk::mint::Mint> {
        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let auth_db = Arc::new(
            cdk_sqlite::mint::MintSqliteAuthDatabase::new(":memory:")
                .await
                .unwrap(),
        );
        let mut builder = MintBuilder::new(db.clone())
            .with_keyset_version(Some(keyset_version))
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
        mint
    }

    #[tokio::test]
    async fn point_admission_precedes_typed_decoding_on_http_routes() {
        let state = create_test_state_with_limits(1, 2).await;
        let router = crate::create_mint_router(state.mint.clone(), vec!["bolt11".to_owned()])
            .await
            .unwrap();
        let item = serde_json::json!({"id": format!("02{}", "00".repeat(32))});
        let inputs = serde_json::json!({"inputs": [&item, &item], "outputs": []});
        for uri in ["/v1/swap", "/v1/melt/bolt11", "/v1/melt/onchain"] {
            assert_error_response(
                post_json(&router, uri, inputs.clone()).await,
                cdk::Error::MaxInputsExceeded { actual: 2, max: 1 },
            )
            .await;
            assert_error_response(
                post_json(
                    &router,
                    uri,
                    serde_json::json!({"inputs": [&item], "outputs": []}),
                )
                .await,
                cdk::Error::DelegationKeyset,
            )
            .await;
        }
        let outputs = serde_json::json!({"outputs": [&item, &item, &item]});
        for uri in ["/v1/mint/bolt11", "/v1/mint/bolt11/batch", "/v1/restore"] {
            assert_error_response(
                post_json(&router, uri, outputs.clone()).await,
                cdk::Error::MaxOutputsExceeded { actual: 3, max: 2 },
            )
            .await;
        }
        assert_error_response(
            post_json(&router, "/v1/auth/blind/mint", outputs).await,
            cdk::Error::ClearAuthRequired,
        )
        .await;
        state.mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn delegation_http_admits_foreign_v3_inputs_and_scopes_state() {
        use cdk::nuts::nut01::{BlsG1PublicKey, BlsSecretKey, MintPublicKey};
        use cdk::nuts::{Id, KeySet, Keys};
        let state = create_test_state_with_limits(3, 2).await;
        let db = state.mint.localstore();
        let issuer = "https://issuer.example".parse().unwrap();
        let public_key = MintPublicKey::Bls(BlsSecretKey::generate().unwrap().public_key_g2());
        let keys = Keys::new([(1.into(), public_key)].into());
        let id = Id::v3_from_data(&keys, &CurrencyUnit::Sat, 0);
        let keyset = KeySet {
            id,
            unit: CurrencyUnit::Sat,
            active: None,
            keys,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        assert!(db
            .enroll_source(&issuer, "issuer", None, &[keyset])
            .await
            .unwrap());
        db.apply_mirror_events(&issuer, "issuer", &[], true)
            .await
            .unwrap();
        let router = crate::create_mint_router(state.mint.clone(), vec!["bolt11".into()])
            .await
            .unwrap();
        let y = cdk::nuts::ProofId::from(BlsG1PublicKey::hash_to_curve(b"scoped proof state"));
        assert_error_response(
            post_json(
                &router,
                "/v1/delegation/checkstate",
                serde_json::json!({"id": id, "Ys": [y,y]}),
            )
            .await,
            cdk::Error::DelegationInactive,
        )
        .await;

        let secret = cdk_common::secret::Secret::generate_v3().0;
        let response = post_json(
            &router,
            "/v1/swap",
            serde_json::json!({
                "inputs": [{"id": id, "amount": 1, "secret": secret, "C": y}],
                "outputs": [],
            }),
        )
        .await;
        assert_error_response(
            response,
            cdk::Error::DHKE(cdk_common::dhke::Error::TokenNotVerified),
        )
        .await;
        state.mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn restore_preserves_matches_among_unknown_keysets() {
        let state = create_test_state().await;
        let quote = create_paid_bolt11_quote(&state).await;
        let outputs = outputs_for_amount(&state, 2);
        let signatures = state
            .mint
            .post_mint(
                &PaymentMethod::Known(KnownMethod::Bolt11),
                MintRequest {
                    quote,
                    outputs: outputs.clone(),
                    signature: None,
                },
            )
            .await
            .unwrap()
            .signatures;

        let router = crate::create_mint_router(state.mint.clone(), vec![])
            .await
            .unwrap();
        let unknown = serde_json::json!({
            "id": format!("02{}", "00".repeat(32)),
            "amount": 0,
            "B_": cdk::util::hex::encode(cdk::nuts::nut01::BlsG1PublicKey::hash_to_curve(b"restore").to_bytes())
        });
        let response = post_json(
            &router,
            "/v1/restore",
            serde_json::json!({
                "outputs": [unknown, outputs[0]],
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 16_384)
            .await
            .unwrap();
        let restored: cdk::nuts::RestoreResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(restored.outputs, outputs);
        assert_eq!(restored.signatures, signatures);
        state.mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn auth_precedes_point_decoding_on_protected_routes() {
        let protected = vec![
            ProtectedEndpoint::new(Method::Post, RoutePath::Restore),
            ProtectedEndpoint::new(Method::Post, RoutePath::Swap),
            ProtectedEndpoint::new(Method::Post, RoutePath::Mint("bolt11".to_string())),
            ProtectedEndpoint::new(Method::Post, RoutePath::Melt("bolt11".to_string())),
        ];
        let mint = create_auth_test_mint(cdk::nuts::KeySetVersion::Version02, protected).await;
        let known_v3_id = mint
            .keysets()
            .keysets
            .into_iter()
            .find(|k| k.active && k.unit == CurrencyUnit::Sat)
            .expect("active v3 sat keyset")
            .id;

        // Saturate the router's decoder pool: any request that reaches v3
        // decoding fails immediately with Error::Busy instead of auth errors.
        let (saturated_pool, _release) = saturated_work_pool().await;
        let state = MintState::new(mint.clone(), Arc::new(HttpCache::default()))
            .with_point_decoders(saturated_pool);
        let router =
            crate::create_mint_router_with_state(state, vec!["bolt11".to_owned()], false).unwrap();

        let bls_point = cdk::util::hex::encode(
            cdk::nuts::nut01::BlsG1PublicKey::hash_to_curve(b"auth-before-decode").to_bytes(),
        );
        let unknown_v3_output = serde_json::json!({
            "id": format!("02{}", "00".repeat(32)),
            "amount": 1,
            "B_": &bls_point,
        });
        let known_v3_output = serde_json::json!({
            "id": known_v3_id,
            "amount": 1,
            "B_": &bls_point,
        });
        let known_v3_input = serde_json::json!({
            "id": known_v3_id,
            "amount": 1,
            "secret": "02".to_string() + &"11".repeat(32),
            "C": &bls_point,
        });

        assert_error_response(
            post_json(
                &router,
                "/v1/restore",
                serde_json::json!({ "outputs": [unknown_v3_output] }),
            )
            .await,
            cdk::Error::BlindAuthRequired,
        )
        .await;

        assert_error_response(
            post_json(
                &router,
                "/v1/swap",
                serde_json::json!({
                    "inputs": [&known_v3_input],
                    "outputs": [&known_v3_output],
                }),
            )
            .await,
            cdk::Error::BlindAuthRequired,
        )
        .await;

        assert_error_response(
            post_json(
                &router,
                "/v1/mint/bolt11",
                serde_json::json!({
                    "quote": QuoteId::new(),
                    "outputs": [&known_v3_output],
                }),
            )
            .await,
            cdk::Error::BlindAuthRequired,
        )
        .await;

        assert_error_response(
            post_json(
                &router,
                "/v1/mint/bolt11/batch",
                serde_json::json!({
                    "quotes": [QuoteId::new()],
                    "outputs": [&known_v3_output],
                }),
            )
            .await,
            cdk::Error::BlindAuthRequired,
        )
        .await;

        assert_error_response(
            post_json(
                &router,
                "/v1/melt/bolt11",
                serde_json::json!({
                    "quote": QuoteId::new(),
                    "inputs": [&known_v3_input],
                }),
            )
            .await,
            cdk::Error::BlindAuthRequired,
        )
        .await;

        // Blind auth minting requires a valid CAT before decoding outputs.
        assert_error_response(
            post_json(
                &router,
                "/v1/auth/blind/mint",
                serde_json::json!({ "outputs": [&known_v3_output] }),
            )
            .await,
            cdk::Error::ClearAuthRequired,
        )
        .await;

        let invalid_cat_response = post_json_with_header(
            &router,
            "/v1/auth/blind/mint",
            Some(("Clear-auth", "not-a-valid-jwt")),
            serde_json::json!({ "outputs": [&known_v3_output] }),
        )
        .await;
        let busy_body = axum::body::to_bytes(into_response(cdk::Error::Busy).into_body(), 1024)
            .await
            .unwrap();
        let invalid_cat_body = axum::body::to_bytes(invalid_cat_response.into_body(), 1024)
            .await
            .unwrap();
        assert_ne!(
            invalid_cat_body, busy_body,
            "invalid Clear-auth must fail before reaching the point decoder pool"
        );

        mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn blind_auth_swap_verifies_once_and_does_not_double_spend_bat() {
        use cdk::dhke::{blind_message, unblind_message};
        use cdk::nuts::{AuthProof, BlindAuthToken, Proof, SwapRequest};
        use cdk::secret::Secret;

        let protected = vec![ProtectedEndpoint::new(Method::Post, RoutePath::Swap)];
        let mint = create_auth_test_mint(cdk::nuts::KeySetVersion::Version01, protected).await;
        let state = MintState::new(mint.clone(), Arc::new(HttpCache::default()));
        let router =
            crate::create_mint_router_with_state(state.clone(), vec!["bolt11".to_owned()], false)
                .unwrap();

        // Mint one spendable sat proof.
        let quote = create_paid_bolt11_quote(&state).await;
        let sat_keyset = mint
            .pubkeys()
            .keysets
            .into_iter()
            .find(|k| k.unit == CurrencyUnit::Sat)
            .expect("sat keyset");
        let input_secret = Secret::generate();
        let (input_b, input_r) = blind_message(&input_secret.to_bytes(), None).unwrap();
        let minted = mint
            .post_mint(
                &PaymentMethod::Known(KnownMethod::Bolt11),
                MintRequest {
                    quote,
                    outputs: vec![BlindedMessage::new(Amount::from(2), sat_keyset.id, input_b)],
                    signature: None,
                },
            )
            .await
            .unwrap();
        let sat_pubkey = sat_keyset
            .keys
            .amount_key(Amount::from(2))
            .expect("sat 2 key");
        let input_c = unblind_message(&minted.signatures[0].c, &input_r, &sat_pubkey).unwrap();
        let input_proof = Proof::new(Amount::from(2), sat_keyset.id, input_secret, input_c);

        // Mint one blind auth token directly via auth_blind_sign.
        let auth_keyset = mint
            .auth_pubkeys()
            .unwrap()
            .keysets
            .into_iter()
            .next()
            .expect("auth keyset");
        let bat_secret = Secret::generate();
        let (bat_b, bat_r) = blind_message(&bat_secret.to_bytes(), None).unwrap();
        let bat_sig = mint
            .auth_blind_sign(&BlindedMessage::new(Amount::from(1), auth_keyset.id, bat_b))
            .await
            .unwrap();
        let auth_pubkey = auth_keyset
            .keys
            .amount_key(Amount::from(1))
            .expect("auth 1 key");
        let bat_c = unblind_message(&bat_sig.c, &bat_r, &auth_pubkey).unwrap();
        let bat = BlindAuthToken::new(AuthProof {
            keyset_id: auth_keyset.id,
            secret: bat_secret,
            c: bat_c,
            dleq: None,
        });
        let bat_header = bat.to_string();

        let swap_request = SwapRequest::new(vec![input_proof], outputs_for_amount(&state, 2));
        let response = post_json_with_header(
            &router,
            "/v1/swap",
            Some(("Blind-auth", &bat_header)),
            serde_json::to_value(&swap_request).unwrap(),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a single valid BAT must succeed without being burned twice"
        );

        // Reusing the same BAT must be rejected even on a cached request body.
        assert_error_response(
            post_json_with_header(
                &router,
                "/v1/swap",
                Some(("Blind-auth", &bat_header)),
                serde_json::to_value(&swap_request).unwrap(),
            )
            .await,
            cdk::Error::TokenAlreadySpent,
        )
        .await;

        mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn point_decoder_pools_are_isolated_per_mint_state() {
        let busy_state = create_test_state().await;
        let free_state = create_test_state().await;

        let (saturated_pool, _release) = saturated_work_pool().await;
        let busy_router = crate::create_mint_router_with_state(
            busy_state.clone().with_point_decoders(saturated_pool),
            vec![],
            false,
        )
        .unwrap();
        let free_router =
            crate::create_mint_router_with_state(free_state.clone(), vec![], false).unwrap();

        let payload = serde_json::json!({
            "outputs": [{
                "id": format!("02{}", "00".repeat(32)),
                "amount": 1,
                "B_": cdk::util::hex::encode(
                    cdk::nuts::nut01::BlsG1PublicKey::hash_to_curve(b"pool-isolation").to_bytes(),
                ),
            }]
        });

        assert_error_response(
            post_json(&busy_router, "/v1/restore", payload.clone()).await,
            cdk::Error::Busy,
        )
        .await;

        let ok_response = post_json(&free_router, "/v1/restore", payload).await;
        assert_eq!(ok_response.status(), StatusCode::OK);

        busy_state.mint.stop().await.unwrap();
        free_state.mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn blind_auth_header_is_deferred_validated_and_offloaded_for_v3() {
        use cdk::dhke::{blind_secret, unblind_message};
        use cdk::nuts::{AuthProof, BlindAuthToken, KeySetVersion};
        use cdk::secret::Secret;

        let protected = vec![ProtectedEndpoint::new(Method::Post, RoutePath::Checkstate)];
        let mint = create_auth_test_mint(KeySetVersion::Version02, protected).await;
        let sat_v3_id = mint
            .keysets()
            .keysets
            .into_iter()
            .find(|k| k.active && k.unit == CurrencyUnit::Sat)
            .expect("active v3 sat keyset")
            .id;
        let auth_keyset = mint
            .auth_pubkeys()
            .unwrap()
            .keysets
            .into_iter()
            .next()
            .expect("active v3 auth keyset");
        assert_eq!(auth_keyset.id.get_version(), KeySetVersion::Version02);

        let dummy_v3_id: cdk::nuts::Id = format!("02{}", "00".repeat(32)).parse().unwrap();
        let dummy_g1: cdk::nuts::DhkePoint =
            cdk::nuts::nut01::BlsG1PublicKey::hash_to_curve(b"blind-auth-header").into();
        let make_bat = |keyset_id| {
            BlindAuthToken::new(AuthProof {
                keyset_id,
                secret: Secret::generate_v3().0,
                c: dummy_g1,
                dleq: None,
            })
            .to_string()
        };

        let unknown_bat = make_bat(dummy_v3_id);
        let non_auth_bat = make_bat(sat_v3_id);
        let known_auth_bat = make_bat(auth_keyset.id);

        let (saturated_pool, _release) = saturated_work_pool().await;
        let busy_router = crate::create_mint_router_with_state(
            MintState::new(mint.clone(), Arc::new(HttpCache::default()))
                .with_point_decoders(saturated_pool),
            vec!["bolt11".to_owned()],
            false,
        )
        .unwrap();

        // 1. Oversized Blind-auth header is rejected immediately before decoding.
        let oversized = format!("authA{}", "A".repeat(5000));
        let oversized_response = post_json_with_header(
            &busy_router,
            "/v1/restore",
            Some(("Blind-auth", &oversized)),
            serde_json::json!({ "outputs": [] }),
        )
        .await;
        assert_eq!(oversized_response.status(), StatusCode::BAD_REQUEST);

        // 2. Unprotected route ignores Blind-auth without decoding or touching the pool.
        let unprotected_response = post_json_with_header(
            &busy_router,
            "/v1/restore",
            Some(("Blind-auth", &unknown_bat)),
            serde_json::json!({ "outputs": [] }),
        )
        .await;
        assert_eq!(unprotected_response.status(), StatusCode::OK);

        // 3. Protected route rejects unknown and non-Auth v3 keysets before touching the pool.
        assert_error_response(
            post_json_with_header(
                &busy_router,
                "/v1/checkstate",
                Some(("Blind-auth", &unknown_bat)),
                serde_json::json!({ "Ys": [] }),
            )
            .await,
            cdk::Error::UnknownKeySet,
        )
        .await;

        assert_error_response(
            post_json_with_header(
                &busy_router,
                "/v1/checkstate",
                Some(("Blind-auth", &non_auth_bat)),
                serde_json::json!({ "Ys": [] }),
            )
            .await,
            cdk::Error::BlindAuthFailed,
        )
        .await;

        // 4. Known v3 Auth keyset decodes on point_decoders (refused with Busy when saturated).
        assert_error_response(
            post_json_with_header(
                &busy_router,
                "/v1/checkstate",
                Some(("Blind-auth", &known_auth_bat)),
                serde_json::json!({ "Ys": [] }),
            )
            .await,
            cdk::Error::Busy,
        )
        .await;

        // 5. A real v3 BAT succeeds end-to-end when the router's decoder pool has capacity.
        let free_router = crate::create_mint_router_with_state(
            MintState::new(mint.clone(), Arc::new(HttpCache::default())),
            vec!["bolt11".to_owned()],
            false,
        )
        .unwrap();
        let (bat_secret, _) = Secret::generate_v3();
        let (bat_b, bat_r) = blind_secret(&bat_secret, None, KeySetVersion::Version02).unwrap();
        let bat_sig = mint
            .auth_blind_sign(&BlindedMessage::new(Amount::from(1), auth_keyset.id, bat_b))
            .await
            .unwrap();
        let auth_pubkey = auth_keyset
            .keys
            .amount_key(Amount::from(1))
            .expect("auth 1 key");
        let bat_c = unblind_message(&bat_sig.c, &bat_r, &auth_pubkey).unwrap();
        let valid_v3_bat = BlindAuthToken::new(AuthProof {
            keyset_id: auth_keyset.id,
            secret: bat_secret,
            c: bat_c,
            dleq: None,
        })
        .to_string();

        let ok_response = post_json_with_header(
            &free_router,
            "/v1/checkstate",
            Some(("Blind-auth", &valid_v3_bat)),
            serde_json::json!({ "Ys": [] }),
        )
        .await;
        assert_eq!(ok_response.status(), StatusCode::OK);

        mint.stop().await.unwrap();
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
            Json(serde_json::value::to_raw_value(&mint_request).unwrap()),
        )
        .await;
        assert!(result.is_ok(), "bolt11 mint should populate the cache");

        let result = cache_post_mint_custom(
            AuthHeader::None,
            State(state),
            Path("bolt12".to_string()),
            Json(serde_json::value::to_raw_value(&mint_request).unwrap()),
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
            Json(serde_json::value::to_raw_value(&batch_request).unwrap()),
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
            Json(serde_json::value::to_raw_value(&batch_request).unwrap()),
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
                Json(
                    serde_json::value::to_raw_value(&BatchMintRequest {
                        quotes,
                        outputs: vec![],
                        quote_amounts: None,
                        signatures: None,
                    })
                    .unwrap(),
                ),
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
            cdk_sqlite::mint::MintSqliteAuthDatabase::new(":memory:")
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

        MintState::new(mint, Arc::new(HttpCache::default()))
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

        AuthHeader::Blind(cdk::nuts::BlindAuthToken::new(proof.try_into().unwrap()).to_string())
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
            Json(serde_json::value::to_raw_value(&mint_request).unwrap()),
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
            Json(serde_json::value::to_raw_value(&mint_request).unwrap()),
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
            Json(serde_json::value::to_raw_value(&mint_request).unwrap()),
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
            Json(serde_json::value::to_raw_value(&mint_request).unwrap()),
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
            Json(serde_json::value::to_raw_value(&uncached_request).unwrap()),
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
            Json(serde_json::value::to_raw_value(&batch_request).unwrap()),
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
            Json(serde_json::value::to_raw_value(&batch_request).unwrap()),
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
            Json(serde_json::value::to_raw_value(&batch_request).unwrap()),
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
            Json(serde_json::value::to_raw_value(&batch_request).unwrap()),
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
            Json(serde_json::value::to_raw_value(&uncached_request).unwrap()),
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
        let melt_payload = serde_json::value::to_raw_value(&melt_request).unwrap();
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
        let uncached_melt_payload = serde_json::value::to_raw_value(&cdk::nuts::MeltRequest::new(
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
}
