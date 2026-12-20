use axum::extract::{Json, State};
use axum::response::Response;
use cdk::federation::{
    FederationLocalStatusResponse, FederationPeerStatus, FederationPeerStatusRequest,
    FederationRestMessageKind, FederationSignedRequest,
};
use tracing::instrument;

use crate::MintState;

use super::{admit_private_request, anyhow_response};

#[instrument(skip_all)]
pub(super) async fn post_status(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationPeerStatusRequest>>,
) -> Result<Json<FederationPeerStatus>, Response> {
    let verified =
        admit_private_request(&state, &payload, FederationRestMessageKind::Status).await?;
    state
        .node
        .record_federation_sequence(
            FederationRestMessageKind::Status,
            verified.sender(),
            verified.sequence(),
        )
        .await;
    let peer_status = cdk_federation::local_peer_status(&state.node)
        .await
        .map_err(anyhow_response)?;
    Ok(Json(peer_status))
}

#[instrument(skip_all)]
pub(super) async fn post_local_status(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationPeerStatusRequest>>,
) -> Result<Json<FederationLocalStatusResponse>, Response> {
    let verified =
        admit_private_request(&state, &payload, FederationRestMessageKind::Status).await?;
    state
        .node
        .record_federation_sequence(
            FederationRestMessageKind::Status,
            verified.sender(),
            verified.sequence(),
        )
        .await;
    let response = state
        .node
        .local_status_response(payload.payload.include_materialized_rows)
        .await
        .map_err(anyhow_response)?;
    Ok(Json(response))
}
