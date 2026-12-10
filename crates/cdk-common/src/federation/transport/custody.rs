//! Application custody (Virtual MuSig2 and Threshold DH) transport payloads.

use serde::{Deserialize, Serialize};

use super::super::{FederationId, MemberId, Result};
use super::{
    decode_custody_scope, ensure_rest_version, frost_signing_error, frost_signing_invalid,
    validate_custody_context, FEDERATION_REST_API_VERSION,
};

/// Coordinator request for one durable application virtual MuSig2 commitment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationApplicationVirtualMusigCommitmentRequest {
    /// Private custody payload version.
    pub version: u16,
    /// Canonical protocol-separated signing context.
    pub context: Vec<u8>,
    /// Canonical application signing derivation.
    pub derivation: Vec<u8>,
    /// Canonical accepted-operation authorization.
    pub authorization: Vec<u8>,
}

impl FederationApplicationVirtualMusigCommitmentRequest {
    /// Construct one bounded virtual MuSig2 round-one request.
    #[must_use]
    pub fn new(
        context: &cdk_frost::SigningSessionContext,
        derivation: &cdk_frost::SigningDerivation,
        authorization: &cdk_frost::AuthorizationRequest,
    ) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            context: context.encode(),
            derivation: derivation.encode(),
            authorization: authorization.encode(),
        }
    }

    /// Decode and verify all session, signer, derivation, and application bindings.
    pub fn decode(
        &self,
        federation_id: FederationId,
        signer: MemberId,
    ) -> Result<(
        cdk_frost::SigningSessionContext,
        cdk_frost::SigningDerivation,
        cdk_frost::AuthorizationRequest,
    )> {
        ensure_rest_version(self.version)?;
        decode_custody_scope(
            &self.context,
            &self.derivation,
            &self.authorization,
            federation_id,
            signer,
            Some(cdk_frost::CustodyProtocol::VirtualMusig2),
        )
    }
}

/// Signed participant response containing one durable application virtual nonce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationApplicationVirtualMusigCommitmentResponse {
    /// Private custody payload version.
    pub version: u16,
    /// Protocol-separated session identifier.
    pub session_id: [u8; 32],
    /// Canonical public virtual MuSig2 nonce commitment.
    pub commitment: Vec<u8>,
}

impl FederationApplicationVirtualMusigCommitmentResponse {
    /// Construct a response after durable commitment publication.
    #[must_use]
    pub fn new(commitment: &cdk_frost::VirtualMusigNonceCommitment) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            session_id: commitment.session_id().to_bytes(),
            commitment: commitment.encode(),
        }
    }

    /// Decode and verify the exact expected session and participant.
    pub fn decode(
        &self,
        signer: MemberId,
        context: &cdk_frost::SigningSessionContext,
    ) -> Result<cdk_frost::VirtualMusigNonceCommitment> {
        ensure_rest_version(self.version)?;
        let commitment = cdk_frost::VirtualMusigNonceCommitment::decode(&self.commitment, context)
            .map_err(frost_signing_error)?;
        if self.session_id != context.session_id().to_bytes()
            || commitment.participant().get() != signer.get()
        {
            return Err(frost_signing_invalid(
                "application virtual commitment has the wrong signer or session",
            ));
        }
        Ok(commitment)
    }
}

/// Coordinator request for one finalized application virtual MuSig2 partial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationApplicationVirtualMusigPartialRequest {
    /// Private custody payload version.
    pub version: u16,
    /// Canonical protocol-separated signing context.
    pub context: Vec<u8>,
    /// Selected signer's durable nonce identifier.
    pub nonce_id: [u8; 32],
    /// Canonical accepted-operation authorization.
    pub authorization: Vec<u8>,
    /// Complete canonically ordered virtual nonce set.
    pub commitment_set: Vec<u8>,
    /// Exact finalized outer BIP327 transcript.
    pub transcript: Vec<u8>,
    /// Commitment to every byte of the finalized transcript.
    pub transcript_binding: [u8; 32],
}

impl FederationApplicationVirtualMusigPartialRequest {
    /// Construct one exact virtual MuSig2 round-two request.
    #[must_use]
    pub fn new(
        context: &cdk_frost::SigningSessionContext,
        nonce_id: cdk_frost::VirtualMusigNonceId,
        authorization: &cdk_frost::AuthorizationRequest,
        commitments: &cdk_frost::VirtualMusigNonceCommitmentSet,
        transcript: &cdk_frost::VirtualMusigTranscript,
    ) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            context: context.encode(),
            nonce_id: nonce_id.to_bytes(),
            authorization: authorization.encode(),
            commitment_set: commitments.encode(),
            transcript: transcript.encode(),
            transcript_binding: transcript.binding(),
        }
    }

    /// Decode and cross-check the exact signer, commitment set, and transcript.
    pub fn decode(
        &self,
        federation_id: FederationId,
        signer: MemberId,
    ) -> Result<(
        cdk_frost::SigningSessionContext,
        cdk_frost::VirtualMusigNonceId,
        cdk_frost::AuthorizationRequest,
        cdk_frost::VirtualMusigNonceCommitmentSet,
        cdk_frost::VirtualMusigTranscript,
    )> {
        ensure_rest_version(self.version)?;
        let context =
            cdk_frost::SigningSessionContext::decode(&self.context).map_err(frost_signing_error)?;
        let authorization = cdk_frost::AuthorizationRequest::decode(&self.authorization)
            .map_err(frost_signing_error)?;
        validate_custody_context(
            &context,
            &authorization,
            federation_id,
            signer,
            Some(cdk_frost::CustodyProtocol::VirtualMusig2),
        )?;
        let commitments =
            cdk_frost::VirtualMusigNonceCommitmentSet::decode(&self.commitment_set, &context)
                .map_err(frost_signing_error)?;
        let transcript = cdk_frost::VirtualMusigTranscript::decode(&self.transcript)
            .map_err(frost_signing_error)?;
        let signer = cdk_frost::MemberId::new(signer.get()).map_err(frost_signing_error)?;
        let own = commitments.commitments().get(&signer).ok_or_else(|| {
            frost_signing_invalid("application virtual commitment set omits the receiving signer")
        })?;
        let commitment_signers = commitments
            .commitments()
            .keys()
            .copied()
            .collect::<Vec<_>>();
        if commitment_signers != context.signer_set()
            || own.nonce_id().to_bytes() != self.nonce_id
            || transcript.session_id() != context.session_id()
            || transcript.message() != context.message_commitment()
            || transcript.binding() != self.transcript_binding
            || commitments
                .aggregate_public_nonce()
                .map_err(frost_signing_error)?
                != transcript.user_public_nonce()
        {
            return Err(frost_signing_invalid(
                "application virtual partial request bindings are inconsistent",
            ));
        }
        Ok((
            context,
            own.nonce_id(),
            authorization,
            commitments,
            transcript,
        ))
    }
}

/// Signed participant response containing one verified application virtual partial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationApplicationVirtualMusigPartialResponse {
    /// Private custody payload version.
    pub version: u16,
    /// Exact finalized transcript binding.
    pub transcript_binding: [u8; 32],
    /// Canonical participant partial.
    pub partial: Vec<u8>,
}

impl FederationApplicationVirtualMusigPartialResponse {
    /// Construct a response after durable nonce consumption.
    #[must_use]
    pub fn new(partial: &cdk_frost::VirtualMusigPartialShare) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            transcript_binding: partial.transcript_binding(),
            partial: partial.encode(),
        }
    }

    /// Decode and verify signer, session, and finalized transcript ownership.
    pub fn decode(
        &self,
        signer: MemberId,
        expected_session: cdk_frost::SigningSessionId,
        expected_transcript_binding: [u8; 32],
    ) -> Result<cdk_frost::VirtualMusigPartialShare> {
        ensure_rest_version(self.version)?;
        let partial = cdk_frost::VirtualMusigPartialShare::decode(&self.partial)
            .map_err(frost_signing_error)?;
        if partial.participant().get() != signer.get()
            || partial.session_id() != expected_session
            || partial.transcript_binding() != expected_transcript_binding
            || self.transcript_binding != expected_transcript_binding
        {
            return Err(frost_signing_invalid(
                "application virtual partial has the wrong signer, session, or transcript",
            ));
        }
        Ok(partial)
    }
}

/// Coordinator request for one verifiable application threshold-DH contribution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationApplicationThresholdDhRequest {
    /// Private custody payload version.
    pub version: u16,
    /// Canonical protocol-separated signing context.
    pub context: Vec<u8>,
    /// Canonical application derivation.
    pub derivation: Vec<u8>,
    /// Canonical accepted-operation authorization.
    pub authorization: Vec<u8>,
    /// Exact canonical threshold-DH input.
    pub request: Vec<u8>,
    /// Commitment to the exact threshold-DH input.
    pub request_binding: [u8; 32],
}

impl FederationApplicationThresholdDhRequest {
    /// Construct one bounded operation-bound threshold-DH request.
    #[must_use]
    pub fn new(
        context: &cdk_frost::SigningSessionContext,
        derivation: &cdk_frost::SigningDerivation,
        authorization: &cdk_frost::AuthorizationRequest,
        request: &cdk_frost::ThresholdDhRequest,
    ) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            context: context.encode(),
            derivation: derivation.encode(),
            authorization: authorization.encode(),
            request: request.encode(),
            request_binding: request.binding(),
        }
    }

    /// Decode and verify every request, derivation, session, and signer binding.
    pub fn decode(
        &self,
        federation_id: FederationId,
        signer: MemberId,
    ) -> Result<(
        cdk_frost::SigningSessionContext,
        cdk_frost::SigningDerivation,
        cdk_frost::AuthorizationRequest,
        cdk_frost::ThresholdDhRequest,
    )> {
        ensure_rest_version(self.version)?;
        let (context, derivation, authorization) = decode_custody_scope(
            &self.context,
            &self.derivation,
            &self.authorization,
            federation_id,
            signer,
            Some(cdk_frost::CustodyProtocol::ThresholdDh),
        )?;
        let request =
            cdk_frost::ThresholdDhRequest::decode(&self.request).map_err(frost_signing_error)?;
        if request.session_id() != context.session_id()
            || request.context() != context.message_commitment()
            || request.binding() != self.request_binding
        {
            return Err(frost_signing_invalid(
                "application threshold-DH request bindings are inconsistent",
            ));
        }
        Ok((context, derivation, authorization, request))
    }
}

/// Signed participant response containing one DLEQ-proven threshold-DH share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationApplicationThresholdDhResponse {
    /// Private custody payload version.
    pub version: u16,
    /// Commitment to the exact threshold-DH input.
    pub request_binding: [u8; 32],
    /// Canonical share and standalone DLEQ proof.
    pub share: Vec<u8>,
}

impl FederationApplicationThresholdDhResponse {
    /// Construct a response from a durably cached threshold-DH result.
    #[must_use]
    pub fn new(share: &cdk_frost::ThresholdDhShare) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            request_binding: share.request_binding(),
            share: share.encode(),
        }
    }

    /// Decode and verify the exact expected signer, session, and request.
    pub fn decode(
        &self,
        signer: MemberId,
        expected_session: cdk_frost::SigningSessionId,
        expected_request_binding: [u8; 32],
    ) -> Result<cdk_frost::ThresholdDhShare> {
        ensure_rest_version(self.version)?;
        let share =
            cdk_frost::ThresholdDhShare::decode(&self.share).map_err(frost_signing_error)?;
        if share.participant().get() != signer.get()
            || share.session_id() != expected_session
            || share.request_binding() != expected_request_binding
            || self.request_binding != expected_request_binding
        {
            return Err(frost_signing_invalid(
                "application threshold-DH share has the wrong signer, session, or request",
            ));
        }
        Ok(share)
    }
}

/// Coordinator request to permanently burn one application custody protocol session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationApplicationCustodyAbortRequest {
    /// Private custody payload version.
    pub version: u16,
    /// Canonical protocol-separated signing context.
    pub context: Vec<u8>,
    /// Canonical accepted-operation authorization.
    pub authorization: Vec<u8>,
    /// Terminal reason for burning ambiguous local protocol state.
    pub reason: cdk_frost::NonceBurnReason,
}

impl FederationApplicationCustodyAbortRequest {
    /// Construct an exact session-bound application custody abort.
    #[must_use]
    pub fn new(
        context: &cdk_frost::SigningSessionContext,
        authorization: &cdk_frost::AuthorizationRequest,
        reason: cdk_frost::NonceBurnReason,
    ) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            context: context.encode(),
            authorization: authorization.encode(),
            reason,
        }
    }

    /// Decode and validate the application protocol, application, session, and signer.
    pub fn decode(
        &self,
        federation_id: FederationId,
        signer: MemberId,
    ) -> Result<(
        cdk_frost::SigningSessionContext,
        cdk_frost::AuthorizationRequest,
        cdk_frost::NonceBurnReason,
    )> {
        ensure_rest_version(self.version)?;
        let context =
            cdk_frost::SigningSessionContext::decode(&self.context).map_err(frost_signing_error)?;
        let authorization = cdk_frost::AuthorizationRequest::decode(&self.authorization)
            .map_err(frost_signing_error)?;
        if !matches!(
            context.protocol(),
            cdk_frost::CustodyProtocol::VirtualMusig2 | cdk_frost::CustodyProtocol::ThresholdDh
        ) {
            return Err(frost_signing_invalid(
                "application custody abort uses an ordinary FROST session",
            ));
        }
        validate_custody_context(
            &context,
            &authorization,
            federation_id,
            signer,
            Some(context.protocol()),
        )?;
        Ok((context, authorization, self.reason))
    }
}
