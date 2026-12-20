//! HTTP routes serving checkpoint state snapshots and validity windows.

use axum::extract::{Json, State};
use axum::response::Response;
use cdk::federation::{
    FederationRestMessageKind, FederationSignedRequest, FederationStateTransferRequest,
    FederationStateTransferResponse, FederationStateTransferWindowRequest,
    FederationStateTransferWindowResponse,
};
use tracing::instrument;

use super::{admit_private_request, cdk_error_response};
use crate::MintState;

#[instrument(skip_all)]
pub(super) async fn post_state_transfer(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationStateTransferRequest>>,
) -> Result<Json<FederationStateTransferResponse>, Response> {
    let verified =
        admit_private_request(&state, &payload, FederationRestMessageKind::StateTransfer).await?;
    state
        .node
        .record_federation_sequence(
            FederationRestMessageKind::StateTransfer,
            verified.sender(),
            verified.sequence(),
        )
        .await;
    tracing::debug!(
        checkpoint = %payload.payload.checkpoint_id,
        next_row_index = payload.payload.next_row_index,
        "Received federation state transfer request"
    );
    state
        .node
        .state_transfer_page(&payload.payload)
        .await
        .map(Json)
        .map_err(cdk_error_response)
}

#[instrument(skip_all)]
pub(super) async fn post_state_transfer_window(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationStateTransferWindowRequest>>,
) -> Result<Json<FederationStateTransferWindowResponse>, Response> {
    let verified =
        admit_private_request(&state, &payload, FederationRestMessageKind::StateTransfer).await?;
    state
        .node
        .record_federation_sequence(
            FederationRestMessageKind::StateTransfer,
            verified.sender(),
            verified.sequence(),
        )
        .await;
    state
        .node
        .state_transfer_window_page(&payload.payload)
        .await
        .map(Json)
        .map_err(cdk_error_response)
}
