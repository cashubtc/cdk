//! HTTP routes for Bark custody.

use axum::extract::{Json, State};
use axum::response::Response;
use cdk::federation::{
    FederationBarkCustodyAbortRequest, FederationBarkThresholdDhRequest,
    FederationBarkThresholdDhResponse, FederationBarkVirtualMusigCommitmentRequest,
    FederationBarkVirtualMusigCommitmentResponse, FederationBarkVirtualMusigPartialRequest,
    FederationBarkVirtualMusigPartialResponse, FederationFrostSigningAck,
    FederationRestMessageKind, FederationSignedRequest,
};
use tracing::instrument;

use crate::MintState;

use super::frost_signing_routes::handle_signed_custody_request;

#[instrument(skip_all)]
pub async fn post_bark_virtual_musig_commitment(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationBarkVirtualMusigCommitmentRequest>>,
) -> Result<Json<FederationSignedRequest<FederationBarkVirtualMusigCommitmentResponse>>, Response> {
    handle_signed_custody_request(
        state,
        payload,
        FederationRestMessageKind::ApplicationVirtualMusigCommitment,
        true,
        |ctx, body| async move {
            let (context, derivation, authorization) =
                body.decode(ctx.federation_id, ctx.member_id)?;
            let commitment = ctx
                .signing
                .commit_bark_virtual_musig(
                    &ctx.state.mint,
                    &context,
                    &derivation,
                    &authorization,
                    Some(ctx.sender),
                )
                .await?;
            Ok(FederationBarkVirtualMusigCommitmentResponse::new(
                &commitment,
            ))
        },
    )
    .await
}

#[instrument(skip_all)]
pub async fn post_bark_virtual_musig_partial(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationBarkVirtualMusigPartialRequest>>,
) -> Result<Json<FederationSignedRequest<FederationBarkVirtualMusigPartialResponse>>, Response> {
    handle_signed_custody_request(
        state,
        payload,
        FederationRestMessageKind::ApplicationVirtualMusigPartial,
        true,
        |ctx, body| async move {
            let (context, nonce_id, authorization, commitments, transcript) =
                body.decode(ctx.federation_id, ctx.member_id)?;
            let partial = ctx
                .signing
                .sign_bark_virtual_musig(
                    &ctx.state.mint,
                    &context,
                    nonce_id,
                    &authorization,
                    &commitments,
                    &transcript,
                    Some(ctx.sender),
                )
                .await?;
            Ok(FederationBarkVirtualMusigPartialResponse::new(&partial))
        },
    )
    .await
}

#[instrument(skip_all)]
pub async fn post_bark_threshold_dh(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationBarkThresholdDhRequest>>,
) -> Result<Json<FederationSignedRequest<FederationBarkThresholdDhResponse>>, Response> {
    handle_signed_custody_request(
        state,
        payload,
        FederationRestMessageKind::ApplicationThresholdDh,
        true,
        |ctx, body| async move {
            let (context, derivation, authorization, request) =
                body.decode(ctx.federation_id, ctx.member_id)?;
            let share = ctx
                .signing
                .bark_threshold_dh(
                    &ctx.state.mint,
                    &context,
                    &derivation,
                    &authorization,
                    &request,
                    Some(ctx.sender),
                )
                .await?;
            Ok(FederationBarkThresholdDhResponse::new(&share))
        },
    )
    .await
}

#[instrument(skip_all)]
pub async fn post_bark_custody_abort(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationBarkCustodyAbortRequest>>,
) -> Result<Json<FederationSignedRequest<FederationFrostSigningAck>>, Response> {
    let kind = FederationRestMessageKind::ApplicationCustodyAbort;
    handle_signed_custody_request(state, payload, kind, false, |ctx, body| async move {
        let (context, authorization, reason) = body.decode(ctx.federation_id, ctx.member_id)?;
        ctx.signing
            .abort_bark_custody(
                &ctx.state.mint,
                &context,
                &authorization,
                reason,
                Some(ctx.sender),
            )
            .await?;
        Ok(FederationFrostSigningAck::new(context.session_id(), kind))
    })
    .await
}
