//! Federation-node latency labels extending `cdk_common::federation::latency`.

pub use cdk::federation::latency::{
    record_duration, FederationLatencyBackend, FederationLatencyCorrelation,
    FederationLatencyDirection, FederationLatencyOutcome, FederationLatencyPhase,
    FederationLatencyTimer,
};

#[allow(dead_code)]
pub(crate) const BDK_BACKEND: FederationLatencyBackend = FederationLatencyBackend::new("bdk");
#[allow(dead_code)]
pub(crate) const BARK_BACKEND: FederationLatencyBackend = FederationLatencyBackend::new("bark");

#[allow(dead_code)]
pub(crate) const BDK_ADDRESS_ALLOCATION: FederationLatencyPhase =
    FederationLatencyPhase::new("bdk_address_allocation");
#[allow(dead_code)]
pub(crate) const BDK_WALLET_SCAN: FederationLatencyPhase =
    FederationLatencyPhase::new("bdk_wallet_scan");
#[allow(dead_code)]
pub(crate) const BDK_LIVENESS_ROUND: FederationLatencyPhase =
    FederationLatencyPhase::new("bdk_liveness_round");
#[allow(dead_code)]
pub(crate) const BDK_FEE_ESTIMATION: FederationLatencyPhase =
    FederationLatencyPhase::new("bdk_fee_estimation");
#[allow(dead_code)]
pub(crate) const BDK_PSBT_BUILD: FederationLatencyPhase =
    FederationLatencyPhase::new("bdk_psbt_build");
#[allow(dead_code)]
pub(crate) const BDK_PROPOSAL_PREPARATION: FederationLatencyPhase =
    FederationLatencyPhase::new("bdk_proposal_preparation");
#[allow(dead_code)]
pub(crate) const BDK_TRANSACTION_FINALIZATION: FederationLatencyPhase =
    FederationLatencyPhase::new("bdk_transaction_finalization");
#[allow(dead_code)]
pub(crate) const BDK_BROADCAST_ROUND: FederationLatencyPhase =
    FederationLatencyPhase::new("bdk_broadcast_round");
#[allow(dead_code)]
pub(crate) const BDK_BROADCAST: FederationLatencyPhase =
    FederationLatencyPhase::new("bdk_broadcast");
#[allow(dead_code)]
pub(crate) const BDK_CONFIRMATION_POLL: FederationLatencyPhase =
    FederationLatencyPhase::new("bdk_confirmation_poll");
