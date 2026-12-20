//! HTTP routes for FROST signing.

use axum::extract::{Json, State};
use axum::response::{IntoResponse, Response};
use cdk::federation::{
    FederationFrostAggregateResultNotification, FederationFrostBatchAggregateResultNotification,
    FederationFrostBatchCommitmentRequest, FederationFrostBatchCommitmentResponse,
    FederationFrostBatchSignatureShareResponse, FederationFrostBatchSigningAbortRequest,
    FederationFrostBatchSigningAck, FederationFrostBatchSigningPackageRequest,
    FederationFrostCommitmentRequest, FederationFrostCommitmentResponse,
    FederationFrostSignatureShareResponse, FederationFrostSigningAbortRequest,
    FederationFrostSigningAck, FederationFrostSigningPackageRequest, FederationId,
    FederationRestMessageKind, FederationSignedRequest, MemberId,
};
use cdk_federation::custody::frost_signing::{signing_runtime, FederationFrostSigningRuntime};
use serde::Serialize;
use tracing::instrument;

use crate::MintState;

use super::{
    admit_private_request, federation_error_response, federation_runtime_config,
    sign_federation_response,
};

pub(crate) fn signing_unavailable_response() -> Response {
    (
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "federation FROST signing is unavailable",
    )
        .into_response()
}

pub(crate) fn signing_error_response(error: cdk::Error) -> Response {
    match error {
        cdk::Error::Federation(error) => federation_error_response(error),
        error => {
            tracing::error!(
                "Federation FROST signing failed: {}",
                cdk::federation::redact_federation_operator_message(&error.to_string())
            );
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "federation FROST signing failed closed",
            )
                .into_response()
        }
    }
}

pub(crate) struct CustodyRouteContext {
    pub(crate) state: MintState,
    pub(crate) signing: FederationFrostSigningRuntime,
    pub(crate) federation_id: FederationId,
    pub(crate) member_id: MemberId,
    pub(crate) sender: MemberId,
}

pub(crate) async fn handle_signed_custody_request<Req, Resp, F, Fut>(
    state: MintState,
    payload: FederationSignedRequest<Req>,
    kind: FederationRestMessageKind,
    require_ready: bool,
    execute: F,
) -> Result<Json<FederationSignedRequest<Resp>>, Response>
where
    Req: Serialize,
    Resp: Serialize,
    F: FnOnce(CustodyRouteContext, Req) -> Fut,
    Fut: std::future::Future<Output = Result<Resp, cdk::Error>>,
{
    let verified = admit_private_request(&state, &payload, kind).await?;
    if require_ready {
        state
            .node
            .ensure_federation_ready_for_authoritative_read()
            .await
            .map_err(signing_error_response)?;
    }
    let runtime_config = federation_runtime_config(&state)?;
    let federation_id = runtime_config.federation_id();
    let member_id = runtime_config.member_id();
    let signing = signing_runtime(&state.node)
        .cloned()
        .ok_or_else(signing_unavailable_response)?;
    let ctx = CustodyRouteContext {
        state: state.clone(),
        signing,
        federation_id,
        member_id,
        sender: verified.sender(),
    };
    let response_payload = execute(ctx, payload.payload)
        .await
        .map_err(signing_error_response)?;
    state
        .node
        .record_federation_sequence(kind, verified.sender(), verified.sequence())
        .await;
    sign_federation_response(&state, &verified, kind, response_payload)
}

#[instrument(skip_all)]
pub async fn post_frost_signing_commitment(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationFrostCommitmentRequest>>,
) -> Result<Json<FederationSignedRequest<FederationFrostCommitmentResponse>>, Response> {
    handle_signed_custody_request(
        state,
        payload,
        FederationRestMessageKind::FrostSigningCommitment,
        true,
        |ctx, body| async move {
            let (context, derivation, authorization) =
                body.decode(ctx.federation_id, ctx.member_id)?;
            let commitment = ctx
                .signing
                .commit(
                    &ctx.state.mint,
                    &context,
                    &derivation,
                    &authorization,
                    Some(ctx.sender),
                )
                .await?;
            Ok(FederationFrostCommitmentResponse::new(&commitment))
        },
    )
    .await
}

#[instrument(skip_all)]
pub async fn post_frost_signing_package(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationFrostSigningPackageRequest>>,
) -> Result<Json<FederationSignedRequest<FederationFrostSignatureShareResponse>>, Response> {
    handle_signed_custody_request(
        state,
        payload,
        FederationRestMessageKind::FrostSigningPackage,
        true,
        |ctx, body| async move {
            let package_hash = body.package_hash;
            let (context, nonce_id, authorization, commitments) =
                body.decode(ctx.federation_id, ctx.member_id)?;
            let share = ctx
                .signing
                .sign(
                    &ctx.state.mint,
                    &context,
                    nonce_id,
                    &authorization,
                    &commitments,
                    Some(ctx.sender),
                )
                .await?;
            Ok(FederationFrostSignatureShareResponse::new(
                package_hash,
                &share,
            ))
        },
    )
    .await
}

#[instrument(skip_all)]
pub async fn post_frost_signing_abort(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationFrostSigningAbortRequest>>,
) -> Result<Json<FederationSignedRequest<FederationFrostSigningAck>>, Response> {
    let kind = FederationRestMessageKind::FrostSigningAbort;
    handle_signed_custody_request(state, payload, kind, false, |ctx, body| async move {
        let (context, authorization, reason) = body.decode(ctx.federation_id, ctx.member_id)?;
        ctx.signing
            .abort(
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

#[instrument(skip_all)]
pub async fn post_frost_aggregate_result(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationFrostAggregateResultNotification>>,
) -> Result<Json<FederationSignedRequest<FederationFrostSigningAck>>, Response> {
    let kind = FederationRestMessageKind::FrostAggregateResult;
    handle_signed_custody_request(state, payload, kind, false, |ctx, body| async move {
        let (context, authorization, package_hash, signature) = body.decode()?;
        ctx.signing
            .record_aggregate(
                &ctx.state.mint,
                &context,
                &authorization,
                package_hash,
                signature,
                Some(ctx.sender),
            )
            .await?;
        Ok(FederationFrostSigningAck::new(context.session_id(), kind))
    })
    .await
}

#[instrument(skip_all)]
pub async fn post_frost_signing_batch_commitment(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationFrostBatchCommitmentRequest>>,
) -> Result<Json<FederationSignedRequest<FederationFrostBatchCommitmentResponse>>, Response> {
    handle_signed_custody_request(
        state,
        payload,
        FederationRestMessageKind::FrostSigningBatchCommitment,
        true,
        |ctx, body| async move {
            let items = body.decode(ctx.federation_id, ctx.member_id)?;
            let commitments = ctx
                .signing
                .commit_batch(&ctx.state.mint, &items, Some(ctx.sender))
                .await?;
            let indexed = items
                .iter()
                .zip(commitments)
                .map(|(item, commitment)| (item.input_index, commitment))
                .collect::<Vec<_>>();
            Ok(FederationFrostBatchCommitmentResponse::new(&indexed))
        },
    )
    .await
}

#[instrument(skip_all)]
pub async fn post_frost_signing_batch_package(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationFrostBatchSigningPackageRequest>>,
) -> Result<Json<FederationSignedRequest<FederationFrostBatchSignatureShareResponse>>, Response> {
    handle_signed_custody_request(
        state,
        payload,
        FederationRestMessageKind::FrostSigningBatchPackage,
        true,
        |ctx, body| async move {
            let items = body.decode(ctx.federation_id, ctx.member_id)?;
            let shares = ctx
                .signing
                .sign_batch(&ctx.state.mint, &items, Some(ctx.sender))
                .await?;
            let indexed = items
                .iter()
                .zip(shares)
                .map(|(item, share)| (item.input_index, item.package_hash, share))
                .collect::<Vec<_>>();
            Ok(FederationFrostBatchSignatureShareResponse::new(&indexed))
        },
    )
    .await
}

#[instrument(skip_all)]
pub async fn post_frost_signing_batch_abort(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationFrostBatchSigningAbortRequest>>,
) -> Result<Json<FederationSignedRequest<FederationFrostBatchSigningAck>>, Response> {
    let kind = FederationRestMessageKind::FrostSigningBatchAbort;
    handle_signed_custody_request(state, payload, kind, false, |ctx, body| async move {
        let (reason, items) = body.decode(ctx.federation_id, ctx.member_id)?;
        ctx.signing
            .abort_batch(&ctx.state.mint, &items, reason, Some(ctx.sender))
            .await?;
        let session_ids = items
            .iter()
            .map(|item| item.context.session_id())
            .collect::<Vec<_>>();
        Ok(FederationFrostBatchSigningAck::new(&session_ids, kind))
    })
    .await
}

#[instrument(skip_all)]
pub async fn post_frost_aggregate_batch_result(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationFrostBatchAggregateResultNotification>>,
) -> Result<Json<FederationSignedRequest<FederationFrostBatchSigningAck>>, Response> {
    let kind = FederationRestMessageKind::FrostAggregateBatchResult;
    handle_signed_custody_request(state, payload, kind, false, |ctx, body| async move {
        let items = body.decode()?;
        ctx.signing
            .record_aggregate_batch(&ctx.state.mint, &items, Some(ctx.sender))
            .await?;
        let session_ids = items
            .iter()
            .map(|item| item.context.session_id())
            .collect::<Vec<_>>();
        Ok(FederationFrostBatchSigningAck::new(&session_ids, kind))
    })
    .await
}
