//! Ordinary FROST single and batched signing transport payloads.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::super::{FederationId, MemberId, Result};
use super::{
    decode_custody_scope, ensure_rest_version, frost_signing_error, frost_signing_invalid,
    FederationRestMessageKind, FEDERATION_REST_API_VERSION,
};

/// Coordinator request for one signer to durably reserve a FROST nonce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostCommitmentRequest {
    /// Private signing payload version.
    pub version: u16,
    /// Canonical signing-session context bytes.
    pub context: Vec<u8>,
    /// Canonical additive signing-derivation bytes.
    pub derivation: Vec<u8>,
    /// Canonical typed application-authorization bytes.
    pub authorization: Vec<u8>,
}

impl FederationFrostCommitmentRequest {
    /// Construct a bounded round-one request.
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

    /// Decode and cross-check every round-one session binding.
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
            None,
        )
    }
}

/// Signed signer response containing one durable public nonce commitment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostCommitmentResponse {
    /// Private signing payload version.
    pub version: u16,
    /// Fully bound signing session identifier.
    pub session_id: [u8; 32],
    /// Canonical public nonce commitment bytes.
    pub commitment: Vec<u8>,
}

impl FederationFrostCommitmentResponse {
    /// Construct a response from one key-manager commitment.
    #[must_use]
    pub fn new(commitment: &cdk_frost::NonceCommitment) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            session_id: commitment.session_id().to_bytes(),
            commitment: commitment.encode(),
        }
    }

    /// Decode and verify signer ownership and session identity.
    pub fn decode(
        &self,
        signer: MemberId,
        expected_session: cdk_frost::SigningSessionId,
    ) -> Result<cdk_frost::NonceCommitment> {
        ensure_rest_version(self.version)?;
        let commitment =
            cdk_frost::NonceCommitment::decode(&self.commitment).map_err(frost_signing_error)?;
        if self.session_id != expected_session.to_bytes()
            || commitment.session_id() != expected_session
            || commitment.participant().get() != signer.get()
        {
            return Err(frost_signing_invalid(
                "commitment response has the wrong signer or session",
            ));
        }
        Ok(commitment)
    }
}

/// Coordinator request delivering one exact authorized FROST signing package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostSigningPackageRequest {
    /// Private signing payload version.
    pub version: u16,
    /// Canonical signing-session context bytes.
    pub context: Vec<u8>,
    /// Local nonce selected by this signer in round one.
    pub nonce_id: [u8; 32],
    /// Canonical typed application-authorization bytes.
    pub authorization: Vec<u8>,
    /// Canonically ordered signer commitment set.
    pub commitment_set: Vec<u8>,
    /// Canonical hash of the exact session, message, and commitments.
    pub package_hash: [u8; 32],
}

impl FederationFrostSigningPackageRequest {
    /// Construct a complete round-two request.
    pub fn new(
        context: &cdk_frost::SigningSessionContext,
        nonce_id: cdk_frost::NonceId,
        authorization: &cdk_frost::AuthorizationRequest,
        commitments: &cdk_frost::NonceCommitmentSet,
    ) -> Result<Self> {
        let package_hash = cdk_frost::signing_package_hash(
            context.session_id(),
            &context.message_commitment(),
            commitments,
        )
        .map_err(frost_signing_error)?;
        Ok(Self {
            version: FEDERATION_REST_API_VERSION,
            context: context.encode(),
            nonce_id: nonce_id.to_bytes(),
            authorization: authorization.encode(),
            commitment_set: commitments.encode(),
            package_hash,
        })
    }

    /// Decode and cross-check the complete round-two package.
    pub fn decode(
        &self,
        federation_id: FederationId,
        signer: MemberId,
    ) -> Result<(
        cdk_frost::SigningSessionContext,
        cdk_frost::NonceId,
        cdk_frost::AuthorizationRequest,
        cdk_frost::NonceCommitmentSet,
    )> {
        ensure_rest_version(self.version)?;
        let context =
            cdk_frost::SigningSessionContext::decode(&self.context).map_err(frost_signing_error)?;
        let nonce_id =
            cdk_frost::NonceId::from_bytes(self.nonce_id).map_err(frost_signing_error)?;
        let authorization = cdk_frost::AuthorizationRequest::decode(&self.authorization)
            .map_err(frost_signing_error)?;
        let commitments = cdk_frost::NonceCommitmentSet::decode(&self.commitment_set)
            .map_err(frost_signing_error)?;
        let signer = cdk_frost::MemberId::new(signer.get()).map_err(frost_signing_error)?;
        let own = commitments.commitments().get(&signer);
        let expected_hash = cdk_frost::signing_package_hash(
            context.session_id(),
            &context.message_commitment(),
            &commitments,
        )
        .map_err(frost_signing_error)?;
        if context.federation_id() != federation_id.to_bytes()
            || authorization.session_id() != context.session_id()
            || authorization.application_id() != context.registration().id()
            || authorization.application_key_epoch() != context.registration().key_epoch()
            || authorization.derivation_version() != context.registration().derivation_version()
            || own.map(cdk_frost::NonceCommitment::nonce_id) != Some(nonce_id)
            || self.package_hash != expected_hash
        {
            return Err(frost_signing_invalid(
                "signing package bindings are inconsistent",
            ));
        }
        Ok((context, nonce_id, authorization, commitments))
    }
}

/// Signed signer response containing one application-authorized signature share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostSignatureShareResponse {
    /// Private signing payload version.
    pub version: u16,
    /// Canonical signing package hash used by this share.
    pub package_hash: [u8; 32],
    /// Canonical signature-share bytes.
    pub share: Vec<u8>,
}

impl FederationFrostSignatureShareResponse {
    /// Construct a share response after durable nonce consumption.
    #[must_use]
    pub fn new(package_hash: [u8; 32], share: &cdk_frost::SignatureShare) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            package_hash,
            share: share.encode(),
        }
    }

    /// Decode and verify signer, session, and package ownership.
    pub fn decode(
        &self,
        signer: MemberId,
        expected_session: cdk_frost::SigningSessionId,
        expected_package_hash: [u8; 32],
    ) -> Result<cdk_frost::SignatureShare> {
        ensure_rest_version(self.version)?;
        let share = cdk_frost::SignatureShare::decode(&self.share).map_err(frost_signing_error)?;
        if self.package_hash != expected_package_hash
            || share.session_id() != expected_session
            || share.participant().get() != signer.get()
        {
            return Err(frost_signing_invalid(
                "signature share has the wrong signer, session, or package hash",
            ));
        }
        Ok(share)
    }
}

/// Coordinator request to permanently burn one exact signing-session nonce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostSigningAbortRequest {
    /// Private signing payload version.
    pub version: u16,
    /// Canonical signing-session context bytes.
    pub context: Vec<u8>,
    /// Canonical typed application authorization bytes.
    pub authorization: Vec<u8>,
    /// Terminal reason for burning any local nonce.
    pub reason: cdk_frost::NonceBurnReason,
}

impl FederationFrostSigningAbortRequest {
    /// Construct a session-bound abort request.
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

    /// Decode and validate session, application, federation, and signer bindings.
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
        let (context, authorization) =
            decode_abort_binding(&self.context, &self.authorization, federation_id, signer)?;
        Ok((context, authorization, self.reason))
    }
}

fn decode_abort_binding(
    context: &[u8],
    authorization: &[u8],
    federation_id: FederationId,
    signer: MemberId,
) -> Result<(
    cdk_frost::SigningSessionContext,
    cdk_frost::AuthorizationRequest,
)> {
    let context = cdk_frost::SigningSessionContext::decode(context).map_err(frost_signing_error)?;
    let authorization =
        cdk_frost::AuthorizationRequest::decode(authorization).map_err(frost_signing_error)?;
    if context.federation_id() != federation_id.to_bytes()
        || authorization.session_id() != context.session_id()
        || authorization.application_id() != context.registration().id()
        || !context
            .signer_set()
            .iter()
            .any(|member| member.get() == signer.get())
    {
        return Err(frost_signing_invalid(
            "signing abort bindings are inconsistent",
        ));
    }
    Ok((context, authorization))
}

/// Coordinator notification of an independently verified aggregate signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostAggregateResultNotification {
    /// Private signing payload version.
    pub version: u16,
    /// Canonical signing-session context bytes.
    pub context: Vec<u8>,
    /// Canonical typed application-authorization bytes.
    pub authorization: Vec<u8>,
    /// Exact signing package hash that produced the aggregate.
    pub package_hash: [u8; 32],
    /// Compact BIP340 aggregate signature.
    pub signature: Vec<u8>,
}

impl FederationFrostAggregateResultNotification {
    /// Construct a successful aggregate-result notification.
    #[must_use]
    pub fn new(
        context: &cdk_frost::SigningSessionContext,
        authorization: &cdk_frost::AuthorizationRequest,
        package_hash: [u8; 32],
        signature: cdk_frost::AggregateSignature,
    ) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            context: context.encode(),
            authorization: authorization.encode(),
            package_hash,
            signature: signature.to_bytes().to_vec(),
        }
    }

    /// Decode the bounded aggregate signature and session identifier.
    pub fn decode(
        &self,
    ) -> Result<(
        cdk_frost::SigningSessionContext,
        cdk_frost::AuthorizationRequest,
        [u8; 32],
        cdk_frost::AggregateSignature,
    )> {
        ensure_rest_version(self.version)?;
        let context =
            cdk_frost::SigningSessionContext::decode(&self.context).map_err(frost_signing_error)?;
        let authorization = cdk_frost::AuthorizationRequest::decode(&self.authorization)
            .map_err(frost_signing_error)?;
        if authorization.session_id() != context.session_id()
            || authorization.application_id() != context.registration().id()
        {
            return Err(frost_signing_invalid(
                "aggregate result has inconsistent application or session bindings",
            ));
        }
        let signature: [u8; 64] = self.signature.clone().try_into().map_err(|_| {
            frost_signing_invalid("aggregate signature must contain exactly 64 bytes")
        })?;
        let signature =
            cdk_frost::AggregateSignature::from_bytes(signature).map_err(frost_signing_error)?;
        Ok((context, authorization, self.package_hash, signature))
    }
}

/// Signed acknowledgement for an aggregate-result notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostSigningAck {
    /// Private signing payload version.
    pub version: u16,
    /// Accepted session identifier.
    pub session_id: [u8; 32],
    /// Accepted request kind.
    pub kind: FederationRestMessageKind,
}

impl FederationFrostSigningAck {
    /// Construct an acknowledgement for one signing message.
    #[must_use]
    pub fn new(session_id: cdk_frost::SigningSessionId, kind: FederationRestMessageKind) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            session_id: session_id.to_bytes(),
            kind,
        }
    }
}

/// Maximum number of inputs admitted in one batched FROST signing request.
pub const FEDERATION_MAX_FROST_SIGNING_BATCH_ITEMS: usize = cdk_frost::MAX_SIGNING_BATCH_SIZE;

/// Bounded, versioned batch of canonically ordered FROST signing items.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostBatch<T> {
    /// Private signing payload version.
    pub version: u16,
    /// Canonically ordered per-input items.
    pub items: Vec<T>,
}

/// Decoded and cross-checked round-one item in a batched FROST commitment request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrostBatchCommitmentItem {
    /// Transaction input index bound to this session.
    pub input_index: u32,
    /// Decoded canonical signing session context.
    pub context: cdk_frost::SigningSessionContext,
    /// Decoded canonical additive derivation plan.
    pub derivation: cdk_frost::SigningDerivation,
    /// Decoded canonical application authorization request.
    pub authorization: cdk_frost::AuthorizationRequest,
}

/// Decoded and cross-checked round-two item in a batched FROST signing package request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrostBatchSigningPackageItem {
    /// Transaction input index bound to this session.
    pub input_index: u32,
    /// Decoded canonical signing session context.
    pub context: cdk_frost::SigningSessionContext,
    /// Signer's round-one single-use nonce identifier.
    pub nonce_id: cdk_frost::NonceId,
    /// Decoded canonical application authorization request.
    pub authorization: cdk_frost::AuthorizationRequest,
    /// Decoded canonical commitment set.
    pub commitments: cdk_frost::NonceCommitmentSet,
    /// Canonical signing package hash.
    pub package_hash: [u8; 32],
}

/// Decoded and cross-checked item in a batched FROST signing abort request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrostBatchSigningAbortItem {
    /// Transaction input index bound to this session.
    pub input_index: u32,
    /// Decoded canonical signing session context.
    pub context: cdk_frost::SigningSessionContext,
    /// Decoded canonical application authorization request.
    pub authorization: cdk_frost::AuthorizationRequest,
}

/// Decoded and cross-checked item in a batched FROST aggregate-result notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrostBatchAggregateResultItem {
    /// Transaction input index bound to this session.
    pub input_index: u32,
    /// Decoded canonical signing session context.
    pub context: cdk_frost::SigningSessionContext,
    /// Decoded canonical application authorization request.
    pub authorization: cdk_frost::AuthorizationRequest,
    /// Canonical signing package hash.
    pub package_hash: [u8; 32],
    /// Decoded compact BIP340 aggregate signature.
    pub signature: cdk_frost::AggregateSignature,
}

/// One input item in a batched FROST round-one commitment request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostBatchCommitmentItem {
    /// Canonical transaction input index.
    pub input_index: u32,
    /// Per-input round-one commitment request.
    pub request: FederationFrostCommitmentRequest,
}

/// Coordinator request asking one signer for durable single-use commitments
/// across a bounded batch of inputs in one atomic write transaction.
pub type FederationFrostBatchCommitmentRequest =
    FederationFrostBatch<FederationFrostBatchCommitmentItem>;

impl FederationFrostBatchCommitmentRequest {
    /// Construct a bounded batched round-one commitment request.
    #[must_use]
    pub fn new(items: Vec<FederationFrostBatchCommitmentItem>) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            items,
        }
    }

    /// Decode and cross-check every item, rejecting empty/oversized batches,
    /// duplicate or out-of-order input indices, duplicate sessions/slots, and
    /// mismatched batch scope.
    pub fn decode(
        &self,
        federation_id: FederationId,
        signer: MemberId,
    ) -> Result<Vec<DecodedFrostBatchCommitmentItem>> {
        let mut scope = FrostBatchScopeValidator::start(self.version, self.items.len(), true)?;
        let mut decoded = Vec::with_capacity(self.items.len());
        for item in &self.items {
            let (context, derivation, authorization) =
                item.request.decode(federation_id, signer)?;
            scope.check_item(item.input_index, &context, true, None)?;
            decoded.push(DecodedFrostBatchCommitmentItem {
                input_index: item.input_index,
                context,
                derivation,
                authorization,
            });
        }
        Ok(decoded)
    }
}

/// One input commitment in a batched signer round-one response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostBatchCommitmentResponseItem {
    /// Canonical transaction input index.
    pub input_index: u32,
    /// Per-input commitment response.
    pub response: FederationFrostCommitmentResponse,
}

/// Signed signer response containing one durable commitment per batched input.
pub type FederationFrostBatchCommitmentResponse =
    FederationFrostBatch<FederationFrostBatchCommitmentResponseItem>;

impl FederationFrostBatchCommitmentResponse {
    /// Construct a batched commitment response in canonical input order.
    #[must_use]
    pub fn new(commitments: &[(u32, cdk_frost::NonceCommitment)]) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            items: commitments
                .iter()
                .map(
                    |(input_index, commitment)| FederationFrostBatchCommitmentResponseItem {
                        input_index: *input_index,
                        response: FederationFrostCommitmentResponse::new(commitment),
                    },
                )
                .collect(),
        }
    }

    /// Decode and verify exact ordering, signer ownership, and session identity
    /// for every commitment in the batch.
    pub fn decode(
        &self,
        signer: MemberId,
        expected: &[(u32, cdk_frost::SigningSessionId)],
    ) -> Result<Vec<cdk_frost::NonceCommitment>> {
        decode_frost_batch_response(
            self.version,
            &self.items,
            expected,
            |item| item.input_index,
            |(input_index, _)| *input_index,
            |item, (_, expected_session)| item.response.decode(signer, *expected_session),
        )
    }
}

/// One input item in a batched FROST round-two signing package request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostBatchSigningPackageItem {
    /// Canonical transaction input index.
    pub input_index: u32,
    /// Per-input round-two signing package request.
    pub request: FederationFrostSigningPackageRequest,
}

/// Coordinator request delivering a bounded batch of exact authorized FROST
/// signing packages for one signer.
pub type FederationFrostBatchSigningPackageRequest =
    FederationFrostBatch<FederationFrostBatchSigningPackageItem>;

impl FederationFrostBatchSigningPackageRequest {
    /// Construct a bounded batched round-two signing package request.
    #[must_use]
    pub fn new(items: Vec<FederationFrostBatchSigningPackageItem>) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            items,
        }
    }

    /// Decode and cross-check every signing package, rejecting empty/oversized
    /// batches, duplicate or out-of-order input indices, duplicate sessions/slots/nonces,
    /// and mismatched batch scope.
    pub fn decode(
        &self,
        federation_id: FederationId,
        signer: MemberId,
    ) -> Result<Vec<DecodedFrostBatchSigningPackageItem>> {
        let mut scope = FrostBatchScopeValidator::start(self.version, self.items.len(), true)?;
        let mut decoded = Vec::with_capacity(self.items.len());
        for item in &self.items {
            let (context, nonce_id, authorization, commitments) =
                item.request.decode(federation_id, signer)?;
            scope.check_item(item.input_index, &context, true, Some(nonce_id))?;
            decoded.push(DecodedFrostBatchSigningPackageItem {
                input_index: item.input_index,
                context,
                nonce_id,
                authorization,
                commitments,
                package_hash: item.request.package_hash,
            });
        }
        Ok(decoded)
    }
}

/// One signature share in a batched signer round-two response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostBatchSignatureShareResponseItem {
    /// Canonical transaction input index.
    pub input_index: u32,
    /// Per-input signature share response.
    pub response: FederationFrostSignatureShareResponse,
}

/// Signed signer response containing one signature share per batched input.
pub type FederationFrostBatchSignatureShareResponse =
    FederationFrostBatch<FederationFrostBatchSignatureShareResponseItem>;

impl FederationFrostBatchSignatureShareResponse {
    /// Construct a batched signature share response after durable consumption.
    #[must_use]
    pub fn new(shares: &[(u32, [u8; 32], cdk_frost::SignatureShare)]) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            items: shares
                .iter()
                .map(|(input_index, package_hash, share)| {
                    FederationFrostBatchSignatureShareResponseItem {
                        input_index: *input_index,
                        response: FederationFrostSignatureShareResponse::new(*package_hash, share),
                    }
                })
                .collect(),
        }
    }

    /// Decode and verify exact ordering, signer ownership, session identity,
    /// and package hash for every signature share in the batch.
    pub fn decode(
        &self,
        signer: MemberId,
        expected: &[(u32, cdk_frost::SigningSessionId, [u8; 32])],
    ) -> Result<Vec<cdk_frost::SignatureShare>> {
        decode_frost_batch_response(
            self.version,
            &self.items,
            expected,
            |item| item.input_index,
            |(input_index, _, _)| *input_index,
            |item, (_, expected_session, expected_hash)| {
                item.response
                    .decode(signer, *expected_session, *expected_hash)
            },
        )
    }
}

/// One input item in a batched FROST signing abort request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostBatchSigningAbortItem {
    /// Canonical transaction input index.
    pub input_index: u32,
    /// Canonical signing-session context bytes.
    pub context: Vec<u8>,
    /// Canonical typed application authorization bytes.
    pub authorization: Vec<u8>,
}

/// Coordinator request to permanently burn every nonterminal nonce for a
/// bounded batch of signing sessions in one atomic write transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostBatchSigningAbortRequest {
    /// Private signing payload version.
    pub version: u16,
    /// Terminal reason for burning every nonterminal local nonce in the batch.
    pub reason: cdk_frost::NonceBurnReason,
    /// Canonically ordered per-input abort bindings.
    pub items: Vec<FederationFrostBatchSigningAbortItem>,
}

impl FederationFrostBatchSigningAbortRequest {
    /// Construct a bounded batched abort request.
    #[must_use]
    pub fn new(
        reason: cdk_frost::NonceBurnReason,
        items: Vec<FederationFrostBatchSigningAbortItem>,
    ) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            reason,
            items,
        }
    }

    /// Decode and cross-check every abort item in the batch.
    pub fn decode(
        &self,
        federation_id: FederationId,
        signer: MemberId,
    ) -> Result<(
        cdk_frost::NonceBurnReason,
        Vec<DecodedFrostBatchSigningAbortItem>,
    )> {
        let mut scope = FrostBatchScopeValidator::start(self.version, self.items.len(), true)?;
        let mut decoded = Vec::with_capacity(self.items.len());
        for item in &self.items {
            let (context, authorization) =
                decode_abort_binding(&item.context, &item.authorization, federation_id, signer)?;
            scope.check_item(item.input_index, &context, false, None)?;
            decoded.push(DecodedFrostBatchSigningAbortItem {
                input_index: item.input_index,
                context,
                authorization,
            });
        }
        Ok((self.reason, decoded))
    }
}

/// One input aggregate result in a batched coordinator notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostBatchAggregateResultItem {
    /// Canonical transaction input index.
    pub input_index: u32,
    /// Per-input aggregate-result notification.
    pub notification: FederationFrostAggregateResultNotification,
}

/// Coordinator notification carrying a bounded batch of independently verified
/// aggregate signatures for one accepted transaction.
pub type FederationFrostBatchAggregateResultNotification =
    FederationFrostBatch<FederationFrostBatchAggregateResultItem>;

impl FederationFrostBatchAggregateResultNotification {
    /// Construct a bounded batched aggregate-result notification.
    #[must_use]
    pub fn new(items: Vec<FederationFrostBatchAggregateResultItem>) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            items,
        }
    }

    /// Decode and cross-check every aggregate-result item in the batch.
    pub fn decode(&self) -> Result<Vec<DecodedFrostBatchAggregateResultItem>> {
        let mut scope = FrostBatchScopeValidator::start(self.version, self.items.len(), false)?;
        let mut decoded = Vec::with_capacity(self.items.len());
        for item in &self.items {
            let (context, authorization, package_hash, signature) = item.notification.decode()?;
            scope.check_item(item.input_index, &context, false, None)?;
            decoded.push(DecodedFrostBatchAggregateResultItem {
                input_index: item.input_index,
                context,
                authorization,
                package_hash,
                signature,
            });
        }
        Ok(decoded)
    }
}

/// Signed acknowledgement for a batched signing abort or aggregate-result notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationFrostBatchSigningAck {
    /// Private signing payload version.
    pub version: u16,
    /// Accepted request kind.
    pub kind: FederationRestMessageKind,
    /// Accepted session identifiers in canonical input order.
    pub session_ids: Vec<[u8; 32]>,
}

impl FederationFrostBatchSigningAck {
    /// Construct a batched signing acknowledgement.
    #[must_use]
    pub fn new(
        session_ids: &[cdk_frost::SigningSessionId],
        kind: FederationRestMessageKind,
    ) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            kind,
            session_ids: session_ids
                .iter()
                .map(|session| session.to_bytes())
                .collect(),
        }
    }

    /// Validate version, message kind, and exact ordered session identifiers.
    pub fn validate(
        &self,
        expected_kind: FederationRestMessageKind,
        expected_sessions: &[cdk_frost::SigningSessionId],
    ) -> Result<()> {
        ensure_rest_version(self.version)?;
        ensure_frost_batch_len(self.session_ids.len())?;
        if self.kind != expected_kind
            || self.session_ids.len() != expected_sessions.len()
            || self
                .session_ids
                .iter()
                .zip(expected_sessions)
                .any(|(actual, expected)| *actual != expected.to_bytes())
        {
            return Err(frost_signing_invalid(
                "batch signing acknowledgement bindings are inconsistent",
            ));
        }
        Ok(())
    }
}

struct FrostBatchScopeValidator {
    check_signers: bool,
    previous_input: Option<u32>,
    seen_sessions: BTreeSet<cdk_frost::SigningSessionId>,
    seen_slots: BTreeSet<cdk_frost::SigningSlotId>,
    seen_nonces: BTreeSet<cdk_frost::NonceId>,
    batch_root_epoch: Option<cdk_frost::RootKeyEpoch>,
    batch_signers: Option<Vec<cdk_frost::MemberId>>,
}

impl FrostBatchScopeValidator {
    fn start(version: u16, len: usize, check_signers: bool) -> Result<Self> {
        ensure_rest_version(version)?;
        ensure_frost_batch_len(len)?;
        Ok(Self {
            check_signers,
            previous_input: None,
            seen_sessions: BTreeSet::new(),
            seen_slots: BTreeSet::new(),
            seen_nonces: BTreeSet::new(),
            batch_root_epoch: None,
            batch_signers: None,
        })
    }

    fn check_item(
        &mut self,
        input_index: u32,
        context: &cdk_frost::SigningSessionContext,
        check_slot: bool,
        nonce_id: Option<cdk_frost::NonceId>,
    ) -> Result<()> {
        if self.previous_input.is_some_and(|prev| prev >= input_index) {
            return Err(frost_signing_invalid(
                "batch signing input indices are duplicated or not strictly ordered",
            ));
        }
        self.previous_input = Some(input_index);
        if !self.seen_sessions.insert(context.session_id())
            || (check_slot && !self.seen_slots.insert(context.slot_id()))
            || nonce_id.is_some_and(|nonce| !self.seen_nonces.insert(nonce))
        {
            return Err(frost_signing_invalid(
                "batch signing contains duplicate sessions, slots, or nonces",
            ));
        }
        match self.batch_root_epoch {
            None => self.batch_root_epoch = Some(context.root_epoch()),
            Some(epoch) if epoch != context.root_epoch() => {
                return Err(frost_signing_invalid(
                    "batch signing items disagree on root key epoch",
                ));
            }
            Some(_) => {}
        }
        if self.check_signers {
            match self.batch_signers.as_deref() {
                None => self.batch_signers = Some(context.signer_set().to_vec()),
                Some(signers) if signers != context.signer_set() => {
                    return Err(frost_signing_invalid(
                        "batch signing items disagree on signer set",
                    ));
                }
                Some(_) => {}
            }
        }
        Ok(())
    }
}

fn decode_frost_batch_response<I, E, T, FIdx, EIdx, FDecode>(
    version: u16,
    items: &[I],
    expected: &[E],
    item_index: FIdx,
    expected_index: EIdx,
    mut decode_item: FDecode,
) -> Result<Vec<T>>
where
    FIdx: Fn(&I) -> u32,
    EIdx: Fn(&E) -> u32,
    FDecode: FnMut(&I, &E) -> Result<T>,
{
    ensure_rest_version(version)?;
    ensure_frost_batch_len(items.len())?;
    if items.len() != expected.len() {
        return Err(frost_signing_invalid(
            "batch signing response length differs from request",
        ));
    }
    let mut decoded = Vec::with_capacity(items.len());
    for (item, exp) in items.iter().zip(expected) {
        if item_index(item) != expected_index(exp) {
            return Err(frost_signing_invalid(
                "batch signing response input index mismatch",
            ));
        }
        decoded.push(decode_item(item, exp)?);
    }
    Ok(decoded)
}

fn ensure_frost_batch_len(len: usize) -> Result<()> {
    if len == 0 || len > FEDERATION_MAX_FROST_SIGNING_BATCH_ITEMS {
        return Err(frost_signing_invalid(
            "FROST signing batch length is empty or exceeds the protocol bound",
        ));
    }
    Ok(())
}
