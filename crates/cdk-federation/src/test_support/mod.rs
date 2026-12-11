//! Crates and shared non-HTTP fixtures for federation unit and integration tests.
//!
//! Available only when the `test-utils` feature is enabled.

pub use aleph_bft;
#[cfg(feature = "federation-bark")]
pub use cdk_bark;
#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
pub use cdk_bitcoin_wallet;
pub use cdk_frost;
#[cfg(feature = "federation-bark")]
pub use cdk_frost::bark as cdk_frost_bark;
#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
pub use cdk_frost::bip32 as cdk_frost_bip32;
pub use musig2;
pub use parity_scale_codec;

#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::missing_panics_doc
)]
mod aleph;
#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::missing_panics_doc
)]
mod envelopes;
#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::missing_panics_doc
)]
mod requests;
#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::missing_panics_doc
)]
mod state;
#[cfg(feature = "prometheus")]
#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::missing_panics_doc
)]
mod telemetry;
#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::missing_panics_doc
)]
mod transport;

#[allow(unused_imports)]
mod fixtures_prelude {
    pub use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
    #[cfg(feature = "prometheus")]
    pub use std::io;
    pub use std::pin::Pin;
    pub use std::str::FromStr;
    pub use std::sync::atomic::{AtomicUsize, Ordering};
    pub use std::sync::{Arc, Mutex};
    pub use std::time::Duration;

    pub use aleph_bft::default_delay_config;
    pub use async_trait::async_trait;
    pub use bip39::Mnemonic;
    pub use cdk::cdk_database::{
        MintDatabase, MintProofsDatabase, MintQuotesDatabase, MintSignaturesDatabase,
    };
    pub use cdk::cdk_payment::{
        self, CreateIncomingPaymentResponse, DynMintPayment, Event, IncomingPaymentOptions,
        MakePaymentResponse, MintPayment, OutgoingPaymentOptions, PaymentIdentifier,
        PaymentQuoteResponse, SettingsResponse, WaitPaymentResponse,
    };
    pub use cdk::federation::{
        generate_trusted_dealer_configs, FederationAlephBftActivityRequest,
        FederationAlephBftBackupRequest, FederationAlephBftBackupResponse, FederationAlephBftError,
        FederationAlephBftFinalizedItemStatus, FederationAlephBftNetworkMessageBatchRequest,
        FederationAlephBftNetworkMessageBatchResponse, FederationAlephBftNetworkMessageRequest,
        FederationAlephBftNetworkMessageResponse, FederationAlephBftPendingOperationRecord,
        FederationAlephBftUnitPayload, FederationApplicationState, FederationCheckpoint,
        FederationCheckpointAuditRequest, FederationCheckpointBoundary, FederationCheckpointKind,
        FederationCheckpointPolicy, FederationCheckpointQuorum, FederationCheckpointSignature,
        FederationCheckpointSummaryRequest, FederationCheckpointSummaryResponse, FederationConfig,
        FederationConfigSnapshot, FederationConsensusItem, FederationConsensusItemAdmission,
        FederationConsensusModuleFact, FederationConsensusRuntime,
        FederationDatabaseBackupManifest, FederationDkgActivationRequest, FederationDkgCeremonyId,
        FederationDkgCeremonyRecord, FederationDkgCeremonyState, FederationDkgCommitmentRequest,
        FederationDkgCommitmentRound, FederationDkgMemberKeysetShare,
        FederationDkgReadinessRequest, FederationDkgRevealRequest, FederationDkgSecretShareRequest,
        FederationDkgSetupMethod, FederationDkgSetupResponse, FederationDkgTranscript,
        FederationDkgTranscriptHash, FederationDkgTranscriptSignature,
        FederationDkgTranscriptSignatureRequest, FederationError, FederationId,
        FederationJournalAppendOutcome, FederationJournalCatchUpRequest,
        FederationJournalCatchUpResponse, FederationJournalDigest, FederationJournalEntry,
        FederationKeysetRotationOperation, FederationMaterializedStateDigest,
        FederationMaterializedStateRow, FederationMaterializedStateSnapshot,
        FederationMeltQuoteMetadata, FederationMeltQuotePaymentObservation,
        FederationMintQuoteOperation, FederationMintQuotePaymentObservation, FederationOperation,
        FederationOperationEnvelope, FederationOperationId, FederationOperationKind,
        FederationOperationStatus, FederationPaymentObservation,
        FederationPaymentObservationContext, FederationPaymentObservationPolicy,
        FederationPaymentObservationRecord, FederationPaymentObservationReportAction,
        FederationPaymentVerificationPolicy, FederationPeerStatus, FederationPeerStatusRequest,
        FederationRecoveryBarrier, FederationRestMessageKind, FederationSignedRequest,
        FederationSubmitOperationRequest, FederationSubmitOperationResponse,
        InMemoryFederationJournal, MemberConfigPrivate, MemberConfigPublic, MemberId,
        ThresholdParams, TrustedDealerKeysetSpec, TrustedDealerMember,
    };
    pub use cdk::mint::{MintBuilder, MintInput, MintMeltLimits, MintQuote, QuoteId};
    pub use cdk::mint_url::MintUrl;
    pub use cdk::nuts::nut00::KnownMethod;
    pub use cdk::nuts::nut01::{
        aggregate_blind_signature_shares, evaluate_secret_key_coefficients, BlsG1PublicKey,
        BlsSecretKey,
    };
    pub use cdk::nuts::nut22::AuthToken;
    pub use cdk::nuts::{
        BlindedMessage, CurrencyUnit, Id, MeltQuoteBolt11Request, MeltQuoteBolt11Response,
        MeltQuoteState, MintQuoteBolt11Request, MintQuoteBolt11Response, MintQuoteState,
        MintRequest, PaymentMethod, PublicKey, RestoreRequest, SecretKey,
    };
    pub use cdk::types::FeeReserve;
    pub use cdk::Amount;
    pub use cdk_common::database::mint::{
        CompletedOperationsDatabase, FederationApplicationDatabase,
    };
    pub use cdk_common::database::MintFederationJournalDatabase;
    pub use cdk_common::mint::Operation;
    pub use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription, FakeWallet};
    pub use cdk_http_client::{HttpError, RawResponse, Transport};
    pub use futures::Stream;
    pub use parity_scale_codec::{Decode, Encode};
    pub use serde::Serialize;
    pub use tokio::time;

    pub use crate::consensus::aleph_bft_latency::{
        CdkAlephBftLatencyEvent, CdkAlephBftLatencyRecorder, CdkAlephBftLatencyStage,
    };
    pub use crate::consensus::aleph_bft_network::CdkAlephBftNetworkPumpConfig;
    pub use crate::consensus::aleph_bft_runtime::CdkAlephBftNetworkData;
    pub use crate::sync::sync_loop;
    pub use crate::*;

    pub use super::aleph::*;
    pub use super::envelopes::*;
    pub use super::requests::*;
    pub use super::state::*;
    #[cfg(feature = "prometheus")]
    pub use super::telemetry::*;
    pub use super::transport::*;
}

/// Shared non-HTTP federation test fixtures (configs, nodes, envelopes, requests, mocks).
#[allow(missing_docs, missing_debug_implementations)]
pub mod fixtures {
    pub use super::aleph::*;
    pub use super::envelopes::*;
    pub use super::requests::*;
    pub use super::state::*;
    #[cfg(feature = "prometheus")]
    pub use super::telemetry::*;
    pub use super::transport::*;
}
