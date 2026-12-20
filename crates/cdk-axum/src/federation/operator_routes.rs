//! Authenticated, redacted operator routes for federated on-chain and Bark custody.

#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
use axum::extract::{Json, State};
#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
use axum::response::Response;
#[cfg(feature = "federation-bark")]
use cdk::federation::{
    FederationBarkReconcileRequest, FederationBarkReconcileResponse,
    FederationBarkRecoveryAddressRequest, FederationBarkRecoveryAddressResponse,
    FederationBarkRetryRequest, FederationBarkRetryResponse,
};
#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
use cdk::federation::{FederationRestMessageKind, FederationSignedRequest};
#[cfg(feature = "federation-bdk")]
use cdk::federation::{
    FederationWalletRebroadcastResponse, FederationWalletTransactionRequest,
    FederationWalletTransactionStatus,
};
#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
use tracing::instrument;

#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
use crate::MintState;

#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
use super::{admit_private_request, cdk_error_response, federation_error_response};

#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
async fn handle_operator_request<Req, Resp, F, Fut>(
    state: &MintState,
    payload: &FederationSignedRequest<Req>,
    kind: FederationRestMessageKind,
    validate: fn(&Req) -> Result<(), cdk::federation::FederationError>,
    execute: F,
) -> Result<Json<Resp>, Response>
where
    Req: serde::Serialize,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Resp, cdk::Error>>,
{
    let verified = admit_private_request(state, payload, kind).await?;
    validate(&payload.payload).map_err(federation_error_response)?;
    state
        .node
        .ensure_federation_ready_for_authoritative_read()
        .await
        .map_err(cdk_error_response)?;
    let response = execute().await.map_err(cdk_error_response)?;
    state
        .node
        .record_federation_sequence(kind, verified.sender(), verified.sequence())
        .await;
    Ok(Json(response))
}

#[cfg(feature = "federation-bdk")]
#[instrument(skip_all)]
pub(super) async fn post_wallet_transaction_status(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationWalletTransactionRequest>>,
) -> Result<Json<FederationWalletTransactionStatus>, Response> {
    handle_operator_request(
        &state,
        &payload,
        FederationRestMessageKind::WalletTransactionStatus,
        FederationWalletTransactionRequest::validate,
        || {
            state
                .node
                .wallet_transaction_status(payload.payload.proposal_id)
        },
    )
    .await
}

#[cfg(feature = "federation-bdk")]
#[instrument(skip_all)]
pub(super) async fn post_wallet_rebroadcast(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationWalletTransactionRequest>>,
) -> Result<Json<FederationWalletRebroadcastResponse>, Response> {
    handle_operator_request(
        &state,
        &payload,
        FederationRestMessageKind::WalletRebroadcast,
        FederationWalletTransactionRequest::validate,
        || state.node.wallet_rebroadcast(payload.payload.proposal_id),
    )
    .await
}

#[cfg(feature = "federation-bark")]
#[instrument(skip_all)]
pub(super) async fn post_bark_reconcile(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationBarkReconcileRequest>>,
) -> Result<Json<FederationBarkReconcileResponse>, Response> {
    handle_operator_request(
        &state,
        &payload,
        FederationRestMessageKind::ApplicationReconcile,
        |request| request.validate(),
        || state.node.bark_reconcile(),
    )
    .await
}

#[cfg(feature = "federation-bark")]
#[instrument(skip_all)]
pub(super) async fn post_bark_action_retry(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationBarkRetryRequest>>,
) -> Result<Json<FederationBarkRetryResponse>, Response> {
    handle_operator_request(
        &state,
        &payload,
        FederationRestMessageKind::ApplicationActionRetry,
        |request| request.validate(),
        || state.node.bark_retry_action(payload.payload.action_id),
    )
    .await
}

#[cfg(feature = "federation-bark")]
#[instrument(skip_all)]
pub(super) async fn post_bark_recovery_address(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationBarkRecoveryAddressRequest>>,
) -> Result<Json<FederationBarkRecoveryAddressResponse>, Response> {
    handle_operator_request(
        &state,
        &payload,
        FederationRestMessageKind::ApplicationWalletAddress,
        FederationBarkRecoveryAddressRequest::validate,
        || state.node.bark_recovery_address(&payload.payload),
    )
    .await
}
