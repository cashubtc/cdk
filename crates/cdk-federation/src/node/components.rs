//! Focused state owners composed by the federation node runtime.
//!
//! Authority is deliberately split by workflow:
//!
//! - [`FederationOperationPipeline`] owns the application serialization lock;
//! - [`FederationCheckpointManager`] owns recovery-checkpoint demand and the
//!   local proposal lease;
//! - [`FederationReadinessCoordinator`] owns mutable readiness state;
//! - [`FederationDkgCoordinator`] owns DKG ceremony configuration and admission;
//! - [`FederationWalletReconciler`] owns on-chain/FROST reconciliation handles.
//!
//! None of these components owns networking or may make peer requests. Network
//! work completes before runtime mutation begins. The mutation lock order is:
//! short readiness/recovery-proposal locks independently, then operation
//! application, then consensus, then a database transaction. A component must
//! not acquire an earlier lock while holding a later one. Database reads used
//! to build a deterministic plan may occur under the consensus lock; no peer
//! request may.

#[cfg(any(test, feature = "test-utils"))]
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cdk::federation::MemberId;
#[cfg(feature = "federation-bdk")]
use cdk::mint::Mint;

use crate::custody::frost_signing::FederationFrostSigningRuntime;
use crate::FederationDkgAutoStartConfig;
use crate::{
    FederationDkgMemberAdmissionHandle, FederationSyncHandle, FederationSyncState,
    FederationSyncStatus,
};

/// Serializes deterministic journal persistence and business application.
#[derive(Debug, Clone, Default)]
pub struct FederationOperationPipeline {
    pub application: Arc<tokio::sync::Mutex<()>>,
}

/// Held outer operation-application lock with bounded wait/hold instrumentation.
#[derive(Debug)]
pub struct FederationOperationPipelineGuard<'a> {
    _guard: tokio::sync::MutexGuard<'a, ()>,
    #[cfg(feature = "prometheus")]
    acquired_at: Instant,
}

#[cfg(feature = "prometheus")]
impl Drop for FederationOperationPipelineGuard<'_> {
    fn drop(&mut self) {
        cdk_prometheus::METRICS.record_federation_performance_operation(
            cdk_prometheus::FederationPerformanceOperation::OperationApplicationLockHold,
            cdk_prometheus::FederationPerformanceOutcome::Success,
            self.acquired_at.elapsed().as_secs_f64(),
        );
    }
}

impl FederationOperationPipeline {
    /// Acquire the outer mutation lock shared by live finality and catch-up.
    pub async fn lock(&self) -> FederationOperationPipelineGuard<'_> {
        #[cfg(feature = "prometheus")]
        let wait_started_at = Instant::now();
        let guard = self.application.lock().await;
        #[cfg(feature = "prometheus")]
        cdk_prometheus::METRICS.record_federation_performance_operation(
            cdk_prometheus::FederationPerformanceOperation::OperationApplicationLockWait,
            cdk_prometheus::FederationPerformanceOutcome::Success,
            wait_started_at.elapsed().as_secs_f64(),
        );
        FederationOperationPipelineGuard {
            _guard: guard,
            #[cfg(feature = "prometheus")]
            acquired_at: Instant::now(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum FederationRecoveryRequestState {
    #[default]
    Idle,
    Requested {
        next_proposal_at: Option<Instant>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledCheckpointCanonicalByteBase {
    pub batch_base_finalized_index: u64,
    pub retained_from_finalized_index: u64,
    pub canonical_bytes: u64,
}

/// Owns checkpoint demand and the bounded local barrier-proposal lease.
#[derive(Debug, Clone, Default)]
pub struct FederationCheckpointManager {
    recovery: Arc<tokio::sync::Mutex<FederationRecoveryRequestState>>,
    pub scheduled_canonical_byte_base:
        Arc<tokio::sync::Mutex<Option<ScheduledCheckpointCanonicalByteBase>>>,
}

impl FederationCheckpointManager {
    pub async fn request_recovery(&self) {
        let mut state = self.recovery.lock().await;
        if *state == FederationRecoveryRequestState::Idle {
            *state = FederationRecoveryRequestState::Requested {
                next_proposal_at: None,
            };
        }
    }

    pub async fn recovery_is_requested(&self) -> bool {
        matches!(
            *self.recovery.lock().await,
            FederationRecoveryRequestState::Requested { .. }
        )
    }

    pub async fn reserve_recovery_proposal(&self, now: Instant, lease: Duration) -> bool {
        let mut state = self.recovery.lock().await;
        match *state {
            FederationRecoveryRequestState::Requested {
                next_proposal_at: Some(deadline),
            } if deadline > now => false,
            FederationRecoveryRequestState::Requested { .. } => {
                *state = FederationRecoveryRequestState::Requested {
                    next_proposal_at: Some(now + lease),
                };
                true
            }
            FederationRecoveryRequestState::Idle => false,
        }
    }

    pub async fn clear_recovery(&self) {
        *self.recovery.lock().await = FederationRecoveryRequestState::Idle;
    }
}

/// Owns readiness transitions and the local peer-view state they mutate.
#[derive(Debug, Clone, Default)]
pub struct FederationReadinessCoordinator {
    pub sync: Option<FederationSyncHandle>,
}

impl FederationReadinessCoordinator {
    pub async fn status(&self) -> Option<FederationSyncStatus> {
        let sync = self.sync.as_ref()?;
        Some(sync.lock().await.status())
    }

    pub async fn subscribe_status(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<FederationSyncStatus>> {
        let sync = self.sync.as_ref()?;
        Some(sync.lock().await.subscribe_status())
    }

    pub async fn update<F>(&self, update: F)
    where
        F: FnOnce(&mut FederationSyncState),
    {
        let Some(sync) = self.sync.as_ref() else {
            return;
        };
        sync.lock().await.update_status(update);
    }

    pub async fn finish_startup_revalidation(
        &self,
        expected: &FederationSyncStatus,
        next: FederationSyncStatus,
    ) {
        self.update(|sync| sync.finish_startup_revalidation(expected, next))
            .await;
    }

    pub async fn mark_lagging(
        &self,
        peer: MemberId,
        local_operation_count: u64,
        peer_operation_count: u64,
    ) {
        self.update(|sync| {
            sync.mark_lagging(peer, local_operation_count, peer_operation_count);
        })
        .await;
    }

    pub async fn mark_awaiting_quorum(&self, operation_count: u64) {
        self.update(|sync| sync.mark_awaiting_quorum(operation_count))
            .await;
    }

    pub async fn mark_catching_up(&self, peer: MemberId) {
        self.update(|sync| sync.mark_catching_up(peer)).await;
    }

    pub async fn mark_healthy(&self) {
        self.update(FederationSyncState::mark_healthy).await;
    }

    pub async fn mark_healthy_after_replay(&self) {
        self.update(FederationSyncState::mark_healthy_after_replay)
            .await;
    }

    pub async fn mark_halted(&self, reason: String) {
        self.update(|sync| sync.mark_halted(reason)).await;
    }

    pub async fn mark_reset_required(&self, journal_next_index: u64) {
        self.update(|sync| sync.mark_reset_required(journal_next_index))
            .await;
    }
}

/// Owns DKG ceremony configuration and per-member admission state.
#[derive(Debug, Clone, Default)]
pub struct FederationDkgCoordinator {
    pub auto_start_config: Option<Arc<FederationDkgAutoStartConfig>>,
    pub member_admission: Option<FederationDkgMemberAdmissionHandle>,
}

/// Owns wallet/FROST handles used only after deterministic application.
#[derive(Clone, Default)]
#[allow(missing_debug_implementations)]
pub struct FederationWalletReconciler {
    #[cfg(feature = "federation-bdk")]
    pub onchain_wallets: Vec<cdk_bitcoin_wallet::FederatedBdkWallet>,
    pub frost_signing: Option<FederationFrostSigningRuntime>,
    #[cfg(feature = "federation-bark")]
    pub bark: Option<Arc<cdk_bark::FederatedBarkRuntime>>,
    #[cfg(feature = "federation-bark")]
    pub bark_incoming: Arc<tokio::sync::Mutex<()>>,
    #[cfg(feature = "federation-bdk")]
    bdk_degraded_reason: std::sync::Arc<tokio::sync::RwLock<Option<String>>>,
}

impl FederationWalletReconciler {
    /// Reconcile the accepted on-chain projection into member-local BDK
    /// state. A failure marks this member BDK-degraded with the typed reason
    /// and is returned so the caller can log it; a success clears the
    /// degraded state. The degraded state never participates in the
    /// deterministic consensus application decision.
    #[cfg(feature = "federation-bdk")]
    pub async fn reconcile(&self, mint: &Mint) -> anyhow::Result<()> {
        match crate::reconcile_federation_onchain_wallets(mint, &self.onchain_wallets).await {
            Ok(()) => {
                if self.bdk_degraded_reason.write().await.take().is_some() {
                    tracing::info!("federation local BDK projection recovered from degraded state");
                }
                Ok(())
            }
            Err(err) => {
                let reason = format!("{err:#}");
                tracing::error!(
                    reason = %reason,
                    "federation local BDK reconciliation failed; member is BDK-degraded and local signing is blocked"
                );
                self.set_bdk_degraded_reason(Some(reason)).await;
                Err(err)
            }
        }
    }

    /// Typed reason this member is BDK-degraded, when reconciliation last
    /// failed. While set, local FROST signing must stay blocked; it never
    /// affects the deterministic consensus application decision.
    #[cfg(feature = "federation-bdk")]
    pub async fn bdk_degraded_reason(&self) -> Option<String> {
        self.bdk_degraded_reason.read().await.clone()
    }

    /// Record or clear the BDK-degraded reason after a reconciliation
    /// failure or recovery.
    #[cfg(feature = "federation-bdk")]
    pub async fn set_bdk_degraded_reason(&self, reason: Option<String>) {
        *self.bdk_degraded_reason.write().await = reason;
    }
}

/// State components composed by [`crate::FederationNodeRuntime`].
#[derive(Clone, Default)]
#[allow(missing_debug_implementations)]
pub struct FederationRuntimeComponents {
    pub operation: FederationOperationPipeline,
    pub checkpoint: FederationCheckpointManager,
    pub readiness: FederationReadinessCoordinator,
    pub dkg: FederationDkgCoordinator,
    pub wallet: FederationWalletReconciler,
    #[cfg(any(test, feature = "test-utils"))]
    pub faults: FederationRuntimeFaultHarness,
}

impl FederationRuntimeComponents {
    /// Compose runtime state without exposing component-private fields.
    pub fn new(
        sync: Option<FederationSyncHandle>,
        dkg_auto_start_config: Option<Arc<FederationDkgAutoStartConfig>>,
        dkg_member_admission: Option<FederationDkgMemberAdmissionHandle>,
        #[cfg(feature = "federation-bdk")] onchain_wallets: Vec<
            cdk_bitcoin_wallet::FederatedBdkWallet,
        >,
        frost_signing: Option<FederationFrostSigningRuntime>,
        #[cfg(feature = "federation-bark")] bark: Option<Arc<cdk_bark::FederatedBarkRuntime>>,
    ) -> Self {
        Self {
            readiness: FederationReadinessCoordinator { sync },
            dkg: FederationDkgCoordinator {
                auto_start_config: dkg_auto_start_config,
                member_admission: dkg_member_admission,
            },
            wallet: FederationWalletReconciler {
                #[cfg(feature = "federation-bdk")]
                onchain_wallets,
                frost_signing,
                #[cfg(feature = "federation-bark")]
                bark,
                #[cfg(feature = "federation-bark")]
                bark_incoming: Arc::new(tokio::sync::Mutex::new(())),
                #[cfg(feature = "federation-bdk")]
                bdk_degraded_reason: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            },
            ..Default::default()
        }
    }

    /// Seed the startup BDK-degraded reason after a failed startup
    /// reconciliation; the member starts degraded with local signing blocked
    /// instead of failing startup.
    #[cfg(feature = "federation-bdk")]
    pub async fn set_startup_bdk_degraded_reason(&self, reason: Option<String>) {
        self.wallet.set_bdk_degraded_reason(reason).await;
    }
}

/// Fault controls injected only into the test runtime composition.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Clone, Default)]
pub struct FederationRuntimeFaultHarness {
    pub fail_next_pending_operation_persistence: Arc<AtomicBool>,
    pub fail_next_finalization_persistence: Arc<AtomicBool>,
    #[cfg(feature = "federation-bdk")]
    pub fail_next_onchain_reconciliation: Arc<AtomicBool>,
    pub permanent_federation_apply_contention: Arc<AtomicBool>,
    pub suppress_next_terminal_response_publication: Arc<AtomicBool>,
    pub suppress_next_scheduled_checkpoint_capture: Arc<AtomicBool>,
    pub suppress_next_recovery_checkpoint_capture: Arc<AtomicBool>,
    pub fail_next_checkpoint_promotion: Arc<AtomicBool>,
    pub keep_terminal_entities: Arc<AtomicBool>,
}
