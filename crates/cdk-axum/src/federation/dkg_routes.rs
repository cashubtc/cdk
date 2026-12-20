use axum::extract::{Json, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use cdk::federation::{
    redact_federation_operator_message, FederationDkgActivationRequest,
    FederationDkgCommitmentRequest, FederationDkgError, FederationDkgReadinessRequest,
    FederationDkgRevealRequest, FederationDkgSecretShareRequest, FederationDkgSetupResponse,
    FederationDkgTranscriptSignatureRequest, FederationFrostDkgConfirmationRequest,
    FederationFrostDkgRound1Request, FederationFrostDkgRound2Request, FederationRestMessageKind,
    FederationSignedRequest, MemberId,
};
use cdk_federation::dkg::persistence::DkgIngressError;
use cdk_federation::FederationDkgAutoStartConfig;
use serde::Serialize;
use tracing::instrument;

use crate::MintState;

use super::{
    acquire_private_dkg_member_admission, acquire_private_rest_admission,
    federation_error_response, federation_runtime_config, verify_federation_request,
};

fn dkg_error_response(err: cdk::Error) -> Response {
    match err {
        cdk::Error::Federation(err) => federation_error_response(err),
        cdk::Error::Database(err) => {
            tracing::error!(
                "Federation DKG storage mutation failed: {}",
                redact_federation_operator_message(&err.to_string())
            );
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "federation DKG storage unavailable",
            )
                .into_response()
        }
        err => {
            tracing::error!(
                "Federation DKG processing failed: {}",
                redact_federation_operator_message(&err.to_string())
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "federation DKG processing failed",
            )
                .into_response()
        }
    }
}

fn dkg_ingress_error_response(err: DkgIngressError) -> Response {
    match err {
        DkgIngressError::CeremonyNotActive => (
            StatusCode::CONFLICT,
            "federation DKG ceremony is not active",
        )
            .into_response(),
        DkgIngressError::FinalizedConfigNotReady => (
            StatusCode::TOO_EARLY,
            "federation DKG finalized config is not ready",
        )
            .into_response(),
        DkgIngressError::Cdk(err) => dkg_error_response(err),
    }
}

fn active_dkg_config(
    state: &MintState,
) -> Result<std::sync::Arc<FederationDkgAutoStartConfig>, Response> {
    state
        .node
        .federation
        .dkg_auto_start_config()
        .cloned()
        .ok_or_else(|| dkg_ingress_error_response(DkgIngressError::CeremonyNotActive))
}

struct DkgRequestAdmission {
    _rest_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    _member_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    _sequence_reservation: Option<super::SequenceReservationGuard>,
    verified: super::VerifiedFederationRequest,
}

async fn admit_dkg_request<T>(
    state: &MintState,
    payload: &FederationSignedRequest<T>,
    kind: FederationRestMessageKind,
) -> Result<DkgRequestAdmission, Response>
where
    T: Serialize,
{
    let rest_permit = acquire_private_rest_admission(state, kind)?;
    let (verified, sequence_reservation) = verify_federation_request(state, payload, kind).await?;
    let member_permit = acquire_private_dkg_member_admission(state, verified.sender, kind)?;
    Ok(DkgRequestAdmission {
        _rest_permit: rest_permit,
        _member_permit: member_permit,
        _sequence_reservation: sequence_reservation,
        verified,
    })
}

struct DkgRouteContext {
    state: MintState,
    verified: super::VerifiedFederationRequest,
    dkg_config: std::sync::Arc<FederationDkgAutoStartConfig>,
}

async fn handle_dkg_request<Req, F, Fut>(
    state: MintState,
    payload: FederationSignedRequest<Req>,
    kind: FederationRestMessageKind,
    handle: F,
) -> Result<Json<FederationDkgSetupResponse>, Response>
where
    Req: Serialize,
    F: FnOnce(DkgRouteContext, Req) -> Fut,
    Fut: std::future::Future<Output = Result<MemberId, Response>>,
{
    let admission = admit_dkg_request(&state, &payload, kind).await?;
    let dkg_config = active_dkg_config(&state)?;
    let runtime_config = federation_runtime_config(&state)?;
    let federation_id = runtime_config.federation_id();
    let local_member = runtime_config.member_id();
    let ctx = DkgRouteContext {
        state,
        verified: admission.verified,
        dkg_config,
    };
    let subject = handle(ctx, payload.payload).await?;
    Ok(Json(FederationDkgSetupResponse::new(
        federation_id,
        local_member,
        kind,
        subject,
    )))
}

#[instrument(skip_all)]
pub(super) async fn post_dkg_readiness(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationDkgReadinessRequest>>,
) -> Result<Json<FederationDkgSetupResponse>, Response> {
    let kind = FederationRestMessageKind::DkgReadiness;
    handle_dkg_request(state, payload, kind, |ctx, body| async move {
        let runtime = federation_runtime_config(&ctx.state)?;
        body.validate(
            runtime.public_config(),
            ctx.dkg_config.ceremony_id,
            &ctx.dkg_config.keyset_spec,
        )
        .map_err(federation_error_response)?;
        ctx.state
            .node
            .record_federation_sequence(kind, ctx.verified.sender, ctx.verified.sequence)
            .await;
        Ok(ctx.verified.sender)
    })
    .await
}

#[instrument(skip_all)]
pub(super) async fn post_dkg_commitment(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationDkgCommitmentRequest>>,
) -> Result<Json<FederationDkgSetupResponse>, Response> {
    let kind = FederationRestMessageKind::DkgCommitment;
    handle_dkg_request(state, payload, kind, |ctx, body| async move {
        let runtime = federation_runtime_config(&ctx.state)?;
        body.validate_sender_for_ceremony(
            runtime.public_config(),
            ctx.verified.sender,
            ctx.dkg_config.ceremony_id,
        )
        .map_err(federation_error_response)?;
        ctx.state
            .node
            .federation
            .persist_dkg_commitment(&body.commitment, ctx.verified.sender, ctx.verified.sequence)
            .await
            .map_err(dkg_error_response)?;
        Ok(body.commitment.member_id)
    })
    .await
}

#[instrument(skip_all)]
pub(super) async fn post_dkg_reveal(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationDkgRevealRequest>>,
) -> Result<Json<FederationDkgSetupResponse>, Response> {
    let kind = FederationRestMessageKind::DkgReveal;
    handle_dkg_request(state, payload, kind, |ctx, body| async move {
        let runtime = federation_runtime_config(&ctx.state)?;
        body.validate_sender_for_ceremony(
            runtime.public_config(),
            ctx.verified.sender,
            ctx.dkg_config.ceremony_id,
            &ctx.dkg_config.keyset_spec,
        )
        .map_err(federation_error_response)?;
        ctx.state
            .node
            .federation
            .persist_dkg_reveal(&body.reveal, ctx.verified.sender, ctx.verified.sequence)
            .await
            .map_err(dkg_error_response)?;
        Ok(body.reveal.member_id)
    })
    .await
}

#[instrument(skip_all)]
pub(super) async fn post_dkg_secret_share(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationDkgSecretShareRequest>>,
) -> Result<Json<FederationDkgSetupResponse>, Response> {
    let kind = FederationRestMessageKind::DkgSecretShare;
    handle_dkg_request(state, payload, kind, |ctx, body| async move {
        let runtime = federation_runtime_config(&ctx.state)?;
        body.validate_sender_receiver_for_ceremony(
            runtime.public_config(),
            ctx.verified.sender,
            runtime.member_id(),
            ctx.dkg_config.ceremony_id,
            &ctx.dkg_config.keyset_spec,
        )
        .map_err(federation_error_response)?;
        ctx.state
            .node
            .federation
            .persist_dkg_secret_share_contribution(
                &body,
                ctx.verified.sender,
                ctx.verified.sequence,
            )
            .await
            .map_err(dkg_error_response)?;
        Ok(body.sender)
    })
    .await
}

#[instrument(skip_all)]
pub(super) async fn post_frost_dkg_round1(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationFrostDkgRound1Request>>,
) -> Result<Json<FederationDkgSetupResponse>, Response> {
    let kind = FederationRestMessageKind::FrostDkgRound1;
    handle_dkg_request(state, payload, kind, |ctx, body| async move {
        let runtime = federation_runtime_config(&ctx.state)?;
        if body.context.ceremony_id != ctx.dkg_config.ceremony_id
            || body.context.root_key_epoch != ctx.dkg_config.root_key_epoch
        {
            return Err(federation_error_response(
                cdk::federation::FederationError::Dkg(FederationDkgError::Transcript {
                    reason: "FROST round one belongs to another ceremony or root epoch",
                }),
            ));
        }
        body.decode_package(runtime.public_config(), ctx.verified.sender)
            .map_err(federation_error_response)?;
        ctx.state
            .node
            .federation
            .persist_frost_dkg_round1(&body, ctx.verified.sender, ctx.verified.sequence)
            .await
            .map_err(dkg_error_response)?;
        Ok(ctx.verified.sender)
    })
    .await
}

#[instrument(skip_all)]
pub(super) async fn post_frost_dkg_round2(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationFrostDkgRound2Request>>,
) -> Result<Json<FederationDkgSetupResponse>, Response> {
    let kind = FederationRestMessageKind::FrostDkgRound2;
    handle_dkg_request(state, payload, kind, |ctx, body| async move {
        ctx.state
            .node
            .federation
            .ingest_frost_dkg_round2(&body, ctx.verified.sender, ctx.verified.sequence)
            .await
            .map_err(dkg_ingress_error_response)?;
        Ok(ctx.verified.sender)
    })
    .await
}

#[instrument(skip_all)]
pub(super) async fn post_frost_dkg_confirmation(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationFrostDkgConfirmationRequest>>,
) -> Result<Json<FederationDkgSetupResponse>, Response> {
    let kind = FederationRestMessageKind::FrostDkgConfirmation;
    handle_dkg_request(state, payload, kind, |ctx, body| async move {
        ctx.state
            .node
            .federation
            .ingest_frost_dkg_confirmation(&body, ctx.verified.sender, ctx.verified.sequence)
            .await
            .map_err(dkg_ingress_error_response)?;
        Ok(ctx.verified.sender)
    })
    .await
}

#[instrument(skip_all)]
pub(super) async fn post_dkg_transcript_signature(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationDkgTranscriptSignatureRequest>>,
) -> Result<Json<FederationDkgSetupResponse>, Response> {
    let kind = FederationRestMessageKind::DkgTranscriptSignature;
    handle_dkg_request(state, payload, kind, |ctx, body| async move {
        let runtime = federation_runtime_config(&ctx.state)?;
        body.validate_sender(runtime.public_config(), ctx.verified.sender)
            .map_err(federation_error_response)?;
        ctx.state
            .node
            .federation
            .persist_dkg_transcript_signature(&body, ctx.verified.sender, ctx.verified.sequence)
            .await
            .map_err(dkg_error_response)?;
        Ok(body.signer)
    })
    .await
}

#[instrument(skip_all)]
pub(super) async fn post_dkg_activation(
    State(state): State<MintState>,
    Json(payload): Json<FederationSignedRequest<FederationDkgActivationRequest>>,
) -> Result<Json<FederationDkgSetupResponse>, Response> {
    let kind = FederationRestMessageKind::DkgActivation;
    handle_dkg_request(state, payload, kind, |ctx, body| async move {
        ctx.state
            .node
            .federation
            .ingest_dkg_activation(&body, ctx.verified.sender, ctx.verified.sequence)
            .await
            .map_err(dkg_ingress_error_response)?;
        Ok(body.signer)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dkg_error_response_distinguishes_storage_from_internal_failure() {
        let storage = dkg_error_response(cdk::Error::Database(cdk::cdk_database::Error::Duplicate));
        assert_eq!(storage.status(), StatusCode::SERVICE_UNAVAILABLE);

        let internal = dkg_error_response(cdk::Error::Custom(
            "private internal response detail".to_string(),
        ));
        assert_eq!(internal.status(), StatusCode::INTERNAL_SERVER_ERROR);

        assert_eq!(
            dkg_ingress_error_response(DkgIngressError::FinalizedConfigNotReady).status(),
            StatusCode::TOO_EARLY
        );
    }
}
