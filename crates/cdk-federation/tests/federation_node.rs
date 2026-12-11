//! `FederationNode` unit and component tests (non-HTTP).

#![allow(missing_docs, unused_imports, clippy::unwrap_used, clippy::use_debug)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bip39::Mnemonic;
use cdk::cdk_database::{
    MintDatabase, MintProofsDatabase, MintQuotesDatabase, MintSignaturesDatabase,
};
use cdk::cdk_payment::{DynMintPayment, PaymentIdentifier};
use cdk::federation::{
    generate_trusted_dealer_configs, FederationAlephBftActivityRequest,
    FederationAlephBftBackupRequest, FederationAlephBftBackupResponse, FederationAlephBftError,
    FederationAlephBftFinalizedItemStatus, FederationAlephBftNetworkMessageBatchRequest,
    FederationAlephBftNetworkMessageBatchResponse, FederationAlephBftNetworkMessageRequest,
    FederationAlephBftNetworkMessageResponse, FederationAlephBftPendingOperationRecord,
    FederationAlephBftUnitPayload, FederationApplicationState, FederationCheckpoint,
    FederationCheckpointAuditRequest, FederationCheckpointBoundary, FederationCheckpointError,
    FederationCheckpointKind, FederationCheckpointPolicy, FederationCheckpointQuorum,
    FederationCheckpointSignature, FederationCheckpointSummaryRequest,
    FederationCheckpointSummaryResponse, FederationConfig, FederationConfigSnapshot,
    FederationConsensusItem, FederationConsensusItemAdmission, FederationConsensusModuleFact,
    FederationConsensusRuntime, FederationDatabaseBackupManifest, FederationDkgActivationRequest,
    FederationDkgCeremonyId, FederationDkgCeremonyRecord, FederationDkgCeremonyState,
    FederationDkgCommitmentRound, FederationDkgMemberKeysetShare, FederationDkgSetupMethod,
    FederationDkgTranscript, FederationDkgTranscriptHash, FederationDkgTranscriptSignature,
    FederationError, FederationId, FederationJournalAppendOutcome, FederationJournalCatchUpRequest,
    FederationJournalCatchUpResponse, FederationJournalDigest, FederationJournalEntry,
    FederationKeysetRotationOperation, FederationMaterializedStateDigest,
    FederationMaterializedStateRow, FederationMaterializedStateSnapshot,
    FederationMeltQuoteMetadata, FederationMeltQuotePaymentObservation,
    FederationMintQuoteOperation, FederationMintQuotePaymentObservation, FederationOperation,
    FederationOperationEnvelope, FederationOperationId, FederationOperationKind,
    FederationOperationStatus, FederationPaymentObservation, FederationPaymentObservationContext,
    FederationPaymentObservationPolicy, FederationPaymentObservationRecord,
    FederationPaymentObservationReportAction, FederationPaymentVerificationPolicy,
    FederationPeerStatus, FederationPeerStatusRequest, FederationRecoveryBarrier,
    FederationRestMessageKind, FederationSignedRequest, FederationSubmitOperationRequest,
    FederationSubmitOperationResponse, InMemoryFederationJournal, MemberConfigPrivate,
    MemberConfigPublic, MemberId, ThresholdParams, TrustedDealerKeysetSpec, TrustedDealerMember,
};
use cdk::mint::{MintBuilder, MintInput, MintMeltLimits, MintQuote, QuoteId};
use cdk::mint_url::MintUrl;
use cdk::nuts::nut00::KnownMethod;
use cdk::nuts::nut01::{
    aggregate_blind_signature_shares, evaluate_secret_key_coefficients, BlsG1PublicKey,
    BlsSecretKey,
};
use cdk::nuts::{
    BlindedMessage, CheckStateRequest, CurrencyUnit, Id, MeltQuoteBolt11Request,
    MeltQuoteBolt11Response, MeltQuoteState, MintQuoteBolt11Request, MintQuoteBolt11Response,
    MintQuoteState, MintRequest, PaymentMethod, PublicKey, RestoreRequest, SecretKey,
};
use cdk::types::FeeReserve;
use cdk::Amount;
use cdk_common::database::mint::{CompletedOperationsDatabase, FederationApplicationDatabase};
use cdk_common::database::MintFederationJournalDatabase;
use cdk_common::mint::Operation;
use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription, FakeWallet};
use cdk_federation::consensus::aleph_bft_latency::{
    CdkAlephBftLatencyEvent, CdkAlephBftLatencyRecorder, CdkAlephBftLatencyStage,
};
use cdk_federation::consensus::aleph_bft_network::{
    CdkAlephBftNetworkInboundHandle, CdkAlephBftNetworkPumpConfig,
};
#[cfg(feature = "prometheus")]
use cdk_federation::consensus::aleph_bft_runtime::CdkAlephBftSessionIo;
use cdk_federation::consensus::aleph_bft_runtime::{
    CdkAlephBftActivityHint, CdkAlephBftNetwork, CdkAlephBftNetworkData,
};
use cdk_federation::consensus::aleph_bft_session::AlephBftSessionSupervisorState;
use cdk_federation::custody::wallet_operation_publisher;
use cdk_federation::network::peer_client::FederationRestPeerClientError;
use cdk_federation::sync::{checkpoint_manager, sync_loop};
use cdk_federation::test_support::aleph_bft::{default_delay_config, Network};
use cdk_federation::test_support::fixtures::*;
use cdk_federation::test_support::parity_scale_codec::{Decode, Encode};
use cdk_federation::*;
use tokio::time;
#[cfg(feature = "prometheus")]
use tracing::instrument::WithSubscriber;

#[cfg(feature = "federation-bark")]
#[path = "node/bark_melt.rs"]
mod bark_melt;
#[path = "node/checkpoint.rs"]
mod checkpoint;
#[path = "node/finalization.rs"]
mod finalization;
#[path = "node/operation_results.rs"]
mod operation_results;
#[path = "node/recovery_barrier.rs"]
mod recovery_barrier;
#[path = "node/service_startup.rs"]
mod service_startup;
#[path = "node/startup_quorum.rs"]
mod startup_quorum;
#[path = "node/sync_config.rs"]
mod sync_config;
