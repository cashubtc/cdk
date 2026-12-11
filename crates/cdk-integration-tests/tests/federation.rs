//! Multi-member federation protocol integration tests over in-process Axum routers.

#![allow(missing_docs, unused_imports, clippy::unwrap_used, clippy::use_debug)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::Router;
use bip39::Mnemonic;
use cdk::cdk_database::{
    MintDatabase, MintProofsDatabase, MintQuotesDatabase, MintSignaturesDatabase,
};
use cdk::cdk_payment::{
    self, CreateIncomingPaymentResponse, DynMintPayment, Event, IncomingPaymentOptions,
    MakePaymentResponse, MintPayment, OutgoingPaymentOptions, PaymentIdentifier,
    PaymentQuoteResponse, SettingsResponse, WaitPaymentResponse,
};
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
    FederationDkgCommitmentRequest, FederationDkgCommitmentRound, FederationDkgMemberKeysetShare,
    FederationDkgReadinessRequest, FederationDkgRevealRequest, FederationDkgSecretShareRequest,
    FederationDkgSetupMethod, FederationDkgSetupResponse, FederationDkgTranscript,
    FederationDkgTranscriptHash, FederationDkgTranscriptSignature,
    FederationDkgTranscriptSignatureRequest, FederationError, FederationId,
    FederationJournalAppendOutcome, FederationJournalCatchUpRequest,
    FederationJournalCatchUpResponse, FederationJournalDigest, FederationJournalEntry,
    FederationKeysetRotationOperation, FederationLocalStatusResponse,
    FederationMaterializedStateDigest, FederationMaterializedStateRow,
    FederationMaterializedStateSnapshot, FederationMeltQuoteMetadata,
    FederationMeltQuotePaymentObservation, FederationMintQuoteOperation,
    FederationMintQuotePaymentObservation, FederationOperation, FederationOperationEnvelope,
    FederationOperationId, FederationOperationKind, FederationOperationStatus,
    FederationPaymentObservation, FederationPaymentObservationContext,
    FederationPaymentObservationPolicy, FederationPaymentObservationRecord,
    FederationPaymentObservationReportAction, FederationPaymentVerificationPolicy,
    FederationPeerStatus, FederationPeerStatusRequest, FederationRecoveryBarrier,
    FederationRestMessageKind, FederationSignedRequest, FederationSubmitOperationRequest,
    FederationSubmitOperationResponse, InMemoryFederationJournal, MemberConfigPrivate,
    MemberConfigPublic, MemberId, ThresholdParams, TrustedDealerKeysetSpec, TrustedDealerMember,
    FEDERATION_REST_API_VERSION,
};
use cdk::mint::{MintBuilder, MintInput, MintMeltLimits, MintQuote, QuoteId};
use cdk::mint_url::MintUrl;
use cdk::nuts::nut00::KnownMethod;
use cdk::nuts::nut01::{
    aggregate_blind_signature_shares, evaluate_secret_key_coefficients, BlsG1PublicKey,
    BlsSecretKey,
};
use cdk::nuts::nut22::AuthToken;
use cdk::nuts::{
    BlindedMessage, CheckStateRequest, CurrencyUnit, Id, MeltQuoteBolt11Request,
    MeltQuoteBolt11Response, MeltQuoteState, MintQuoteBolt11Request, MintQuoteBolt11Response,
    MintQuoteState, MintRequest, PaymentMethod, PublicKey, RestoreRequest, SecretKey,
};
use cdk::types::FeeReserve;
use cdk::Amount;
use cdk_common::database::mint::{
    CompletedOperationsDatabase, FederationApplicationDatabase, FederationCheckpointSelector,
};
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
use cdk_http_client::{HttpError, RawResponse, Transport};
use futures::Stream;
use serde::Serialize;
use tokio::time;
use tower::ServiceExt;
#[cfg(feature = "prometheus")]
use tracing::instrument::WithSubscriber;

#[path = "federation/live_session.rs"]
mod live_session;
#[path = "federation/router_transport.rs"]
mod router_transport;

use self::live_session::*;
use self::router_transport::*;

#[path = "federation/aleph_network.rs"]
mod aleph_network;
#[path = "federation/aleph_restart.rs"]
mod aleph_restart;
#[path = "federation/aleph_runtime.rs"]
mod aleph_runtime;
#[path = "federation/aleph_session.rs"]
mod aleph_session;
#[path = "federation/aleph_value_flow.rs"]
mod aleph_value_flow;
#[path = "federation/catch_up.rs"]
mod catch_up;
#[path = "federation/dkg_driver.rs"]
mod dkg_driver;
#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
#[path = "federation/frost_signing.rs"]
mod frost_signing;
#[cfg(feature = "iroh")]
#[path = "federation/iroh_transport.rs"]
mod iroh_transport;
#[path = "federation/live_session_routes.rs"]
mod live_session_routes;
#[path = "federation/operations.rs"]
mod operations;
#[path = "federation/peer_client.rs"]
mod peer_client;
#[cfg(feature = "federation-bdk")]
#[path = "federation/rbf.rs"]
mod rbf;
#[path = "federation/recovery.rs"]
mod recovery;
#[path = "federation/retention.rs"]
mod retention;
#[path = "federation/state_transfer.rs"]
mod state_transfer;
