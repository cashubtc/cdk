//! Outgoing melt payment event handling and bounded background retries.

use core::fmt;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cdk_common::mint::{MeltQuote, Saga};
use cdk_common::nuts::MeltQuoteState;
use cdk_common::payment::MakePaymentResponse;
use cdk_common::quote_id::QuoteId;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use super::{melt, Mint};
use crate::error::Error;

#[cfg(not(test))]
const MELT_EVENT_RETRY_INITIAL_DELAY: Duration = Duration::from_secs(1);
#[cfg(not(test))]
const MELT_EVENT_RETRY_MAX_DELAY: Duration = Duration::from_secs(15);

#[cfg(test)]
const MELT_EVENT_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(25);
#[cfg(test)]
const MELT_EVENT_RETRY_MAX_DELAY: Duration = Duration::from_millis(250);

/// Maximum number of distinct `(quote_id, notification_kind)` entries tracked
/// simultaneously by a processor's deferred melt-event retry scheduler.
///
/// Unresolved melts still have durable `saga` rows in storage and recover via
/// on-demand quote status checks or startup recovery if the in-memory queue is
/// saturated.
const MELT_EVENT_RETRY_MAX_TRACKED: usize = 256;

/// Maximum number of background retry attempts per deferred melt event before
/// releasing its scheduler slot.
const MELT_EVENT_RETRY_MAX_ATTEMPTS: u32 = 20;

/// Maximum number of deferred melt-event retries executing concurrently per
/// payment processor.
const MELT_EVENT_RETRY_MAX_CONCURRENCY: usize = 4;

/// Test hooks for observing and fault-injecting deferred melt event retries.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct MeltEventTestHooks {
    /// Signalled when the retry scheduler accepts a new deferred melt event.
    pub(crate) deferred: tokio::sync::Notify,
    /// Counts how many deferred melt events the retry scheduler has accepted.
    pub(crate) retries_scheduled: AtomicUsize,
    /// Causes `internal_melt_settlement_response` to return a transient
    /// database error for the given number of calls.
    pub(crate) fail_internal_settlement_checks: AtomicUsize,
    /// Optional override for the maximum concurrently tracked retry entries (0 = default).
    pub(crate) max_tracked_override: AtomicUsize,
    /// Optional override for the maximum retry attempts per entry (0 = default).
    pub(crate) max_attempts_override: AtomicUsize,
    /// Current number of entries tracked in the retry scheduler (queued + in-flight).
    pub(crate) active_retries: AtomicUsize,
    /// Peak number of entries simultaneously tracked in the retry scheduler.
    pub(crate) peak_active_retries: AtomicUsize,
    /// Number of deferred events dropped because the retry scheduler was at capacity.
    pub(crate) retries_dropped_at_capacity: AtomicUsize,
    /// Number of deferred events evicted after exhausting max retry attempts.
    pub(crate) retries_exhausted: AtomicUsize,
}

#[cfg(test)]
impl MeltEventTestHooks {
    fn max_tracked(&self) -> usize {
        match self.max_tracked_override.load(Ordering::SeqCst) {
            0 => MELT_EVENT_RETRY_MAX_TRACKED,
            limit => limit,
        }
    }

    fn max_attempts(&self) -> u32 {
        match self.max_attempts_override.load(Ordering::SeqCst) {
            0 => MELT_EVENT_RETRY_MAX_ATTEMPTS,
            limit => u32::try_from(limit).unwrap_or(u32::MAX),
        }
    }

    fn record_active(&self, active: usize) {
        self.active_retries.store(active, Ordering::SeqCst);
        self.peak_active_retries.fetch_max(active, Ordering::SeqCst);
    }

    fn record_scheduled(&self, active: usize) {
        self.retries_scheduled.fetch_add(1, Ordering::SeqCst);
        self.record_active(active);
        self.deferred.notify_one();
    }

    fn record_dropped_at_capacity(&self) {
        self.retries_dropped_at_capacity
            .fetch_add(1, Ordering::SeqCst);
    }

    fn record_exhausted(&self) {
        self.retries_exhausted.fetch_add(1, Ordering::SeqCst);
    }

    fn reset_active(&self) {
        self.active_retries.store(0, Ordering::SeqCst);
    }
}

/// Outcome of handling a terminal outgoing melt payment event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MeltEventDisposition {
    /// Quote reached a terminal or non-retriable state.
    Resolved,
    /// Reconciliation could not finish yet (e.g. another owner holds the melt
    /// lease, backend returned `Pending`/`Unknown`, or legacy `Finalizing`
    /// recovery hit a transient error); retry after backoff.
    Deferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum MeltNotificationKind {
    Successful,
    Failed,
}

impl fmt::Display for MeltNotificationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Successful => f.write_str("successful"),
            Self::Failed => f.write_str("failed"),
        }
    }
}

enum PendingMeltNotification {
    Successful(MakePaymentResponse),
    Failed,
}

impl PendingMeltNotification {
    fn kind(&self) -> MeltNotificationKind {
        match self {
            Self::Successful(_) => MeltNotificationKind::Successful,
            Self::Failed => MeltNotificationKind::Failed,
        }
    }
}

type MeltEventRetryKey = (QuoteId, MeltNotificationKind);

struct QueuedMeltRetry {
    notification: PendingMeltNotification,
    next_attempt: tokio::time::Instant,
    delay: Duration,
    attempts: u32,
}

impl QueuedMeltRetry {
    fn initial(notification: PendingMeltNotification) -> Self {
        Self::new(notification, MELT_EVENT_RETRY_INITIAL_DELAY, 0)
    }

    fn new(notification: PendingMeltNotification, delay: Duration, attempts: u32) -> Self {
        Self {
            notification,
            next_attempt: tokio::time::Instant::now() + jittered_melt_retry_delay(delay),
            delay,
            attempts,
        }
    }
}

enum TrackedMeltRetry {
    Queued(QueuedMeltRetry),
    InFlight {
        /// Latest deferred notification received while an attempt for this key
        /// was already in flight (e.g., if the same quote was re-melted).
        retrigger: Option<PendingMeltNotification>,
    },
}

struct MeltEventRetryOutcome {
    quote_id: QuoteId,
    notification: PendingMeltNotification,
    delay: Duration,
    attempts: u32,
    result: Result<MeltEventDisposition, Error>,
}

/// Applies ±25% randomized jitter to a backoff delay to avoid synchronized
/// retry bursts against the database and payment backend.
fn jittered_melt_retry_delay(base: Duration) -> Duration {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        return base;
    }
    let bps = 7_500 + (u64::from_le_bytes(bytes) % 5_001);
    let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    let jittered_ms = base_ms.saturating_mul(bps).saturating_div(10_000).max(1);
    Duration::from_millis(jittered_ms)
}

/// Returns `true` when an outgoing melt payment event error may succeed on a
/// later retry (e.g. transient DB, backend, lease, or signatory errors).
///
/// Deterministic domain/configuration errors cannot resolve by retrying the
/// same notification and must not keep a background retry entry alive.
fn is_retryable_melt_event_error(err: &Error) -> bool {
    !matches!(
        err,
        Error::UnsupportedUnit
            | Error::UnitMismatch
            | Error::IncorrectQuoteAmount
            | Error::PaidQuote
            | Error::RequestAlreadyPaid
            | Error::UnknownQuote
            | Error::InvalidPaymentMethod
            | Error::AmountOverflow
            | Error::AmountUndefined
            | Error::AmountError(_)
            | Error::SignatureMissingOrInvalid
            | Error::TokenAlreadySpent
            | Error::ShuttingDown
    )
}

fn should_retry_melt_event(
    quote_id: &QuoteId,
    kind: MeltNotificationKind,
    result: &Result<MeltEventDisposition, Error>,
    retry_delay: Option<Duration>,
) -> bool {
    match result {
        Ok(MeltEventDisposition::Resolved) => false,
        Ok(MeltEventDisposition::Deferred) => {
            if let Some(delay) = retry_delay {
                tracing::debug!(
                    quote_id = %quote_id,
                    retry_in_ms = delay.as_millis(),
                    "Outgoing {kind} payment notification still deferred; retrying",
                );
            }
            true
        }
        Err(err) if !is_retryable_melt_event_error(err) => {
            tracing::error!(
                quote_id = %quote_id,
                error = %err,
                "Non-retryable error processing {kind} payment event; not retrying",
            );
            false
        }
        Err(err) => {
            if let Some(delay) = retry_delay {
                tracing::warn!(
                    quote_id = %quote_id,
                    retry_in_ms = delay.as_millis(),
                    error = %err,
                    "Retrying outgoing {kind} payment notification after transient error",
                );
            }
            true
        }
    }
}

async fn sleep_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn retry_limits(_mint: &Mint) -> (usize, u32) {
    #[cfg(test)]
    {
        (
            _mint.melt_event_test_hooks.max_tracked(),
            _mint.melt_event_test_hooks.max_attempts(),
        )
    }
    #[cfg(not(test))]
    {
        (MELT_EVENT_RETRY_MAX_TRACKED, MELT_EVENT_RETRY_MAX_ATTEMPTS)
    }
}

/// Per-processor handle for handling outgoing melt events and scheduling
/// bounded background retries for deferred notifications.
pub(super) struct MeltEventRetries {
    mint: Arc<Mint>,
    shutdown: CancellationToken,
    tx: Option<mpsc::Sender<(QuoteId, PendingMeltNotification)>>,
    scheduler: Option<JoinHandle<()>>,
}

impl MeltEventRetries {
    pub(super) fn new(mint: Arc<Mint>, shutdown: CancellationToken) -> Self {
        Self {
            mint,
            shutdown,
            tx: None,
            scheduler: None,
        }
    }

    pub(super) async fn handle_successful(
        &mut self,
        quote_id: QuoteId,
        details: MakePaymentResponse,
    ) {
        self.handle_event(quote_id, PendingMeltNotification::Successful(details))
            .await;
    }

    pub(super) async fn handle_failed(&mut self, quote_id: QuoteId) {
        self.handle_event(quote_id, PendingMeltNotification::Failed)
            .await;
    }

    async fn handle_event(&mut self, quote_id: QuoteId, notification: PendingMeltNotification) {
        let result = tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return,
            result = self.mint.handle_melt_payment_event(&quote_id, &notification) => result,
        };
        if should_retry_melt_event(
            &quote_id,
            notification.kind(),
            &result,
            Some(MELT_EVENT_RETRY_INITIAL_DELAY),
        ) {
            self.schedule(quote_id, notification);
        }
    }

    fn schedule(&mut self, quote_id: QuoteId, notification: PendingMeltNotification) {
        if self.shutdown.is_cancelled() {
            return;
        }

        let tx = self.tx.get_or_insert_with(|| {
            let (max_tracked, max_attempts) = retry_limits(&self.mint);
            let (tx, rx) = mpsc::channel(max_tracked.max(1));
            let scheduler =
                MeltEventRetryScheduler::new(Arc::clone(&self.mint), max_tracked, max_attempts);
            self.scheduler = Some(tokio::spawn(scheduler.run(self.shutdown.clone(), rx)));
            tx
        });

        match tx.try_send((quote_id, notification)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full((quote_id, notification))) => {
                tracing::warn!(
                    quote_id = %quote_id,
                    "Deferred outgoing {} payment retry channel full; leaving quote for polling or startup recovery",
                    notification.kind(),
                );
                #[cfg(test)]
                self.mint.melt_event_test_hooks.record_dropped_at_capacity();
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    /// Closes the retry channel and joins the scheduler task so in-flight
    /// retry attempts finish releasing their melt leases before shutdown returns.
    pub(super) async fn shutdown(&mut self) {
        self.tx = None;
        if let Some(scheduler) = self.scheduler.take() {
            if let Err(err) = scheduler.await {
                tracing::warn!("Deferred melt retry scheduler failed: {:?}", err);
            }
        }
    }
}

/// Bounded retry scheduler for one payment processor.
///
/// Tracks at most `max_tracked` distinct `(quote_id, kind)` entries, runs at
/// most [`MELT_EVENT_RETRY_MAX_CONCURRENCY`] attempts concurrently, applies
/// jittered exponential backoff, and drops entries after `max_attempts` (their
/// durable `saga` rows remain recoverable via polling or startup recovery).
struct MeltEventRetryScheduler {
    mint: Arc<Mint>,
    max_tracked: usize,
    max_attempts: u32,
    tracked: HashMap<MeltEventRetryKey, TrackedMeltRetry>,
    in_flight: JoinSet<MeltEventRetryOutcome>,
    in_flight_keys: HashMap<tokio::task::Id, MeltEventRetryKey>,
}

impl MeltEventRetryScheduler {
    fn new(mint: Arc<Mint>, max_tracked: usize, max_attempts: u32) -> Self {
        Self {
            mint,
            max_tracked,
            max_attempts,
            tracked: HashMap::new(),
            in_flight: JoinSet::new(),
            in_flight_keys: HashMap::new(),
        }
    }

    fn enqueue(&mut self, quote_id: QuoteId, notification: PendingMeltNotification) {
        let kind = notification.kind();
        let current_len = self.tracked.len();
        match self.tracked.entry((quote_id.clone(), kind)) {
            Entry::Occupied(mut occupied) => match occupied.get_mut() {
                TrackedMeltRetry::Queued(entry) => {
                    entry.notification = notification;
                }
                TrackedMeltRetry::InFlight { retrigger } => {
                    *retrigger = Some(notification);
                }
            },
            Entry::Vacant(vacant) => {
                if current_len >= self.max_tracked {
                    tracing::warn!(
                        quote_id = %quote_id,
                        max_tracked = self.max_tracked,
                        "Deferred outgoing {kind} payment retry queue at capacity; leaving quote for polling or startup recovery",
                    );
                    #[cfg(test)]
                    self.mint.melt_event_test_hooks.record_dropped_at_capacity();
                    return;
                }

                vacant.insert(TrackedMeltRetry::Queued(QueuedMeltRetry::initial(
                    notification,
                )));

                #[cfg(test)]
                self.mint
                    .melt_event_test_hooks
                    .record_scheduled(current_len + 1);
            }
        }
    }

    /// Spawns due queued entries up to [`MELT_EVENT_RETRY_MAX_CONCURRENCY`] and
    /// returns the next wakeup deadline when concurrency permits more work.
    fn spawn_due_and_next_deadline(&mut self) -> Option<tokio::time::Instant> {
        let now = tokio::time::Instant::now();
        while self.in_flight.len() < MELT_EVENT_RETRY_MAX_CONCURRENCY {
            let next = self
                .tracked
                .iter()
                .filter_map(|(key, state)| match state {
                    TrackedMeltRetry::Queued(entry) => Some((entry.next_attempt, key)),
                    TrackedMeltRetry::InFlight { .. } => None,
                })
                .min_by_key(|(instant, _)| *instant)
                .map(|(instant, key)| (instant, key.clone()));

            let (next_attempt, key) = next?;
            if next_attempt > now {
                return Some(next_attempt);
            }

            let Some(TrackedMeltRetry::Queued(entry)) = self
                .tracked
                .insert(key.clone(), TrackedMeltRetry::InFlight { retrigger: None })
            else {
                continue;
            };

            let quote_id = key.0.clone();
            let mint = Arc::clone(&self.mint);
            let abort_handle = self.in_flight.spawn(async move {
                let result = mint
                    .handle_melt_payment_event(&quote_id, &entry.notification)
                    .await;
                MeltEventRetryOutcome {
                    quote_id,
                    notification: entry.notification,
                    delay: entry.delay,
                    attempts: entry.attempts.saturating_add(1),
                    result,
                }
            });
            self.in_flight_keys.insert(abort_handle.id(), key);
        }
        None
    }

    fn handle_completed(
        &mut self,
        joined: Result<(tokio::task::Id, MeltEventRetryOutcome), tokio::task::JoinError>,
    ) {
        match joined {
            Ok((task_id, outcome)) => {
                let MeltEventRetryOutcome {
                    quote_id,
                    notification,
                    delay,
                    attempts,
                    result,
                } = outcome;
                self.in_flight_keys.remove(&task_id);
                let kind = notification.kind();
                let key = (quote_id.clone(), kind);
                let retrigger = match self.tracked.get_mut(&key) {
                    Some(TrackedMeltRetry::InFlight { retrigger }) => retrigger.take(),
                    _ => None,
                };

                let next_delay = delay.saturating_mul(2).min(MELT_EVENT_RETRY_MAX_DELAY);
                let will_requeue = attempts < self.max_attempts;
                let wants_retry = should_retry_melt_event(
                    &quote_id,
                    kind,
                    &result,
                    will_requeue.then_some(next_delay),
                );

                let next_entry = match (wants_retry && will_requeue, retrigger) {
                    (true, retrigger) => Some(QueuedMeltRetry::new(
                        retrigger.unwrap_or(notification),
                        next_delay,
                        attempts,
                    )),
                    (false, Some(fresh_notification)) => {
                        Some(QueuedMeltRetry::initial(fresh_notification))
                    }
                    (false, None) => {
                        if wants_retry {
                            tracing::warn!(
                                quote_id = %quote_id,
                                attempts,
                                "Exhausted deferred outgoing {kind} payment retries; leaving quote for polling or startup recovery",
                            );
                            #[cfg(test)]
                            self.mint.melt_event_test_hooks.record_exhausted();
                        }
                        None
                    }
                };
                match next_entry {
                    Some(entry) => {
                        self.tracked.insert(key, TrackedMeltRetry::Queued(entry));
                    }
                    None => {
                        self.tracked.remove(&key);
                    }
                }
            }
            Err(join_err) => {
                tracing::warn!("Deferred melt retry task failed: {:?}", join_err);
                if let Some(key) = self.in_flight_keys.remove(&join_err.id()) {
                    self.tracked.remove(&key);
                }
            }
        }
        #[cfg(test)]
        self.mint
            .melt_event_test_hooks
            .record_active(self.tracked.len());
    }

    async fn run(
        mut self,
        shutdown: CancellationToken,
        mut rx: mpsc::Receiver<(QuoteId, PendingMeltNotification)>,
    ) {
        loop {
            while let Ok((quote_id, notification)) = rx.try_recv() {
                self.enqueue(quote_id, notification);
            }

            if shutdown.is_cancelled() {
                break;
            }

            let next_deadline = self.spawn_due_and_next_deadline();

            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                Some(joined) = self.in_flight.join_next_with_id(), if !self.in_flight.is_empty() => {
                    self.handle_completed(joined);
                }
                maybe_msg = rx.recv() => match maybe_msg {
                    Some((quote_id, notification)) => self.enqueue(quote_id, notification),
                    None => break,
                },
                _ = sleep_until_optional(next_deadline), if next_deadline.is_some() => {}
            }
        }

        self.in_flight.shutdown().await;
        #[cfg(test)]
        self.mint.melt_event_test_hooks.reset_active();
    }
}

impl Mint {
    #[cfg(test)]
    #[instrument(skip_all)]
    pub(crate) async fn handle_successful_melt_payment_event(
        &self,
        quote_id: &QuoteId,
        payment_response: MakePaymentResponse,
    ) -> Result<(), Error> {
        self.handle_melt_payment_event(
            quote_id,
            &PendingMeltNotification::Successful(payment_response),
        )
        .await
        .map(|_| ())
    }

    #[cfg(test)]
    #[instrument(skip_all)]
    pub(crate) async fn handle_failed_melt_payment_event(
        &self,
        quote_id: &QuoteId,
    ) -> Result<(), Error> {
        self.handle_melt_payment_event(quote_id, &PendingMeltNotification::Failed)
            .await
            .map(|_| ())
    }

    /// Quick pre-lease check to skip claiming a `MeltLease` when the quote is
    /// already resolved or has no active saga.
    async fn load_melt_event_quote_for_claim(
        &self,
        quote_id: &QuoteId,
        kind: MeltNotificationKind,
    ) -> Result<Option<MeltQuote>, Error> {
        let Some(quote) = self.localstore.get_melt_quote(quote_id).await? else {
            tracing::warn!("Outgoing payment event for unknown quote {}", quote_id);
            return Ok(None);
        };

        let saga = self.localstore.get_melt_saga_by_quote_id(quote_id).await?;
        Ok(Self::validate_melt_event_target(&quote, saga, kind).map(|_| quote))
    }

    fn validate_melt_event_target(
        quote: &MeltQuote,
        saga: Option<Saga>,
        kind: MeltNotificationKind,
    ) -> Option<Saga> {
        match (quote.state, saga) {
            (MeltQuoteState::Pending | MeltQuoteState::Paid, Some(saga)) => Some(saga),
            (MeltQuoteState::Paid, None) => {
                tracing::info!(
                    "Ignoring {kind} payment event for already finalized melt quote {}",
                    quote.id
                );
                None
            }
            (MeltQuoteState::Pending, None) => {
                tracing::warn!(
                    "Outgoing {kind} payment event for quote {} but saga metadata is missing",
                    quote.id
                );
                None
            }
            (MeltQuoteState::Unpaid | MeltQuoteState::Failed, _) => {
                tracing::info!(
                    "Ignoring {kind} payment event for already resolved melt quote {} in state {}",
                    quote.id,
                    quote.state
                );
                None
            }
            (MeltQuoteState::Unknown, _) => {
                tracing::warn!(
                    "Ignoring outgoing payment event for melt quote {} in unexpected state {}",
                    quote.id,
                    quote.state
                );
                None
            }
        }
    }

    #[instrument(skip_all)]
    async fn handle_melt_payment_event(
        &self,
        quote_id: &QuoteId,
        notification: &PendingMeltNotification,
    ) -> Result<MeltEventDisposition, Error> {
        let kind = notification.kind();
        let quote_lock = self.melt_quote_lock(quote_id).await;
        let _quote_guard = quote_lock.lock_owned().await;

        let Some(mut quote) = self.load_melt_event_quote_for_claim(quote_id, kind).await? else {
            return Ok(MeltEventDisposition::Resolved);
        };

        let Some(mut lease) =
            melt::lease::MeltLease::claim(&self.localstore, &mut quote, &self.operations).await?
        else {
            return Ok(MeltEventDisposition::Deferred);
        };

        let result = lease
            .run(async {
                let saga = self.localstore.get_melt_saga_by_quote_id(quote_id).await?;
                let Some(saga) = Self::validate_melt_event_target(&quote, saga, kind) else {
                    return Ok(MeltEventDisposition::Resolved);
                };

                match notification {
                    PendingMeltNotification::Successful(payment_response) => {
                        self.process_melt_saga_outcome_with_lease(
                            &saga,
                            &mut quote,
                            payment_response,
                        )
                        .await?;
                        Ok(MeltEventDisposition::Resolved)
                    }
                    PendingMeltNotification::Failed => {
                        self.reconcile_melt_saga_with_lease(&saga, &mut quote).await
                    }
                }
            })
            .await;
        lease.release().await;
        result
    }
}
