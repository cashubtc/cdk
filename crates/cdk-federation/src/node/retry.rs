//! Runtime handle aliases, transient storage retry budgets, and bounded channel limits.

use std::sync::Arc;
use std::time::Duration;

use cdk::federation::{
    FederationConsensusRuntime, FederationOperationId, FederationOperationStatus,
    FederationRestSequenceTracker, FederationSubmitOperationResponse,
};

use super::alerts::FederationInvalidOperationAlertTracker;
use super::notifications::FederationOperationNotifications;
use super::sync_state::FederationSyncState;
use crate::dkg::admission::FederationDkgAdmissionState;

pub type FederationConsensusHandle = Arc<tokio::sync::Mutex<FederationConsensusRuntime>>;
pub type FederationSequenceHandle = Arc<tokio::sync::Mutex<FederationRestSequenceTracker>>;
pub type FederationSyncHandle = Arc<tokio::sync::Mutex<FederationSyncState>>;
pub type FederationNotificationHandle = Arc<FederationOperationNotifications>;
pub type FederationRestAdmissionHandle = Arc<tokio::sync::Semaphore>;
pub type FederationDkgMemberAdmissionHandle = Arc<FederationDkgAdmissionState>;
pub type FederationInvalidOperationAlertHandle =
    Arc<tokio::sync::Mutex<FederationInvalidOperationAlertTracker>>;
pub type FederationAlephBftNetworkInboundHandle = Arc<dyn crate::CdkAlephBftNetworkInboundQueue>;
pub type FederationAlephBftLiveSessionTaskHandle = Arc<crate::AlephBftSessionSupervisor>;
pub type FederationAlephBftNetworkInboundState =
    Arc<tokio::sync::RwLock<Option<FederationAlephBftNetworkInboundHandle>>>;
pub type FederationAlephBftLiveSessionState =
    Arc<tokio::sync::RwLock<Option<FederationAlephBftLiveSessionTaskHandle>>>;

pub const FEDERATION_APPLY_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(25);
pub const FEDERATION_APPLY_RETRY_MAX_DELAY: Duration = Duration::from_secs(1);
/// Terminal elapsed budget for retrying recognized transient storage
/// contention during finalized application and backup persistence. When the
/// budget is exhausted the caller transitions to a bounded operator-visible
/// state instead of retrying forever; the exact item is retained for replay.
pub const FEDERATION_APPLY_RETRY_BUDGET: Duration = Duration::from_secs(30);

#[cfg(any(test, feature = "test-utils"))]
pub static FEDERATION_APPLY_RETRY_BUDGET_OVERRIDE_MILLIS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub fn federation_apply_retry_budget() -> Duration {
    #[cfg(any(test, feature = "test-utils"))]
    {
        let millis = FEDERATION_APPLY_RETRY_BUDGET_OVERRIDE_MILLIS
            .load(std::sync::atomic::Ordering::Relaxed);
        if millis > 0 {
            return Duration::from_millis(millis);
        }
    }
    FEDERATION_APPLY_RETRY_BUDGET
}

/// How [`retry_transient_storage`] ended without success.
#[derive(Debug)]
pub enum TransientRetryFailure<E> {
    /// The operation failed with an error that is not transient.
    Permanent(E),
    /// Transient failures outlasted [`federation_apply_retry_budget`].
    Exhausted {
        /// The last transient error.
        error: E,
        /// Retries made before giving up.
        attempts: usize,
        /// Time spent retrying.
        elapsed: Duration,
    },
}

/// Runs `operation`, retrying while `is_transient` classifies its error as
/// transient storage contention.
///
/// The delay doubles from [`FEDERATION_APPLY_RETRY_INITIAL_DELAY`] up to
/// [`FEDERATION_APPLY_RETRY_MAX_DELAY`] until [`federation_apply_retry_budget`]
/// has elapsed. `label` names the work in logs.
pub async fn retry_transient_storage<T, E, F, Fut, P>(
    label: &str,
    is_transient: P,
    mut operation: F,
) -> Result<T, TransientRetryFailure<E>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
    P: Fn(&E) -> bool,
{
    let mut attempts = 0usize;
    let mut retry_delay = FEDERATION_APPLY_RETRY_INITIAL_DELAY;
    let started_at = tokio::time::Instant::now();

    loop {
        match operation().await {
            Ok(value) => {
                if attempts > 0 {
                    tracing::info!(
                        retry_attempts = attempts,
                        "{} recovered after transient storage contention",
                        label
                    );
                }
                return Ok(value);
            }
            Err(error) if is_transient(&error) => {
                attempts = attempts.saturating_add(1);
                let elapsed = started_at.elapsed();
                if elapsed >= federation_apply_retry_budget() {
                    tracing::error!(
                        retry_attempts = attempts,
                        elapsed_ms = elapsed.as_millis(),
                        "{} retry budget exhausted; transitioning to bounded operator-repairable state",
                        label
                    );
                    return Err(TransientRetryFailure::Exhausted {
                        error,
                        attempts,
                        elapsed,
                    });
                }
                if attempts == 1 || attempts.is_multiple_of(10) {
                    tracing::warn!(
                        retry_attempts = attempts,
                        retry_delay_ms = retry_delay.as_millis(),
                        "{} hit transient storage contention; retrying",
                        label
                    );
                }
                tokio::time::sleep(retry_delay).await;
                retry_delay = retry_delay
                    .saturating_mul(2)
                    .min(FEDERATION_APPLY_RETRY_MAX_DELAY);
            }
            Err(error) => return Err(TransientRetryFailure::Permanent(error)),
        }
    }
}

/// Bounded message-count budget for each AlephBFT runtime channel
/// (inbound/outbound network, finalized units, and essential/activity
/// events). Bounds memory growth independent of the bounded
/// pending-operation mempool.
pub const FEDERATION_ALEPH_BFT_CHANNEL_CAPACITY: usize = 4_096;
/// Bounded total buffered byte budget for the inbound AlephBFT network
/// queue. Together with the per-message size cap and the count budget, this
/// keeps an authenticated flood from growing process memory without limit.
pub const FEDERATION_ALEPH_BFT_INBOUND_BYTE_BUDGET: usize = 256 * 1024 * 1024;

#[cfg(any(test, feature = "test-utils"))]
pub static FEDERATION_ALEPH_BFT_CHANNEL_CAPACITY_OVERRIDE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[cfg(any(test, feature = "test-utils"))]
pub fn federation_aleph_bft_channel_capacity() -> usize {
    #[cfg(any(test, feature = "test-utils"))]
    {
        let override_capacity = FEDERATION_ALEPH_BFT_CHANNEL_CAPACITY_OVERRIDE
            .load(std::sync::atomic::Ordering::Relaxed);
        if override_capacity > 0 {
            return usize::try_from(override_capacity).unwrap_or(usize::MAX);
        }
    }
    FEDERATION_ALEPH_BFT_CHANNEL_CAPACITY
}

#[cfg(any(test, feature = "test-utils"))]
pub static FEDERATION_ALEPH_BFT_INBOUND_BYTE_BUDGET_OVERRIDE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub fn federation_aleph_bft_inbound_byte_budget() -> usize {
    #[cfg(any(test, feature = "test-utils"))]
    {
        let override_budget = FEDERATION_ALEPH_BFT_INBOUND_BYTE_BUDGET_OVERRIDE
            .load(std::sync::atomic::Ordering::Relaxed);
        if override_budget > 0 {
            return usize::try_from(override_budget).unwrap_or(usize::MAX);
        }
    }
    FEDERATION_ALEPH_BFT_INBOUND_BYTE_BUDGET
}

pub fn validate_federation_submit_response(
    response: &FederationSubmitOperationResponse,
    operation_id: FederationOperationId,
) -> Result<(), cdk::Error> {
    response.validate(operation_id)?;
    if response.outcome.entry().status() == FederationOperationStatus::Rejected {
        if let Some(rejection) = response.outcome.entry().rejection().cloned() {
            return Err(cdk::Error::from(rejection));
        }
    }
    response.ensure_accepted()?;
    Ok(())
}
