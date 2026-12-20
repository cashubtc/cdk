use axum::extract::{Json, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use cdk::federation::{
    FederationAlephBftActivityRequest, FederationAlephBftActivityResponse,
    FederationAlephBftNetworkMessageBatchRequest, FederationAlephBftNetworkMessageBatchResponse,
    FederationAlephBftNetworkMessageRequest, FederationAlephBftNetworkMessageResponse,
    FederationRestMessageKind, FederationSignedRequest,
};
use tracing::instrument;

use crate::MintState;

use super::{
    admit_private_request, cdk_error_response, federation_error_response, federation_runtime_config,
};

#[instrument(skip_all)]
pub(super) async fn post_aleph_bft_activity(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationAlephBftActivityRequest>>,
) -> Result<Json<FederationAlephBftActivityResponse>, Response> {
    let verified = admit_private_request(
        &state,
        &payload,
        FederationRestMessageKind::AlephBftActivity,
    )
    .await?;
    let runtime_config = federation_runtime_config(&state)?;
    state
        .node
        .mark_aleph_bft_peer_activity(payload.payload.session_id, payload.payload.operation_id)
        .await
        .map_err(cdk_error_response)?;
    state
        .node
        .record_federation_sequence(
            FederationRestMessageKind::AlephBftActivity,
            verified.sender(),
            verified.sequence(),
        )
        .await;

    Ok(Json(FederationAlephBftActivityResponse::new(
        runtime_config.federation_id(),
        payload.payload.session_id,
        payload.payload.operation_id,
    )))
}

async fn inbound_network_receiver(
    state: &MintState,
) -> Result<cdk_federation::FederationAlephBftNetworkInboundHandle, Response> {
    state
        .node
        .federation
        .aleph_bft_network_inbound
        .read()
        .await
        .clone()
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "AlephBFT network message receiver is not available",
            )
                .into_response()
        })
}

#[instrument(skip_all)]
pub(super) async fn post_aleph_bft_network_message(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationAlephBftNetworkMessageRequest>>,
) -> Result<Json<FederationAlephBftNetworkMessageResponse>, Response> {
    let kind = FederationRestMessageKind::AlephBftNetworkMessage;
    let verified = admit_private_request(&state, &payload, kind).await?;
    payload
        .payload
        .ensure_admissible_size()
        .map_err(federation_error_response)?;
    let federation_id = federation_runtime_config(&state)?.federation_id();
    let inbound = inbound_network_receiver(&state).await?;
    inbound
        .queue_request(&payload.payload)
        .map_err(cdk_error_response)?;
    state
        .node
        .record_federation_sequence(kind, verified.sender(), verified.sequence())
        .await;

    Ok(Json(FederationAlephBftNetworkMessageResponse::new(
        federation_id,
        payload.payload.session_id,
    )))
}

#[instrument(skip_all)]
pub(super) async fn post_aleph_bft_network_message_batch(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationAlephBftNetworkMessageBatchRequest>>,
) -> Result<Json<FederationAlephBftNetworkMessageBatchResponse>, Response> {
    let kind = FederationRestMessageKind::AlephBftNetworkMessageBatch;
    let verified = admit_private_request(&state, &payload, kind).await?;
    payload
        .payload
        .ensure_admissible_size()
        .map_err(federation_error_response)?;
    let federation_id = federation_runtime_config(&state)?.federation_id();
    let inbound = inbound_network_receiver(&state).await?;
    let (accepted_count, _) = inbound
        .queue_batch_request(&payload.payload)
        .map_err(cdk_error_response)?;
    state
        .node
        .record_federation_sequence(kind, verified.sender(), verified.sequence())
        .await;

    Ok(Json(FederationAlephBftNetworkMessageBatchResponse::new(
        federation_id,
        payload.payload.session_id,
        accepted_count,
    )))
}
