//! Shared authenticated private federation request admission and signed response helpers.
//!
//! This module owns only the common, side-effect-free transport boundary:
//! bounded global admission plus signed-envelope verification and response signing.
//! Route handlers retain their message-class-specific validation and sequence-consumption
//! point, especially for DKG's durable atomic replay protection.

use axum::extract::Json;
use axum::response::Response;
use cdk::federation::{FederationRestMessageKind, FederationSignedRequest};
use serde::Serialize;

use crate::MintState;

use super::{
    acquire_private_rest_admission, federation_error_response, federation_runtime_config,
    verify_federation_request, SequenceReservationGuard, VerifiedFederationRequest,
};

/// Verified private request that retains its global admission permit.
#[derive(Debug)]
pub(crate) struct AdmittedFederationRequest {
    /// Signed sender and sequence, verified with an in-flight sequence reservation.
    pub(crate) verified: VerifiedFederationRequest,
    _admission: Option<tokio::sync::OwnedSemaphorePermit>,
    _sequence_reservation: Option<SequenceReservationGuard>,
}

impl AdmittedFederationRequest {
    /// Verified sender identity.
    pub(crate) fn sender(&self) -> cdk::federation::MemberId {
        self.verified.sender
    }

    /// Verified request sequence.
    pub(crate) fn sequence(&self) -> u64 {
        self.verified.sequence
    }
}

/// Acquire global private-request admission and verify the signed envelope.
///
/// Reserves the sequence while the request is in flight (preventing concurrent
/// duplicate acceptance) and releases it automatically if the handler exits
/// without committing the sequence.
pub(crate) async fn admit_private_request<T>(
    state: &MintState,
    request: &FederationSignedRequest<T>,
    kind: FederationRestMessageKind,
) -> Result<AdmittedFederationRequest, Response>
where
    T: Serialize,
{
    let admission = acquire_private_rest_admission(state, kind)?;
    let (verified, sequence_reservation) = verify_federation_request(state, request, kind).await?;
    Ok(AdmittedFederationRequest {
        verified,
        _admission: admission,
        _sequence_reservation: sequence_reservation,
    })
}

/// Sign a private federation response envelope bound to the admitted request's sender and sequence.
pub(crate) fn sign_federation_response<R>(
    state: &MintState,
    verified: &AdmittedFederationRequest,
    kind: FederationRestMessageKind,
    payload: R,
) -> Result<Json<FederationSignedRequest<R>>, Response>
where
    R: Serialize,
{
    let runtime_config = federation_runtime_config(state)?;
    let response = FederationSignedRequest::new_signed(
        runtime_config.federation_id(),
        verified.sender(),
        verified.sequence(),
        kind,
        payload,
        runtime_config.private_config(),
    )
    .map_err(federation_error_response)?;
    Ok(Json(response))
}
