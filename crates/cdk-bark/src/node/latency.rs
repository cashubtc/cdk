//! Bark-owned low-cardinality latency labels built on `cdk_common::federation::latency`.

pub use cdk::federation::latency::{
    FederationLatencyBackend, FederationLatencyCorrelation, FederationLatencyDirection,
    FederationLatencyOutcome, FederationLatencyPhase, FederationLatencyTimer,
};

pub(crate) const BARK_BACKEND: FederationLatencyBackend = FederationLatencyBackend::new("bark");

pub(crate) const BARK_PROJECTION_READY: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_projection_ready");
pub(crate) const BARK_SECRET_REPLICATION: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_secret_replication");
pub(crate) const BARK_INVOICE_PREPARATION: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_invoice_preparation");
pub(crate) const BARK_RECEIVE_HTLC_OBSERVATION: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_receive_htlc_observation");
pub(crate) const BARK_RECEIVE_SERVER_WAIT: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_receive_server_wait");
pub(crate) const BARK_EVIDENCE_COLLECTION: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_evidence_collection");
pub(crate) const BARK_RECEIVE_CLAIM: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_receive_claim");
pub(crate) const BARK_RECEIVE_ACKNOWLEDGE: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_receive_acknowledge");
pub(crate) const BARK_SEND_PLAN_PREPARATION: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_send_plan_preparation");
pub(crate) const BARK_HTLC_COSIGNING: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_htlc_cosigning");
pub(crate) const BARK_LIGHTNING_INITIATION: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_lightning_initiation");
pub(crate) const BARK_LIGHTNING_TERMINAL_POLL: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_lightning_terminal_poll");
pub(crate) const BARK_LIGHTNING_SERVER_WAIT: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_lightning_server_wait");
pub(crate) const BARK_RESULT_VALIDATION: FederationLatencyPhase =
    FederationLatencyPhase::new("bark_result_validation");
