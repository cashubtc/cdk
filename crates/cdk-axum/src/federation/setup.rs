//! HTTP routes of the setup-only coordinator.
//!
//! The coordinator itself, its typed client and its errors live in
//! `cdk_federation::setup`; this module maps requests and errors to HTTP.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::error_handling::HandleErrorLayer;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Json, State};
use axum::http::{header, request::Parts, HeaderValue, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use cdk_common::federation::{
    FederationSetupApproval, FederationSetupEnrollment, FEDERATION_MAX_SETUP_ARTIFACT_BYTES,
    FEDERATION_MAX_SETUP_ENROLLMENT_BYTES, FEDERATION_MAX_SETUP_STATUS_BYTES,
    FEDERATION_SETUP_CORRELATION_HEADER,
};
use cdk_federation::setup::{
    FederationSetupCoordinatorService, FederationSetupHttpError, FederationSetupHttpErrorCode,
    FederationSetupRequestAuthorization, FederationSetupRequestSource,
    FEDERATION_SETUP_APPROVALS_PATH, FEDERATION_SETUP_APPROVAL_REQUEST_BYTES,
    FEDERATION_SETUP_ENROLLMENTS_PATH, FEDERATION_SETUP_ERROR_RESPONSE_BYTES,
    FEDERATION_SETUP_MANIFEST_PATH, FEDERATION_SETUP_PROPOSAL_PATH, FEDERATION_SETUP_STATUS_PATH,
};
use serde::Serialize;
use tower::{BoxError, ServiceBuilder};

/// A setup error as an HTTP response.
#[derive(Debug)]
struct SetupErrorResponse(FederationSetupHttpError);

impl From<FederationSetupHttpError> for SetupErrorResponse {
    fn from(error: FederationSetupHttpError) -> Self {
        Self(error)
    }
}

impl IntoResponse for SetupErrorResponse {
    fn into_response(self) -> Response {
        let status =
            StatusCode::from_u16(self.0.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        no_store((status, Json(self.0.body())).into_response())
    }
}

/// Verified transport source and authorization headers for one setup request.
struct SetupRequestContext {
    source: FederationSetupRequestSource,
    authorization: FederationSetupRequestAuthorization,
}

impl<S> FromRequestParts<S> for SetupRequestContext
where
    S: Send + Sync,
{
    type Rejection = SetupErrorResponse;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let source =
            if let Some(ConnectInfo(source)) = parts.extensions.get::<ConnectInfo<SocketAddr>>() {
                FederationSetupRequestSource::Ip(source.ip())
            } else {
                #[cfg(feature = "iroh")]
                let iroh_source =
                    parts
                        .extensions
                        .get::<cdk_iroh::IrohConnectionInfo>()
                        .map(|connection| {
                            FederationSetupRequestSource::Iroh(connection.remote_endpoint_id)
                        });
                #[cfg(not(feature = "iroh"))]
                let iroh_source: Option<FederationSetupRequestSource> = None;

                iroh_source.ok_or_else(|| {
                    FederationSetupHttpError::new(
                        FederationSetupHttpErrorCode::InvalidRequest,
                        "setup connection identity is unavailable",
                    )
                })?
            };
        let authorization = FederationSetupRequestAuthorization::from_headers(
            parts
                .headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            parts
                .headers
                .get(FEDERATION_SETUP_CORRELATION_HEADER)
                .and_then(|value| value.to_str().ok()),
        )?;
        Ok(Self {
            source,
            authorization,
        })
    }
}

/// Create the isolated router containing only the five setup protocol routes.
pub fn create_federation_setup_router(service: Arc<FederationSetupCoordinatorService>) -> Router {
    let request_deadline = service.request_deadline();
    Router::new()
        .route(
            FEDERATION_SETUP_ENROLLMENTS_PATH,
            post(post_enrollment).layer(DefaultBodyLimit::max(
                FEDERATION_MAX_SETUP_ENROLLMENT_BYTES + FEDERATION_SETUP_ERROR_RESPONSE_BYTES,
            )),
        )
        .route(FEDERATION_SETUP_PROPOSAL_PATH, get(get_proposal))
        .route(
            FEDERATION_SETUP_APPROVALS_PATH,
            post(post_approval).layer(DefaultBodyLimit::max(
                FEDERATION_SETUP_APPROVAL_REQUEST_BYTES,
            )),
        )
        .route(FEDERATION_SETUP_MANIFEST_PATH, get(get_manifest))
        .route(FEDERATION_SETUP_STATUS_PATH, get(get_status))
        .fallback(setup_not_found)
        .layer(
            ServiceBuilder::new()
                .layer(HandleErrorLayer::new(handle_setup_timeout))
                .timeout(request_deadline),
        )
        .layer(axum::middleware::from_fn(add_no_store))
        .with_state(service)
}

async fn add_no_store(request: Request<Body>, next: Next) -> Response {
    no_store(next.run(request).await)
}

async fn handle_setup_timeout(error: BoxError) -> SetupErrorResponse {
    match error.is::<tower::timeout::error::Elapsed>() {
        true => FederationSetupHttpError::timeout().into(),
        false => FederationSetupHttpError::storage().into(),
    }
}

async fn post_enrollment(
    State(service): State<Arc<FederationSetupCoordinatorService>>,
    ctx: SetupRequestContext,
    Json(enrollment): Json<FederationSetupEnrollment>,
) -> Result<Response, SetupErrorResponse> {
    let response = service
        .enroll_request(ctx.source, ctx.authorization, enrollment)
        .await?;
    bounded_json_response(response, FEDERATION_MAX_SETUP_ENROLLMENT_BYTES)
}

async fn get_proposal(
    State(service): State<Arc<FederationSetupCoordinatorService>>,
    ctx: SetupRequestContext,
) -> Result<Response, SetupErrorResponse> {
    let response = service
        .proposal_request(ctx.source, ctx.authorization)
        .await?;
    bounded_json_response(response, FEDERATION_MAX_SETUP_ARTIFACT_BYTES)
}

async fn post_approval(
    State(service): State<Arc<FederationSetupCoordinatorService>>,
    ctx: SetupRequestContext,
    Json(approval): Json<FederationSetupApproval>,
) -> Result<Response, SetupErrorResponse> {
    let response = service
        .approval_request(ctx.source, ctx.authorization, approval)
        .await?;
    bounded_json_response(response, FEDERATION_SETUP_APPROVAL_REQUEST_BYTES)
}

async fn get_manifest(
    State(service): State<Arc<FederationSetupCoordinatorService>>,
    ctx: SetupRequestContext,
) -> Result<Response, SetupErrorResponse> {
    let response = service
        .manifest_request(ctx.source, ctx.authorization)
        .await?;
    bounded_json_response(response, FEDERATION_MAX_SETUP_ARTIFACT_BYTES)
}

async fn get_status(
    State(service): State<Arc<FederationSetupCoordinatorService>>,
    ctx: SetupRequestContext,
) -> Result<Response, SetupErrorResponse> {
    let response = service
        .status_request(ctx.source, ctx.authorization)
        .await?;
    bounded_json_response(response, FEDERATION_MAX_SETUP_STATUS_BYTES)
}

async fn setup_not_found() -> SetupErrorResponse {
    FederationSetupHttpError::new(
        FederationSetupHttpErrorCode::InvalidRequest,
        "unknown setup-only route",
    )
    .into()
}

fn bounded_json_response<T>(value: T, max: usize) -> Result<Response, SetupErrorResponse>
where
    T: Serialize,
{
    let body = serde_json::to_vec(&value).map_err(|_| FederationSetupHttpError::storage())?;
    if body.len() > max {
        return Err(FederationSetupHttpError::new(
            FederationSetupHttpErrorCode::StorageFailure,
            "setup response exceeds its configured bound",
        )
        .into());
    }
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Ok(no_store(response))
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
