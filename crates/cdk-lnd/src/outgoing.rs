//! Outgoing payment dispatch, monitoring, and bounded status lookups.

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cdk_common::database::DynKVStore;
use cdk_common::nuts::{CurrencyUnit, MeltQuoteState};
use cdk_common::payment::{Event, MakePaymentResponse, PaymentIdentifier};
use cdk_common::util::hex;
use cdk_common::{Amount, QuoteId};
use futures::stream::FuturesUnordered;
use futures::{Stream, StreamExt};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::lnrpc::payment::PaymentStatus;
use crate::{
    client, kv_write_monotonic, lnrpc, routerrpc, Error, Lnd, LND_KV_PRIMARY_NAMESPACE, RPC_TIMEOUT,
};

/// Maximum time `make_payment` waits on `SendPaymentV2` for a terminal outcome
/// after LND acknowledges the payment, before returning `Pending` and handing
/// off to the background monitor.
pub(crate) const PAYMENT_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Delay before reattaching an interrupted `TrackPaymentV2` stream.
pub(crate) const RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// Periodically reattach even a silent stream so a half-open connection cannot
/// leave a settled payment unobserved indefinitely.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum consecutive `NotFound` or stale-failure responses for an ambiguously
/// dispatched payment before stopping the background watcher without failing
/// the melt.
const MAX_AMBIGUOUS_MISSING_ATTEMPTS: usize = 6;

/// Secondary KV namespace used to persist stale-failure barriers across
/// restarts or independent backend instances sharing the same database.
const STALE_FAILURE_KV_SECONDARY_NAMESPACE: &str = "stale_failure_barriers";

/// Identifies a specific LND payment attempt so a retry whose dispatch is
/// indeterminate cannot mistake an earlier attempt's `FAILED` record for a
/// terminal failure of the new attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PaymentFingerprint {
    payment_index: u64,
    creation_time_ns: i64,
}

impl PaymentFingerprint {
    #[cfg(test)]
    pub(crate) fn for_test(payment_index: u64, creation_time_ns: i64) -> Self {
        Self {
            payment_index,
            creation_time_ns,
        }
    }

    fn from_payment(payment: &lnrpc::Payment) -> Self {
        Self {
            payment_index: payment.payment_index,
            creation_time_ns: payment.creation_time_ns,
        }
    }

    pub(crate) fn to_bytes(self) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&self.payment_index.to_be_bytes());
        bytes[8..].copy_from_slice(&self.creation_time_ns.to_be_bytes());
        bytes
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let raw: [u8; 16] = bytes.try_into().ok()?;
        let payment_index = u64::from_be_bytes(raw[..8].try_into().ok()?);
        let creation_time_ns = i64::from_be_bytes(raw[8..].try_into().ok()?);
        Some(Self {
            payment_index,
            creation_time_ns,
        })
    }
}

/// Persist a monotonic stale-failure barrier before dispatching a retry of a
/// previously failed payment.
pub(crate) async fn persist_stale_failure_barrier(
    kv_store: &DynKVStore,
    payment_hash: [u8; 32],
    fingerprint: PaymentFingerprint,
) -> Result<(), Error> {
    let key = hex::encode(payment_hash);
    tokio::time::timeout(
        RPC_TIMEOUT,
        kv_write_monotonic(
            kv_store,
            STALE_FAILURE_KV_SECONDARY_NAMESPACE,
            &key,
            fingerprint,
            PaymentFingerprint::from_bytes,
            |fp| fp.to_bytes().to_vec(),
        ),
    )
    .await
    .map_err(|_| Error::UnknownPaymentStatus)??;
    Ok(())
}

async fn read_persisted_stale_failure_barrier(
    kv_store: &DynKVStore,
    payment_hash: [u8; 32],
) -> Result<Option<PaymentFingerprint>, Error> {
    let key = hex::encode(payment_hash);
    let bytes = kv_store
        .kv_read(
            LND_KV_PRIMARY_NAMESPACE,
            STALE_FAILURE_KV_SECONDARY_NAMESPACE,
            &key,
        )
        .await
        .map_err(|e| Error::Database(e.to_string()))?;
    Ok(bytes.and_then(|raw| PaymentFingerprint::from_bytes(&raw)))
}

async fn is_stale_failed_payment(
    kv_store: &DynKVStore,
    payment_hash: [u8; 32],
    fingerprint: PaymentFingerprint,
) -> Result<bool, Error> {
    Ok(read_persisted_stale_failure_barrier(kv_store, payment_hash)
        .await?
        .is_some_and(|barrier| fingerprint <= barrier))
}

#[derive(Debug, Clone)]
enum TrackState {
    /// Dispatch RPC is in flight; background watchers must wait.
    Dispatching,
    /// Actively monitored (`ambiguous` distinguishes acknowledged vs ambiguous).
    Active,
    /// Terminal event observed and retained until acknowledged by a consumer.
    Terminal(Event),
}

#[derive(Debug, Clone)]
struct TrackedPayment {
    quote_id: QuoteId,
    payment_hash: [u8; 32],
    state: TrackState,
    /// Whether this tracked payment is still awaiting first LND acknowledgement
    /// (cleared on `TrackExisting` or any non-stale stream update).
    ambiguous: Arc<AtomicBool>,
    /// Consecutive `NotFound` or stale-failure observations for an ambiguous
    /// dispatch, preserved across watcher reattachments.
    missing_attempts: Arc<AtomicUsize>,
}

impl TrackedPayment {
    fn new(quote_id: QuoteId, payment_hash: [u8; 32], state: TrackState) -> Self {
        Self {
            quote_id,
            payment_hash,
            state,
            ambiguous: Arc::new(AtomicBool::new(false)),
            missing_attempts: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn mark_known(&self) {
        self.ambiguous.store(false, Ordering::SeqCst);
        self.missing_attempts.store(0, Ordering::SeqCst);
    }
}

enum WatchOutcome {
    Terminal(Event),
    Abandoned,
}

enum Command {
    SyncWatchers,
    Attach {
        sub_id: u64,
        sender: mpsc::Sender<(u64, Event)>,
    },
    Detach(u64),
    CancelAll(oneshot::Sender<()>),
    #[cfg(test)]
    ActiveWatcherCount(oneshot::Sender<usize>),
}

type PaymentsMap = HashMap<u64, TrackedPayment>;

fn lock_payments(
    payments: &std::sync::Mutex<PaymentsMap>,
) -> std::sync::MutexGuard<'_, PaymentsMap> {
    payments
        .lock()
        .expect("outgoing monitor payments lock poisoned")
}

/// Handle to the background outgoing payment monitor actor.
///
/// The actor is started lazily on the active Tokio runtime when an event stream
/// attaches (and respawned if the active actor lives on a closed or different
/// runtime, cancelling subscriptions from the previous runtime so they
/// terminate cleanly instead of remaining stranded), while tracked payments and
/// retained terminal events live in shared state so they survive runtime
/// handoffs. While no event stream is attached, tracked entries remain in
/// memory without opening LND streams.
#[derive(Debug, Clone)]
pub(crate) struct Monitor {
    next_id: Arc<AtomicU64>,
    payments: Arc<std::sync::Mutex<PaymentsMap>>,
    actor: Arc<std::sync::Mutex<MonitorActor>>,
}

struct ActiveMonitor {
    runtime_id: tokio::runtime::Id,
    commands: mpsc::UnboundedSender<Command>,
    cancel: CancellationToken,
    subscriber_cancels: HashMap<u64, CancellationToken>,
}

struct MonitorActor {
    client: client::Client,
    kv_store: DynKVStore,
    retry_interval: Duration,
    payments: Arc<std::sync::Mutex<PaymentsMap>>,
    active: Option<ActiveMonitor>,
}

impl core::fmt::Debug for MonitorActor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MonitorActor")
            .field("retry_interval", &self.retry_interval)
            .field("active", &self.active.is_some())
            .finish_non_exhaustive()
    }
}

impl MonitorActor {
    fn stop_active_actor(&mut self) {
        if let Some(active) = self.active.take() {
            active.cancel.cancel();
            for sub_cancel in active.subscriber_cancels.into_values() {
                sub_cancel.cancel();
            }
        }
    }

    fn detach(&mut self, sub_id: u64) {
        if let Some(active) = &mut self.active {
            active.subscriber_cancels.remove(&sub_id);
        }
        self.send_if_active(Command::Detach(sub_id));
    }

    fn send_if_active(&mut self, command: Command) {
        if let Some(active) = &self.active {
            if active.commands.send(command).is_err() {
                self.stop_active_actor();
            }
        }
    }

    fn request_on_current_runtime<T, F>(
        &mut self,
        stop_if_foreign: bool,
        build: F,
    ) -> Option<oneshot::Receiver<T>>
    where
        F: FnOnce(oneshot::Sender<T>) -> Command,
    {
        let active = self.active.as_ref()?;
        let on_same_runtime = tokio::runtime::Handle::try_current()
            .is_ok_and(|handle| handle.id() == active.runtime_id);
        if !on_same_runtime {
            if stop_if_foreign {
                // Do not wait on a foreign (potentially idle) runtime; cancel
                // and release the previous actor immediately.
                self.stop_active_actor();
            }
            return None;
        }

        let (reply, rx) = oneshot::channel();
        if active.commands.send(build(reply)).is_err() {
            self.stop_active_actor();
            return None;
        }
        Some(rx)
    }

    fn attach(
        &mut self,
        sub_id: u64,
        mut sender: mpsc::Sender<(u64, Event)>,
        sub_cancel: CancellationToken,
    ) -> Result<(), Error> {
        let handle = tokio::runtime::Handle::try_current().map_err(|_| Error::Connection)?;
        let current_rt = handle.id();

        if let Some(active) = &mut self.active {
            if active.runtime_id == current_rt {
                match active.commands.send(Command::Attach { sub_id, sender }) {
                    Ok(()) => {
                        active
                            .subscriber_cancels
                            .retain(|_, token| !token.is_cancelled());
                        active.subscriber_cancels.insert(sub_id, sub_cancel);
                        return Ok(());
                    }
                    Err(mpsc::error::SendError(Command::Attach {
                        sender: returned, ..
                    })) => {
                        sender = returned;
                    }
                    Err(_) => return Err(Error::Connection),
                }
            }
            // The previous actor is dead or pinned to another Tokio runtime
            // (which may stay alive without polling). Cancel it and its
            // existing subscriptions, then respawn on the current runtime
            // while preserving shared tracked payments.
            self.stop_active_actor();
        }

        self.spawn_and_attach(handle, sub_id, sender, sub_cancel)
    }

    fn spawn_and_attach(
        &mut self,
        handle: tokio::runtime::Handle,
        sub_id: u64,
        sender: mpsc::Sender<(u64, Event)>,
        sub_cancel: CancellationToken,
    ) -> Result<(), Error> {
        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let runtime_id = handle.id();
        handle.spawn(run_monitor(
            self.client.clone(),
            self.kv_store.clone(),
            self.retry_interval,
            Arc::clone(&self.payments),
            rx,
            cancel.clone(),
        ));
        tx.send(Command::Attach { sub_id, sender })
            .map_err(|_| Error::Connection)?;
        let mut subscriber_cancels = HashMap::new();
        subscriber_cancels.insert(sub_id, sub_cancel);
        self.active = Some(ActiveMonitor {
            runtime_id,
            commands: tx,
            cancel,
            subscriber_cancels,
        });
        Ok(())
    }
}

pub(crate) type EventStream = Pin<Box<dyn Stream<Item = Event> + Send>>;

impl Monitor {
    /// Create a lazy monitor handle bound to `client` and `kv_store`.
    pub(crate) fn new(
        client: client::Client,
        kv_store: DynKVStore,
        retry_interval: Duration,
    ) -> Self {
        let payments = Arc::new(std::sync::Mutex::new(HashMap::new()));
        Self {
            next_id: Arc::new(AtomicU64::new(0)),
            payments: Arc::clone(&payments),
            actor: Arc::new(std::sync::Mutex::new(MonitorActor {
                client,
                kv_store,
                retry_interval,
                payments,
                active: None,
            })),
        }
    }

    fn lock_actor(&self) -> std::sync::MutexGuard<'_, MonitorActor> {
        self.actor.lock().expect("outgoing monitor lock poisoned")
    }

    fn lock_payments(&self) -> std::sync::MutexGuard<'_, PaymentsMap> {
        lock_payments(&self.payments)
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Register a new dispatch attempt before calling `SendPaymentV2` or
    /// `SendToRouteV2`.
    pub(crate) fn register_dispatch(
        &self,
        quote_id: QuoteId,
        payment_hash: [u8; 32],
    ) -> DispatchGuard {
        let key = self.next_id();
        self.lock_payments().insert(
            key,
            TrackedPayment::new(quote_id, payment_hash, TrackState::Dispatching),
        );
        DispatchGuard {
            key: Some(key),
            monitor: self.clone(),
            acknowledged: false,
        }
    }

    /// Register an already-pending payment for background monitoring.
    pub(crate) fn register_existing(&self, quote_id: QuoteId, payment_hash: [u8; 32]) {
        {
            let mut payments = self.lock_payments();
            let mut already_tracked = false;
            for tracked in payments.values_mut() {
                if matches!(tracked.state, TrackState::Active)
                    && tracked.quote_id == quote_id
                    && tracked.payment_hash == payment_hash
                {
                    already_tracked = true;
                    tracked.mark_known();
                }
            }
            if !already_tracked {
                payments.insert(
                    self.next_id(),
                    TrackedPayment::new(quote_id, payment_hash, TrackState::Active),
                );
            }
        }
        self.lock_actor().send_if_active(Command::SyncWatchers);
    }

    /// Detach all active subscribers and cancel all running `TrackPaymentV2`
    /// watchers, returning a receiver that resolves once the monitor actor on
    /// the current runtime has dropped every watcher future (or `None` if no
    /// actor is running on the current runtime).
    pub(crate) fn cancel_all(&self) -> Option<oneshot::Receiver<()>> {
        let mut actor = self.lock_actor();
        if let Some(active) = &mut actor.active {
            for (_, sub_cancel) in active.subscriber_cancels.drain() {
                sub_cancel.cancel();
            }
        }
        actor.request_on_current_runtime(true, Command::CancelAll)
    }

    /// Detach a single subscriber by ID immediately.
    pub(crate) fn detach(&self, sub_id: u64) {
        self.lock_actor().detach(sub_id);
    }

    /// Attach a new outgoing event subscriber, returning its subscription ID
    /// and event stream.
    ///
    /// Because [`cdk_common::payment::MintPayment::wait_payment_event`] returns
    /// a plain `Stream<Item = Event>` without an explicit acknowledgement
    /// callback, polling for the next item is the acknowledgement boundary:
    /// dropping the subscription before the next poll replays that retained
    /// terminal event on reconnect without re-querying LND, whereas a consumer
    /// (or gRPC relay) that logs/enqueues an event and keeps polling releases
    /// the retained entry and relies on status lookups for later recovery.
    pub(crate) fn events(&self, cancel: CancellationToken) -> Result<(u64, EventStream), Error> {
        let sub_id = self.next_id();
        let (sender, receiver) = mpsc::channel(32);
        self.lock_actor().attach(sub_id, sender, cancel.clone())?;
        let payments = Arc::clone(&self.payments);

        let stream = Box::pin(futures::stream::unfold(
            (receiver, payments, cancel, None::<u64>),
            |(mut receiver, payments, cancel, previous)| async move {
                if let Some(key) = previous {
                    lock_payments(&payments).remove(&key);
                }
                let (key, event) = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return None,
                    item = receiver.recv() => item?,
                };
                Some((event, (receiver, payments, cancel, Some(key))))
            },
        ));

        Ok((sub_id, stream))
    }

    #[cfg(test)]
    pub(crate) async fn tracked_count(&self) -> usize {
        self.lock_payments().len()
    }

    #[cfg(test)]
    pub(crate) async fn active_watcher_count(&self) -> usize {
        let rx = self
            .lock_actor()
            .request_on_current_runtime(false, Command::ActiveWatcherCount);
        match rx {
            Some(rx) => rx.await.unwrap_or(0),
            None => 0,
        }
    }
}

/// Guard held while a `SendPaymentV2` or `SendToRouteV2` dispatch is in flight.
///
/// Prevents a background watcher from attaching to LND and observing a previous
/// failed attempt for the same payment hash before LND acknowledges the new
/// attempt. Calling [`Self::finish_terminal`] removes the entry on a
/// synchronous terminal outcome; dropping the guard otherwise hands the payment
/// off to the background monitor (even if the future is cancelled).
pub(crate) struct DispatchGuard {
    key: Option<u64>,
    monitor: Monitor,
    acknowledged: bool,
}

impl DispatchGuard {
    pub(crate) fn mark_acknowledged(&mut self) {
        self.acknowledged = true;
    }

    pub(crate) fn finish_terminal(mut self) {
        if let Some(key) = self.key.take() {
            self.monitor.lock_payments().remove(&key);
        }
    }
}

impl Drop for DispatchGuard {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        let is_ambiguous = !self.acknowledged;
        let updated = {
            let mut payments = self.monitor.lock_payments();
            match payments.get_mut(&key) {
                Some(payment) => {
                    payment.state = TrackState::Active;
                    if is_ambiguous {
                        payment.ambiguous.store(true, Ordering::SeqCst);
                    } else {
                        payment.mark_known();
                    }
                    true
                }
                None => false,
            }
        };
        if updated {
            self.monitor
                .lock_actor()
                .send_if_active(Command::SyncWatchers);
        }
    }
}

impl Lnd {
    /// Dispatch a BOLT11 payment via `SendPaymentV2`, waiting briefly for fast
    /// settlement before returning `Pending` for background monitoring.
    pub(crate) async fn send_outgoing_payment(
        &self,
        quote_id: QuoteId,
        payment_hash: [u8; 32],
        pay_req: routerrpc::SendPaymentRequest,
        unit: &CurrencyUnit,
        prior_failed: Option<PaymentFingerprint>,
    ) -> Result<MakePaymentResponse, Error> {
        let mut client = self.lnd_client.clone();
        let payment_lookup_id = PaymentIdentifier::PaymentHash(payment_hash);

        if let Some(fp) = prior_failed {
            persist_stale_failure_barrier(&self.kv_store, payment_hash, fp).await?;
        }

        // Register before dispatch so a lost RPC response cannot lose the
        // payment's association with its melt saga.
        let mut dispatch_guard = self
            .outgoing_monitor
            .register_dispatch(quote_id, payment_hash);

        let dispatch_start = tokio::time::Instant::now();
        let ack_deadline = dispatch_start + RPC_TIMEOUT;
        let wait_deadline = dispatch_start + self.payment_wait_timeout;

        let (mut stream, first_update) = tokio::time::timeout_at(ack_deadline, async {
            let mut stream = client.router().send_payment_v2(pay_req).await?.into_inner();
            let first = stream.message().await?;
            Ok::<_, tonic::Status>((stream, first))
        })
        .await
        .map_err(|_| {
            tracing::warn!(
                payment_lookup_id = %payment_lookup_id,
                "LND payment dispatch timed out; payment outcome requires verification",
            );
            Error::AmbiguousDispatch
        })?
        .map_err(|err| {
            tracing::warn!(
                payment_lookup_id = %payment_lookup_id,
                rpc_code = %err.code(),
                error = %err.message(),
                "LND payment dispatch RPC failed; payment outcome requires verification",
            );
            // A gRPC error here may arrive after LND accepted the payment; the
            // dispatch outcome is unknown.
            Error::AmbiguousDispatch
        })?;

        let Some(mut update) = first_update else {
            tracing::warn!(
                payment_lookup_id = %payment_lookup_id,
                "LND payment stream ended before dispatch acknowledgement; payment outcome remains unknown",
            );
            return Err(Error::AmbiguousDispatch);
        };

        loop {
            let response = payment_response(&update, payment_lookup_id.clone(), unit)?;
            match response.status {
                MeltQuoteState::Paid => {
                    dispatch_guard.finish_terminal();
                    return Ok(response);
                }
                MeltQuoteState::Failed => {
                    tracing::warn!(
                        payment_lookup_id = %payment_lookup_id,
                        failure_code = update.failure_reason,
                        failure_reason = update.failure_reason().as_str_name(),
                        "LND outgoing payment failed",
                    );
                    dispatch_guard.finish_terminal();
                    return Ok(response);
                }
                MeltQuoteState::Pending => {
                    dispatch_guard.mark_acknowledged();

                    // SendPaymentV2's cancelable flag is false. Dropping this stream
                    // after the bounded wait does not cancel dispatch; the
                    // background monitor attaches by hash when `dispatch_guard`
                    // drops.
                    match tokio::time::timeout_at(wait_deadline, stream.message()).await {
                        Ok(Ok(Some(next_update))) => update = next_update,
                        Ok(Ok(None)) => {
                            tracing::debug!(
                                payment_lookup_id = %payment_lookup_id,
                                "LND payment stream ended while payment was in flight; handing off to background monitor",
                            );
                            return Ok(response);
                        }
                        Ok(Err(err)) => {
                            tracing::warn!(
                                payment_lookup_id = %payment_lookup_id,
                                rpc_code = %err.code(),
                                error = %err.message(),
                                "LND payment stream interrupted after acknowledgement; handing off to background monitor",
                            );
                            return Ok(response);
                        }
                        Err(_) => {
                            tracing::debug!(
                                payment_lookup_id = %payment_lookup_id,
                                timeout_secs = self.payment_wait_timeout.as_secs(),
                                "LND payment still in flight after dispatch wait; returning Pending",
                            );
                            return Ok(response);
                        }
                    }
                }
                MeltQuoteState::Unknown | MeltQuoteState::Unpaid => {
                    return Ok(response);
                }
            }
        }
    }

    /// Perform a bounded, non-blocking outgoing payment status lookup via
    /// `TrackPaymentV2`, also returning the recorded fingerprint when LND
    /// reports a `FAILED` payment so a subsequent retry can persist a monotonic
    /// barrier.
    pub(crate) async fn check_outgoing_payment_with_fingerprint(
        &self,
        identifier: &PaymentIdentifier,
    ) -> Result<(MakePaymentResponse, Option<PaymentFingerprint>), Error> {
        let mut client = self.lnd_client.clone();
        let deadline = tokio::time::Instant::now() + RPC_TIMEOUT;
        let hash_bytes = hex::decode(identifier.to_string()).map_err(|_| Error::InvalidHash)?;
        let payment_hash: Option<[u8; 32]> = hash_bytes.as_slice().try_into().ok();

        tokio::time::timeout_at(deadline, async {
            let result = async {
                let mut stream = client
                    .router()
                    .track_payment_v2(routerrpc::TrackPaymentRequest {
                        payment_hash: hash_bytes,
                        no_inflight_updates: false,
                    })
                    .await?
                    .into_inner();
                stream.message().await
            }
            .await;

            match result {
                Ok(Some(payment)) => {
                    let failed_fingerprint = if payment.status() == PaymentStatus::Failed {
                        let fingerprint = PaymentFingerprint::from_payment(&payment);
                        if let Some(hash) = payment_hash {
                            if is_stale_failed_payment(&self.kv_store, hash, fingerprint).await? {
                                tracing::warn!(
                                    payment_lookup_id = %identifier,
                                    payment_index = payment.payment_index,
                                    "LND reported a FAILED payment matching an earlier attempt; reporting Unknown",
                                );
                                return Ok((
                                    unknown_payment_response(identifier.clone(), &self.unit),
                                    None,
                                ));
                            }
                        }

                        tracing::debug!(
                            payment_lookup_id = %identifier,
                            failure_code = payment.failure_reason,
                            failure_reason = payment.failure_reason().as_str_name(),
                            "LND outgoing payment status is failed",
                        );
                        Some(fingerprint)
                    } else {
                        None
                    };

                    let response = payment_response(&payment, identifier.clone(), &self.unit)?;
                    Ok((response, failed_fingerprint))
                }
                Err(err) if err.code() == tonic::Code::NotFound => {
                    tracing::debug!(
                        payment_lookup_id = %identifier,
                        "LND does not know this outgoing payment; reporting Unknown",
                    );
                    Ok((
                        unknown_payment_response(identifier.clone(), &self.unit),
                        None,
                    ))
                }
                Ok(None) => {
                    tracing::warn!(
                        payment_lookup_id = %identifier,
                        "LND outgoing payment status stream ended without a result",
                    );
                    Err(Error::UnknownPaymentStatus)
                }
                Err(err) => {
                    tracing::warn!(
                        payment_lookup_id = %identifier,
                        rpc_code = %err.code(),
                        error = %err.message(),
                        "LND outgoing payment status RPC failed",
                    );
                    Err(Error::LndError(err))
                }
            }
        })
        .await
        .map_err(|_| {
            tracing::warn!(
                payment_lookup_id = %identifier,
                "LND outgoing payment status lookup timed out",
            );
            Error::UnknownPaymentStatus
        })?
    }
}

/// Convert an LND payment update into a [`MakePaymentResponse`].
fn payment_response(
    payment: &lnrpc::Payment,
    payment_lookup_id: PaymentIdentifier,
    unit: &CurrencyUnit,
) -> Result<MakePaymentResponse, Error> {
    let status = match payment.status() {
        PaymentStatus::Initiated | PaymentStatus::InFlight => MeltQuoteState::Pending,
        PaymentStatus::Succeeded => MeltQuoteState::Paid,
        PaymentStatus::Failed => MeltQuoteState::Failed,
        #[allow(deprecated)]
        PaymentStatus::Unknown => MeltQuoteState::Unknown,
    };

    let total_spent = match status {
        MeltQuoteState::Paid => crate::lnrpc_payment_total_spent(payment)?.convert_to_ceil(unit)?,
        _ => Amount::new(0, unit.clone()),
    };

    let payment_proof = (status == MeltQuoteState::Paid && !payment.payment_preimage.is_empty())
        .then(|| payment.payment_preimage.clone());

    Ok(MakePaymentResponse {
        payment_lookup_id,
        payment_proof,
        status,
        total_spent,
    })
}

fn unknown_payment_response(
    payment_lookup_id: PaymentIdentifier,
    unit: &CurrencyUnit,
) -> MakePaymentResponse {
    MakePaymentResponse {
        payment_lookup_id,
        payment_proof: None,
        status: MeltQuoteState::Unknown,
        total_spent: Amount::new(0, unit.clone()),
    }
}

struct MonitorLoop<F> {
    client: client::Client,
    kv_store: DynKVStore,
    retry_interval: Duration,
    payments: Arc<std::sync::Mutex<PaymentsMap>>,
    subscribers: HashMap<u64, mpsc::Sender<(u64, Event)>>,
    watching: HashSet<u64>,
    watchers: FuturesUnordered<F>,
}

impl<F> MonitorLoop<F> {
    fn clear_watchers(&mut self) {
        self.watchers.clear();
        self.watching.clear();
    }

    fn deliver_event(&mut self, key: u64, event: &Event) {
        self.subscribers
            .retain(|&sub_id, sender| match sender.try_send((key, event.clone())) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Closed(_)) => false,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!(
                        subscriber_id = sub_id,
                        "LND outgoing event subscriber lagged behind; disconnecting so it can reconnect and replay retained events",
                    );
                    false
                }
            });
    }
}

async fn run_monitor(
    client: client::Client,
    kv_store: DynKVStore,
    retry_interval: Duration,
    payments: Arc<std::sync::Mutex<PaymentsMap>>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    cancel: CancellationToken,
) {
    let mut state = MonitorLoop {
        client,
        kv_store,
        retry_interval,
        payments,
        subscribers: HashMap::new(),
        watching: HashSet::new(),
        watchers: FuturesUnordered::new(),
    };

    let sync_watchers = |state: &mut MonitorLoop<_>| {
        if state.subscribers.is_empty() {
            return;
        }
        let to_watch: Vec<(u64, TrackedPayment)> = lock_payments(&state.payments)
            .iter()
            .filter(|(key, payment)| {
                matches!(payment.state, TrackState::Active) && !state.watching.contains(key)
            })
            .map(|(&key, payment)| (key, payment.clone()))
            .collect();
        for (key, payment) in to_watch {
            if state.watching.insert(key) {
                state.watchers.push(watch(
                    state.client.clone(),
                    state.kv_store.clone(),
                    key,
                    payment,
                    state.retry_interval,
                ));
            }
        }
    };

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return;
            }
            command = commands.recv() => {
                let Some(command) = command else {
                    return;
                };
                match command {
                    Command::SyncWatchers => {
                        sync_watchers(&mut state);
                    }
                    Command::Attach { sub_id, sender } => {
                        let retained_terminals: Vec<(u64, Event)> = lock_payments(&state.payments)
                            .iter()
                            .filter_map(|(&key, payment)| match &payment.state {
                                TrackState::Terminal(event) => Some((key, event.clone())),
                                TrackState::Dispatching | TrackState::Active => None,
                            })
                            .collect();
                        let mut alive = true;
                        for (key, event) in retained_terminals {
                            if sender.try_send((key, event)).is_err() {
                                alive = false;
                                break;
                            }
                        }
                        if alive {
                            state.subscribers.insert(sub_id, sender);
                            sync_watchers(&mut state);
                        }
                    }
                    Command::Detach(sub_id) => {
                        state.subscribers.remove(&sub_id);
                        if state.subscribers.is_empty() {
                            state.clear_watchers();
                        }
                    }
                    Command::CancelAll(reply) => {
                        state.subscribers.clear();
                        state.clear_watchers();
                        let _ = reply.send(());
                    }
                    #[cfg(test)]
                    Command::ActiveWatcherCount(reply) => {
                        let _ = reply.send(state.watching.len());
                    }
                }
            }
            Some((key, outcome)) = state.watchers.next(), if !state.watchers.is_empty() => {
                state.watching.remove(&key);
                match outcome {
                    WatchOutcome::Terminal(event) => {
                        let updated = match lock_payments(&state.payments).get_mut(&key) {
                            Some(payment) => {
                                payment.state = TrackState::Terminal(event.clone());
                                true
                            }
                            None => false,
                        };
                        if updated {
                            state.deliver_event(key, &event);
                            if state.subscribers.is_empty() {
                                state.clear_watchers();
                            }
                        }
                    }
                    WatchOutcome::Abandoned => {
                        lock_payments(&state.payments).remove(&key);
                    }
                }
            }
        }
    }
}

enum StreamStep {
    Terminal(Event),
    NotFoundOrStale,
    TransientError,
}

fn classify_track_status(
    status: &tonic::Status,
    payment: &TrackedPayment,
    lookup_id: &PaymentIdentifier,
    context: &str,
) -> StreamStep {
    if status.code() == tonic::Code::NotFound {
        StreamStep::NotFoundOrStale
    } else {
        tracing::debug!(
            quote_id = %payment.quote_id,
            payment_lookup_id = %lookup_id,
            rpc_code = %status.code(),
            error = %status.message(),
            "LND payment monitor {context} failed; will retry",
        );
        StreamStep::TransientError
    }
}

async fn watch_once(
    client: &mut client::Client,
    kv_store: &DynKVStore,
    payment: &TrackedPayment,
    lookup_id: &PaymentIdentifier,
) -> StreamStep {
    let open = tokio::time::timeout(
        RPC_TIMEOUT,
        client
            .router()
            .track_payment_v2(routerrpc::TrackPaymentRequest {
                payment_hash: payment.payment_hash.to_vec(),
                no_inflight_updates: false,
            }),
    )
    .await;

    let mut stream = match open {
        Ok(Ok(response)) => response.into_inner(),
        Ok(Err(status)) => return classify_track_status(&status, payment, lookup_id, "RPC"),
        Err(_) => {
            tracing::debug!(quote_id = %payment.quote_id, payment_lookup_id = %lookup_id, "LND payment monitor timed out opening stream; will retry");
            return StreamStep::TransientError;
        }
    };

    loop {
        match tokio::time::timeout(STREAM_IDLE_TIMEOUT, stream.message()).await {
            Ok(Ok(Some(update))) => {
                let fingerprint = PaymentFingerprint::from_payment(&update);
                if update.status() == PaymentStatus::Failed {
                    // Consult durable storage only on FAILED updates so
                    // InFlight and Succeeded updates stay zero-KV.
                    match tokio::time::timeout(
                        RPC_TIMEOUT,
                        is_stale_failed_payment(kv_store, payment.payment_hash, fingerprint),
                    )
                    .await
                    {
                        Ok(Ok(true)) => {
                            tracing::debug!(quote_id = %payment.quote_id, payment_lookup_id = %lookup_id, payment_index = update.payment_index, "Ignoring FAILED record suppressed by persisted stale-failure barrier");
                            return StreamStep::NotFoundOrStale;
                        }
                        Ok(Ok(false)) => {}
                        Ok(Err(err)) => {
                            tracing::warn!(quote_id = %payment.quote_id, payment_lookup_id = %lookup_id, error = %err, "Failed to verify stale-failure barrier; reattaching monitor");
                            return StreamStep::TransientError;
                        }
                        Err(_) => {
                            tracing::warn!(quote_id = %payment.quote_id, payment_lookup_id = %lookup_id, "Timed out verifying stale-failure barrier; reattaching monitor");
                            return StreamStep::TransientError;
                        }
                    }
                }

                // Any non-stale update proves LND knows about the current attempt.
                payment.mark_known();

                let response = match payment_response(
                    &update,
                    lookup_id.clone(),
                    &CurrencyUnit::Msat,
                ) {
                    Ok(response) => response,
                    Err(err) => {
                        tracing::warn!(quote_id = %payment.quote_id, payment_lookup_id = %lookup_id, error = %err, "Invalid LND payment update; reattaching monitor");
                        return StreamStep::TransientError;
                    }
                };

                match response.status {
                    MeltQuoteState::Paid => {
                        return StreamStep::Terminal(Event::PaymentSuccessful {
                            quote_id: payment.quote_id.clone(),
                            details: response,
                        });
                    }
                    MeltQuoteState::Failed => {
                        tracing::warn!(
                            quote_id = %payment.quote_id,
                            payment_lookup_id = %lookup_id,
                            failure_code = update.failure_reason,
                            failure_reason = update.failure_reason().as_str_name(),
                            "LND outgoing payment monitor observed terminal failure",
                        );
                        return StreamStep::Terminal(Event::PaymentFailed {
                            quote_id: payment.quote_id.clone(),
                            reason: format!(
                                "LND reported terminal payment failure: {}",
                                update.failure_reason().as_str_name()
                            ),
                        });
                    }
                    MeltQuoteState::Pending | MeltQuoteState::Unknown | MeltQuoteState::Unpaid => {
                        continue;
                    }
                }
            }
            Ok(Err(status)) => return classify_track_status(&status, payment, lookup_id, "stream"),
            Ok(Ok(None)) | Err(_) => {
                return StreamStep::TransientError;
            }
        }
    }
}

async fn watch(
    mut client: client::Client,
    kv_store: DynKVStore,
    key: u64,
    payment: TrackedPayment,
    retry_interval: Duration,
) -> (u64, WatchOutcome) {
    let lookup_id = PaymentIdentifier::PaymentHash(payment.payment_hash);

    loop {
        match watch_once(&mut client, &kv_store, &payment, &lookup_id).await {
            StreamStep::Terminal(event) => return (key, WatchOutcome::Terminal(event)),
            StreamStep::NotFoundOrStale => {
                if payment.ambiguous.load(Ordering::SeqCst) {
                    let attempts = payment.missing_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    if attempts >= MAX_AMBIGUOUS_MISSING_ATTEMPTS {
                        tracing::warn!(
                            quote_id = %payment.quote_id,
                            payment_lookup_id = %lookup_id,
                            attempts,
                            "LND still does not report a new attempt for ambiguously dispatched payment; stopping background monitor without failing melt",
                        );
                        return (key, WatchOutcome::Abandoned);
                    }
                }
            }
            StreamStep::TransientError => {
                // Only consecutive missing/stale observations count toward
                // abandoning an ambiguous dispatch.
                payment.missing_attempts.store(0, Ordering::SeqCst);
            }
        }

        // Transport errors, missing payments, and silence are indeterminate.
        // Reattach rather than release funds or initiate another payment.
        tracing::debug!(
            quote_id = %payment.quote_id,
            payment_lookup_id = %lookup_id,
            "Reconnecting LND payment monitor",
        );
        tokio::time::sleep(retry_interval).await;
    }
}
