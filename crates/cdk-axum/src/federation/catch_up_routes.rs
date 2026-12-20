use axum::extract::{Json, State};
use axum::response::Response;
use cdk::federation::{
    FederationJournalCatchUpRequest, FederationJournalCatchUpResponse, FederationRestMessageKind,
    FederationSignedRequest,
};
use tracing::instrument;

use crate::MintState;

use super::{admit_private_request, cdk_error_response};

#[instrument(skip_all)]
pub(super) async fn post_journal(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationJournalCatchUpRequest>>,
) -> Result<Json<FederationJournalCatchUpResponse>, Response> {
    let verified =
        admit_private_request(&state, &payload, FederationRestMessageKind::CatchUp).await?;
    state
        .node
        .record_federation_sequence(
            FederationRestMessageKind::CatchUp,
            verified.sender(),
            verified.sequence(),
        )
        .await;
    tracing::debug!(
        next_index = payload.payload.next_index,
        limit = ?payload.payload.limit,
        "Received federation journal catch-up request"
    );
    state
        .node
        .durable_catch_up_response(&payload.payload)
        .await
        .map(Json)
        .map_err(cdk_error_response)
}
