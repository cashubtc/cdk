//! Shared federation types and public facade.
//!
//! Domain modules keep configuration, DKG, consensus, journal, operation,
//! signing, and transport ownership separate while this facade preserves the
//! established `cdk_common::federation` API.

#[cfg(feature = "federation")]
mod address_allocation;
#[cfg(feature = "federation")]
mod backup;
mod bounded_fifo;
pub mod canonical;
#[cfg(feature = "federation")]
mod chain_observation;
#[cfg(feature = "federation")]
mod checkpoint;
mod config;
#[cfg(feature = "federation")]
mod consensus;
mod dkg;
#[cfg(feature = "federation")]
mod dkg_driver;
mod error;
mod frost_config;
#[cfg(feature = "federation")]
mod frost_dkg;
pub mod hex_serde;
#[cfg(feature = "federation")]
mod journal;
#[cfg(feature = "federation")]
#[allow(missing_docs)]
pub mod latency;
#[cfg(feature = "federation")]
mod liveness;
#[cfg(feature = "federation")]
mod operation;
#[cfg(feature = "federation")]
mod operator_status;
#[cfg(feature = "federation")]
mod payment_advancement;
#[cfg(feature = "federation")]
mod recovery;
mod redaction;
#[cfg(feature = "federation")]
mod retention;
#[cfg(feature = "federation")]
mod setup;
#[cfg(feature = "federation")]
mod signing;
#[cfg(feature = "federation")]
mod state_table;
#[cfg(feature = "federation")]
mod state_transfer;
#[cfg(feature = "federation")]
mod suffix_verifier;
#[cfg(any(test, feature = "test"))]
pub mod test_support;
#[cfg(feature = "federation")]
mod transaction_proposal;
#[cfg(feature = "federation")]
mod transport;
#[cfg(any(test, feature = "test"))]
mod trusted_dealer;

/// Minimum number of members in a federation.
///
/// A one-node deployment has no remote consensus participant and must use
/// standalone mint mode instead of advertising an inoperable federation.
pub const FEDERATION_MIN_MEMBERS: u16 = 2;
/// Maximum members admitted into one dealer-free federation DKG ceremony.
///
/// This keeps the all-to-all participant state and public reveal dimensions
/// bounded independently of the broader federation configuration format.
pub const FEDERATION_MAX_DKG_MEMBERS: usize = 64;
/// Maximum denomination keys admitted into one dealer-free DKG keyset.
///
/// Cashu amounts are `u64`; 64 keys cover the complete conventional power-of-two
/// denomination set while bounding DKG work and transport size.
pub const FEDERATION_MAX_DKG_KEYSET_AMOUNTS: usize = 64;
/// Maximum JSON body accepted by one private DKG REST route.
pub const FEDERATION_MAX_DKG_REQUEST_BODY_BYTES: usize = 1024 * 1024;
/// Maximum JSON body accepted by one private FROST signing REST route.
pub const FEDERATION_MAX_FROST_SIGNING_REQUEST_BODY_BYTES: usize = 512 * 1024;
/// Maximum JSON body accepted by one batched private FROST signing REST route.
pub const FEDERATION_MAX_FROST_BATCH_SIGNING_REQUEST_BODY_BYTES: usize = 4 * 1024 * 1024;

#[cfg(feature = "federation")]
pub use self::address_allocation::{
    apply_federation_address_allocation_in_tx, load_federation_address_allocation_in_tx,
    read_federation_address_allocation, FederationAddressAllocation,
    FederationAddressAllocationOperation, FederationAddressAllocationOutcome,
    FederationAddressAllocationScope, FederationAddressAllocationState, FederationAddressKeychain,
    FederationAddressWalletState, FEDERATION_ADDRESS_ALLOCATION_INDEX_NAMESPACE,
    FEDERATION_MAX_DERIVATION_INDEX,
};
#[cfg(feature = "federation")]
pub use self::backup::{
    FederationDatabaseBackupManifest, FEDERATION_DATABASE_BACKUP_MANIFEST_VERSION,
    FEDERATION_DATABASE_BACKUP_SCHEMA_VERSION,
};
pub use self::bounded_fifo::BoundedFifoMap;
pub use self::canonical::{append_hash_bytes, append_hash_bytes_u64, append_hash_str};
#[cfg(feature = "federation")]
pub use self::chain_observation::{
    apply_federation_deposit_observation_in_tx, apply_federation_reorg_observation_in_tx,
    load_federation_chain_utxos_in_tx, load_federation_quote_payment_at_or_before_in_tx,
    mark_federation_quote_liability_issued_at_or_before_in_tx, read_federation_chain_utxos,
    read_federation_quote_payment_at_or_before, reserve_federation_chain_utxos_in_tx,
    spend_reserved_federation_chain_utxos_in_tx, FederationAllocatedAddressRef,
    FederationChainObservation, FederationChainObservationEvidence,
    FederationChainObservationOutcome, FederationChainObservationState,
    FederationChainSourceDescriptor, FederationChainSourceScope, FederationChainSourceSummary,
    FederationDepositConfirmation, FederationDepositObservation, FederationDepositReorgObservation,
    FederationOnchainQuotePayment, FederationSpentWalletUtxo, FederationSpentWalletUtxoPayment,
    FederationWalletUtxo, FederationWalletUtxoState, FEDERATION_CHAIN_OBSERVATION_INDEX_NAMESPACE,
};
#[cfg(feature = "federation")]
pub use self::checkpoint::{
    federation_checkpoint_batch_canonical_bytes, FederationAlephBftRecoveryCursor,
    FederationApplicationDigest, FederationApplicationFrontier, FederationCheckpoint,
    FederationCheckpointBoundary, FederationCheckpointError, FederationCheckpointFrontier,
    FederationCheckpointId, FederationCheckpointKind, FederationCheckpointQuorum,
    FederationCheckpointSignature, FederationCommittedFrontier, FederationFinalizedFrontier,
    FederationFinalizedItemDigest, FederationJournalFrontier, VerifiedFederationCheckpointQuorum,
    FEDERATION_CHECKPOINT_VERSION, FEDERATION_MAX_CHECKPOINT_CATCH_UP_PAGE_BYTES,
    FEDERATION_MAX_CHECKPOINT_CATCH_UP_REQUEST_BYTES,
    FEDERATION_MAX_CHECKPOINT_CATCH_UP_TRANSFER_BYTES,
};
pub use self::config::{
    FederatedKeyset, FederationCheckpointPolicy, FederationConfig, FederationConfigDigest,
    FederationConfigSnapshot, FederationId, FederationInvite, FederationPaymentObservationContext,
    FederationPaymentObservationPolicy, FederationPaymentVerificationPolicy,
    FederationSetupAuthorizationHash, MemberConfigPrivate, MemberConfigPublic, MemberId,
    ThresholdParams, DEFAULT_CHECKPOINT_INTERVAL_CANONICAL_BYTES,
    DEFAULT_CHECKPOINT_INTERVAL_FINALIZED_ITEMS, DEFAULT_CHECKPOINT_INTERVAL_JOURNAL_OPERATIONS,
    FEDERATION_MAX_CHECKPOINT_BATCH_CANONICAL_BYTES,
    FEDERATION_MAX_CHECKPOINT_BATCH_FINALIZED_ITEMS,
    FEDERATION_MAX_CHECKPOINT_BATCH_JOURNAL_OPERATIONS,
};
#[cfg(all(feature = "federation", any(test, feature = "test")))]
pub use self::consensus::FederationConsensusModuleFact;
#[cfg(feature = "federation")]
pub use self::consensus::{
    FederationAlephBftError, FederationAlephBftFinalizedItem,
    FederationAlephBftFinalizedItemStatus, FederationAlephBftFinalizedUnitOutcome,
    FederationAlephBftOrderedOperationGroup, FederationAlephBftPendingOperationRecord,
    FederationAlephBftUnitBodyHash, FederationAlephBftUnitPayload, FederationConsensusItem,
    FederationConsensusItemAdmission, FederationConsensusRecoveryBase, FederationConsensusRuntime,
    FederationConsensusRuntimeStatus, FederationPreparedAlephBftFinalization,
    FederationPreparedAlephBftSubmission, FederationPreparedAlephBftSubmissionGroup,
    FederationRecoveryBarrier, FederationRecoveryBarrierId, FederationVerifiedOperationAdmission,
    FEDERATION_ALEPH_BFT_UNIT_PAYLOAD_VERSION, FEDERATION_CONSENSUS_ITEM_VERSION,
    FEDERATION_MAX_ALEPH_BFT_UNIT_BODY_BYTES, FEDERATION_MAX_ALEPH_BFT_UNIT_ITEMS,
    FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES, FEDERATION_MAX_CONSENSUS_ITEM_BYTES,
    FEDERATION_RECOVERY_BARRIER_VERSION,
};
pub use self::dkg::{
    FederationDkgCeremonyId, FederationDkgCommitmentHash, FederationDkgCommitmentRound,
    FederationDkgError, FederationDkgKeysetSpec, FederationDkgKeysetTranscript,
    FederationDkgParticipantCommitment, FederationDkgParticipantCommitmentReveal,
    FederationDkgPublicCeremony, FederationDkgSetupMethod, FederationDkgTranscript,
    FederationDkgTranscriptHash, FederationDkgTranscriptPayload, FederationDkgTranscriptSignature,
};
#[cfg(feature = "federation")]
pub use self::dkg::{
    FederationDkgCeremonyRecord, FederationDkgCeremonyState, FederationDkgFinalizedMemberConfig,
    FederationDkgMemberKeysetShare, FederationDkgParticipantState, FederationDkgSetupState,
};
#[cfg(feature = "federation")]
pub use self::dkg_driver::{
    FederationDkgDriverPhase, FederationDkgDriverPlan, FederationDkgDriverProgress,
    FederationDkgDriverRecords, ValidatedFederationDkgParticipantState,
};
pub use self::error::FederationError;
#[cfg(feature = "federation")]
pub use self::frost_config::{
    FederationCdkOnchainFrostAuthorizationAdapter, FederationFrostRootPrivateConfig,
    FederationFrostSealedStorageMetadata,
};
pub use self::frost_config::{
    FederationFrostApplicationConfig, FederationFrostApplicationId,
    FederationFrostExtensionApplicationConfig, FederationFrostRootPublicConfig,
    FederationFrostWalletConfig, FederationOnchainConfirmationPolicy,
};
#[cfg(feature = "federation")]
pub use self::frost_dkg::{
    FederationDualDkgResult, FederationFrostDkgConfirmationRequest, FederationFrostDkgContext,
    FederationFrostDkgLocalPhase, FederationFrostDkgLocalState, FederationFrostDkgRound1Request,
    FederationFrostDkgRound2Record, FederationFrostDkgRound2Request, FederationFrostRootRecord,
};
#[cfg(feature = "federation")]
pub use self::journal::{
    FederationApplicationState, FederationJournalAppendOutcome, FederationJournalConsensusEvidence,
    FederationJournalDigest, FederationJournalEntry, FederationJournalTip,
    FederationMaterializedStateDigest, FederationMaterializedStateKey,
    FederationMaterializedStateKeyRecord, FederationMaterializedStateKind,
    FederationMaterializedStateRow, FederationMaterializedStateRowFingerprint,
    FederationMaterializedStateSnapshot, FederationOperationStatus, InMemoryFederationJournal,
};
#[cfg(feature = "federation")]
pub use self::liveness::{
    federation_wallet_signing_attempt_at, federation_wallet_signing_attempt_is_current,
    FederationWalletLivenessActivity, FederationWalletLivenessSchedule,
    FederationWalletLivenessStatus, FederationWalletSigningPlan,
    FEDERATION_WALLET_SIGNING_ATTEMPT_LEASE_MILLIS,
};
#[cfg(feature = "federation")]
pub use self::operation::{
    federation_operation_guards_session, federation_operation_window_start_session,
    verify_evaluation_time_attestations, FederationApplicationConflictKey,
    FederationApplicationOperation, FederationApplicationStateKey,
    FederationKeysetRotationOperation, FederationMeltOperation, FederationMeltQuoteMetadata,
    FederationMeltQuoteOperation, FederationMeltQuotePaymentObservation, FederationMintOperation,
    FederationMintQuoteOperation, FederationMintQuotePaymentObservation, FederationMintRequest,
    FederationOperation, FederationOperationAuthorization, FederationOperationBalanceAudit,
    FederationOperationConflictKey, FederationOperationEnvelope, FederationOperationId,
    FederationOperationKind, FederationOperationSignature, FederationPaymentObservation,
    FederationPaymentObservationEvidenceGroup, FederationPaymentObservationEvidenceGroupSummary,
    FederationPaymentObservationQuorum, FederationPaymentObservationRecord,
    FederationPaymentObservationReport, FederationPaymentObservationReportAction,
    FederationPaymentObservationReportStatus, FederationPaymentObservationReportSummary,
    FederationSwapOperation, FederationTimeAttestation,
    FEDERATION_APPLICATION_OPERATION_ID_STATE_KEY, FEDERATION_APPLICATION_OPERATION_VERSION,
    FEDERATION_MAX_APPLICATION_CONFLICT_KEYS, FEDERATION_MAX_APPLICATION_CONFLICT_KEY_BYTES,
    FEDERATION_MAX_APPLICATION_LABEL_BYTES, FEDERATION_MAX_APPLICATION_OPERATION_PAYLOAD_BYTES,
    FEDERATION_MAX_INPUTS, FEDERATION_MAX_OPERATION_ENVELOPE_BYTES, FEDERATION_MAX_OUTPUTS,
    FEDERATION_OPERATION_VALIDITY_SESSIONS, FEDERATION_OPERATION_VERSION,
};
#[cfg(feature = "federation")]
pub use self::operator_status::{
    FederationWalletBroadcastHealth, FederationWalletOperationPhase,
    FederationWalletOperationPhaseCount, FederationWalletOperatorStatus,
    FederationWalletTransactionStatus, FederationWalletUtxoStatusCount,
};
#[cfg(feature = "federation")]
pub use self::payment_advancement::FederationPaymentAdvancement;
#[cfg(feature = "federation")]
pub use self::recovery::{
    FederationRecoveryAction, FederationRecoveryActionCount, FederationRecoveryPhase,
    FederationWalletRecoveryStatus,
};
pub use self::redaction::redact_federation_operator_message;
#[cfg(feature = "federation")]
pub use self::retention::{FederationRetentionFloor, FEDERATION_RETENTION_PRUNE_BATCH_ROWS};
#[cfg(feature = "federation")]
pub use self::setup::{
    validate_federation_setup_invitation_consumption, FederationSetupActivation,
    FederationSetupApproval, FederationSetupBitcoinNetwork, FederationSetupCoordinatorPhase,
    FederationSetupCoordinatorPublicKey, FederationSetupCorrelationNonce,
    FederationSetupEnrollment, FederationSetupEnrollmentAcknowledgement,
    FederationSetupEnrollmentHash, FederationSetupFrostApplication, FederationSetupFrostPolicy,
    FederationSetupId, FederationSetupInvitation, FederationSetupInvitationCapability,
    FederationSetupInvitationCapabilityHash, FederationSetupInvitationId,
    FederationSetupInvitationRecord, FederationSetupInvitationState, FederationSetupLocalRole,
    FederationSetupManifest, FederationSetupManifestHash, FederationSetupMemberReview,
    FederationSetupParticipantPhase, FederationSetupProposal, FederationSetupProposalBody,
    FederationSetupProposalHash, FederationSetupProposalReview, FederationSetupProtocolVersions,
    FederationSetupRecord, FederationSetupResponseBody, FederationSetupResponseEnvelope,
    FederationSetupResponseRouteKind, FederationSetupSession, FederationSetupSignature,
    FederationSetupSignedResponse, FederationSetupStatus, FederationSetupStep,
    FederationSetupUrlPolicy, FEDERATION_MAX_SETUP_ARTIFACT_BYTES,
    FEDERATION_MAX_SETUP_ENROLLMENT_BYTES, FEDERATION_MAX_SETUP_INVITATION_BYTES,
    FEDERATION_MAX_SETUP_KEYSETS, FEDERATION_MAX_SETUP_STATUS_BYTES,
    FEDERATION_MAX_SETUP_URL_BYTES, FEDERATION_SETUP_BLS_DKG_PROTOCOL_VERSION,
    FEDERATION_SETUP_BLS_KEYSET_VERSION, FEDERATION_SETUP_CORRELATION_HEADER,
    FEDERATION_SETUP_DEFAULT_INVITATION_LIFETIME_SECS, FEDERATION_SETUP_FROST_CIPHERSUITE_VERSION,
    FEDERATION_SETUP_FROST_DKG_PROTOCOL_VERSION, FEDERATION_SETUP_INVITATION_CAPABILITY_BYTES,
    FEDERATION_SETUP_INVITATION_PREFIX, FEDERATION_SETUP_MAX_INVITATION_LIFETIME_SECS,
    FEDERATION_SETUP_MIN_INVITATION_LIFETIME_SECS, FEDERATION_SETUP_PRIVATE_REST_PROTOCOL_VERSION,
    FEDERATION_SETUP_PROTOCOL_VERSION,
};
#[cfg(feature = "federation")]
pub use self::signing::{
    FederationAcceptedSigningRequest, FederationBlindSignatureShare,
    FederationBlindSignatureShareSet, FederationSignatureShareRecord,
};
#[cfg(feature = "federation")]
pub use self::state_table::{
    decode_row, digest_row_key, federation_state_rows_at_floor, hex_row_key, insert_row,
    load_federation_state_rows, outpoint_row_key, read_federation_state,
    read_federation_state_rows, retire_federation_state_below, row_kind,
    sync_federation_state_indexes, unknown_row_kind, write_federation_state, FederationStateRows,
    FederationStateTable, FederationStoredState, FEDERATION_STATE_PRIMARY_NAMESPACE,
};
#[cfg(feature = "federation")]
pub use self::state_transfer::{
    ensure_federation_state_snapshot_rows_sorted, federation_state_snapshot_digest,
    sort_federation_state_snapshot_rows, FederationStateSnapshotInfo, FederationStateSnapshotRow,
    FederationStateTransferRequest, FederationStateTransferResponse, FederationStateTransferWindow,
    FederationStateTransferWindowBounds, FederationStateTransferWindowRequest,
    FederationStateTransferWindowResponse, VerifiedFederationStateTransferWindow,
    DEFAULT_FEDERATION_STATE_TRANSFER_PAGE_ROWS, FEDERATION_MAX_STATE_TRANSFER_BYTES,
    FEDERATION_STATE_SNAPSHOT_RETAINED, MAX_FEDERATION_STATE_TRANSFER_PAGE_ROWS,
};
#[cfg(feature = "federation")]
pub use self::suffix_verifier::{FederationSuffixVerifier, VerifiedFederationSuffix};
#[cfg(feature = "federation")]
pub use self::transaction_proposal::{
    add_pending_federation_onchain_intent_in_tx, authorize_federation_transaction_broadcast_in_tx,
    federation_onchain_change_allocation_key, load_federation_accepted_transaction_in_tx,
    load_federation_completed_payment_for_quote_in_tx, load_federation_onchain_intent_in_tx,
    load_federation_transaction_lineage_for_quote_settlement_in_tx,
    load_federation_utxo_reservation_in_tx, mark_federation_transaction_signed_in_tx,
    read_federation_accepted_transaction, read_federation_completed_payment_for_quote,
    read_federation_transaction_lineage, record_federation_transaction_broadcast_observation_in_tx,
    FederationAcceptedTransaction, FederationAcceptedTransactionState,
    FederationCdkOnchainFrostAuthorization, FederationFrostInputSignatureAudit,
    FederationFrostSigningAuthorizationReference, FederationOnchainBatchId,
    FederationOnchainMeltPaymentReceipt, FederationOnchainPaymentBatch,
    FederationOnchainPaymentIntent, FederationOnchainPaymentIntentId,
    FederationOnchainPaymentIntentRecord, FederationOnchainPaymentIntentState,
    FederationSignedTransaction, FederationTaprootSighashType,
    FederationTransactionBroadcastIntent, FederationTransactionBroadcastObservation,
    FederationTransactionBroadcastObservationRecord, FederationTransactionBroadcastResult,
    FederationTransactionBroadcastState, FederationTransactionChangeOutput,
    FederationTransactionInput, FederationTransactionPolicyAudit, FederationTransactionProposal,
    FederationTransactionProposalId, FederationTransactionRecipientOutput,
    FederationTransactionScope, FederationTransactionSettlement,
    FederationTransactionSettlementPolicy, FederationTransactionState,
    FederationTransactionStateOutcome, LoadedFederationTransactionLineage,
    FEDERATION_MAX_ONCHAIN_BATCH_INTENTS, FEDERATION_MAX_ONCHAIN_PROPOSAL_BYTES,
    FEDERATION_MAX_ONCHAIN_PROPOSAL_INPUTS, FEDERATION_MAX_ONCHAIN_PROPOSAL_OUTPUTS,
    FEDERATION_MAX_ONCHAIN_PSBT_CONSENSUS_BYTES, FEDERATION_MAX_ONCHAIN_TRANSACTION_WEIGHT,
    FEDERATION_TRANSACTION_INDEX_NAMESPACE,
};
#[cfg(feature = "federation")]
pub use self::transport::{
    DecodedFrostBatchAggregateResultItem, DecodedFrostBatchCommitmentItem,
    DecodedFrostBatchSigningAbortItem, DecodedFrostBatchSigningPackageItem,
    FederationAlephBftActivityRequest, FederationAlephBftActivityResponse,
    FederationAlephBftBackupRequest, FederationAlephBftBackupResponse,
    FederationAlephBftBackupStatus, FederationAlephBftNetworkMessageBatchRequest,
    FederationAlephBftNetworkMessageBatchResponse, FederationAlephBftNetworkMessageRequest,
    FederationAlephBftNetworkMessageResponse, FederationApplicationCustodyAbortRequest,
    FederationApplicationThresholdDhRequest, FederationApplicationThresholdDhResponse,
    FederationApplicationVirtualMusigCommitmentRequest,
    FederationApplicationVirtualMusigCommitmentResponse,
    FederationApplicationVirtualMusigPartialRequest,
    FederationApplicationVirtualMusigPartialResponse, FederationCatchUpOperation,
    FederationCheckpointAuditRequest, FederationCheckpointAuditResponse,
    FederationCheckpointFetchRequest, FederationCheckpointFetchResponse,
    FederationCheckpointQuorumRequest, FederationCheckpointQuorumResponse,
    FederationCheckpointQuorumSummary, FederationCheckpointSignatureRequest,
    FederationCheckpointSignatureResponse, FederationCheckpointStatus, FederationCheckpointSummary,
    FederationCheckpointSummaryRequest, FederationCheckpointSummaryResponse,
    FederationDkgActivationRequest, FederationDkgCommitmentRequest, FederationDkgReadinessRequest,
    FederationDkgRevealRequest, FederationDkgSecretShareRequest, FederationDkgSetupResponse,
    FederationDkgTranscriptSignatureRequest, FederationFrostAggregateResultNotification,
    FederationFrostBatch, FederationFrostBatchAggregateResultItem,
    FederationFrostBatchAggregateResultNotification, FederationFrostBatchCommitmentItem,
    FederationFrostBatchCommitmentRequest, FederationFrostBatchCommitmentResponse,
    FederationFrostBatchCommitmentResponseItem, FederationFrostBatchSignatureShareResponse,
    FederationFrostBatchSignatureShareResponseItem, FederationFrostBatchSigningAbortItem,
    FederationFrostBatchSigningAbortRequest, FederationFrostBatchSigningAck,
    FederationFrostBatchSigningPackageItem, FederationFrostBatchSigningPackageRequest,
    FederationFrostCommitmentRequest, FederationFrostCommitmentResponse,
    FederationFrostSignatureShareResponse, FederationFrostSigningAbortRequest,
    FederationFrostSigningAck, FederationFrostSigningPackageRequest,
    FederationInvalidOperationAlertSummary, FederationJournalCatchUpRequest,
    FederationJournalCatchUpResponse, FederationLocalStatusResponse, FederationOnchainWalletStatus,
    FederationPeerStatus, FederationPeerStatusRequest, FederationRecoveryRetentionStatus,
    FederationRestBodyHash, FederationRestMessageKind, FederationRestSequenceTracker,
    FederationRestSignature, FederationSignedRequest, FederationSubmitOperationRequest,
    FederationSubmitOperationResponse, FederationWalletRebroadcastResponse,
    FederationWalletTransactionRequest, FEDERATION_MAX_ALEPH_BFT_BACKUP_CHUNKS_PER_PAGE,
    FEDERATION_MAX_ALEPH_BFT_BACKUP_PAGE_BYTES, FEDERATION_MAX_ALEPH_BFT_BACKUP_RAW_BYTES_PER_PAGE,
    FEDERATION_MAX_ALEPH_BFT_BACKUP_REQUEST_BYTES, FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_BYTES,
    FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_MESSAGES,
    FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_REQUEST_BYTES, FEDERATION_MAX_FROST_SIGNING_BATCH_ITEMS,
    FEDERATION_REST_API_VERSION,
};
#[cfg(any(test, feature = "test"))]
pub use self::trusted_dealer::{
    generate_trusted_dealer_configs, generate_trusted_dealer_configs_with_options,
    TrustedDealerConfigBundle, TrustedDealerGenerationOptions, TrustedDealerKeysetSpec,
    TrustedDealerMember,
};

const FEDERATION_ROSTER_HASH_VERSION: &[u8] = b"cdk-federation-roster-v1";
const FEDERATION_CONFIG_DIGEST_VERSION: &[u8] = b"cdk-federation-config-digest-v1";
const FEDERATION_DKG_COMMITMENT_HASH_VERSION: &[u8] = b"cdk-federation-dkg-commitment-v2";
#[cfg(feature = "federation")]
const FEDERATION_DKG_PARTICIPANT_STATE_VERSION: u16 = 2;
const FEDERATION_DKG_PUBLIC_CEREMONY_VERSION: u16 = 2;
const FEDERATION_DKG_TRANSCRIPT_HASH_VERSION: &[u8] = b"cdk-federation-dkg-transcript-v2";
const FEDERATION_DKG_TRANSCRIPT_SIGNATURE_VERSION: &[u8] =
    b"cdk-federation-dkg-transcript-signature-v2";
const FEDERATION_KEYSET_ROTATION_PROOF_VERSION: &[u8] = b"cdk-federation-keyset-rotation-pop-v1";
/// Versioned prefix for federation invite codes.
pub const FEDERATION_INVITE_PREFIX: &str = "cashufedA";
/// Federation invite payload version supported by this build.
pub const FEDERATION_INVITE_VERSION: u16 = 1;
/// Wallet-facing federation protocol version advertised by configs and members.
pub const FEDERATION_WALLET_PROTOCOL_VERSION: u16 = 1;

/// Result alias for federation configuration validation.
pub type Result<T> = std::result::Result<T, FederationError>;

use self::canonical::{append_hash_bytes as append_bytes, append_hash_str as append_str};

#[cfg(all(test, feature = "federation"))]
mod tests;
