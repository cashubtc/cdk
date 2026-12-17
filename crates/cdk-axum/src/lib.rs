//! Axum server for Mint

#![doc = include_str!("../README.md")]

use std::sync::Arc;

use anyhow::{Context, Result};
use auth::create_auth_router;
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
};
use axum::http::HeaderValue;
use axum::middleware::from_fn;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use cache::HttpCache;
use cdk::mint::Mint;
use cdk_common::work_pool::WorkPool;
use router_handlers::*;

mod metrics;

mod auth;
pub mod cache;
mod custom_handlers;
mod custom_router;
mod firehose;
mod point_request;
mod router_handlers;
mod ws;

use ws::{WsConnectionGuard, WsConnectionLimiter};
pub use ws::{WsLimits, WsLimitsError, WsLimitsField};

/// CDK Mint State
#[derive(Clone)]
#[allow(missing_debug_implementations)]
pub struct MintState {
    mint: Arc<Mint>,
    cache: Arc<cache::HttpCache>,
    ws_limiter: Arc<WsConnectionLimiter>,
    point_decoders: Arc<WorkPool>,
}

impl MintState {
    pub(crate) fn new(mint: Arc<Mint>, cache: Arc<cache::HttpCache>) -> Self {
        Self {
            mint,
            cache,
            ws_limiter: Arc::new(WsConnectionLimiter::new(WsLimits::default())),
            point_decoders: Arc::new(WorkPool::sized_to_host()),
        }
    }

    pub(crate) fn with_ws_limits(mut self, ws_limits: WsLimits) -> Self {
        self.ws_limiter = Arc::new(WsConnectionLimiter::new(ws_limits));
        self
    }

    fn ws_limits(&self) -> &WsLimits {
        self.ws_limiter.limits()
    }

    fn claim_ws_connection(&self) -> Option<WsConnectionGuard> {
        self.ws_limiter.try_acquire()
    }

    #[cfg(test)]
    pub(crate) fn with_point_decoders(mut self, point_decoders: Arc<WorkPool>) -> Self {
        self.point_decoders = point_decoders;
        self
    }

    pub(crate) async fn verify_auth(
        &self,
        auth: auth::AuthHeader,
        endpoint: &cdk::nuts::nut21::ProtectedEndpoint,
    ) -> Result<(), Response> {
        auth::verify_auth(self, auth, endpoint).await
    }
}

/// Create mint [`Router`] with required endpoints for cashu mint with the default cache
///
/// The `custom_methods` parameter should include all custom payment methods supported
/// by the payment processor, including "bolt11" and "bolt12" if they are supported.
pub async fn create_mint_router(mint: Arc<Mint>, custom_methods: Vec<String>) -> Result<Router> {
    create_mint_router_with_custom_cache(
        mint,
        Default::default(),
        custom_methods,
        false,
        WsLimits::default(),
    )
    .await
}

const CORS_ALLOW_ORIGIN: HeaderValue = HeaderValue::from_static("*");
const CORS_ALLOW_METHODS: HeaderValue = HeaderValue::from_static("GET, POST, OPTIONS");
const CORS_ALLOW_HEADERS: HeaderValue = HeaderValue::from_static("*");

async fn cors_middleware(
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    // Handle preflight requests
    if req.method() == axum::http::Method::OPTIONS {
        let mut response = Response::new("".into());
        let headers = response.headers_mut();
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, CORS_ALLOW_ORIGIN);
        headers.insert(ACCESS_CONTROL_ALLOW_METHODS, CORS_ALLOW_METHODS);
        headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, CORS_ALLOW_HEADERS);
        return response;
    }

    // Call the next handler
    let mut response = next.run(req).await;

    let headers = response.headers_mut();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, CORS_ALLOW_ORIGIN);
    headers.insert(ACCESS_CONTROL_ALLOW_METHODS, CORS_ALLOW_METHODS);
    headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, CORS_ALLOW_HEADERS);

    response
}

/// Create mint [`Router`] with required endpoints for cashu mint with a custom
/// backend for cache
///
/// The `custom_methods` parameter should include all custom payment methods supported
/// by the payment processor, including "bolt11" and "bolt12" if they are supported.
///
/// `ws_limits` is checked here so a configuration the endpoint could not serve
/// fails at startup instead of at the first subscription.
#[allow(unused_mut, unused_variables)]
pub async fn create_mint_router_with_custom_cache(
    mint: Arc<Mint>,
    cache: HttpCache,
    custom_methods: Vec<String>,
    enable_info_page: bool,
    ws_limits: WsLimits,
) -> Result<Router> {
    ws_limits.validate().context("Invalid WebSocket limits")?;

    let state = MintState::new(mint, Arc::new(cache)).with_ws_limits(ws_limits);
    create_mint_router_with_state(state, custom_methods, enable_info_page)
}

#[allow(unused_mut, unused_variables)]
pub(crate) fn create_mint_router_with_state(
    state: MintState,
    custom_methods: Vec<String>,
    enable_info_page: bool,
) -> Result<Router> {
    let v1_router = Router::new()
        .route("/keys", get(get_keys))
        .route("/keysets", get(get_keysets))
        .route("/keys/{keyset_id}", get(get_keyset_pubkeys))
        .route("/swap", post(admitted_swap))
        .route("/ws", get(ws_handler))
        .route("/checkstate", post(post_check))
        .route(
            "/delegation/checkstate",
            post(router_handlers::post_delegation_check),
        )
        .route("/firehose/batch", post(firehose::batch))
        .route("/firehose/sse", get(firehose::sse))
        .route("/info", get(get_mint_info))
        .route("/restore", post(post_restore));

    let mut mint_router = Router::new().nest("/v1", v1_router);

    #[cfg(feature = "info-page")]
    if enable_info_page {
        mint_router = mint_router.route("/", get(get_index));
    }

    let mint_router = {
        let auth_router = create_auth_router(state.clone());
        mint_router.nest("/v1", auth_router)
    };

    // Create and merge custom payment method routers
    // This now includes bolt11 and bolt12 if they are in custom_methods
    let mint_router = if !custom_methods.is_empty() {
        // Validate custom method names
        custom_router::validate_custom_method_names(&custom_methods)
            .map_err(|e| anyhow::anyhow!("Invalid custom method names: {}", e))?;

        tracing::info!(
            "Creating routes for {} payment methods: {:?}",
            custom_methods.len(),
            custom_methods
        );

        let custom_router = custom_router::create_custom_routers(state.clone(), custom_methods);
        mint_router.nest("/v1", custom_router)
    } else {
        mint_router
    };

    #[cfg(feature = "prometheus")]
    let mint_router = mint_router.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        metrics::global_metrics_middleware,
    ));
    let mint_router = mint_router
        .layer(from_fn(cors_middleware))
        .with_state(state);

    Ok(mint_router)
}
