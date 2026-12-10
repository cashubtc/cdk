//! Private REST transport payloads for federation members.
//!
//! Domain submodules separate signed envelopes, FROST signing, application
//! custody, checkpoint sync, DKG, peer status, AlephBFT backup, and consensus
//! catch-up payloads while this facade preserves the public transport API.

use super::{FederationError, FederationId, MemberId, Result};

mod aleph_bft_backup;
mod checkpoint;
mod consensus;
mod custody;
mod dkg;
mod envelope;
mod frost_signing;
mod status;
#[cfg(test)]
mod tests;

pub use self::aleph_bft_backup::{
    FederationAlephBftBackupRequest, FederationAlephBftBackupResponse,
    FEDERATION_MAX_ALEPH_BFT_BACKUP_CHUNKS_PER_PAGE, FEDERATION_MAX_ALEPH_BFT_BACKUP_PAGE_BYTES,
    FEDERATION_MAX_ALEPH_BFT_BACKUP_RAW_BYTES_PER_PAGE,
    FEDERATION_MAX_ALEPH_BFT_BACKUP_REQUEST_BYTES,
};
pub use self::checkpoint::{
    FederationCheckpointAuditRequest, FederationCheckpointAuditResponse,
    FederationCheckpointFetchRequest, FederationCheckpointFetchResponse,
    FederationCheckpointQuorumRequest, FederationCheckpointQuorumResponse,
    FederationCheckpointSignatureRequest, FederationCheckpointSignatureResponse,
    FederationCheckpointSummary, FederationCheckpointSummaryRequest,
    FederationCheckpointSummaryResponse, FederationWalletRebroadcastResponse,
    FederationWalletTransactionRequest,
};
pub use self::consensus::{
    FederationAlephBftActivityRequest, FederationAlephBftActivityResponse,
    FederationAlephBftNetworkMessageBatchRequest, FederationAlephBftNetworkMessageBatchResponse,
    FederationAlephBftNetworkMessageRequest, FederationAlephBftNetworkMessageResponse,
    FederationCatchUpOperation, FederationJournalCatchUpRequest, FederationJournalCatchUpResponse,
    FederationSubmitOperationRequest, FederationSubmitOperationResponse,
    FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_BYTES, FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_MESSAGES,
    FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_REQUEST_BYTES,
};
pub use self::custody::{
    FederationApplicationCustodyAbortRequest, FederationApplicationThresholdDhRequest,
    FederationApplicationThresholdDhResponse, FederationApplicationVirtualMusigCommitmentRequest,
    FederationApplicationVirtualMusigCommitmentResponse,
    FederationApplicationVirtualMusigPartialRequest,
    FederationApplicationVirtualMusigPartialResponse,
};
pub use self::dkg::{
    FederationDkgActivationRequest, FederationDkgCommitmentRequest, FederationDkgReadinessRequest,
    FederationDkgRevealRequest, FederationDkgSecretShareRequest, FederationDkgSetupResponse,
    FederationDkgTranscriptSignatureRequest,
};
pub use self::envelope::{
    FederationRestBodyHash, FederationRestMessageKind, FederationRestSequenceTracker,
    FederationRestSignature, FederationSignedRequest,
};
pub use self::frost_signing::{
    DecodedFrostBatchAggregateResultItem, DecodedFrostBatchCommitmentItem,
    DecodedFrostBatchSigningAbortItem, DecodedFrostBatchSigningPackageItem,
    FederationFrostAggregateResultNotification, FederationFrostBatch,
    FederationFrostBatchAggregateResultItem, FederationFrostBatchAggregateResultNotification,
    FederationFrostBatchCommitmentItem, FederationFrostBatchCommitmentRequest,
    FederationFrostBatchCommitmentResponse, FederationFrostBatchCommitmentResponseItem,
    FederationFrostBatchSignatureShareResponse, FederationFrostBatchSignatureShareResponseItem,
    FederationFrostBatchSigningAbortItem, FederationFrostBatchSigningAbortRequest,
    FederationFrostBatchSigningAck, FederationFrostBatchSigningPackageItem,
    FederationFrostBatchSigningPackageRequest, FederationFrostCommitmentRequest,
    FederationFrostCommitmentResponse, FederationFrostSignatureShareResponse,
    FederationFrostSigningAbortRequest, FederationFrostSigningAck,
    FederationFrostSigningPackageRequest, FEDERATION_MAX_FROST_SIGNING_BATCH_ITEMS,
};
pub use self::status::{
    FederationAlephBftBackupStatus, FederationCheckpointQuorumSummary, FederationCheckpointStatus,
    FederationInvalidOperationAlertSummary, FederationLocalStatusResponse,
    FederationOnchainWalletStatus, FederationPeerStatus, FederationPeerStatusRequest,
    FederationRecoveryRetentionStatus,
};

/// Version of the private federation REST payload format.
pub const FEDERATION_REST_API_VERSION: u16 = 2;

pub(crate) fn ensure_rest_version(version: u16) -> Result<()> {
    if version != FEDERATION_REST_API_VERSION {
        return Err(FederationError::version_mismatch(
            "REST",
            FEDERATION_REST_API_VERSION,
            version,
        ));
    }
    Ok(())
}

pub(crate) fn ensure_rest_federation(expected: FederationId, found: FederationId) -> Result<()> {
    if found != expected {
        return Err(FederationError::FederationIdMismatch { expected, found });
    }
    Ok(())
}

pub(crate) fn frost_signing_error(error: cdk_frost::Error) -> FederationError {
    FederationError::FrostSigning(error)
}

pub(crate) fn frost_signing_invalid(reason: &'static str) -> FederationError {
    FederationError::FrostSigningInvalid { reason }
}

pub(crate) fn decode_custody_scope(
    context: &[u8],
    derivation: &[u8],
    authorization: &[u8],
    federation_id: FederationId,
    signer: MemberId,
    expected_protocol: Option<cdk_frost::CustodyProtocol>,
) -> Result<(
    cdk_frost::SigningSessionContext,
    cdk_frost::SigningDerivation,
    cdk_frost::AuthorizationRequest,
)> {
    let context = cdk_frost::SigningSessionContext::decode(context).map_err(frost_signing_error)?;
    let derivation =
        cdk_frost::SigningDerivation::decode(derivation).map_err(frost_signing_error)?;
    let authorization =
        cdk_frost::AuthorizationRequest::decode(authorization).map_err(frost_signing_error)?;
    validate_custody_context(
        &context,
        &authorization,
        federation_id,
        signer,
        expected_protocol,
    )?;
    if context.derivation_binding() != derivation.binding() {
        return Err(frost_signing_invalid(
            "custody derivation differs from its session",
        ));
    }
    Ok((context, derivation, authorization))
}

pub(crate) fn validate_custody_context(
    context: &cdk_frost::SigningSessionContext,
    authorization: &cdk_frost::AuthorizationRequest,
    federation_id: FederationId,
    signer: MemberId,
    expected_protocol: Option<cdk_frost::CustodyProtocol>,
) -> Result<()> {
    if expected_protocol.is_some_and(|protocol| context.protocol() != protocol)
        || context.federation_id() != federation_id.to_bytes()
        || !context
            .signer_set()
            .iter()
            .any(|member| member.get() == signer.get())
        || authorization.session_id() != context.session_id()
        || authorization.application_id() != context.registration().id()
        || authorization.application_key_epoch() != context.registration().key_epoch()
        || authorization.derivation_version() != context.registration().derivation_version()
    {
        return Err(frost_signing_invalid(
            "custody request bindings are inconsistent",
        ));
    }
    Ok(())
}
