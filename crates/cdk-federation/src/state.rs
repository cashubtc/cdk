//! Federation state integration.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;

use cdk::federation::{
    redact_federation_operator_message, FederationAlephBftError, FederationConfig,
    FederationConsensusRuntime, FederationDkgFinalizedMemberConfig, FederationError,
    FederationInvalidOperationAlertSummary, FederationOperationId, FederationOperationStatus,
    FederationRestSequenceTracker, FederationSubmitOperationResponse, MemberId,
};

use sha2::{Digest, Sha256};

#[cfg(any(test, feature = "test-utils"))]
use cdk::federation::{
    FederationAlephBftFinalizedItem, FederationJournalCatchUpResponse, FederationJournalEntry,
};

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

pub const FEDERATION_INVALID_OPERATION_ALERT_THRESHOLD: u64 = 20;
const FEDERATION_INVALID_OPERATION_ALERT_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(60);
// The blocking closure owns the permit so cancellation cannot admit
// overlapping uncancellable DKG work.
pub static FEDERATION_DKG_CPU_ADMISSION: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(1);

#[derive(Debug)]
pub struct FederationDkgAdmissionState {
    pub members: BTreeMap<MemberId, Arc<FederationDkgMemberAdmission>>,
    pub finalized_config: tokio::sync::OnceCell<Arc<FederationDkgFinalizedMemberConfig>>,
}

impl FederationDkgAdmissionState {
    pub fn get(&self, member: &MemberId) -> Option<&Arc<FederationDkgMemberAdmission>> {
        self.members.get(member)
    }
}

#[derive(Debug)]
pub struct FederationDkgMemberAdmission {
    pub in_flight: Arc<tokio::sync::Semaphore>,
    pub rate_limit: Mutex<FederationDkgMemberRateLimit>,
}

#[derive(Debug)]
pub struct FederationDkgMemberRateLimit {
    pub capacity: usize,
    pub available: usize,
    pub refill_interval: Duration,
    pub last_refill: Instant,
}

impl FederationDkgMemberRateLimit {
    pub fn new(capacity: usize, refill_interval: Duration) -> Self {
        Self {
            capacity,
            available: capacity,
            refill_interval,
            last_refill: Instant::now(),
        }
    }

    pub fn try_acquire_at(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last_refill);
        let refill_count = elapsed.as_nanos() / self.refill_interval.as_nanos();
        if refill_count >= self.capacity as u128 {
            self.available = self.capacity;
            self.last_refill = now;
        } else if refill_count > 0 {
            let refill_count =
                usize::try_from(refill_count).expect("bounded DKG request refill count fits usize");
            self.available = self.capacity.min(self.available + refill_count);
            self.last_refill += self.refill_interval
                * u32::try_from(refill_count).expect("bounded DKG request refill count fits u32");
        }

        match self.available.checked_sub(1) {
            Some(remaining) => {
                self.available = remaining;
                true
            }
            None => false,
        }
    }
}

pub fn federation_dkg_member_admission(
    public_config: &FederationConfig,
    member_request_burst: usize,
    member_request_refill_interval: Duration,
) -> FederationDkgMemberAdmissionHandle {
    Arc::new(FederationDkgAdmissionState {
        members: public_config
            .members
            .keys()
            .copied()
            .map(|member_id| {
                (
                    member_id,
                    Arc::new(FederationDkgMemberAdmission {
                        in_flight: Arc::new(tokio::sync::Semaphore::new(1)),
                        rate_limit: Mutex::new(FederationDkgMemberRateLimit::new(
                            member_request_burst,
                            member_request_refill_interval,
                        )),
                    }),
                )
            })
            .collect(),
        finalized_config: tokio::sync::OnceCell::new(),
    })
}

pub async fn run_federation_dkg_cpu_task<T, E, F>(
    join_error: &'static str,
    task: F,
) -> Result<T, cdk::Error>
where
    T: Send + 'static,
    E: Into<cdk::Error> + Send + 'static,
    F: FnOnce() -> Result<T, E> + Send + 'static,
{
    run_federation_dkg_cpu_task_with_admission(&FEDERATION_DKG_CPU_ADMISSION, join_error, task)
        .await
}

pub async fn run_federation_dkg_cpu_task_with_admission<T, E, F>(
    admission: &'static tokio::sync::Semaphore,
    join_error: &'static str,
    task: F,
) -> Result<T, cdk::Error>
where
    T: Send + 'static,
    E: Into<cdk::Error> + Send + 'static,
    F: FnOnce() -> Result<T, E> + Send + 'static,
{
    let permit = admission
        .acquire()
        .await
        .map_err(|_| cdk::Error::Custom("federation DKG CPU admission closed".to_string()))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        task()
    })
    .await
    .map_err(|_| cdk::Error::Custom(join_error.to_string()))?
    .map_err(Into::into)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FederationInvalidOperationSourceKind {
    AuthToken,
    ClientIp,
    Anonymous,
}

impl FederationInvalidOperationSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AuthToken => "auth_token",
            Self::ClientIp => "client_ip",
            Self::Anonymous => "anonymous",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FederationInvalidOperationBucket {
    pub source: FederationInvalidOperationSourceKind,
    pub digest: [u8; 32],
}

#[derive(Debug, Clone)]
pub struct FederationInvalidOperationBucketState {
    pub window_started: std::time::Instant,
    pub count: u64,
    pub alerted: bool,
}

impl FederationInvalidOperationBucketState {
    pub fn new(now: std::time::Instant) -> Self {
        Self {
            window_started: now,
            count: 0,
            alerted: false,
        }
    }

    pub fn reset_if_expired(&mut self, now: std::time::Instant, window: std::time::Duration) {
        if now.duration_since(self.window_started) >= window {
            self.window_started = now;
            self.count = 0;
            self.alerted = false;
        }
    }

    pub fn is_alerting(&self, threshold: u64) -> bool {
        self.count >= threshold
    }
}

#[derive(Debug, Clone)]
pub struct FederationInvalidOperationAlertEvent {
    pub source: FederationInvalidOperationSourceKind,
    pub count: u64,
    pub threshold: u64,
    pub window_secs: u64,
}

#[derive(Debug, Clone)]
pub struct FederationInvalidOperationAlertTracker {
    pub salt: [u8; 32],
    pub threshold: u64,
    pub window: std::time::Duration,
    pub buckets: HashMap<FederationInvalidOperationBucket, FederationInvalidOperationBucketState>,
}

impl Default for FederationInvalidOperationAlertTracker {
    fn default() -> Self {
        Self::new(
            FEDERATION_INVALID_OPERATION_ALERT_THRESHOLD,
            FEDERATION_INVALID_OPERATION_ALERT_WINDOW,
        )
    }
}

impl FederationInvalidOperationAlertTracker {
    pub fn new(threshold: u64, window: std::time::Duration) -> Self {
        Self {
            salt: federation_invalid_operation_alert_salt(),
            threshold,
            window,
            buckets: HashMap::new(),
        }
    }

    pub fn record(
        &mut self,
        source: FederationInvalidOperationSource,
        now: std::time::Instant,
    ) -> Option<FederationInvalidOperationAlertEvent> {
        let bucket = self.bucket_for(&source);
        let state = self
            .buckets
            .entry(bucket)
            .or_insert_with(|| FederationInvalidOperationBucketState::new(now));
        state.reset_if_expired(now, self.window);
        state.count = state.count.saturating_add(1);
        if state.is_alerting(self.threshold) && !state.alerted {
            state.alerted = true;
            return Some(FederationInvalidOperationAlertEvent {
                source: source.kind,
                count: state.count,
                threshold: self.threshold,
                window_secs: self.window.as_secs(),
            });
        }

        None
    }

    pub fn summaries(
        &mut self,
        now: std::time::Instant,
    ) -> Vec<FederationInvalidOperationAlertSummary> {
        self.prune_expired(now);
        let mut summaries = BTreeMap::<
            FederationInvalidOperationSourceKind,
            FederationInvalidOperationAlertSummary,
        >::new();
        for (bucket, state) in &self.buckets {
            if !state.is_alerting(self.threshold) {
                continue;
            }
            let entry = summaries.entry(bucket.source).or_insert_with(|| {
                FederationInvalidOperationAlertSummary {
                    source: bucket.source.as_str().to_string(),
                    alerting_buckets: 0,
                    max_count: 0,
                    threshold: self.threshold,
                    window_secs: self.window.as_secs(),
                }
            });
            entry.alerting_buckets = entry.alerting_buckets.saturating_add(1);
            entry.max_count = entry.max_count.max(state.count);
        }

        summaries.into_values().collect()
    }

    pub fn bucket_for(
        &self,
        source: &FederationInvalidOperationSource,
    ) -> FederationInvalidOperationBucket {
        let mut hasher = Sha256::new();
        hasher.update(self.salt);
        hasher.update(source.kind.as_str().as_bytes());
        hasher.update(&source.material);
        FederationInvalidOperationBucket {
            source: source.kind,
            digest: hasher.finalize().into(),
        }
    }

    pub fn prune_expired(&mut self, now: std::time::Instant) {
        let window = self.window;
        self.buckets
            .retain(|_, state| now.duration_since(state.window_started) < window);
    }
}

#[derive(Debug, Clone)]
pub struct FederationInvalidOperationSource {
    pub kind: FederationInvalidOperationSourceKind,
    pub material: Vec<u8>,
}

impl FederationInvalidOperationSource {
    pub fn auth_token(token_kind: &'static str, token: &[u8]) -> Self {
        let mut material = Vec::with_capacity(token_kind.len() + 1 + token.len());
        material.extend_from_slice(token_kind.as_bytes());
        material.push(0);
        material.extend_from_slice(token);
        Self {
            kind: FederationInvalidOperationSourceKind::AuthToken,
            material,
        }
    }

    pub fn client_ip(ip: std::net::IpAddr) -> Self {
        Self {
            kind: FederationInvalidOperationSourceKind::ClientIp,
            material: ip.to_string().into_bytes(),
        }
    }

    pub fn anonymous() -> Self {
        Self {
            kind: FederationInvalidOperationSourceKind::Anonymous,
            material: b"anonymous".to_vec(),
        }
    }
}

pub fn federation_invalid_operation_alert_salt() -> [u8; 32] {
    let mut hasher = Sha256::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    hasher.update(now.to_be_bytes());
    hasher.finalize().into()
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

#[derive(Debug)]
pub struct FederationOperationNotifications {
    pub inner: Mutex<FederationOperationNotificationState>,
    applied_frontier: tokio::sync::watch::Sender<u64>,
    #[cfg(any(test, feature = "test-utils"))]
    pub waiter_count_changed: tokio::sync::Notify,
}

impl Default for FederationOperationNotifications {
    fn default() -> Self {
        let (applied_frontier, _) = tokio::sync::watch::channel(0);
        Self {
            inner: Mutex::new(FederationOperationNotificationState::default()),
            applied_frontier,
            #[cfg(any(test, feature = "test-utils"))]
            waiter_count_changed: tokio::sync::Notify::new(),
        }
    }
}

#[derive(Debug, Default)]
pub struct FederationOperationNotificationState {
    pub outcomes: HashMap<FederationOperationId, FederationSubmitOperationResponse>,
    pub outcome_order: VecDeque<FederationOperationId>,
    pub notifiers: HashMap<FederationOperationId, FederationOperationNotifier>,
    pub waiter_count: usize,
    pub response_cache_lookups: u64,
    pub response_cache_hits: u64,
    pub duplicate_submissions: u64,
    pub duplicate_pending_waiter_joins: u64,
}

impl FederationOperationNotificationState {
    pub fn record_response_cache_lookup(&mut self, hit: bool) {
        self.response_cache_lookups = self.response_cache_lookups.saturating_add(1);
        if hit {
            self.response_cache_hits = self.response_cache_hits.saturating_add(1);
        }
    }

    pub fn record_duplicate_submission(&mut self) {
        self.duplicate_submissions = self.duplicate_submissions.saturating_add(1);
    }

    pub fn record_duplicate_pending_waiter_join(&mut self) {
        self.record_duplicate_submission();
        self.duplicate_pending_waiter_joins = self.duplicate_pending_waiter_joins.saturating_add(1);
    }

    pub fn prune_outcomes(&mut self, response_cache_limit: usize) {
        while self.outcomes.len() > response_cache_limit {
            let Some(operation_id) = self.outcome_order.pop_front() else {
                break;
            };
            self.outcomes.remove(&operation_id);
        }
    }
}

#[derive(Debug)]
pub struct FederationOperationNotifier {
    pub sender: tokio::sync::watch::Sender<Option<FederationSubmitOperationResponse>>,
    pub waiters: usize,
}

impl Default for FederationOperationNotifier {
    fn default() -> Self {
        let (sender, _) = tokio::sync::watch::channel(None);
        Self { sender, waiters: 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FederationOperationNotificationStats {
    pub pending_response_waiters: usize,
    pub response_cache_items: usize,
    pub response_cache_lookups: u64,
    pub response_cache_hits: u64,
    pub duplicate_submissions: u64,
    pub duplicate_pending_waiter_joins: u64,
}

#[allow(missing_debug_implementations)]
pub enum FederationOperationWaitRegistration<'a> {
    Outcome(Box<FederationSubmitOperationResponse>),
    Waiting(FederationOperationWaiter<'a>),
}

impl<'a> FederationOperationWaitRegistration<'a> {
    pub async fn wait(self) -> FederationSubmitOperationResponse {
        match self {
            Self::Outcome(response) => *response,
            Self::Waiting(waiter) => waiter.wait().await,
        }
    }
}

#[allow(missing_debug_implementations)]
pub struct FederationOperationWaiter<'a> {
    pub notifications: &'a FederationOperationNotifications,
    pub operation_id: FederationOperationId,
    pub receiver: tokio::sync::watch::Receiver<Option<FederationSubmitOperationResponse>>,
}

impl<'a> FederationOperationWaiter<'a> {
    pub async fn wait(mut self) -> FederationSubmitOperationResponse {
        if let Ok(guard) = self.receiver.wait_for(Option::is_some).await {
            if let Some(response) = guard.clone() {
                return response;
            }
        }
        self.notifications
            .waiter_response(self.operation_id)
            .expect("notified federation operation has an accepted outcome")
    }
}

impl Drop for FederationOperationWaiter<'_> {
    fn drop(&mut self) {
        self.notifications.release_waiter(self.operation_id);
    }
}

impl FederationOperationNotifications {
    pub fn lock_inner(&self) -> std::sync::MutexGuard<'_, FederationOperationNotificationState> {
        self.inner
            .lock()
            .expect("federation operation notification state mutex poisoned")
    }

    pub fn notify(&self, response: FederationSubmitOperationResponse, response_cache_limit: usize) {
        let operation_id = response.operation_id;
        let mut inner = self.lock_inner();
        if !inner.outcomes.contains_key(&operation_id) {
            inner.outcome_order.push_back(operation_id);
        }
        inner.outcomes.insert(operation_id, response.clone());
        if let Some(notifier) = inner.notifiers.get(&operation_id) {
            notifier.sender.send_replace(Some(response));
        }
        inner.prune_outcomes(response_cache_limit);
    }

    pub fn register_waiter(
        &self,
        operation_id: FederationOperationId,
        waiter_limit: usize,
    ) -> Result<FederationOperationWaitRegistration<'_>, cdk::Error> {
        let mut inner = self.lock_inner();
        if let Some(response) = inner.outcomes.get(&operation_id) {
            let response = response.clone();
            inner.record_response_cache_lookup(true);
            return Ok(FederationOperationWaitRegistration::Outcome(Box::new(
                response,
            )));
        }
        inner.record_response_cache_lookup(false);
        if let Some(response) = inner
            .notifiers
            .get(&operation_id)
            .and_then(|notifier| notifier.sender.borrow().clone())
        {
            return Ok(FederationOperationWaitRegistration::Outcome(Box::new(
                response,
            )));
        }
        if inner.waiter_count >= waiter_limit {
            return Err(cdk::Error::from(
                FederationError::ResponseWaiterLimitExceeded {
                    waiting: inner.waiter_count,
                    max: waiter_limit,
                },
            ));
        }
        let receiver = {
            let notifier = inner.notifiers.entry(operation_id).or_default();
            notifier.waiters = notifier.waiters.saturating_add(1);
            notifier.sender.subscribe()
        };
        inner.waiter_count = inner.waiter_count.saturating_add(1);
        #[cfg(any(test, feature = "test-utils"))]
        self.waiter_count_changed.notify_waiters();
        Ok(FederationOperationWaitRegistration::Waiting(
            FederationOperationWaiter {
                notifications: self,
                operation_id,
                receiver,
            },
        ))
    }

    pub fn release_waiter(&self, operation_id: FederationOperationId) {
        let mut inner = self.lock_inner();
        inner.waiter_count = inner.waiter_count.saturating_sub(1);
        let remove_notifier = match inner.notifiers.get_mut(&operation_id) {
            Some(notifier) => {
                notifier.waiters = notifier.waiters.saturating_sub(1);
                notifier.waiters == 0
            }
            None => false,
        };
        if remove_notifier {
            inner.notifiers.remove(&operation_id);
        }
        #[cfg(any(test, feature = "test-utils"))]
        self.waiter_count_changed.notify_waiters();
    }

    pub fn waiter_response(
        &self,
        operation_id: FederationOperationId,
    ) -> Option<FederationSubmitOperationResponse> {
        let inner = self.lock_inner();
        inner
            .notifiers
            .get(&operation_id)
            .and_then(|notifier| notifier.sender.borrow().clone())
            .or_else(|| inner.outcomes.get(&operation_id).cloned())
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn pending_waiter_count(&self) -> usize {
        self.lock_inner().waiter_count
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn wait_for_pending_waiter_count(&self, expected: usize) {
        let wait = async {
            loop {
                let changed = self.waiter_count_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.pending_waiter_count() == expected {
                    return;
                }
                changed.await;
            }
        };
        tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "timed out waiting for {expected} federation response waiters; found {}",
                    self.pending_waiter_count()
                )
            });
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn response_cache_count(&self) -> usize {
        self.lock_inner().outcomes.len()
    }

    pub fn record_duplicate_submission(&self) {
        self.lock_inner().record_duplicate_submission();
    }

    pub fn record_duplicate_pending_waiter_join(&self) {
        self.lock_inner().record_duplicate_pending_waiter_join();
    }

    pub fn stats(&self) -> FederationOperationNotificationStats {
        let inner = self.lock_inner();
        FederationOperationNotificationStats {
            pending_response_waiters: inner.waiter_count,
            response_cache_items: inner.outcomes.len(),
            response_cache_lookups: inner.response_cache_lookups,
            response_cache_hits: inner.response_cache_hits,
            duplicate_submissions: inner.duplicate_submissions,
            duplicate_pending_waiter_joins: inner.duplicate_pending_waiter_joins,
        }
    }

    pub async fn wait_for(
        &self,
        operation_id: FederationOperationId,
        waiter_limit: usize,
    ) -> Result<FederationSubmitOperationResponse, cdk::Error> {
        Ok(self
            .register_waiter(operation_id, waiter_limit)?
            .wait()
            .await)
    }

    /// Subscribe to notifications emitted whenever local journal application advances.
    pub fn subscribe_applied_frontier(&self) -> tokio::sync::watch::Receiver<u64> {
        self.applied_frontier.subscribe()
    }

    /// Return the latest locally applied journal frontier published by this runtime.
    pub fn applied_frontier(&self) -> u64 {
        *self.applied_frontier.borrow()
    }

    /// Publish a locally applied journal frontier update.
    ///
    /// Keeps the stored frontier monotonic while ensuring waiters still wake when
    /// `mutated` is true (for example, after retrying a previously failed entry).
    pub fn notify_applied_frontier(&self, next_index: u64, mutated: bool) {
        self.applied_frontier.send_if_modified(|current| {
            let advanced = next_index > *current;
            if advanced {
                *current = next_index;
            }
            advanced || mutated
        });
    }
}

#[cfg(test)]
mod applied_frontier_tests {
    use std::time::Duration;

    use super::FederationOperationNotifications;

    #[tokio::test]
    async fn applied_frontier_wakes_waiters_monotonically() {
        let notifications = FederationOperationNotifications::default();
        let mut rx = notifications.subscribe_applied_frontier();
        assert_eq!(*rx.borrow_and_update(), 0);
        assert_eq!(notifications.applied_frontier(), 0);

        notifications.notify_applied_frontier(3, true);
        tokio::time::timeout(Duration::from_millis(100), rx.changed())
            .await
            .expect("frontier advance must wake immediately")
            .expect("watch sender stays alive");
        assert_eq!(*rx.borrow_and_update(), 3);
        assert_eq!(notifications.applied_frontier(), 3);

        // Unmutated replay at or below current frontier must not spuriously wake waiters.
        notifications.notify_applied_frontier(3, false);
        notifications.notify_applied_frontier(2, false);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), rx.changed())
                .await
                .is_err(),
            "non-mutating replay at or below frontier must not wake waiters"
        );

        // Mutated retry at or below current frontier wakes waiters without regressing the value.
        notifications.notify_applied_frontier(2, true);
        tokio::time::timeout(Duration::from_millis(100), rx.changed())
            .await
            .expect("mutated retry must wake waiters")
            .expect("watch sender stays alive");
        assert_eq!(*rx.borrow_and_update(), 3);
        assert_eq!(notifications.applied_frontier(), 3);
    }
}

#[cfg(any(test, feature = "test-utils"))]
pub fn catch_up_response_suffix_for_local_journal(
    local_entries: &[FederationJournalEntry],
    local_next_index: u64,
    response: &FederationJournalCatchUpResponse,
) -> Result<Option<FederationJournalCatchUpResponse>, cdk::Error> {
    if response.from_index >= local_next_index {
        return Ok(Some(response.clone()));
    }

    let local_base_index = local_entries
        .first()
        .map_or(local_next_index, |entry| entry.index);
    let mut suffix_start = 0usize;
    for entry in &response.entries {
        if entry.index >= local_next_index {
            break;
        }
        let offset = entry
            .index
            .checked_sub(local_base_index)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or_else(|| {
                cdk::Error::Federation(FederationError::CatchUpIndexMismatch {
                    expected: local_base_index,
                    found: entry.index,
                })
            })?;
        let local_entry = local_entries.get(offset).ok_or_else(|| {
            cdk::Error::Federation(FederationError::CatchUpIndexMismatch {
                expected: entry.index,
                found: local_next_index,
            })
        })?;
        entry.ensure_matches_journal_entry(local_entry)?;
        suffix_start = suffix_start.saturating_add(1);
    }

    if suffix_start >= response.entries.len() {
        return Ok(None);
    }

    let mut suffix = response.clone();
    suffix.from_index = local_next_index;
    suffix.entries = response.entries[suffix_start..].to_vec();
    Ok(Some(suffix))
}

#[cfg(any(test, feature = "test-utils"))]
pub fn aleph_bft_finalized_item_suffix_for_local(
    local_items: &[FederationAlephBftFinalizedItem],
    local_next_item_index: u64,
    response: &FederationJournalCatchUpResponse,
) -> Result<Vec<FederationAlephBftFinalizedItem>, cdk::Error> {
    let local_base_item_index = local_items
        .first()
        .map_or(local_next_item_index, |item| item.accepted_item_index);
    let mut suffix = Vec::new();
    for peer_item in &response.aleph_bft_finalized_items {
        if peer_item.accepted_item_index < local_next_item_index {
            let local_index = peer_item
                .accepted_item_index
                .checked_sub(local_base_item_index)
                .and_then(|index| usize::try_from(index).ok())
                .ok_or_else(|| {
                    cdk::Error::from(FederationAlephBftError::RecoveryItemIndexMismatch {
                        reason: "finalized item precedes the retained base",
                        accepted_item_index: peer_item.accepted_item_index,
                    })
                })?;
            let local_item = local_items.get(local_index).ok_or_else(|| {
                cdk::Error::from(FederationAlephBftError::RecoveryItemIndexMismatch {
                    reason: "missing local finalized item for catch-up overlap",
                    accepted_item_index: peer_item.accepted_item_index,
                })
            })?;
            local_item.ensure_matches(peer_item)?;
        } else {
            suffix.push(peer_item.clone());
        }
    }

    if suffix.is_empty() && !response.aleph_bft_finalized_items_complete {
        return Err(cdk::Error::from(
            FederationAlephBftError::RecoveryItemIndexMismatch {
                reason: "AlephBFT catch-up made no finalized-item progress",
                accepted_item_index: local_next_item_index,
            },
        ));
    }

    Ok(suffix)
}

#[cfg(any(test, feature = "test-utils"))]
pub fn ensure_catch_up_entries_match_recovered_journal(
    recovered_entries: &[FederationJournalEntry],
    response_to_apply: Option<&FederationJournalCatchUpResponse>,
) -> Result<(), cdk::Error> {
    match response_to_apply {
        Some(response) => {
            if response.entries.len() != recovered_entries.len() {
                return Err(cdk::Error::from(
                    FederationAlephBftError::RecoveryCountMismatch {
                        reason: "finalized-item catch-up entry count differs from the response",
                        expected: response.entries.len(),
                        found: recovered_entries.len(),
                    },
                ));
            }
            for (recovered_entry, response_entry) in
                recovered_entries.iter().zip(response.entries.iter())
            {
                response_entry.ensure_matches_journal_entry(recovered_entry)?;
            }
        }
        None => {
            if !recovered_entries.is_empty() {
                return Err(cdk::Error::from(
                    FederationAlephBftError::RecoveryCountMismatch {
                        reason:
                            "finalized-item catch-up recovered entries without response entries",
                        expected: 0,
                        found: recovered_entries.len(),
                    },
                ));
            }
        }
    }

    Ok(())
}

pub fn aleph_bft_catch_up_recovery_mismatch(reason: &'static str) -> cdk::Error {
    FederationAlephBftError::RecoveryMismatch { reason }.into()
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FederationSyncStatus {
    #[default]
    Healthy,
    AwaitingQuorum {
        operation_count: u64,
    },
    Lagging {
        peer: MemberId,
        local_operation_count: u64,
        peer_operation_count: u64,
    },
    CatchingUp {
        peer: MemberId,
    },
    Halted {
        reason: String,
    },
    /// The member still holds federation state, but the history it needs to
    /// catch up lies below every peer's retention floor. It stays halted
    /// until an operator resets it (`cdk-mintd federation reset-member`),
    /// after which it rejoins by state transfer.
    ResetRequired {
        /// The member's local journal frontier when it halted.
        journal_next_index: u64,
    },
}

impl FederationSyncStatus {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Healthy)
    }

    pub fn state_name(&self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::AwaitingQuorum { .. } => "awaiting_quorum",
            Self::Lagging { .. } => "lagging",
            Self::CatchingUp { .. } => "catching_up",
            Self::Halted { .. } => "halted",
            Self::ResetRequired { .. } => "reset_required",
        }
    }

    pub fn peer(&self) -> Option<MemberId> {
        match self {
            Self::Lagging { peer, .. } | Self::CatchingUp { peer } => Some(*peer),
            Self::Healthy
            | Self::AwaitingQuorum { .. }
            | Self::Halted { .. }
            | Self::ResetRequired { .. } => None,
        }
    }

    pub fn local_operation_count(&self) -> Option<u64> {
        match self {
            Self::Lagging {
                local_operation_count,
                ..
            } => Some(*local_operation_count),
            Self::ResetRequired { journal_next_index } => Some(*journal_next_index),
            Self::Healthy
            | Self::AwaitingQuorum { .. }
            | Self::CatchingUp { .. }
            | Self::Halted { .. } => None,
        }
    }

    pub fn peer_operation_count(&self) -> Option<u64> {
        match self {
            Self::Lagging {
                peer_operation_count,
                ..
            } => Some(*peer_operation_count),
            Self::Healthy
            | Self::AwaitingQuorum { .. }
            | Self::CatchingUp { .. }
            | Self::Halted { .. }
            | Self::ResetRequired { .. } => None,
        }
    }

    pub fn operation_count(&self) -> Option<u64> {
        match self {
            Self::AwaitingQuorum { operation_count } => Some(*operation_count),
            Self::Healthy
            | Self::Lagging { .. }
            | Self::CatchingUp { .. }
            | Self::Halted { .. }
            | Self::ResetRequired { .. } => None,
        }
    }

    pub fn not_ready_message(&self) -> String {
        match self {
            Self::Healthy => "federation member is healthy".to_string(),
            Self::AwaitingQuorum { operation_count } => format!(
                "federation member is awaiting a quorum-compatible peer view: operation_count={operation_count}"
            ),
            Self::Lagging {
                peer,
                local_operation_count,
                peer_operation_count,
            } => format!(
                "federation member is lagging behind peer {peer}: local_operations={local_operation_count}, peer_operations={peer_operation_count}"
            ),
            Self::CatchingUp { peer } => {
                format!("federation member is catching up from peer {peer}")
            }
            Self::Halted { reason } => {
                format!(
                    "federation member is halted: {}",
                    redact_federation_operator_message(reason)
                )
            }
            Self::ResetRequired { journal_next_index } => format!(
                "federation member is halted: its history (local journal at {journal_next_index}) \
                 is below every peer's retention floor; stop it, run \
                 `cdk-mintd federation reset-member --confirm-wipe` and start it again \
                 to rejoin by state transfer"
            ),
        }
    }

    /// Whether the member waits for an operator reset.
    pub fn is_reset_required(&self) -> bool {
        matches!(self, Self::ResetRequired { .. })
    }
}

#[derive(Debug, Clone, Default)]
pub struct FederationSyncState {
    pub status: FederationSyncStatus,
    #[cfg(any(test, feature = "test-utils"))]
    pub transition_stats: FederationSyncTransitionStats,
}

#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FederationSyncTransitionStats {
    pub lagging: u64,
    pub catching_up: u64,
}

impl FederationSyncState {
    pub fn for_aleph_bft() -> Self {
        Self {
            status: FederationSyncStatus::AwaitingQuorum { operation_count: 0 },
            #[cfg(any(test, feature = "test-utils"))]
            transition_stats: FederationSyncTransitionStats::default(),
        }
    }

    pub fn status(&self) -> FederationSyncStatus {
        self.status.clone()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn transition_stats(&self) -> FederationSyncTransitionStats {
        self.transition_stats
    }

    pub fn finish_startup_revalidation(
        &mut self,
        expected: &FederationSyncStatus,
        next: FederationSyncStatus,
    ) {
        if &self.status != expected || self.status.is_reset_required() {
            return;
        }
        self.status = match next {
            FederationSyncStatus::Halted { reason } => FederationSyncStatus::Halted {
                reason: redact_federation_operator_message(&reason),
            },
            status => status,
        };
    }

    pub fn update_status<F>(&mut self, update: F)
    where
        F: FnOnce(&mut Self),
    {
        update(self);
    }

    pub fn mark_lagging(
        &mut self,
        peer: MemberId,
        local_operation_count: u64,
        peer_operation_count: u64,
    ) {
        if self.status.is_reset_required() {
            return;
        }
        #[cfg(any(test, feature = "test-utils"))]
        {
            self.transition_stats.lagging = self.transition_stats.lagging.saturating_add(1);
        }
        self.status = FederationSyncStatus::Lagging {
            peer,
            local_operation_count,
            peer_operation_count,
        };
    }

    pub fn mark_awaiting_quorum(&mut self, operation_count: u64) {
        match self.status {
            FederationSyncStatus::Lagging { .. }
            | FederationSyncStatus::CatchingUp { .. }
            | FederationSyncStatus::Halted { .. }
            | FederationSyncStatus::ResetRequired { .. } => return,
            FederationSyncStatus::Healthy | FederationSyncStatus::AwaitingQuorum { .. } => {}
        }
        self.status = FederationSyncStatus::AwaitingQuorum { operation_count };
    }

    pub fn mark_catching_up(&mut self, peer: MemberId) {
        if self.status.is_reset_required() {
            return;
        }
        #[cfg(any(test, feature = "test-utils"))]
        {
            self.transition_stats.catching_up = self.transition_stats.catching_up.saturating_add(1);
        }
        self.status = FederationSyncStatus::CatchingUp { peer };
    }

    pub fn mark_healthy(&mut self) {
        if self.status.is_reset_required() {
            return;
        }
        self.status = FederationSyncStatus::Healthy;
    }

    pub fn mark_healthy_after_replay(&mut self) {
        if matches!(self.status, FederationSyncStatus::AwaitingQuorum { .. }) {
            self.status = FederationSyncStatus::Healthy;
        }
    }

    pub fn mark_halted(&mut self, reason: String) {
        if self.status.is_reset_required() {
            return;
        }
        let reason = redact_federation_operator_message(&reason);
        self.status = FederationSyncStatus::Halted { reason };
    }

    /// Halt until an operator resets the member. Nothing but a restart
    /// after the reset clears it.
    pub fn mark_reset_required(&mut self, journal_next_index: u64) {
        self.status = FederationSyncStatus::ResetRequired { journal_next_index };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdk::federation::{FederationJournalAppendOutcome, FederationOperationEnvelope};

    #[cfg(feature = "federation-bdk")]
    #[test]
    fn active_onchain_application_requires_local_watch_only_config() {
        use crate::bootstrap::initialize_accepted_federation_onchain_wallets;
        use std::collections::BTreeMap;
        let application_id = cdk::federation::FederationFrostApplicationId::from_bytes([7; 32])
            .expect("application id");
        let root = cdk::federation::FederationFrostRootPublicConfig {
            version: 2,
            federation_id: cdk::federation::FederationId::from_bytes([11; 32]),
            setup_authorization: cdk::federation::FederationSetupAuthorizationHash::from_bytes(
                [10; 32],
            ),
            ceremony_id: cdk::federation::FederationDkgCeremonyId::from_bytes([12; 32]),
            root_key_epoch: 1,
            dkg_protocol_version: 2,
            ciphersuite_version: 1,
            threshold: 2,
            participant_mapping: BTreeMap::new(),
            verification_shares: BTreeMap::new(),
            untweaked_group_key: [2; 33],
            transcript_binding: [3; 32],
            canonical_public_package: Vec::new(),
        };
        let application = cdk::federation::FederationFrostApplicationConfig {
            version: 1,
            application_id,
            application_key_epoch: 1,
            root_key_epoch: 1,
            derivation_version: 1,
            authorization_policy: [8; 32],
            threshold: 2,
            verification_shares: BTreeMap::new(),
            derived_group_key: [2; 33],
            chain_code: [9; 32],
            external_descriptor: "unused-invalid-external".to_string(),
            internal_descriptor: "unused-invalid-internal".to_string(),
            descriptor_commitment: [10; 32],
            network: cdk_common::bitcoin::Network::Regtest,
            confirmation_policy: cdk::federation::FederationOnchainConfirmationPolicy::new(1)
                .expect("confirmation policy"),
            fee_policy_version: 1,
        };
        let wallet: cdk::federation::FederationFrostWalletConfig =
            serde_json::from_value(serde_json::json!({
                "version": 1,
                "root": root,
                "cdk_onchain_application": application,
                "extension_applications": {},
            }))
            .expect("test wallet config");
        let federation_id = cdk::federation::FederationId::from_bytes([11; 32]);

        let error = initialize_accepted_federation_onchain_wallets(federation_id, &wallet, None)
            .expect_err("active application must require local BDK config");
        assert!(error.to_string().contains("member-local BDK"));
    }

    #[test]
    fn federation_halted_sync_status_redacts_operator_message() {
        let status = FederationSyncStatus::Halted {
            reason: concat!(
                "peer 2 digest mismatch at operation count 4 ",
                "password=hunter2 token=sync-token ",
                "private_config_path=/home/example/fed/private.json ",
                "database_url=postgresql://status:db-secret@db.example.invalid/cdk"
            )
            .to_string(),
        };

        let message = status.not_ready_message();

        assert!(message.contains("digest mismatch"));
        assert!(!message.contains("hunter2"));
        assert!(!message.contains("sync-token"));
        assert!(!message.contains("/home/example"));
        assert!(!message.contains("db-secret"));
    }

    #[test]
    fn federation_sync_state_stores_redacted_halted_reason() {
        let mut state = FederationSyncState::default();

        state.mark_halted(
            "halted while reading secret=sync-secret from /home/example/fed/private.json"
                .to_string(),
        );

        match state.status() {
            FederationSyncStatus::Halted { reason } => {
                assert!(reason.contains("secret=[REDACTED]"));
                assert!(reason.contains("[REDACTED_PATH]"));
                assert!(!reason.contains("sync-secret"));
                assert!(!reason.contains("/home/example"));
            }
            _ => panic!("expected halted status"),
        }
    }

    #[test]
    fn dkg_member_rate_limit_refills_without_exceeding_capacity() {
        let mut rate_limit = FederationDkgMemberRateLimit::new(2, Duration::from_millis(100));
        let start = rate_limit.last_refill;

        assert!(rate_limit.try_acquire_at(start));
        assert!(rate_limit.try_acquire_at(start));
        assert!(!rate_limit.try_acquire_at(start));
        assert!(!rate_limit.try_acquire_at(start + Duration::from_millis(99)));
        assert!(rate_limit.try_acquire_at(start + Duration::from_millis(100)));
        assert!(!rate_limit.try_acquire_at(start + Duration::from_millis(100)));
        assert!(rate_limit.try_acquire_at(start + Duration::from_secs(1)));
        assert!(rate_limit.try_acquire_at(start + Duration::from_secs(1)));
        assert!(!rate_limit.try_acquire_at(start + Duration::from_secs(1)));
    }

    fn test_mint_quote_envelope() -> FederationOperationEnvelope {
        FederationOperationEnvelope::new(
            cdk::federation::FederationId::from_bytes([1; 32]),
            cdk::federation::FederationOperation::MintQuote(
                cdk::federation::FederationMintQuoteOperation {
                    quote: "quote-1".to_string(),
                    request_lookup_id: cdk::cdk_payment::PaymentIdentifier::CustomId(
                        "quote-1".to_string(),
                    ),
                    request: cdk::mint::MintQuoteRequest::Bolt11(
                        cdk::nuts::MintQuoteBolt11Request {
                            amount: cdk::Amount::from(1),
                            unit: cdk::nuts::CurrencyUnit::Sat,
                            description: None,
                            pubkey: None,
                        },
                    ),
                    response: cdk::mint::MintQuoteResponse::Bolt11(
                        cdk::nuts::MintQuoteBolt11Response {
                            quote: "quote-1".to_string(),
                            request: "invoice-quote-1".to_string(),
                            amount: Some(cdk::Amount::from(1)),
                            unit: Some(cdk::nuts::CurrencyUnit::Sat),
                            method: cdk::nuts::PaymentMethod::Known(
                                cdk::nuts::nut00::KnownMethod::Bolt11,
                            ),
                            amount_paid: cdk::Amount::ZERO,
                            amount_issued: cdk::Amount::ZERO,
                            updated_at: 0,
                            state: cdk::nuts::MintQuoteState::Unpaid,
                            expiry: None,
                            pubkey: None,
                        },
                    ),
                },
            ),
        )
    }

    #[test]
    fn federation_submit_validation_rejects_terminal_status_before_state_read() {
        let envelope = test_mint_quote_envelope();
        let operation_id = envelope.operation_id().expect("operation id");
        let mut journal = cdk::federation::InMemoryFederationJournal::new();
        let mut response = FederationSubmitOperationResponse::from_outcome(
            journal.append(envelope).expect("append"),
        );
        match &mut response.outcome {
            FederationJournalAppendOutcome::Appended(entry)
            | FederationJournalAppendOutcome::Duplicate(entry) => {
                entry.application =
                    cdk::federation::FederationApplicationState::ConsensusRejected {};
            }
        }

        assert!(matches!(
            validate_federation_submit_response(&response, operation_id),
            Err(cdk::Error::Federation(
                FederationError::RejectedOperation {
                    operation_id: found_operation_id,
                    status: FederationOperationStatus::Rejected,
                }
            )) if found_operation_id == operation_id
        ));
    }

    #[test]
    fn invalid_operation_alert_tracker_reports_threshold_without_raw_source() {
        let mut tracker =
            FederationInvalidOperationAlertTracker::new(3, std::time::Duration::from_secs(60));
        let now = std::time::Instant::now();

        assert!(tracker
            .record(
                FederationInvalidOperationSource::auth_token("clear", b"secret-token"),
                now
            )
            .is_none());
        assert!(tracker
            .record(
                FederationInvalidOperationSource::auth_token("clear", b"secret-token"),
                now
            )
            .is_none());
        let event = tracker
            .record(
                FederationInvalidOperationSource::auth_token("clear", b"secret-token"),
                now,
            )
            .expect("threshold crossing alert");

        assert_eq!(
            event.source,
            FederationInvalidOperationSourceKind::AuthToken
        );
        assert_eq!(event.count, 3);
        let summaries = tracker.summaries(now);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].source, "auth_token");
        assert_eq!(summaries[0].alerting_buckets, 1);
        assert_eq!(summaries[0].max_count, 3);
        let serialized = serde_json::to_string(&summaries).expect("serialize summaries");
        assert!(!serialized.contains("secret-token"));
    }

    #[test]
    fn invalid_operation_alert_tracker_keeps_auth_buckets_separate() {
        let mut tracker =
            FederationInvalidOperationAlertTracker::new(2, std::time::Duration::from_secs(60));
        let now = std::time::Instant::now();

        assert!(tracker
            .record(
                FederationInvalidOperationSource::auth_token("clear", b"token-a"),
                now
            )
            .is_none());
        assert!(tracker
            .record(
                FederationInvalidOperationSource::auth_token("clear", b"token-b"),
                now
            )
            .is_none());
        assert!(tracker.summaries(now).is_empty());
        assert!(tracker
            .record(
                FederationInvalidOperationSource::auth_token("clear", b"token-a"),
                now
            )
            .is_some());

        let summaries = tracker.summaries(now);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].alerting_buckets, 1);
    }

    #[test]
    fn invalid_operation_alert_tracker_expires_old_buckets() {
        let mut tracker =
            FederationInvalidOperationAlertTracker::new(1, std::time::Duration::from_secs(5));
        let now = std::time::Instant::now();
        assert!(tracker
            .record(FederationInvalidOperationSource::anonymous(), now)
            .is_some());
        assert_eq!(tracker.summaries(now).len(), 1);

        assert!(tracker
            .summaries(now + std::time::Duration::from_secs(5))
            .is_empty());
    }

    #[tokio::test]
    async fn operation_waiter_does_not_lose_wakeup_when_notified_before_poll() {
        use cdk::federation::{
            FederationApplicationState, FederationId, FederationJournalAppendOutcome,
            FederationJournalDigest, FederationJournalEntry, FederationOperation,
            FederationOperationEnvelope,
        };

        let notifications = FederationOperationNotifications::default();
        let operation_id = FederationOperationId::from_bytes([77; 32]);
        let entry = FederationJournalEntry {
            index: 1,
            operation_id,
            conflict_keys: Vec::new(),
            envelope: FederationOperationEnvelope::new(
                FederationId::from_bytes([1; 32]),
                FederationOperation::AddressAllocation(
                    cdk::federation::FederationAddressAllocationOperation {
                        quote: "waiter-race-quote".to_string(),
                        application_id: cdk::federation::FederationFrostApplicationId::from_bytes(
                            [1; 32],
                        )
                        .expect("app id"),
                        application_key_epoch: 1,
                        keychain: cdk::federation::FederationAddressKeychain::Internal,
                    },
                ),
            ),
            previous_order_digest: FederationJournalDigest::genesis(),
            order_digest: FederationJournalDigest::from_bytes([2; 32]),
            consensus_evidence: None,
            application: FederationApplicationState::Applied {},
        };
        let response = FederationSubmitOperationResponse::from_outcome(
            FederationJournalAppendOutcome::Appended(entry),
        );

        let registration_one = notifications
            .register_waiter(operation_id, 16)
            .expect("register first waiter");
        let FederationOperationWaitRegistration::Waiting(waiter_one) = registration_one else {
            panic!("expected waiting registration before notify");
        };
        let registration_two = notifications
            .register_waiter(operation_id, 16)
            .expect("register second waiter");
        let FederationOperationWaitRegistration::Waiting(waiter_two) = registration_two else {
            panic!("expected second waiting registration before notify");
        };
        let registration_cancelled = notifications
            .register_waiter(operation_id, 16)
            .expect("register cancelled waiter");
        let FederationOperationWaitRegistration::Waiting(waiter_cancelled) = registration_cancelled
        else {
            panic!("expected cancelled waiting registration before notify");
        };
        assert_eq!(notifications.pending_waiter_count(), 3);
        drop(waiter_cancelled);
        assert_eq!(notifications.pending_waiter_count(), 2);

        // Notify with response_cache_limit = 0 BEFORE either waiter is polled.
        notifications.notify(response.clone(), 0);
        assert_eq!(notifications.response_cache_count(), 0);

        let (resolved_one, resolved_two) =
            tokio::time::timeout(Duration::from_millis(200), async {
                (waiter_one.wait().await, waiter_two.wait().await)
            })
            .await
            .expect("waiters must not lose wakeup when notified before poll");
        assert_eq!(resolved_one.operation_id, response.operation_id);
        assert_eq!(resolved_two.operation_id, response.operation_id);
        assert_eq!(notifications.pending_waiter_count(), 0);
        assert!(notifications.lock_inner().notifiers.is_empty());
    }
}
