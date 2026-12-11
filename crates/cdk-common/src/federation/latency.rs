//! Low-cardinality metrics and correlated traces for federated transaction latency.
//!
//! Shared by the federation node and the custody backends so every phase of a
//! federated payment reports to one bounded label domain. The label enums are
//! that domain itself, so their variants are not documented one by one.

use std::time::{Duration, Instant};

/// Low-cardinality backend or subsystem label that owns one measured phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FederationLatencyBackend(&'static str);

impl FederationLatencyBackend {
    /// Core Cashu mint protocol handler.
    pub const CASHU: Self = Self("cashu");
    /// Federation consensus layer.
    pub const CONSENSUS: Self = Self("consensus");
    /// AlephBFT ordering and backup subsystem.
    pub const ALEPH_BFT: Self = Self("aleph_bft");

    /// Create a backend label from a static low-cardinality string.
    #[must_use]
    pub const fn new(label: &'static str) -> Self {
        Self(label)
    }

    /// Static label value used in traces and Prometheus metrics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// Direction of value flow for one measured phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FederationLatencyDirection {
    Incoming,
    Outgoing,
    Internal,
}

impl FederationLatencyDirection {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Incoming => "incoming",
            Self::Outgoing => "outgoing",
            Self::Internal => "internal",
        }
    }
}

/// Stable correlation domain used only in structured traces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FederationLatencyCorrelation {
    Quote,
    Operation,
    Action,
    Proposal,
    Batch,
    Wallet,
    Session,
}

impl FederationLatencyCorrelation {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Quote => "quote",
            Self::Operation => "operation",
            Self::Action => "action",
            Self::Proposal => "proposal",
            Self::Batch => "batch",
            Self::Wallet => "wallet",
            Self::Session => "session",
        }
    }
}

/// Low-cardinality phase label for payment and consensus latency attribution.
///
/// Core protocol and consensus phases live here as constants; custody backends
/// define their own static constants via [`Self::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FederationLatencyPhase(&'static str);

impl FederationLatencyPhase {
    pub const CASHU_SWAP: Self = Self("cashu_swap");
    pub const CASHU_MINT: Self = Self("cashu_mint");
    pub const CASHU_MELT: Self = Self("cashu_melt");
    pub const MINT_PAYMENT_WAIT: Self = Self("mint_payment_wait");
    pub const PAYMENT_COORDINATOR_DISPATCH: Self = Self("payment_coordinator_dispatch");
    pub const PAYMENT_OBSERVATION_ROUND: Self = Self("payment_observation_round");
    pub const BACKEND_PAYMENT_PROBE: Self = Self("backend_payment_probe");
    pub const ONCHAIN_WALLET_SYNC: Self = Self("onchain_wallet_sync");
    pub const FROST_COMMITMENT_ROUND: Self = Self("frost_commitment_round");
    pub const FROST_SIGNATURE_ROUND: Self = Self("frost_signature_round");
    pub const CONSENSUS_SUBMISSION: Self = Self("consensus_submission");
    pub const ALEPH_BFT_NETWORK_PUMP: Self = Self("aleph_bft_network_pump");
    pub const ALEPH_BFT_BACKUP_PROBE: Self = Self("aleph_bft_backup_probe");
    pub const ALEPH_BFT_BACKUP_RECOVERY: Self = Self("aleph_bft_backup_recovery");

    /// Create a phase label from a static low-cardinality string.
    #[must_use]
    pub const fn new(label: &'static str) -> Self {
        Self(label)
    }

    /// Static label value used in traces and Prometheus metrics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// Bounded terminal classification for one measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FederationLatencyOutcome {
    Success,
    Pending,
    Error,
    Timeout,
    Skipped,
    Cancelled,
}

impl FederationLatencyOutcome {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Pending => "pending",
            Self::Error => "error",
            Self::Timeout => "timeout",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
        }
    }

    pub const fn from_success(success: bool) -> Self {
        if success {
            Self::Success
        } else {
            Self::Error
        }
    }
}

/// A timer that reports cancellation if control exits before an explicit finish.
#[derive(Debug)]
pub struct FederationLatencyTimer {
    correlation: FederationLatencyCorrelation,
    correlation_id: String,
    backend: FederationLatencyBackend,
    direction: FederationLatencyDirection,
    phase: FederationLatencyPhase,
    started_at: Instant,
    finished: bool,
}

impl FederationLatencyTimer {
    pub fn start(
        correlation: FederationLatencyCorrelation,
        correlation_id: impl Into<String>,
        backend: FederationLatencyBackend,
        direction: FederationLatencyDirection,
        phase: FederationLatencyPhase,
    ) -> Self {
        let correlation_id = correlation_id.into();
        tracing::trace!(
            target: "cdk_axum::federation::transaction_latency",
            event = "start",
            correlation = correlation.as_str(),
            correlation_id = %correlation_id,
            backend = backend.as_str(),
            direction = direction.as_str(),
            phase = phase.as_str(),
            "Federated transaction latency phase started"
        );
        Self {
            correlation,
            correlation_id,
            backend,
            direction,
            phase,
            started_at: Instant::now(),
            finished: false,
        }
    }

    pub fn finish(mut self, outcome: FederationLatencyOutcome) -> Duration {
        let duration = self.started_at.elapsed();
        self.finished = true;
        record_duration(
            self.correlation,
            &self.correlation_id,
            self.backend,
            self.direction,
            self.phase,
            outcome,
            duration,
        );
        duration
    }
}

impl Drop for FederationLatencyTimer {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        record_duration(
            self.correlation,
            &self.correlation_id,
            self.backend,
            self.direction,
            self.phase,
            FederationLatencyOutcome::Cancelled,
            self.started_at.elapsed(),
        );
    }
}

pub fn record_duration(
    correlation: FederationLatencyCorrelation,
    correlation_id: &str,
    backend: FederationLatencyBackend,
    direction: FederationLatencyDirection,
    phase: FederationLatencyPhase,
    outcome: FederationLatencyOutcome,
    duration: Duration,
) {
    tracing::trace!(
        target: "cdk_axum::federation::transaction_latency",
        event = "finish",
        correlation = correlation.as_str(),
        correlation_id = %correlation_id,
        backend = backend.as_str(),
        direction = direction.as_str(),
        phase = phase.as_str(),
        outcome = outcome.as_str(),
        duration_us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX),
        duration_ms = duration.as_secs_f64() * 1_000.0,
        "Federated transaction latency phase finished"
    );
    #[cfg(feature = "prometheus")]
    cdk_prometheus::METRICS.record_federation_transaction_phase_duration(
        backend.as_str(),
        direction.as_str(),
        phase.as_str(),
        outcome.as_str(),
        duration.as_secs_f64(),
    );
}
