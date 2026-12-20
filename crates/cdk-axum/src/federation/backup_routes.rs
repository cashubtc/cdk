use axum::extract::{Json, State};
use axum::response::Response;
use cdk::federation::{
    FederationAlephBftBackupRequest, FederationAlephBftBackupResponse, FederationRestMessageKind,
    FederationSignedRequest,
};
use tracing::instrument;

use crate::MintState;

use super::{admit_private_request, cdk_error_response, sign_federation_response};

#[instrument(skip_all)]
pub(super) async fn post_aleph_bft_backup(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationAlephBftBackupRequest>>,
) -> Result<Json<FederationSignedRequest<FederationAlephBftBackupResponse>>, Response> {
    let kind = FederationRestMessageKind::AlephBftBackup;
    let verified = admit_private_request(&state, &payload, kind).await?;
    let response = state
        .node
        .aleph_bft_backup_page(payload.payload)
        .await
        .map_err(cdk_error_response)?;
    state
        .node
        .record_federation_sequence(kind, verified.sender(), verified.sequence())
        .await;
    sign_federation_response(&state, &verified, kind, response)
}
