//! Cashu Mint

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use arc_swap::ArcSwap;
use cdk_common::common::{PaymentProcessorKey, QuoteTTL};
use cdk_common::database::mint::Acquired;
use cdk_common::database::{self, DynMintAuthDatabase, DynMintDatabase};
use cdk_common::nuts::{BlindSignature, BlindedMessage, CurrencyUnit, Id};
use cdk_common::payment::{DynMintPayment, WaitPaymentResponse};
pub use cdk_common::quote_id::QuoteId;
use cdk_common::stream::{BackoffPolicy, SupervisedStream};
pub use cdk_common::work_pool::Admission;
#[cfg(feature = "prometheus")]
use cdk_prometheus::MintMetricGuard;
use cdk_signatory::signatory::{
    ReconstructDleqArguments, Signatory, SignatoryKeySet, SignatoryKeysets,
};
use futures::{Stream, StreamExt};
use nut21::ProtectedEndpoint;
use subscription::PubSubManager;
use tokio::sync::{watch, Mutex};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use crate::error::Error;
use crate::fees::calculate_fee;
use crate::nuts::*;
use crate::{Amount, OidcClient};

pub(crate) mod auth;
mod builder;
mod check_spendable;
mod issue;
mod keysets;
mod melt;
mod melt_events;
mod payment_backend;
mod proofs;
mod saga_recovery;
mod server;
mod start_up_check;
mod subscription;
mod swap;
mod tasks;
mod verification;

pub use builder::{KeysetRotation, MintBuilder, MintMeltLimits, UnitConfig};
pub use cdk_common::mint::{MeltQuote, MintKeySetInfo, MintQuote};
pub use cdk_common::mint_quote::{MintQuoteRequest, MintQuoteResponse};
pub use issue::MintInput;
pub use melt::PendingMelt;
pub use server::MintServer;
pub use tasks::ConnectionGuard;
pub use verification::Verification;

const CDK_MINT_PRIMARY_NAMESPACE: &str = "cdk_mint";
const CDK_MINT_CONFIG_SECONDARY_NAMESPACE: &str = "config";
const CDK_MINT_CONFIG_KV_KEY: &str = "mint_info";
const CDK_MINT_QUOTE_TTL_KV_KEY: &str = "quote_ttl";

/// Cashu Mint
pub struct Mint {
    /// Signatory backend.
    ///
    /// It is implemented in the cdk-signatory crate, and it can be embedded in the mint or it can
    /// be a gRPC client to a remote signatory server.
    signatory: Arc<dyn Signatory + Send + Sync>,
    /// Mint Storage backend
    localstore: DynMintDatabase,
    /// Auth Storage backend (only available with auth feature)
    auth_localstore: Option<DynMintAuthDatabase>,
    /// Payment processors for mint
    payment_processors: Arc<HashMap<PaymentProcessorKey, DynMintPayment>>,
    /// Subscription manager
    pubsub_manager: Arc<PubSubManager>,
    oidc_client: Option<OidcClient>,
    /// In-memory keyset
    keysets: Arc<ArcSwap<Vec<SignatoryKeySet>>>,
    /// Serializes writes to `keysets`.
    ///
    /// Both a mint-initiated `rotate_keyset` and the signatory subscription
    /// drain task replace the snapshot. Holding this lock across "read the
    /// freshest signatory snapshot, then store it" makes the last write always
    /// the newest one, so a stale snapshot can never overwrite a newer one.
    keyset_store_lock: Arc<Mutex<()>>,
    /// Serializes live melt dispatch and reconciliation for each quote within
    /// this mint process.
    ///
    /// The database remains the source of truth. This guard only closes the
    /// single-instance window where a status check could observe `Unpaid`,
    /// compensate the saga, and then let an already-running task dispatch the
    /// payment. Weak entries avoid retaining every quote id for the lifetime
    /// of the mint.
    melt_quote_locks: Arc<Mutex<HashMap<QuoteId, Weak<Mutex<()>>>>>,
    /// Background task management
    task_state: Arc<Mutex<TaskState>>,
    /// Embedded signatory periodic database reload, started and stopped with
    /// the mint's background services.
    keyset_refresh: Option<(Arc<cdk_signatory::db_signatory::DbSignatory>, Duration)>,
    /// Embedded signatory keyset auto-rotation, started and stopped with the
    /// mint's background services. The interval is both the cadence of the
    /// sweep and the age at which a keyset is due.
    keyset_rotation: Option<(Arc<cdk_signatory::db_signatory::DbSignatory>, Duration)>,
    /// Owner of the swaps and melts that run in their own tasks
    operations: tasks::Operations,
    /// Owner of the long-lived client connections served for this mint
    connections: tasks::Operations,
    /// Maximum number of inputs allowed per transaction
    max_inputs: usize,
    /// Maximum number of outputs allowed per transaction
    max_outputs: usize,
    /// Test hooks for observing and fault-injecting deferred melt event retries.
    #[cfg(test)]
    pub(crate) melt_event_test_hooks: melt_events::MeltEventTestHooks,
}

impl std::fmt::Debug for Mint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mint").finish_non_exhaustive()
    }
}

/// How long [`Mint::stop`] lets running swaps and melts finish before it
/// aborts them.
pub const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a stopping mint waits for aborted operations and for each
/// background service to end before it moves on.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// What happened to the swaps and melts that were running when the mint was
/// stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StopReport {
    /// Swaps and melts that ended on their own within the drain time. A melt
    /// that stopped waiting for its payment to settle is counted here, and
    /// stays pending.
    pub drained: usize,
    /// Swaps and melts that were still running when the drain time ran out,
    /// and were aborted. The next `start()` recovers them.
    pub aborted: usize,
}

/// State for managing background tasks
#[derive(Default)]
struct TaskState {
    /// A failed stop must be retried before recovery may run.
    stopping: bool,
    /// Shutdown signal for all background tasks. `Some` while the mint runs.
    shutdown: Option<CancellationToken>,
    /// Processor stops still running after a bounded wait.
    processor_stops:
        HashMap<PaymentProcessorKey, JoinHandle<Result<(), cdk_common::payment::Error>>>,
    /// Handle to the main supervisor task
    supervisor_handle: Option<JoinHandle<Result<(), Error>>>,
    /// Handle to the embedded signatory's periodic keyset refresh task
    keyset_refresh_handle: Option<JoinHandle<()>>,
    /// Handle to the keyset drain task
    keyset_drain_handle: Option<JoinHandle<()>>,
    /// Keyset subscription retained from construction, drained once by the first
    /// `start()`. `None` after it has been taken; a restart re-subscribes.
    keyset_updates: Option<watch::Receiver<SignatoryKeysets>>,
    /// Handle to the embedded signatory's keyset auto-rotation task
    rotation_handle: Option<JoinHandle<()>>,
}

/// Supervised subscription to a single payment processor's event stream.
///
/// Holds the state the handlers need as fields, so `on_message` reads
/// `&self.field` instead of the closure-based supervisor's per-item cloning.
struct PaymentWaiter {
    /// Identifies the processor in the supervisor's logs (unit and method).
    name: String,
    processor: DynMintPayment,
    localstore: DynMintDatabase,
    pubsub_manager: Arc<PubSubManager>,
    melt_retries: melt_events::MeltEventRetries,
    shutdown: CancellationToken,
}

#[async_trait::async_trait]
impl SupervisedStream for PaymentWaiter {
    type Item = cdk_common::payment::Event;
    // `DynMintPayment::wait_payment_event` fails with `Error`; its stream is
    // already decoded and never yields a stream-level error, so wrap items in
    // `Ok` with an `Infallible` error to satisfy the `Result` item contract.
    type ConnectError = Error;
    type StreamError = std::convert::Infallible;
    type Stream = Pin<Box<dyn Stream<Item = Result<Self::Item, Self::StreamError>> + Send>>;

    fn name(&self) -> &str {
        &self.name
    }

    fn backoff_policy(&self) -> BackoffPolicy {
        // Keep `initial` short so payment-detection latency stays low when a
        // healthy backend cycles its stream (that fixed floor is the wait after
        // every close); the cap only throttles a backend that keeps refusing
        // connections. See `BackoffPolicy` for the full semantics.
        BackoffPolicy {
            initial_connect_backoff: Duration::from_millis(250),
            max_connect_backoff: Duration::from_secs(30),
        }
    }

    async fn connect(&mut self) -> Result<Self::Stream, Error> {
        let stream = self.processor.wait_payment_event().await?;
        Ok(Box::pin(stream.map(Ok::<_, std::convert::Infallible>)))
    }

    async fn on_message(&mut self, event: Self::Item) {
        match event {
            cdk_common::payment::Event::PaymentReceived(wait_payment_response) => {
                tokio::select! {
                    biased;
                    _ = self.shutdown.cancelled() => {
                        tracing::debug!(
                            name = self.name,
                            "Cancelling in-flight payment notification on shutdown"
                        );
                    }
                    result = Mint::handle_payment_notification(
                        &self.localstore,
                        &self.pubsub_manager,
                        wait_payment_response,
                    ) => {
                        if let Err(e) = result {
                            tracing::warn!("Payment notification error: {:?}", e);
                        }
                    }
                }
            }
            cdk_common::payment::Event::PaymentSuccessful { quote_id, details } => {
                tracing::info!(
                    "Outgoing payment confirmed for quote {}: status {}",
                    quote_id,
                    details.status,
                );
                self.melt_retries.handle_successful(quote_id, details).await;
            }
            cdk_common::payment::Event::PaymentFailed { quote_id, reason } => {
                tracing::warn!("Outgoing payment failed for quote {}: {}", quote_id, reason,);
                self.melt_retries.handle_failed(quote_id).await;
            }
        }
    }

    async fn on_shutdown(&mut self) {
        // The loop stopped because shutdown fired; cancel the backend stream
        // and join the retry scheduler (which aborts and joins in-flight retry
        // attempts, dropping any active melt leases).
        self.processor.cancel_payment_event_stream();
        self.melt_retries.shutdown().await;
    }
}

impl Mint {
    /// Returns the process-local coordination lock for a melt quote.
    pub(super) async fn melt_quote_lock(&self, quote_id: &QuoteId) -> Arc<Mutex<()>> {
        let mut locks = self.melt_quote_locks.lock().await;

        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(quote_id).and_then(Weak::upgrade) {
            return lock;
        }

        let lock = Arc::new(Mutex::new(()));
        locks.insert(quote_id.clone(), Arc::downgrade(&lock));
        lock
    }

    /// Create new [`Mint`] without authentication
    pub async fn new(
        mint_info: MintInfo,
        signatory: Arc<dyn Signatory + Send + Sync>,
        localstore: DynMintDatabase,
        payment_processors: HashMap<PaymentProcessorKey, DynMintPayment>,
        max_inputs: usize,
        max_outputs: usize,
    ) -> Result<Self, Error> {
        Self::new_internal(
            mint_info,
            signatory,
            localstore,
            None,
            payment_processors,
            max_inputs,
            max_outputs,
        )
        .await
    }

    /// Create new [`Mint`] with authentication support
    pub async fn new_with_auth(
        mint_info: MintInfo,
        signatory: Arc<dyn Signatory + Send + Sync>,
        localstore: DynMintDatabase,
        auth_localstore: DynMintAuthDatabase,
        payment_processors: HashMap<PaymentProcessorKey, DynMintPayment>,
        max_inputs: usize,
        max_outputs: usize,
    ) -> Result<Self, Error> {
        Self::new_internal(
            mint_info,
            signatory,
            localstore,
            Some(auth_localstore),
            payment_processors,
            max_inputs,
            max_outputs,
        )
        .await
    }

    /// Internal function to create a new [`Mint`] with shared logic
    #[inline]
    async fn new_internal(
        mint_info: MintInfo,
        signatory: Arc<dyn Signatory + Send + Sync>,
        localstore: DynMintDatabase,
        auth_localstore: Option<DynMintAuthDatabase>,
        payment_processors: HashMap<PaymentProcessorKey, DynMintPayment>,
        max_inputs: usize,
        max_outputs: usize,
    ) -> Result<Self, Error> {
        // Subscribe up front and bootstrap the in-memory snapshot from the same
        // receiver that keeps it fresh. `borrow_and_update` pins the receiver
        // cursor to this snapshot, so any signatory rotation that lands before
        // `start()` spawns the drain task makes the loop's first `changed()`
        // return immediately instead of being silently skipped.
        let mut keyset_updates = signatory.subscribe_keysets().await?;
        let keysets = keyset_updates.borrow_and_update().clone();
        let active_keys = keysets
            .keysets
            .iter()
            .filter(|keyset| keyset.active && keyset.unit != CurrencyUnit::Auth)
            .count();
        // The signatory may not report an active keyset yet (for example a
        // remote signatory that is still connecting). Start anyway and let the
        // keyset drain task install keysets if they arrive over the
        // subscription; endpoints return keyset errors until then.
        if active_keys == 0 {
            tracing::warn!(
                "Signatory {} has no active keysets yet; starting without them",
                signatory.name(),
            );
        } else {
            tracing::info!(
                "Using Signatory {} with {} active keys",
                signatory.name(),
                active_keys,
            );
        }

        // Persist missing pubkey early to avoid losing it on next boot and ensure stable identity across restarts
        let mut computed_info = mint_info;
        if computed_info.pubkey.is_none() {
            computed_info.pubkey = Some(keysets.pubkey);
        }

        match localstore
            .kv_read(
                CDK_MINT_PRIMARY_NAMESPACE,
                CDK_MINT_CONFIG_SECONDARY_NAMESPACE,
                CDK_MINT_CONFIG_KV_KEY,
            )
            .await?
        {
            Some(bytes) => {
                let mut stored: MintInfo = serde_json::from_slice(&bytes)?;
                let mut mutated = false;
                if stored.pubkey.is_none() && computed_info.pubkey.is_some() {
                    stored.pubkey = computed_info.pubkey;
                    mutated = true;
                }

                // Merge auth settings from computed_info if stored doesn't have them
                // Protected endpoints will be populated dynamically from auth database
                {
                    if stored.nuts.nut21.is_none() && computed_info.nuts.nut21.is_some() {
                        stored.nuts.nut21 = computed_info.nuts.nut21.clone();
                        mutated = true;
                    }
                    if stored.nuts.nut22.is_none() && computed_info.nuts.nut22.is_some() {
                        stored.nuts.nut22 = computed_info.nuts.nut22.clone();
                        mutated = true;
                    }
                }

                if mutated {
                    let updated = serde_json::to_vec(&stored)?;
                    let mut tx = localstore.begin_transaction().await?;
                    tx.kv_write(
                        CDK_MINT_PRIMARY_NAMESPACE,
                        CDK_MINT_CONFIG_SECONDARY_NAMESPACE,
                        CDK_MINT_CONFIG_KV_KEY,
                        &updated,
                    )
                    .await?;
                    tx.commit().await?;
                }
            }
            None => {
                let bytes = serde_json::to_vec(&computed_info)?;
                let mut tx = localstore.begin_transaction().await?;
                tx.kv_write(
                    CDK_MINT_PRIMARY_NAMESPACE,
                    CDK_MINT_CONFIG_SECONDARY_NAMESPACE,
                    CDK_MINT_CONFIG_KV_KEY,
                    &bytes,
                )
                .await?;
                tx.commit().await?;
            }
        }

        let payment_processors = Arc::new(payment_processors);
        let connections = tasks::Operations::new();

        Ok(Self {
            signatory: Arc::clone(&signatory),
            pubsub_manager: PubSubManager::with_connections(
                (
                    Arc::clone(&localstore),
                    Arc::clone(&payment_processors),
                    signatory,
                ),
                connections.clone(),
            ),
            localstore,
            oidc_client: computed_info.nuts.nut21.as_ref().map(|nut21| {
                OidcClient::new(
                    nut21.openid_discovery.clone(),
                    Some(nut21.client_id.clone()),
                )
            }),
            payment_processors,
            auth_localstore,
            keysets: Arc::new(ArcSwap::new(keysets.keysets.into())),
            keyset_store_lock: Arc::new(Mutex::new(())),
            melt_quote_locks: Arc::new(Mutex::new(HashMap::new())),
            task_state: Arc::new(Mutex::new(TaskState {
                keyset_updates: Some(keyset_updates),
                ..Default::default()
            })),
            keyset_refresh: None,
            keyset_rotation: None,
            operations: tasks::Operations::new(),
            connections,
            max_inputs,
            max_outputs,
            #[cfg(test)]
            melt_event_test_hooks: melt_events::MeltEventTestHooks::default(),
        })
    }

    /// Start the mint's background services and operations
    ///
    /// This function immediately starts background services and returns. The background
    /// tasks will continue running until `stop()` is called.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if background services started successfully, or an `Error`
    /// if startup failed.
    ///
    /// # Background Services
    ///
    /// Currently manages:
    /// - Payment processor initialization and startup
    /// - Invoice payment monitoring across all configured payment processors
    pub async fn start(self: &Arc<Self>) -> Result<(), Error> {
        // Hold the task state for the whole startup, so a concurrent `start()`
        // or `stop()` waits for this one to finish.
        let mut task_state = self.task_state.lock().await;

        // Prevent starting if already running. This has to come before saga
        // recovery: a running mint may have operations in flight, and
        // recovery must not act on those.
        // The same goes for a mint whose last stop failed: it has to be
        // stopped first.
        if task_state.shutdown.is_some()
            || task_state.stopping
            || !task_state.processor_stops.is_empty()
        {
            return Err(Error::Internal);
        }

        // Reconcile keysets before anything signs with them. Saga recovery
        // below may have to sign change for a keyset a peer rotated in while
        // this mint was not polling, so reload the embedded signatory from the
        // database and apply its snapshot first.
        //
        // A failed reload fails the start: nothing has been started or
        // consumed yet, so the caller can retry, whereas recovering on a
        // snapshot known to be unverified could strand a paid melt.
        if let Some((signatory, _)) = &self.keyset_refresh {
            signatory.refresh_keysets().await.inspect_err(|err| {
                tracing::error!("Could not refresh signatory keysets on start: {}", err);
            })?;
        }

        // The receiver is normally the one retained from construction. On a
        // restart after `stop()` that receiver was already consumed, so
        // re-subscribe. Either way the current snapshot is applied here and
        // marked as seen, so the drain task spawned below only waits for
        // later changes.
        let mut keyset_updates = match task_state.keyset_updates.take() {
            Some(rx) => Some(rx),
            None => match self.signatory.subscribe_keysets().await {
                Ok(rx) => Some(rx),
                Err(err) => {
                    tracing::warn!("Could not subscribe to signatory keyset updates: {}", err);
                    None
                }
            },
        };
        if let Some(rx) = keyset_updates.as_mut() {
            let _store = self.keyset_store_lock.lock().await;
            let current = rx.borrow_and_update().keysets.clone();
            if !current.is_empty() {
                self.keysets.store(Arc::new(current));
            }
        }

        // Recover from incomplete swap sagas
        // This cleans up incomplete swap operations using persisted saga state
        if let Err(e) = self.recover_swap_sagas().await {
            tracing::error!("Failed to recover incomplete swap sagas: {}", e);
            // Don't fail startup
        }

        // Recover from incomplete melt sagas
        // This cleans up incomplete melt operations using persisted saga state
        // Now includes checking payment status with the payment backend to determine
        // whether to finalize (if paid) or compensate (if failed/unpaid)
        if let Err(e) = self.recover_melt_sagas().await {
            tracing::error!("Failed to recover incomplete melt sagas: {}", e);
            // Don't fail startup
        }

        // Start all payment processors first
        tracing::info!("Starting payment processors...");
        let processors = Self::unique_payment_processors(&self.payment_processors);
        for (index, &(key, processor)) in processors.iter().enumerate() {
            tracing::info!("Starting payment wait task for {:?}", key);

            match processor.start().await {
                Ok(()) => {
                    tracing::debug!("Successfully started payment processor for {:?}", key);
                }
                Err(e) => {
                    tracing::error!("Failed to start payment processor for {:?}: {}", key, e);

                    // The failing processor may have partially started.
                    if let Err(stop_err) =
                        Self::stop_payment_processors(&mut task_state, &processors[..=index]).await
                    {
                        tracing::error!("Failed to stop payment processors: {}", stop_err);
                    }

                    return Err(e.into());
                }
            }
        }

        tracing::info!("Payment processor startup completed");

        // Create shutdown signal
        let shutdown = CancellationToken::new();

        // Clone required components for the background task
        let mint_clone = Arc::clone(self);
        let payment_processors = self.payment_processors.clone();
        let localstore = Arc::clone(&self.localstore);
        let pubsub_manager = Arc::clone(&self.pubsub_manager);
        let shutdown_clone = shutdown.clone();

        let keyset_refresh_handle =
            self.keyset_refresh
                .as_ref()
                .and_then(|(signatory, interval)| {
                    signatory.spawn_keyset_refresh_until(
                        Some(*interval),
                        shutdown.clone().cancelled_owned(),
                    )
                });

        let rotation_handle = self
            .keyset_rotation
            .as_ref()
            .and_then(|(signatory, interval)| {
                signatory.spawn_auto_rotation(Some(*interval), shutdown.clone().cancelled_owned())
            });

        // Keyset drain: forward later signatory keyset updates into the
        // in-memory keysets, so a signatory-side rotation reaches the mint
        // without a restart or a mint-initiated rotate.
        let keyset_drain_handle = if let Some(mut keyset_updates) = keyset_updates {
            let keysets = self.keysets.clone();
            let keyset_store_lock = Arc::clone(&self.keyset_store_lock);
            let shutdown = shutdown.clone();
            Some(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        changed = keyset_updates.changed() => {
                            if changed.is_err() {
                                // Signatory dropped the sender; stop draining.
                                break;
                            }
                            // Serialize with mint-initiated rotations: read the
                            // freshest snapshot and store it under the lock, so a
                            // concurrent rotate cannot land a stale snapshot after
                            // this newer one.
                            let _store = keyset_store_lock.lock().await;
                            let updated =
                                keyset_updates.borrow_and_update().keysets.clone();
                            if updated.is_empty() {
                                continue;
                            }
                            keysets.store(Arc::new(updated));
                        }
                    }
                }
            }))
        } else {
            None
        };

        // Spawn the supervisor task. Nothing may be awaited between here and
        // recording the handles below: a caller that drops this future would
        // detach a supervisor that no `stop()` can reach.
        let supervisor_handle = tokio::spawn(async move {
            Self::wait_for_paid_invoices(
                mint_clone,
                &payment_processors,
                localstore,
                pubsub_manager,
                shutdown_clone,
            )
            .await
        });

        // Store the handles
        task_state.shutdown = Some(shutdown);
        task_state.supervisor_handle = Some(supervisor_handle);
        task_state.keyset_refresh_handle = keyset_refresh_handle;
        task_state.rotation_handle = rotation_handle;
        task_state.keyset_drain_handle = keyset_drain_handle;

        // Reopen admission in the same step that marks the mint as running.
        // Nothing may be awaited in between: a caller that drops this future
        // would leave a running mint that rejects every operation.
        self.operations.open();
        self.connections.open();

        // Give the background task a tiny bit of time to start waiting
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        tracing::info!("Mint background services started");
        Ok(())
    }

    /// Close admission ahead of a stop
    ///
    /// This is the first step of [`stop_with_timeout`](Self::stop_with_timeout)
    /// on its own: new swaps and melts are rejected with
    /// [`Error::ShuttingDown`], and a melt that only waits for its payment to
    /// settle stops waiting and stays pending. Running operations, the
    /// background services and the payment processors are not touched.
    ///
    /// Call it when a shutdown begins and the stop itself has to wait for
    /// something else, such as a server finishing its in-flight requests:
    /// those requests then end instead of starting new work or waiting for a
    /// settlement. It has to be followed by a stop; admission opens again
    /// only with the `start()` after that.
    pub async fn begin_stop(&self) {
        // Taken so that a `start()` in progress cannot reopen admission
        // after this closes it.
        let _task_state = self.task_state.lock().await;
        self.operations.close();
    }

    /// Stop the mint with the default drain time, [`DEFAULT_STOP_TIMEOUT`]
    ///
    /// See [`stop_with_timeout`](Self::stop_with_timeout) for what stopping
    /// does. It's safe to call multiple times.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` when all background services have shut down cleanly, or an
    /// `Error` if there was an issue during shutdown.
    pub async fn stop(&self) -> Result<(), Error> {
        self.stop_with_timeout(DEFAULT_STOP_TIMEOUT)
            .await
            .map(|_| ())
    }

    /// Stop the mint, giving running swaps and melts up to `timeout` to finish
    ///
    /// Stopping happens in this order:
    ///
    /// 1. Admission closes. Until the next `start()`, new swaps and melts are
    ///    rejected with [`Error::ShuttingDown`].
    /// 2. Running swaps and melts are drained for up to `timeout`. The
    ///    background services, payment processors, signatory and database stay
    ///    available while they finish. A melt whose payment is still pending
    ///    at the backend is not waited for: it stays pending.
    /// 3. Operations still running after `timeout` are aborted. An aborted
    ///    operation stops where it is, as if the process had died there, and
    ///    the saga recovery of the next `start()` resolves it. A `timeout` of
    ///    zero aborts whatever is running at once.
    /// 4. Client connections registered with
    ///    [`track_connection`](Self::track_connection) are told to close. They
    ///    stay open through the drain, so subscribers see how the drained
    ///    operations ended.
    /// 5. The background services are signalled and joined, then the payment
    ///    processors are stopped.
    ///
    /// The whole call is bounded, but it can outlast `timeout`: the aborted
    /// operations, the client connections, the background services, the
    /// keyset task and each payment processor get up to five seconds each to
    /// end. A payment processor that takes longer fails the stop, but is not
    /// cut off: its stop keeps running in the background, so its own shutdown
    /// still runs to the end. When the call returns `Ok`, none of the mint's
    /// tasks is using the database, so the caller may close it.
    ///
    /// A `start()` issued while this runs waits for it to finish.
    ///
    /// # Returns
    ///
    /// A [`StopReport`] with what happened to the running operations, or an
    /// `Error` if a background service or payment processor failed, did not
    /// stop in time, or had to be aborted. A failed stop still stops
    /// everything that reacts. It has to be retried until it succeeds before
    /// `start()` accepts the mint again.
    pub async fn stop_with_timeout(&self, timeout: Duration) -> Result<StopReport, Error> {
        // Held for the whole stop, so that a concurrent `start()` cannot run
        // saga recovery against operations that are still draining.
        let mut task_state = self.task_state.clone().lock_owned().await;
        let operations = self.operations.clone();
        let processors = self.payment_processors.clone();
        // Once admission closes, the lifecycle lock belongs to the shutdown
        // task even if the caller drops its future.
        task_state.stopping = true;
        tokio::spawn(Self::drain_and_stop(
            task_state,
            operations,
            self.connections.clone(),
            processors,
            timeout,
        ))
        .await
        .map_err(|_| Error::Internal)?
    }

    async fn drain_and_stop(
        mut task_state: tokio::sync::OwnedMutexGuard<TaskState>,
        operations: tasks::Operations,
        connections: tasks::Operations,
        processors: Arc<HashMap<PaymentProcessorKey, DynMintPayment>>,
        timeout: Duration,
    ) -> Result<StopReport, Error> {
        // Refuse new swaps and melts from here on, until the next `start()`.
        operations.close();

        // Drain the running operations before anything they depend on stops.
        // The report counts admitted swaps and melts only. Their follow-up
        // work is waited for too, but it has nothing to recover, and it can
        // still start after this point.
        let in_flight = operations.admitted();
        if in_flight > 0 {
            tracing::info!("Waiting for {} running operation(s) to finish", in_flight);
        }
        let mut operations_ended = true;
        let aborted = match tokio::time::timeout(timeout, operations.wait_idle()).await {
            Ok(()) => 0,
            Err(_) => {
                let remaining = operations.admitted();
                tracing::warn!(
                    "{} operation(s) and {} follow-up task(s) still running after {:?}; aborting them, operations are recovered on the next start",
                    remaining,
                    operations.active().saturating_sub(remaining),
                    timeout
                );
                operations.abort();
                if tokio::time::timeout(STOP_GRACE, operations.wait_idle())
                    .await
                    .is_err()
                {
                    tracing::error!(
                        "{} aborted task(s) did not stop within {:?}",
                        operations.active(),
                        STOP_GRACE
                    );
                    // The rest of the stop still runs, so the services and
                    // the payment processors are not left behind.
                    operations_ended = false;
                }
                remaining
            }
        };
        let report = StopReport {
            drained: in_flight.saturating_sub(aborted),
            aborted,
        };

        let mut result = match operations_ended {
            true => Ok(report),
            false => Err(Error::Internal),
        };

        connections.close();
        if tokio::time::timeout(STOP_GRACE, connections.wait_idle())
            .await
            .is_err()
        {
            tracing::warn!(
                "{} client connection(s) did not close during shutdown",
                connections.active()
            );
            // A connection that stays open fails the stop, but must not keep
            // the services and the payment processors running.
            result = Err(Error::Internal);
        }

        if let Some(shutdown) = task_state.shutdown.take() {
            tracing::info!("Stopping mint background services...");
            shutdown.cancel();
        } else if task_state.supervisor_handle.is_none()
            && task_state.keyset_refresh_handle.is_none()
            && task_state.rotation_handle.is_none()
            && task_state.keyset_drain_handle.is_none()
        {
            tracing::debug!("Stop called but no background services were running");
        }

        // Wait for supervisor to complete
        if let Some(mut supervisor_handle) = task_state.supervisor_handle.take() {
            match tokio::time::timeout(STOP_GRACE, &mut supervisor_handle).await {
                Ok(Ok(Ok(()))) => {
                    tracing::info!("Mint background services stopped");
                }
                Ok(Ok(Err(err))) => {
                    tracing::info!("Mint background services stopped");
                    result = Err(err);
                }
                Ok(Err(join_error)) if join_error.is_cancelled() => {
                    tracing::info!("Aborted mint background services finished stopping");
                }
                Ok(Err(join_error)) => {
                    tracing::error!("Background service task panicked: {:?}", join_error);
                    result = Err(Error::Internal);
                }
                Err(_) => {
                    tracing::error!(
                        "Background services did not stop within {:?}; aborting them",
                        STOP_GRACE
                    );
                    supervisor_handle.abort();
                    task_state.supervisor_handle = Some(supervisor_handle);
                    result = Err(Error::Internal);
                }
            }
        }

        if let Err(err) =
            Self::join_or_abort(&mut task_state.keyset_refresh_handle, "Keyset refresh").await
        {
            result = Err(err);
        }

        if let Err(err) =
            Self::join_or_abort(&mut task_state.rotation_handle, "Keyset auto-rotation").await
        {
            result = Err(err);
        }

        if let Err(err) =
            Self::join_or_abort(&mut task_state.keyset_drain_handle, "Keyset drain").await
        {
            result = Err(err);
        }

        // Stopping the supervisor may abort an in-flight payment handler whose
        // dropped melt lease spawns a tracked unlock task. Wait for any such
        // cleanup before letting the caller close the database.
        if tokio::time::timeout(STOP_GRACE, operations.wait_idle())
            .await
            .is_err()
        {
            tracing::error!(
                "{} cleanup operation(s) did not finish within {:?}",
                operations.active(),
                STOP_GRACE
            );
            result = Err(Error::Internal);
        }

        // Stop all payment processors
        if let Err(err) = Self::stop_payment_processors(
            &mut task_state,
            &Self::unique_payment_processors(&processors),
        )
        .await
        {
            result = Err(err);
        }
        task_state.stopping = result.is_err();

        result
    }

    /// Register a long-lived client connection, such as a WebSocket
    ///
    /// The task serving the connection keeps the returned guard and ends
    /// when [`ConnectionGuard::closed`] resolves, which happens when the mint
    /// stops. `stop()` waits for registered connections to end.
    ///
    /// Returns [`Error::ShuttingDown`] once the mint has closed its
    /// connections, until the next `start()`.
    pub fn track_connection(&self) -> Result<ConnectionGuard, Error> {
        self.connections.admit().map(ConnectionGuard::new)
    }

    fn unique_payment_processors(
        processors: &HashMap<PaymentProcessorKey, DynMintPayment>,
    ) -> Vec<(&PaymentProcessorKey, &DynMintPayment)> {
        let mut unique: Vec<(&PaymentProcessorKey, &DynMintPayment)> = Vec::new();
        for (key, processor) in processors {
            if !unique.iter().any(|&(_, seen)| Arc::ptr_eq(seen, processor)) {
                unique.push((key, processor));
            }
        }
        unique
    }

    /// Wait up to [`STOP_GRACE`] for the task in `slot`, named `label` in any
    /// log line.
    ///
    /// A timeout aborts the task and puts the handle back in `slot`, so a later
    /// `stop` retry joins the aborted task instead of leaking it.
    async fn join_or_abort(slot: &mut Option<JoinHandle<()>>, label: &str) -> Result<(), Error> {
        let Some(mut handle) = slot.take() else {
            return Ok(());
        };
        match tokio::time::timeout(STOP_GRACE, &mut handle).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(join_error)) if join_error.is_cancelled() => Ok(()),
            Ok(Err(join_error)) => {
                tracing::error!("{} task panicked: {:?}", label, join_error);
                Err(Error::Internal)
            }
            Err(_) => {
                tracing::error!(
                    "{} task did not stop within {:?}; aborting it",
                    label,
                    STOP_GRACE
                );
                handle.abort();
                *slot = Some(handle);
                Err(Error::Internal)
            }
        }
    }

    /// Stop `processors`, waiting up to [`STOP_GRACE`] for each.
    ///
    /// Each stop runs in its own task, so a stop that outlasts the wait fails
    /// this call without being dropped half way. A processor may bound its
    /// shutdown with a longer limit of its own and clean up when that runs
    /// out; that still happens, in the background.
    async fn stop_payment_processors(
        state: &mut TaskState,
        processors: &[(&PaymentProcessorKey, &DynMintPayment)],
    ) -> Result<(), Error> {
        tracing::info!("Stopping payment processors...");
        let mut result = Ok(());
        for &(key, processor) in processors {
            let stop = state.processor_stops.entry(key.clone()).or_insert_with(|| {
                let processor = Arc::clone(processor);
                tokio::spawn(async move { processor.stop().await })
            });
            match tokio::time::timeout(STOP_GRACE, stop).await {
                Ok(Ok(Ok(()))) => {
                    tracing::debug!("Successfully stopped payment processor for {:?}", key);
                }
                Ok(Ok(Err(e))) => {
                    tracing::error!("Failed to stop payment processor for {:?}: {}", key, e);
                    result = Err(e.into());
                }
                Ok(Err(join_error)) => {
                    tracing::error!(
                        "Payment processor {:?} stop task failed: {}",
                        key,
                        join_error
                    );
                    result = Err(Error::Internal);
                }
                Err(_) => {
                    tracing::error!(
                        "Payment processor {:?} did not stop within {:?}; its stop keeps running in the background",
                        key,
                        STOP_GRACE
                    );
                    result = Err(Error::Internal);
                    continue;
                }
            }
            state.processor_stops.remove(key);
        }
        tracing::info!("Payment processor shutdown completed");
        result
    }

    /// Get all custom payment methods supported by registered payment processors
    ///
    /// This queries all payment processors for their supported custom methods
    /// and returns a deduplicated list.
    pub async fn get_custom_payment_methods(&self) -> Result<Vec<String>, Error> {
        use std::collections::HashSet;
        let mut custom_methods = HashSet::new();
        let mut seen_processors = Vec::new();

        for processor in self.payment_processors.values() {
            // Skip if we've already queried this processor instance
            if seen_processors.iter().any(|p| Arc::ptr_eq(p, processor)) {
                continue;
            }
            seen_processors.push(Arc::clone(processor));

            match processor.get_settings().await {
                Ok(settings) => {
                    for (method, _) in settings.custom {
                        custom_methods.insert(method);
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to get settings from payment processor: {}", e);
                }
            }
        }

        Ok(custom_methods.into_iter().collect())
    }

    /// Get the payment processor for the given unit and payment method
    pub fn get_payment_processor(
        &self,
        unit: CurrencyUnit,
        payment_method: PaymentMethod,
    ) -> Result<DynMintPayment, Error> {
        let key = PaymentProcessorKey::new(unit.clone(), payment_method.clone());
        self.payment_processors.get(&key).cloned().ok_or_else(|| {
            tracing::info!(
                "No payment processor set for pair {}, {}",
                unit,
                payment_method
            );
            Error::UnsupportedUnit
        })
    }

    /// Localstore
    #[inline]
    pub fn localstore(&self) -> DynMintDatabase {
        Arc::clone(&self.localstore)
    }

    /// Get the maximum number of inputs allowed per transaction
    #[inline]
    pub fn max_inputs(&self) -> usize {
        self.max_inputs
    }

    /// Pub Sub manager
    #[inline]
    pub fn pubsub_manager(&self) -> Arc<PubSubManager> {
        Arc::clone(&self.pubsub_manager)
    }

    /// Get mint info
    #[instrument(skip_all)]
    pub async fn mint_info(&self) -> Result<MintInfo, Error> {
        let mint_info = self
            .localstore
            .kv_read(
                CDK_MINT_PRIMARY_NAMESPACE,
                CDK_MINT_CONFIG_SECONDARY_NAMESPACE,
                CDK_MINT_CONFIG_KV_KEY,
            )
            .await?
            .ok_or(Error::CouldNotGetMintInfo)?;

        let mint_info: MintInfo = serde_json::from_slice(&mint_info)?;

        let mut mint_info = if let Some(auth_db) = self.auth_localstore.as_ref() {
            let mut mint_info = mint_info;
            let auth_endpoints = auth_db.get_auth_for_endpoints().await?;

            let mut clear_auth_endpoints: Vec<ProtectedEndpoint> = vec![];
            let mut blind_auth_endpoints: Vec<ProtectedEndpoint> = vec![];

            for (endpoint, auth) in auth_endpoints {
                match auth {
                    Some(AuthRequired::Clear) => {
                        clear_auth_endpoints.push(endpoint);
                    }
                    Some(AuthRequired::Blind) => {
                        blind_auth_endpoints.push(endpoint);
                    }
                    None => (),
                }
            }

            mint_info.nuts.nut21 = mint_info.nuts.nut21.map(|mut a| {
                a.protected_endpoints = clear_auth_endpoints;
                a
            });

            mint_info.nuts.nut22 = mint_info.nuts.nut22.map(|mut a| {
                a.protected_endpoints = blind_auth_endpoints;
                a
            });
            mint_info
        } else {
            mint_info
        };

        // Derived from the running limits rather than stored config, so it cannot drift from what
        // the endpoints actually enforce. One figure for both, so a wallet respecting it trips
        // neither cap.
        mint_info.max_array_length = Some(self.max_inputs.min(self.max_outputs) as u64);

        Ok(mint_info)
    }

    /// Set mint info
    #[instrument(skip_all)]
    pub async fn set_mint_info(&self, mint_info: MintInfo) -> Result<(), Error> {
        tracing::info!("Updating mint info");
        let mint_info_bytes = serde_json::to_vec(&mint_info)?;
        let mut tx = self.localstore.begin_transaction().await?;
        tx.kv_write(
            CDK_MINT_PRIMARY_NAMESPACE,
            CDK_MINT_CONFIG_SECONDARY_NAMESPACE,
            CDK_MINT_CONFIG_KV_KEY,
            &mint_info_bytes,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Set mint info and quote TTL atomically.
    #[instrument(skip_all)]
    pub async fn set_mint_info_and_quote_ttl(
        &self,
        mint_info: MintInfo,
        quote_ttl: QuoteTTL,
    ) -> Result<(), Error> {
        tracing::info!("Updating mint info and quote TTL");
        let mint_info_bytes = serde_json::to_vec(&mint_info)?;
        let quote_ttl_bytes = serde_json::to_vec(&quote_ttl)?;
        let mut tx = self.localstore.begin_transaction().await?;
        tx.kv_write(
            CDK_MINT_PRIMARY_NAMESPACE,
            CDK_MINT_CONFIG_SECONDARY_NAMESPACE,
            CDK_MINT_CONFIG_KV_KEY,
            &mint_info_bytes,
        )
        .await?;
        tx.kv_write(
            CDK_MINT_PRIMARY_NAMESPACE,
            CDK_MINT_CONFIG_SECONDARY_NAMESPACE,
            CDK_MINT_QUOTE_TTL_KV_KEY,
            &quote_ttl_bytes,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Get quote ttl
    #[instrument(skip_all)]
    pub async fn quote_ttl(&self) -> Result<QuoteTTL, Error> {
        let quote_ttl_bytes = self
            .localstore
            .kv_read(
                CDK_MINT_PRIMARY_NAMESPACE,
                CDK_MINT_CONFIG_SECONDARY_NAMESPACE,
                CDK_MINT_QUOTE_TTL_KV_KEY,
            )
            .await?;

        match quote_ttl_bytes {
            Some(bytes) => {
                let quote_ttl: QuoteTTL = serde_json::from_slice(&bytes)?;
                Ok(quote_ttl)
            }
            None => {
                // Return default if not found
                Ok(QuoteTTL::default())
            }
        }
    }

    /// Set quote ttl
    #[instrument(skip_all)]
    pub async fn set_quote_ttl(&self, quote_ttl: QuoteTTL) -> Result<(), Error> {
        let quote_ttl_bytes = serde_json::to_vec(&quote_ttl)?;
        let mut tx = self.localstore.begin_transaction().await?;
        tx.kv_write(
            CDK_MINT_PRIMARY_NAMESPACE,
            CDK_MINT_CONFIG_SECONDARY_NAMESPACE,
            CDK_MINT_QUOTE_TTL_KV_KEY,
            &quote_ttl_bytes,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// For each backend starts a task that waits for any invoice to be paid
    /// Once invoice is paid mint quote status is updated
    /// Returns true if a QuoteTTL is persisted in the database. This is used to avoid overwriting
    /// explicit configuration with defaults when the TTL has already been set by an operator.
    #[instrument(skip_all)]
    pub async fn quote_ttl_is_persisted(&self) -> Result<bool, Error> {
        let quote_ttl_bytes = self
            .localstore
            .kv_read(
                CDK_MINT_PRIMARY_NAMESPACE,
                CDK_MINT_CONFIG_SECONDARY_NAMESPACE,
                CDK_MINT_QUOTE_TTL_KV_KEY,
            )
            .await?;

        Ok(quote_ttl_bytes.is_some())
    }

    #[instrument(skip_all)]
    async fn wait_for_paid_invoices(
        mint: Arc<Mint>,
        payment_processors: &HashMap<PaymentProcessorKey, DynMintPayment>,
        localstore: DynMintDatabase,
        pubsub_manager: Arc<PubSubManager>,
        shutdown: CancellationToken,
    ) -> Result<(), Error> {
        let mut join_set = JoinSet::new();

        // Group processors by unique instance (using Arc pointer equality)
        let mut seen_processors = Vec::new();
        for (key, processor) in payment_processors {
            // Skip if processor is already active
            if processor.is_payment_event_stream_active() {
                continue;
            }

            // Skip if we've already spawned a task for this processor instance
            if seen_processors.iter().any(|p| Arc::ptr_eq(p, processor)) {
                continue;
            }

            seen_processors.push(Arc::clone(processor));

            tracing::info!("Starting payment wait task for {:?}", key);

            // Clone for the spawned task
            let name = format!("payment processor {:?} {:?}", key.method, key.unit);
            let mint = Arc::clone(&mint);
            let processor = Arc::clone(processor);
            let localstore = Arc::clone(&localstore);
            let pubsub_manager = Arc::clone(&pubsub_manager);
            let shutdown = shutdown.clone();

            join_set.spawn(async move {
                let result = Self::wait_for_processor_payments(
                    name,
                    mint,
                    processor,
                    localstore,
                    pubsub_manager,
                    shutdown,
                )
                .await;

                if let Err(e) = result {
                    tracing::error!("Payment processor task failed: {:?}", e);
                }
            });
        }

        // If no payment processors, just wait for shutdown
        if join_set.is_empty() {
            shutdown.cancelled().await;
        } else {
            // Wait for shutdown or all tasks to complete
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => {
                        tracing::info!("Shutting down payment processors");
                        break;
                    }
                    Some(result) = join_set.join_next() => {
                        if let Err(e) = result {
                            tracing::warn!("Task panicked: {:?}", e);
                        }
                    }
                    else => break, // All tasks completed
                }
            }
        }

        // Wait for each processor supervisor to finish `on_shutdown` and join
        // its retry scheduler (including dropping any active melt leases)
        // rather than aborting them prematurely.
        while let Some(result) = join_set.join_next().await {
            if let Err(e) = result {
                tracing::warn!("Task panicked: {:?}", e);
            }
        }
        Ok(())
    }

    /// Handles payment waiting for a single processor
    #[instrument(skip_all)]
    async fn wait_for_processor_payments(
        name: String,
        mint: Arc<Mint>,
        processor: DynMintPayment,
        localstore: DynMintDatabase,
        pubsub_manager: Arc<PubSubManager>,
        shutdown: CancellationToken,
    ) -> Result<(), Error> {
        let mut waiter = PaymentWaiter {
            name,
            processor,
            localstore,
            pubsub_manager,
            melt_retries: melt_events::MeltEventRetries::new(mint, shutdown.clone()),
            shutdown: shutdown.clone(),
        };
        // `supervise` owns the reconnect/backoff/shutdown loop and runs
        // `on_shutdown` (cancelling the backend stream and joining the retry
        // scheduler) on the way out.
        waiter.supervise(shutdown.cancelled_owned()).await;
        Ok(())
    }

    /// Handle payment notification without needing full Mint instance
    /// This is a helper function that can be called with just the required components
    #[instrument(skip_all)]
    async fn handle_payment_notification(
        localstore: &DynMintDatabase,
        pubsub_manager: &Arc<PubSubManager>,
        wait_payment_response: WaitPaymentResponse,
    ) -> Result<(), Error> {
        if wait_payment_response.payment_amount.value() == 0 {
            tracing::warn!(
                "Received payment response with 0 amount with payment id {}.",
                wait_payment_response.payment_id
            );
            return Err(Error::AmountUndefined);
        }

        let mut tx = localstore.begin_transaction().await?;

        let should_notify = if let Ok(Some(mut mint_quote)) = tx
            .get_mint_quote_by_request_lookup_id(&wait_payment_response.payment_identifier)
            .await
        {
            let previous_state = mint_quote.state();
            let notify =
                Self::handle_mint_quote_payment(&mut tx, &mut mint_quote, wait_payment_response)
                    .await?;
            if notify {
                Some((mint_quote.clone(), mint_quote.amount_paid(), previous_state))
            } else {
                None
            }
        } else {
            tracing::warn!(
                "Could not get request for request lookup id {:?}",
                wait_payment_response.payment_identifier
            );
            None
        };

        tx.commit().await?;

        // Publish notification AFTER transaction commits so subscribers
        // see the committed state when they query.
        if let Some((quote, amount_paid, previous_state)) = should_notify {
            tracing::info!(
                quote_id = %quote.id,
                method = %quote.payment_method,
                unit = %quote.unit,
                request_lookup_id = %quote.request_lookup_id,
                previous_state = %previous_state,
                new_state = %quote.state(),
                amount_paid = %amount_paid,
                amount_issued = %quote.amount_issued(),
                amount_mintable = %quote.amount_mintable(),
                "mint quote payment notification committed",
            );
            pubsub_manager.mint_quote_payment(&quote, amount_paid);
        }

        Ok(())
    }

    /// Handle payment for a specific mint quote (extracted from pay_mint_quote)
    ///
    /// Returns `true` if a payment was recorded and a pubsub notification should
    /// be published **after** the enclosing transaction commits.
    #[instrument(skip_all)]
    async fn handle_mint_quote_payment(
        tx: &mut Box<dyn database::MintTransaction<database::Error> + Send + Sync>,
        mint_quote: &mut Acquired<MintQuote>,
        wait_payment_response: WaitPaymentResponse,
    ) -> Result<bool, Error> {
        tracing::debug!(
            "Received payment notification of {} {:?} for mint quote {} with payment id {}",
            wait_payment_response.payment_amount,
            wait_payment_response.unit(),
            mint_quote.id,
            wait_payment_response.payment_id.to_string()
        );

        let quote_state = mint_quote.state();
        if !mint_quote
            .payment_ids()
            .contains(&&wait_payment_response.payment_id)
        {
            if mint_quote.payment_method.is_bolt11()
                && (quote_state == MintQuoteState::Issued || quote_state == MintQuoteState::Paid)
            {
                tracing::debug!("Received payment notification for already issued quote.");
            } else {
                let payment_amount_quote_unit: Amount<CurrencyUnit> = wait_payment_response
                    .payment_amount
                    .convert_to(&mint_quote.unit)?;

                if payment_amount_quote_unit.value() == 0 {
                    tracing::error!("Zero amount payments should not be recorded.");
                    return Err(Error::AmountUndefined);
                }

                tracing::debug!(
                    "Payment received amount in quote unit {} {}",
                    mint_quote.unit,
                    payment_amount_quote_unit
                );

                match mint_quote.add_payment(
                    payment_amount_quote_unit,
                    wait_payment_response.payment_id.clone(),
                    None,
                ) {
                    Ok(()) => {
                        tx.update_mint_quote(mint_quote).await?;
                        return Ok(true);
                    }
                    Err(Error::DuplicatePaymentId) => {
                        tracing::debug!(
                            "Payment ID {} already processed (caught race condition)",
                            wait_payment_response.payment_id
                        );
                        // This is fine - another concurrent request already processed this payment
                    }
                    Err(e) => return Err(e),
                }
            }
        } else {
            tracing::debug!("Received payment notification for already seen payment.");
        }

        Ok(false)
    }

    /// Fee required for proof set
    #[instrument(skip_all)]
    pub async fn get_proofs_fee(
        &self,
        proofs: &Proofs,
    ) -> Result<crate::fees::ProofsFeeBreakdown, Error> {
        let mut proofs_per_keyset = HashMap::new();
        let mut fee_per_keyset = HashMap::new();

        for proof in proofs {
            if let std::collections::hash_map::Entry::Vacant(e) =
                fee_per_keyset.entry(proof.keyset_id)
            {
                let mint_keyset_info = self
                    .get_keyset_info(&proof.keyset_id)
                    .ok_or(Error::UnknownKeySet)?;
                e.insert(mint_keyset_info.input_fee_ppk);
            }

            proofs_per_keyset
                .entry(proof.keyset_id)
                .and_modify(|count| *count += 1)
                .or_insert(1);
        }

        let fee_breakdown = calculate_fee(&proofs_per_keyset, &fee_per_keyset)?;

        Ok(fee_breakdown)
    }

    /// Get active keysets
    pub fn get_active_keysets(&self) -> HashMap<CurrencyUnit, Id> {
        self.keysets
            .load()
            .iter()
            .filter_map(|keyset| {
                if keyset.active {
                    Some((keyset.unit.clone(), keyset.id))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Get keyset info
    pub fn get_keyset_info(&self, id: &Id) -> Option<MintKeySetInfo> {
        self.keysets
            .load()
            .iter()
            .filter_map(|keyset| {
                if keyset.id == *id {
                    Some(keyset.into())
                } else {
                    None
                }
            })
            .next()
    }

    /// Blind Sign
    ///
    /// Pass [`Admission::Bounded`] when nothing has been reserved yet, so an
    /// overloaded signatory may refuse with [`Error::Busy`] and the client can
    /// retry, and [`Admission::Unbounded`] when signing follows a state change
    /// that a refusal would have to unwind.
    #[tracing::instrument(skip_all)]
    pub async fn blind_sign(
        &self,
        blinded_message: Vec<BlindedMessage>,
        admission: Admission,
    ) -> Result<Vec<BlindSignature>, Error> {
        #[cfg(test)]
        {
            if crate::test_helpers::mint::should_fail_in_test() {
                return Err(Error::SignatureMissingOrInvalid);
            }
        }

        #[cfg(feature = "prometheus")]
        let metrics = MintMetricGuard::new("blind_sign");

        let result = self.signatory.blind_sign(blinded_message, admission).await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Verify [`Proof`] meets conditions and is signed
    #[tracing::instrument(skip_all)]
    pub async fn verify_proofs(&self, proofs: Proofs) -> Result<(), Error> {
        // This ignore P2PK and HTLC, as all NUT-10 spending conditions are
        // checked elsewhere.
        #[cfg(feature = "prometheus")]
        let metrics = MintMetricGuard::new("verify_proofs");

        let result = self.signatory.verify_proofs(proofs).await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Restore
    ///
    /// Signatures are returned for every known blinded secret, expired keysets
    /// included, so a recovering wallet can still account for what it was
    /// issued. DLEQ proofs are rebuilt here. An overloaded signatory fails with
    /// [`Error::Busy`] so the caller can retry, and a stored signature that
    /// fails validation is rejected; if the signatory or its keys are otherwise
    /// unavailable, the stored signatures are returned without DLEQ proofs.
    #[instrument(skip_all)]
    pub async fn restore(&self, request: RestoreRequest) -> Result<RestoreResponse, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = MintMetricGuard::new("restore");

        let result = async {
            let blinded_messages = request.outputs;

            let output_len = blinded_messages.len();

            if output_len == 0 {
                return Ok(RestoreResponse {
                    outputs: Vec::new(),
                    signatures: Vec::new(),
                });
            }

            // Bound the request before doing any DB work
            if output_len > self.max_outputs {
                tracing::warn!(
                    "Restore request exceeds max outputs limit: {} > {}",
                    output_len,
                    self.max_outputs
                );
                return Err(Error::MaxOutputsExceeded {
                    actual: output_len,
                    max: self.max_outputs,
                });
            }

            let blinded_secrets: Vec<PublicKey> =
                blinded_messages.iter().map(|b| b.blinded_secret).collect();

            let blinded_signatures = self
                .localstore
                .get_blind_signatures(&blinded_secrets)
                .await?;
            if blinded_signatures.len() != output_len {
                return Err(Error::Internal);
            }

            let mut outputs = Vec::with_capacity(output_len);
            let mut dleq_args = Vec::with_capacity(output_len);

            for (blinded_message, blinded_signature) in
                blinded_messages.into_iter().zip(blinded_signatures)
            {
                if let Some(blinded_signature) = blinded_signature {
                    dleq_args.push(ReconstructDleqArguments {
                        blind_signature: blinded_signature,
                        blind_secret: blinded_message.blinded_secret,
                    });
                    outputs.push(blinded_message);
                }
            }

            let signatures = if dleq_args.is_empty() {
                Vec::new()
            } else {
                let fallback: Vec<BlindSignature> = dleq_args
                    .iter()
                    .map(|a| a.blind_signature.clone())
                    .collect();

                match self.signatory.reconstruct_dleq(dleq_args).await {
                    Ok(signatures) => signatures,
                    // Restore only reads, so the client retries rather than
                    // get signatures without DLEQ proofs.
                    Err(Error::Busy) => return Err(Error::Busy),
                    Err(Error::SignatureMissingOrInvalid) => {
                        tracing::error!(
                            "Stored signature failed DLEQ reconstruction during restore"
                        );
                        return Err(Error::SignatureMissingOrInvalid);
                    }
                    Err(err) => {
                        tracing::warn!("Failed to reconstruct DLEQ proofs on restore: {err}");
                        fallback
                    }
                }
            };

            Ok(RestoreResponse {
                outputs,
                signatures,
            })
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Get the total amount issed by keyset
    #[instrument(skip_all)]
    pub async fn total_issued(&self) -> Result<HashMap<Id, Amount>, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = MintMetricGuard::new("total_issued");

        let result = async {
            let mut total_issued = self.localstore.get_total_issued().await?;
            for keyset in self.keysets().keysets {
                total_issued.entry(keyset.id).or_default();
            }
            Ok(total_issued)
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Total redeemed for keyset
    #[instrument(skip_all)]
    pub async fn total_redeemed(&self) -> Result<HashMap<Id, Amount>, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = MintMetricGuard::new("total_redeemed");

        let result = async {
            let mut total_redeemed = self.localstore.get_total_redeemed().await?;
            for keyset in self.keysets().keysets {
                total_redeemed.entry(keyset.id).or_default();
            }
            Ok(total_redeemed)
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }
}

#[cfg(test)]
mod tests {

    use std::str::FromStr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use cdk_common::melt::MeltQuoteRequest;
    use cdk_common::mint::{OperationKind, SagaStateEnum};
    use cdk_common::nut00::KnownMethod;
    use cdk_common::nuts::MeltQuoteBolt11Request;
    use cdk_common::payment::{self, MakePaymentResponse, MintPayment, PaymentIdentifier};
    use cdk_common::PaymentMethod;
    use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription};
    use cdk_signatory::db_signatory::DbSignatory;
    use cdk_signatory::signatory::{RotateKeyArguments, SignatoryKeysets};
    use cdk_sqlite::mint::memory::new_with_state;
    use tokio::sync::{watch, Notify};

    use super::*;
    use crate::mint::melt::melt_saga::{MeltSaga, PaymentOutcome};
    use crate::test_helpers::mint::{
        create_test_blinded_messages, create_test_mint, mint_test_proofs,
    };

    #[derive(Default)]
    struct MintConfig<'a> {
        active_keysets: HashMap<CurrencyUnit, Id>,
        keysets: Vec<MintKeySetInfo>,
        mint_quotes: Vec<MintQuote>,
        melt_quotes: Vec<MeltQuote>,
        pending_proofs: Proofs,
        spent_proofs: Proofs,
        seed: &'a [u8],
        mint_info: MintInfo,
        supported_units: HashMap<CurrencyUnit, (u64, Vec<u64>)>,
        payment_processors: HashMap<PaymentProcessorKey, DynMintPayment>,
    }

    /// A stand-in for the in-memory signatory whose keyset subscription is
    /// driven by the test. Injected snapshots are delivered verbatim through
    /// `subscribe_keysets`, so the mint's drain task can be exercised in
    /// isolation from `DbSignatory`'s rotation logic.
    pub struct MockSignatory {
        updates: watch::Sender<SignatoryKeysets>,
        reconstruct_error: Option<fn() -> Error>,
        pub(super) signing_requests:
            Option<tokio::sync::mpsc::UnboundedSender<(Vec<BlindedMessage>, Admission)>>,
    }

    impl MockSignatory {
        pub fn new(initial: SignatoryKeysets) -> Self {
            let (updates, _) = watch::channel(initial);
            Self {
                updates,
                reconstruct_error: None,
                signing_requests: None,
            }
        }

        /// Inject a new keyset snapshot through the subscription.
        fn push(&self, keysets: SignatoryKeysets) {
            self.updates.send_replace(keysets);
        }
    }

    #[async_trait::async_trait]
    impl Signatory for MockSignatory {
        fn name(&self) -> String {
            "mock".to_string()
        }

        async fn blind_sign(
            &self,
            blinded_messages: Vec<BlindedMessage>,
            admission: Admission,
        ) -> Result<Vec<BlindSignature>, Error> {
            if let Some(requests) = &self.signing_requests {
                requests.send((blinded_messages, admission)).unwrap();
                return Err(Error::Busy);
            }
            Err(Error::Custom("unsupported in mock".to_string()))
        }

        async fn verify_proofs(&self, _proofs: Vec<cdk_common::Proof>) -> Result<(), Error> {
            Err(Error::Custom("unsupported in mock".to_string()))
        }

        async fn keysets(&self) -> Result<SignatoryKeysets, Error> {
            Ok(self.updates.borrow().clone())
        }

        async fn subscribe_keysets(&self) -> Result<watch::Receiver<SignatoryKeysets>, Error> {
            Ok(self.updates.subscribe())
        }

        async fn rotate_keyset(&self, _args: RotateKeyArguments) -> Result<SignatoryKeySet, Error> {
            Err(Error::Custom("unsupported in mock".to_string()))
        }

        async fn reconstruct_dleq(
            &self,
            args: Vec<ReconstructDleqArguments>,
        ) -> Result<Vec<BlindSignature>, Error> {
            match self.reconstruct_error {
                Some(error) => Err(error()),
                None => Ok(args.into_iter().map(|a| a.blind_signature).collect()),
            }
        }
    }

    /// Produce a sequence of valid, distinct keyset snapshots by rotating a real
    /// `DbSignatory` `count` times and reading the full set after each rotation.
    /// Each rotation makes a new active Sat keyset, so the snapshots differ.
    pub async fn rotated_snapshots(count: usize) -> Vec<SignatoryKeysets> {
        let store = Arc::new(
            cdk_sqlite::mint::memory::empty()
                .await
                .expect("in-memory db"),
        );
        let signatory = DbSignatory::new(
            store,
            b"mock-signatory-seed",
            Default::default(),
            Default::default(),
        )
        .await
        .expect("DbSignatory::new");

        let amounts = vec![1, 2, 4, 8];
        let mut snapshots = Vec::with_capacity(count);
        for _ in 0..count {
            signatory
                .rotate_keyset(RotateKeyArguments {
                    unit: CurrencyUnit::Sat,
                    amounts: amounts.clone(),
                    input_fee_ppk: 0,
                    keyset_id_type: cdk_common::nut02::KeySetVersion::Version00,
                    final_expiry: None,
                })
                .await
                .expect("rotate_keyset");
            snapshots.push(signatory.keysets().await.expect("keysets"));
        }
        snapshots
    }

    /// The id of the active Sat keyset in a snapshot.
    fn active_sat_id(snapshot: &SignatoryKeysets) -> Id {
        snapshot
            .keysets
            .iter()
            .find(|k| k.active && k.unit == CurrencyUnit::Sat)
            .expect("snapshot should have an active Sat keyset")
            .id
    }

    /// Build a mint around an arbitrary signatory, with a fresh empty store.
    async fn create_mint_with_signatory(signatory: Arc<dyn Signatory + Send + Sync>) -> Arc<Mint> {
        let localstore = Arc::new(
            new_with_state(
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                MintInfo::default(),
            )
            .await
            .unwrap(),
        );

        Mint::new(
            MintInfo::default(),
            signatory,
            localstore,
            HashMap::new(),
            1000,
            1000,
        )
        .await
        .map(Arc::new)
        .unwrap()
    }

    /// Auto-rotation follows the lifecycle of the other background tasks:
    /// `start()` spawns it, `stop()` halts it, and a later `start()` spawns it
    /// again.
    #[tokio::test]
    async fn auto_rotation_follows_mint_lifecycle() {
        let localstore = Arc::new(
            new_with_state(
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                MintInfo::default(),
            )
            .await
            .unwrap(),
        );
        let keystore = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());

        // An interval of one second: the loop polls every second, because the
        // cadence is min(interval, MAX_TICK_INTERVAL). The loop then rotates
        // the keyset from the build at an age of one second. The timeout of 5s
        // below gives a margin, because `valid_from` has a granularity of one
        // second.
        let mut builder = MintBuilder::new(localstore)
            .with_keyset_rotation_interval(Some(Duration::from_secs(1)));
        builder
            .configure_unit(
                CurrencyUnit::Sat,
                UnitConfig {
                    amounts: vec![1, 2, 4, 8],
                    input_fee_ppk: 0,
                },
            )
            .unwrap();
        let mint = builder
            .build_with_seed(keystore, b"auto-rotation-lifecycle-seed")
            .await
            .unwrap();

        assert!(mint.task_state.lock().await.rotation_handle.is_none());

        mint.start().await.expect("mint should start");
        assert!(
            mint.task_state.lock().await.rotation_handle.is_some(),
            "start() should have spawned the rotation loop"
        );

        // Read rotation from the signatory, not from the mint's drained view:
        // the test must measure the producer, not the consumer.
        let initial = mint.signatory.keysets().await.unwrap().keysets.len();
        tokio::time::timeout(Duration::from_secs(5), async {
            while mint.signatory.keysets().await.unwrap().keysets.len() == initial {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("auto-rotation should grow the keyset set before stop");

        mint.stop().await.expect("mint should stop");
        assert!(
            mint.task_state.lock().await.rotation_handle.is_none(),
            "stop() must halt embedded auto-rotation"
        );

        mint.start().await.expect("mint should start again");
        assert!(
            mint.task_state.lock().await.rotation_handle.is_some(),
            "a restart spawns the rotation loop again"
        );
        mint.stop().await.expect("mint should stop again");
    }

    /// A zero interval is the documented off value in the mintd configuration,
    /// in the README and in the signatory CLI.
    #[tokio::test]
    async fn zero_interval_disables_auto_rotation() {
        let localstore = Arc::new(
            new_with_state(
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                MintInfo::default(),
            )
            .await
            .unwrap(),
        );
        let keystore = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());

        let mut builder =
            MintBuilder::new(localstore).with_keyset_rotation_interval(Some(Duration::ZERO));
        builder
            .configure_unit(
                CurrencyUnit::Sat,
                UnitConfig {
                    amounts: vec![1, 2, 4, 8],
                    input_fee_ppk: 0,
                },
            )
            .unwrap();
        let mint = builder
            .build_with_seed(keystore, b"zero-interval-seed")
            .await
            .unwrap();

        mint.start().await.expect("mint should start");
        assert!(
            mint.task_state.lock().await.rotation_handle.is_none(),
            "start() must not spawn rotation when it is disabled"
        );

        mint.stop().await.expect("mint should stop");
    }

    #[tokio::test]
    async fn mock_injection_updates_mint_keysets() {
        let snaps = rotated_snapshots(2).await;
        let next = snaps[1].clone();
        let new_id = active_sat_id(&next);

        let mock = Arc::new(MockSignatory::new(snaps[0].clone()));
        let mint = create_mint_with_signatory(mock.clone()).await;
        mint.start().await.expect("mint should start");

        let before: Vec<Id> = mint.keysets.load().iter().map(|k| k.id).collect();
        assert!(
            !before.contains(&new_id),
            "injected keyset id must not exist before injection"
        );

        // Inject a new snapshot straight through the subscription.
        mock.push(next);

        let applied = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if mint.keysets.load().iter().any(|k| k.id == new_id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        assert!(
            applied.is_ok(),
            "injected keyset did not reach the mint in time"
        );

        mint.stop().await.expect("mint should stop");
    }

    #[tokio::test]
    async fn mock_injection_latest_wins() {
        let snaps = rotated_snapshots(3).await;
        let b = snaps[1].clone();
        let c = snaps[2].clone();
        let c_id = active_sat_id(&c);
        let c_len = c.keysets.len();

        let mock = Arc::new(MockSignatory::new(snaps[0].clone()));
        let mint = create_mint_with_signatory(mock.clone()).await;
        mint.start().await.expect("mint should start");

        // Two injections back-to-back: the watch keeps only the latest, so the
        // mint must settle on C even if B is never observed.
        mock.push(b);
        mock.push(c);

        let converged = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if mint.keysets.load().iter().any(|k| k.id == c_id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        assert!(
            converged.is_ok(),
            "mint did not converge to the latest snapshot"
        );
        assert_eq!(
            mint.keysets.load().len(),
            c_len,
            "mint should settle on the latest snapshot, not an earlier one"
        );

        mint.stop().await.expect("mint should stop");
    }

    #[tokio::test]
    async fn empty_snapshot_is_ignored() {
        let snaps = rotated_snapshots(2).await;
        let seed = snaps[0].clone();
        let next = snaps[1].clone();
        let next_id = active_sat_id(&next);
        let seed_pubkey = seed.pubkey;
        let seed_ids: Vec<Id> = seed.keysets.iter().map(|k| k.id).collect();

        let mock = Arc::new(MockSignatory::new(seed));
        let mint = create_mint_with_signatory(mock.clone()).await;
        mint.start().await.expect("mint should start");

        // An empty snapshot must be dropped by the drain guard: the mint
        // keysets stay untouched.
        mock.push(SignatoryKeysets {
            pubkey: seed_pubkey,
            keysets: vec![],
        });
        // Give the drain task time to observe and discard the empty snapshot.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let current: Vec<Id> = mint.keysets.load().iter().map(|k| k.id).collect();
        assert_eq!(
            current, seed_ids,
            "empty snapshot must not change the mint keysets"
        );

        // A valid snapshot after the empty one still propagates: the guard must
        // not wedge the drain loop.
        mock.push(next);
        let applied = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if mint.keysets.load().iter().any(|k| k.id == next_id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            applied.is_ok(),
            "valid snapshot after an empty one should still propagate"
        );

        mint.stop().await.expect("mint should stop");
    }

    /// A mint may boot before any active keyset exists (for example a remote
    /// signatory still connecting). Construction and `start()` must succeed
    /// rather than failing with `NoActiveKeyset`, and keysets that arrive later
    /// over the subscription must install without a restart.
    #[tokio::test]
    async fn mint_starts_without_active_keysets_then_installs_them() {
        // A snapshot to install later; reuse its pubkey for the empty bootstrap
        // snapshot so both carry the same signatory identity.
        let snap = rotated_snapshots(1).await.remove(0);
        let new_id = active_sat_id(&snap);

        // Bootstrap from a snapshot with no keysets at all. This used to return
        // Error::NoActiveKeyset from the constructor.
        let mock = Arc::new(MockSignatory::new(SignatoryKeysets {
            pubkey: snap.pubkey,
            keysets: vec![],
        }));
        let mint = create_mint_with_signatory(mock.clone()).await;
        mint.start()
            .await
            .expect("mint should start with no active keysets");

        assert!(
            mint.keysets.load().is_empty(),
            "no keysets should be present before any arrive"
        );

        // Keysets arriving over the subscription install without a restart.
        mock.push(snap);
        let applied = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if mint
                    .keysets
                    .load()
                    .iter()
                    .any(|k| k.id == new_id && k.active)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            applied.is_ok(),
            "keysets that arrive after an empty start should install"
        );

        mint.stop().await.expect("mint should stop");
    }

    /// Regression test for the bootstrap/subscribe race: a rotation that lands
    /// between mint construction and `start()` must still reach the mint.
    ///
    /// The subscription is now both the bootstrap and the update source, so the
    /// snapshot pushed in that window is delivered by the drain task's first
    /// `changed()`. Under the old two-phase bootstrap (unary `keysets()` in the
    /// constructor, `subscribe_keysets()` later in `start()`) this snapshot was
    /// silently skipped until the next rotation, and this test would time out.
    #[tokio::test]
    async fn rotation_between_construction_and_start_is_not_missed() {
        let snaps = rotated_snapshots(2).await;
        let next = snaps[1].clone();
        let new_id = active_sat_id(&next);

        let mock = Arc::new(MockSignatory::new(snaps[0].clone()));
        let mint = create_mint_with_signatory(mock.clone()).await;

        // The mint bootstrapped snapshot A. Rotate to B *before* start() spawns
        // the drain task: this is exactly the window the old bootstrap missed.
        assert!(
            !mint.keysets.load().iter().any(|k| k.id == new_id),
            "bootstrapped snapshot must not already contain the rotated keyset"
        );
        mock.push(next);

        mint.start().await.expect("mint should start");

        // No push after start(): the mint must converge to B purely from the
        // snapshot that landed in the construction-to-start window.
        let applied = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if mint.keysets.load().iter().any(|k| k.id == new_id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        assert!(
            applied.is_ok(),
            "snapshot pushed before start() did not reach the mint"
        );

        mint.stop().await.expect("mint should stop");
    }

    /// A restart after `stop()` re-subscribes (the retained receiver was
    /// consumed by the first `start()`) and must catch up on any snapshot that
    /// landed while the drain task was stopped.
    #[tokio::test]
    async fn restart_catches_up_on_missed_rotation() {
        let snaps = rotated_snapshots(2).await;
        let next = snaps[1].clone();
        let new_id = active_sat_id(&next);

        let mock = Arc::new(MockSignatory::new(snaps[0].clone()));
        let mint = create_mint_with_signatory(mock.clone()).await;

        mint.start().await.expect("mint should start");
        mint.stop().await.expect("mint should stop");

        // Rotate while stopped: the drain task is gone, so the ArcSwap is stale.
        mock.push(next);

        mint.start().await.expect("mint should restart");

        let applied = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if mint.keysets.load().iter().any(|k| k.id == new_id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        assert!(
            applied.is_ok(),
            "restart did not catch up on the snapshot pushed while stopped"
        );

        mint.stop().await.expect("mint should stop");
    }

    /// A single armed pause point for a `GatedSignatory::keysets` call.
    struct Gate {
        reached: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    }

    /// Wraps a real `DbSignatory`, delegating every call, but lets a test hold a
    /// single `keysets()` call open: it reads the current snapshot, signals the
    /// test, then blocks until released and returns the snapshot it read. This
    /// reproduces the window where `Mint::rotate_keyset` has read a snapshot but
    /// not yet stored it while another rotation lands, which without the shared
    /// store lock let a stale write clobber a newer one in the keyset ArcSwap.
    struct GatedSignatory {
        inner: Arc<DbSignatory>,
        gate: Mutex<Option<Gate>>,
    }

    impl GatedSignatory {
        fn new(inner: Arc<DbSignatory>) -> Self {
            Self {
                inner,
                gate: Mutex::new(None),
            }
        }

        /// Arm the next `keysets()` call to pause. Returns a receiver that fires
        /// once the call has read its snapshot, and a sender that releases it.
        async fn arm(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            *self.gate.lock().await = Some(Gate {
                reached: reached_tx,
                release: release_rx,
            });
            (reached_rx, release_tx)
        }
    }

    #[async_trait::async_trait]
    impl Signatory for GatedSignatory {
        fn name(&self) -> String {
            self.inner.name()
        }

        async fn blind_sign(
            &self,
            blinded_messages: Vec<BlindedMessage>,
            admission: Admission,
        ) -> Result<Vec<BlindSignature>, Error> {
            self.inner.blind_sign(blinded_messages, admission).await
        }

        async fn verify_proofs(&self, proofs: Vec<cdk_common::Proof>) -> Result<(), Error> {
            self.inner.verify_proofs(proofs).await
        }

        async fn keysets(&self) -> Result<SignatoryKeysets, Error> {
            let snapshot = self.inner.keysets().await?;
            let gate = self.gate.lock().await.take();
            if let Some(gate) = gate {
                let _ = gate.reached.send(());
                let _ = gate.release.await;
            }
            Ok(snapshot)
        }

        async fn subscribe_keysets(&self) -> Result<watch::Receiver<SignatoryKeysets>, Error> {
            self.inner.subscribe_keysets().await
        }

        async fn rotate_keyset(&self, args: RotateKeyArguments) -> Result<SignatoryKeySet, Error> {
            self.inner.rotate_keyset(args).await
        }

        async fn reconstruct_dleq(
            &self,
            args: Vec<ReconstructDleqArguments>,
        ) -> Result<Vec<BlindSignature>, Error> {
            self.inner.reconstruct_dleq(args).await
        }
    }

    /// Regression test for the two-writer keyset race. A mint-initiated rotation
    /// reads the signatory snapshot and then stores it, while the subscription
    /// drain task also stores every published snapshot. If a newer rotation is
    /// drained between the mint rotation's read and its store, the stale store
    /// must not clobber the newer snapshot.
    ///
    /// The gate holds the mint rotation's `keysets()` read open while an
    /// out-of-band rotation on another unit lands and is drained. When the
    /// rotation resumes and stores its now-stale read, the shared store lock
    /// serializes it with the drain so the newest snapshot still wins. Without
    /// the lock the stale store sticks and this test times out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rotate_store_does_not_clobber_newer_drained_snapshot() {
        let amounts: Vec<u64> = (0..4).map(|i| 2u64.pow(i)).collect();
        let mut supported_units = HashMap::new();
        supported_units.insert(CurrencyUnit::Sat, (0u64, amounts.clone()));
        supported_units.insert(CurrencyUnit::Msat, (0u64, amounts.clone()));

        let store = Arc::new(
            cdk_sqlite::mint::memory::empty()
                .await
                .expect("in-memory db"),
        );
        let inner = Arc::new(
            DbSignatory::new(
                store,
                b"gated-signatory-seed",
                supported_units.clone(),
                Default::default(),
            )
            .await
            .expect("DbSignatory::new"),
        );
        // Seed an active keyset for each unit.
        for (unit, (fee, amts)) in &supported_units {
            inner
                .rotate_keyset(RotateKeyArguments {
                    unit: unit.clone(),
                    amounts: amts.clone(),
                    input_fee_ppk: *fee,
                    keyset_id_type: cdk_common::nut02::KeySetVersion::Version00,
                    final_expiry: None,
                })
                .await
                .expect("seed rotate");
        }

        let gated = Arc::new(GatedSignatory::new(inner));
        let mint = create_mint_with_signatory(gated.clone()).await;
        mint.start().await.expect("mint should start");

        // Arm the gate, then start a mint-initiated Sat rotation. It commits the
        // new Sat keyset, then reads a snapshot that still predates the Msat
        // rotation below, and blocks before storing it.
        let (reached, release) = gated.arm().await;
        let mint_c = mint.clone();
        let amts = amounts.clone();
        let rotate = tokio::spawn(async move {
            mint_c
                .rotate_keyset(CurrencyUnit::Sat, amts, 0, true, None)
                .await
        });

        // Wait until the rotation has read its soon-to-be-stale snapshot.
        reached.await.expect("rotation reached the gate");

        // Land an out-of-band Msat rotation; the drain applies the newer
        // snapshot while the mint rotation is still parked at the gate.
        let rotated_msat = mint
            .signatory
            .rotate_keyset(RotateKeyArguments {
                unit: CurrencyUnit::Msat,
                amounts: amounts.clone(),
                input_fee_ppk: 0,
                keyset_id_type: cdk_common::nut02::KeySetVersion::Version00,
                final_expiry: None,
            })
            .await
            .expect("out-of-band msat rotate");

        // Release the parked rotation; its stale store must not win.
        release.send(()).expect("release the gate");
        let sat_info = rotate.await.expect("join").expect("mint rotate");

        // The cache must converge to hold BOTH the new Sat and the new Msat
        // keyset. A stale rotate store drops the drained Msat keyset and never
        // recovers, so this loop would time out.
        let converged = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let ids: Vec<Id> = mint.keysets.load().iter().map(|k| k.id).collect();
                if ids.contains(&sat_info.id) && ids.contains(&rotated_msat.id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        assert!(
            converged.is_ok(),
            "stale rotate store clobbered the newer drained Msat keyset"
        );

        mint.stop().await.expect("mint should stop");
    }

    async fn create_mint(config: MintConfig<'_>) -> Arc<Mint> {
        let localstore = Arc::new(
            new_with_state(
                config.active_keysets,
                config.keysets,
                config.mint_quotes,
                config.melt_quotes,
                config.pending_proofs,
                config.spent_proofs,
                config.mint_info,
            )
            .await
            .unwrap(),
        );

        let signatory = Arc::new(
            cdk_signatory::db_signatory::DbSignatory::new(
                localstore.clone(),
                config.seed,
                config.supported_units.clone(),
                HashMap::new(),
            )
            .await
            .expect("Failed to create signatory"),
        );

        for (unit, (fee, amounts)) in &config.supported_units {
            signatory
                .rotate_keyset(RotateKeyArguments {
                    unit: unit.clone(),
                    amounts: amounts.clone(),
                    input_fee_ppk: *fee,
                    keyset_id_type: cdk_common::nut02::KeySetVersion::Version00,
                    final_expiry: None,
                })
                .await
                .unwrap();
        }

        Mint::new(
            MintInfo::default(),
            signatory,
            localstore,
            config.payment_processors,
            1000,
            1000,
        )
        .await
        .map(Arc::new)
        .unwrap()
    }

    #[tokio::test]
    async fn mint_mod_new_mint() {
        let mut supported_units = HashMap::new();
        let amounts: Vec<u64> = (0..32).map(|i| 2u64.pow(i)).collect();
        supported_units.insert(CurrencyUnit::default(), (0, amounts));
        let config = MintConfig::<'_> {
            supported_units,
            ..Default::default()
        };
        let mint = create_mint(config).await;

        assert_eq!(
            mint.total_issued()
                .await
                .unwrap()
                .into_values()
                .collect::<Vec<_>>(),
            vec![Amount::default()]
        );

        assert_eq!(
            mint.total_issued()
                .await
                .unwrap()
                .into_values()
                .collect::<Vec<_>>(),
            vec![Amount::default()]
        );
    }

    #[tokio::test]
    async fn mint_mod_rotate_keyset() {
        let mut supported_units = HashMap::new();
        let amounts: Vec<u64> = (0..32).map(|i| 2u64.pow(i)).collect();
        supported_units.insert(CurrencyUnit::default(), (0, amounts));

        let config = MintConfig::<'_> {
            supported_units,
            ..Default::default()
        };
        let mint = create_mint(config).await;

        let keysets = mint.keysets();
        let first_keyset_id = keysets.keysets[0].id;

        // set the first keyset to inactive and generate a new keyset
        mint.rotate_keyset(CurrencyUnit::default(), vec![1], 1, true, None)
            .await
            .expect("test");

        let keysets = mint.keysets();

        assert_eq!(2, keysets.keysets.len());
        for keyset in &keysets.keysets {
            if keyset.id == first_keyset_id {
                assert!(!keyset.active);
            } else {
                assert!(keyset.active);
            }
        }
    }

    #[tokio::test]
    async fn mint_mod_rotate_keyset_with_expiry() {
        let mut supported_units = HashMap::new();
        let amounts: Vec<u64> = (0..32).map(|i| 2u64.pow(i)).collect();
        supported_units.insert(CurrencyUnit::default(), (0, amounts));

        let config = MintConfig::<'_> {
            supported_units,
            ..Default::default()
        };
        let mint = create_mint(config).await;

        let expiry: u64 = 1_000_000;
        let keyset_info = mint
            .rotate_keyset(CurrencyUnit::default(), vec![1], 0, true, Some(expiry))
            .await
            .expect("rotate with expiry");

        assert_eq!(
            keyset_info.final_expiry,
            Some(expiry),
            "final_expiry must be stored in the rotated keyset"
        );

        // Also verify it is retrievable through get_keyset_info
        let stored = mint
            .get_keyset_info(&keyset_info.id)
            .expect("keyset should be found");
        assert_eq!(stored.final_expiry, Some(expiry));
    }

    #[tokio::test]
    async fn restore_reconstructs_original_dleq() {
        let mint = create_test_mint().await.unwrap();
        let (mut outputs, _) = create_test_blinded_messages(&mint, Amount::from(3))
            .await
            .unwrap();
        outputs.reverse();
        let signatures = mint
            .blind_sign(outputs.clone(), Admission::Unbounded)
            .await
            .unwrap();
        assert!(signatures.iter().all(|signature| signature.dleq.is_some()));

        let blinded_secrets: Vec<_> = outputs.iter().map(|output| output.blinded_secret).collect();
        let mut tx = mint.localstore.begin_transaction().await.unwrap();
        tx.add_blind_signatures(&blinded_secrets, &signatures, None)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let stored = mint
            .localstore
            .get_blind_signatures(&blinded_secrets)
            .await
            .unwrap();
        assert!(stored
            .iter()
            .all(|signature| signature.as_ref().unwrap().dleq.is_none()));

        // Recovery requests do not need to know the originally signed amounts.
        for output in &mut outputs {
            output.amount = Amount::ZERO;
        }
        let response = mint
            .restore(RestoreRequest {
                outputs: outputs.clone(),
            })
            .await
            .unwrap();
        assert_eq!(response.outputs, outputs);
        assert_eq!(response.signatures, signatures);
        mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn restore_rejects_invalid_stored_signature() {
        let mint = create_test_mint().await.unwrap();
        let (outputs, _) = create_test_blinded_messages(&mint, Amount::from(3))
            .await
            .unwrap();
        let mut signatures = mint
            .blind_sign(outputs.clone(), Admission::Unbounded)
            .await
            .unwrap();
        signatures[1].c = SecretKey::generate().public_key();

        let blinded_secrets: Vec<_> = outputs.iter().map(|output| output.blinded_secret).collect();
        let mut tx = mint.localstore.begin_transaction().await.unwrap();
        tx.add_blind_signatures(&blinded_secrets, &signatures, None)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let result = mint.restore(RestoreRequest { outputs }).await;
        assert!(matches!(result, Err(Error::SignatureMissingOrInvalid)));
        mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn restore_without_dleq_when_signatory_unavailable() {
        let errors: [fn() -> Error; 2] = [
            || Error::UnknownKeySet,
            || Error::SendError("signatory unavailable".to_string()),
        ];
        for error in errors {
            let mut mock = MockSignatory::new(SignatoryKeysets {
                pubkey: SecretKey::generate().public_key(),
                keysets: Vec::new(),
            });
            mock.reconstruct_error = Some(error);
            let mint = create_mint_with_signatory(Arc::new(mock)).await;

            let keyset_id = Id::from_str("001711afb1de20cb").unwrap();
            let output = BlindedMessage::new(
                Amount::from(1),
                keyset_id,
                SecretKey::generate().public_key(),
            );
            let signature = BlindSignature {
                amount: Amount::from(1),
                keyset_id,
                c: SecretKey::generate().public_key(),
                dleq: None,
            };

            let mut tx = mint.localstore.begin_transaction().await.unwrap();
            tx.add_blind_signatures(
                &[output.blinded_secret],
                std::slice::from_ref(&signature),
                None,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();

            mint.start()
                .await
                .expect("mint should start without keysets");
            assert!(mint.keysets.load().is_empty());

            let response = mint
                .restore(RestoreRequest {
                    outputs: vec![output.clone()],
                })
                .await
                .expect("restore should succeed without cached keysets");

            mint.stop().await.expect("mint should stop");

            assert_eq!(response.outputs, vec![output]);
            assert_eq!(response.signatures, vec![signature]);
        }
    }

    #[tokio::test]
    async fn restore_empty_outputs() {
        let mint = create_test_mint().await.unwrap();

        let response = mint
            .restore(RestoreRequest {
                outputs: Vec::new(),
            })
            .await
            .expect("empty restore should succeed");

        assert!(response.outputs.is_empty());
        assert!(response.signatures.is_empty());
    }

    #[tokio::test]
    async fn melt_quote_lock_prunes_expired_entries() {
        let mint = create_test_mint().await.unwrap();
        let expired_quote_id = QuoteId::new();
        let active_quote_id = QuoteId::new();

        let expired_lock = mint.melt_quote_lock(&expired_quote_id).await;
        let active_lock = mint.melt_quote_lock(&active_quote_id).await;
        drop(expired_lock);

        let active_lock_again = mint.melt_quote_lock(&active_quote_id).await;

        assert!(Arc::ptr_eq(&active_lock, &active_lock_again));

        let locks = mint.melt_quote_locks.lock().await;
        assert!(!locks.contains_key(&expired_quote_id));
        assert!(locks.contains_key(&active_quote_id));
    }

    #[tokio::test]
    async fn successful_payment_event_replays_cleanup_for_paid_quote_with_saga() {
        let mint = create_test_mint().await.unwrap();
        let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
        let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
        let melt_request = create_test_melt_request(&proofs, &quote);

        let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
        let saga = MeltSaga::new(Arc::clone(&mint), mint.localstore(), mint.pubsub_manager());
        let setup_saga = saga
            .setup_melt(
                &melt_request,
                verification,
                PaymentMethod::Known(KnownMethod::Bolt11),
            )
            .await
            .unwrap();

        let (payment_saga, decision) = setup_saga
            .attempt_internal_settlement(&melt_request)
            .await
            .unwrap();
        let operation_id = assert_single_melt_saga_operation_id(&mint).await;
        let PaymentOutcome::Confirmed(_confirmed_saga) =
            payment_saga.make_payment(decision).await.unwrap()
        else {
            panic!("Expected Confirmed outcome");
        };
        let payment_result = MakePaymentResponse {
            payment_lookup_id: PaymentIdentifier::CustomId(quote.id.to_string()),
            payment_proof: None,
            status: MeltQuoteState::Paid,
            total_spent: quote.amount(),
        };

        let finalized_quote = mint
            .localstore
            .get_melt_quote(&quote.id)
            .await
            .unwrap()
            .unwrap();

        crate::mint::melt::shared::finalize_melt_quote(
            &mint,
            &mint.localstore,
            &mint.pubsub_manager,
            &finalized_quote,
            payment_result.total_spent.clone(),
            payment_result.payment_proof.clone(),
            &payment_result.payment_lookup_id,
            Some(operation_id),
        )
        .await
        .unwrap();

        mint.handle_successful_melt_payment_event(&quote.id, payment_result)
            .await
            .unwrap();

        let persisted_quote = mint
            .localstore
            .get_melt_quote(&quote.id)
            .await
            .unwrap()
            .expect("quote should still exist");
        assert_eq!(persisted_quote.state, MeltQuoteState::Paid);

        let sagas = mint
            .localstore
            .get_incomplete_sagas(OperationKind::Melt)
            .await
            .unwrap();
        assert!(
            !sagas.iter().any(|s| s.operation_id == operation_id),
            "saga should be deleted after replayed success finalization"
        );
    }

    #[tokio::test]
    async fn successful_payment_event_ignored_for_paid_quote_without_saga() {
        let mint = create_test_mint().await.unwrap();
        let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
        let payment_result = MakePaymentResponse {
            payment_lookup_id: PaymentIdentifier::CustomId(quote.id.to_string()),
            payment_proof: None,
            status: MeltQuoteState::Paid,
            total_spent: Amount::from(9_000).with_unit(CurrencyUnit::Sat),
        };
        let mut tx = mint.localstore.begin_transaction().await.unwrap();
        let mut stored_quote = tx.get_melt_quote(&quote.id).await.unwrap().unwrap();
        tx.update_melt_quote_state(&mut stored_quote, MeltQuoteState::Pending, None)
            .await
            .unwrap();
        tx.update_melt_quote_state(&mut stored_quote, MeltQuoteState::Paid, None)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        mint.handle_successful_melt_payment_event(&quote.id, payment_result)
            .await
            .unwrap();

        let sagas = mint
            .localstore
            .get_incomplete_sagas(OperationKind::Melt)
            .await
            .unwrap();
        assert!(sagas.is_empty());
    }

    #[tokio::test]
    async fn failed_payment_event_ignored_for_paid_quote() {
        let mint = create_test_mint().await.unwrap();
        let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
        let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
        let melt_request = create_test_melt_request(&proofs, &quote);

        let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
        let saga = MeltSaga::new(Arc::clone(&mint), mint.localstore(), mint.pubsub_manager());
        let _setup_saga = saga
            .setup_melt(
                &melt_request,
                verification,
                PaymentMethod::Known(KnownMethod::Bolt11),
            )
            .await
            .unwrap();

        let operation_id = assert_single_melt_saga_operation_id(&mint).await;
        let mut tx = mint.localstore.begin_transaction().await.unwrap();
        let mut stored_quote = tx.get_melt_quote(&quote.id).await.unwrap().unwrap();
        tx.update_melt_quote_state(&mut stored_quote, MeltQuoteState::Paid, None)
            .await
            .unwrap();
        let mut saga = tx
            .get_saga_for_update(&operation_id)
            .await
            .unwrap()
            .expect("saga should exist");
        tx.update_acquired_saga(
            &mut saga,
            SagaStateEnum::Melt(cdk_common::mint::MeltSagaState::PaymentAttempted),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();

        mint.handle_failed_melt_payment_event(&quote.id)
            .await
            .unwrap();

        let persisted_quote = mint
            .localstore
            .get_melt_quote(&quote.id)
            .await
            .unwrap()
            .expect("quote should still exist");
        assert_eq!(persisted_quote.state, MeltQuoteState::Paid);

        let sagas = mint
            .localstore
            .get_incomplete_sagas(OperationKind::Melt)
            .await
            .unwrap();
        assert!(sagas.iter().any(|s| s.operation_id == operation_id));
    }

    async fn create_test_melt_quote(mint: &crate::mint::Mint, amount: Amount) -> MeltQuote {
        let fake_description = FakeInvoiceDescription {
            pay_invoice_state: MeltQuoteState::Paid,
            check_payment_state: MeltQuoteState::Paid,
            pay_err: false,
            check_err: false,
        };

        let amount_msats: u64 = amount.into();
        let invoice = create_fake_invoice(
            amount_msats,
            serde_json::to_string(&fake_description).unwrap(),
        );

        let request = MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
            request: invoice,
            unit: CurrencyUnit::Sat,
            options: None,
        });

        let quote_response = mint.get_melt_quote(request).await.unwrap();

        mint.localstore
            .get_melt_quote(quote_response.quote().expect("single-quote method"))
            .await
            .unwrap()
            .expect("quote should exist in database")
    }

    fn create_test_melt_request(
        proofs: &cdk_common::nuts::Proofs,
        quote: &MeltQuote,
    ) -> cdk_common::nuts::MeltRequest<cdk_common::QuoteId> {
        cdk_common::nuts::MeltRequest::new(quote.id.clone(), proofs.clone(), None)
    }

    async fn assert_single_melt_saga_operation_id(mint: &crate::mint::Mint) -> uuid::Uuid {
        let sagas = mint
            .localstore
            .get_incomplete_sagas(OperationKind::Melt)
            .await
            .unwrap();

        assert_eq!(sagas.len(), 1, "expected exactly one melt saga");
        sagas[0].operation_id
    }

    #[tokio::test]
    async fn test_mint_keyset_gen() {
        let seed = bip39::Mnemonic::from_str(
            "dismiss price public alone audit gallery ignore process swap dance crane furnace",
        )
        .unwrap();
        let mut supported_units = HashMap::new();
        let amounts: Vec<u64> = (0..32).map(|i| 2u64.pow(i)).collect();
        supported_units.insert(CurrencyUnit::default(), (0, amounts));

        let config = MintConfig::<'_> {
            seed: &seed.to_seed_normalized(""),
            supported_units,
            ..Default::default()
        };
        let mint = create_mint(config).await;

        let keys = mint.pubkeys();

        let expected_keys = r#"{"keysets":[{"id":"00214f2e37bdebad","unit":"sat","active":true,"keys":{"1":"024aebe0f8be04b1ba1d7d6b7fe454c9ae43e0fa22b2fdc88b172f3c5a0d19aaa4","1024":"02f050a80caa51a655a4adfcb4c9f6954d9d3b465d4535055319090948d4e89eb5","1048576":"0270b4f86ee9b5a3b3e4ee7f0067af466676c57265c65ce91fbecac7d07ee507d1","1073741824":"035f7fd86429f45f19463840cb90a6053197e808b38ca2e32e2e8690e269c6d820","128":"0214318e5f69e01babdfc0fe923801a58e6e4fd24efe13432f2fec03eae746a0ca","131072":"02aee4305555703649245920911f9da6bc86d59ca7a016b753925454288bf05758","134217728":"02647036cd6c6e93a520968a33f20599f147debc4dce1994e83dc86946ff8c0183","16":"03e41c8e640ad4bcba9d39a0553a8ac1059a0bfd65fd9c19efbe6db844d0d04440","16384":"026c140e10dbdf282f47d0889b427a18c18ef9dfc87888c4487aea7093d3a9dd2e","16777216":"0204d4854439b387fdee5ad46806e4f8a38dabc0158ddcc189912fdc76e2f13161","2":"02c36fe78839c9ccbf3ea3f43b0d38ebd0e25df5310975de879b6fe9b53a3f4038","2048":"03b80c919d38ae697f28af7b5812f38ab886072179616d2b1636708473cd351cf3","2097152":"023a0d0e3a76b085df6f02b1b454758062a097c52927e682be458d549781cbcc96","2147483648":"03e47890abf0fc06b178500dc642e01a648a3674b89634eefc0269c0561023b135","256":"0294de1d276c4b092b41eb50a6545c1d07c4fe173214fd299925774ae1dc190925","262144":"02069c8cbd7e26d7cf84d7a1e2080a1006f4541c6ec75628bf2f4f15dff31ca39a","268435456":"03667e9818b5c49d7fb9ce6ddbfee8933a6ad62b9f15297c84adb251d9cb0db4a2","32":"03d49648d7137553edb6d9d45a47e271fff7301b84e7c854844292dc67d3f39aa2","32768":"02ac41bdfbfbdbb6ebedeb2651c05a6c01e44c15f69cc728878e988eab0af98265","33554432":"03502a5360cb536d3e32abd0bddb214c2a51d9a0c6dc41b346b603206b607074ae","4":"03d8deb39a4d45d120980c973aeb2b4aa9ca1ffbf222a2b7b83f7e1bc68453e6fb","4096":"03d131e59268288cb6a9af37e6ad3f6702cefb36cd4b7fb21120355acf2563749f","4194304":"029b1766c75b5c8789c81194551a65c7902e23fc974ae39a1e2f8a69fe1a786a1f","512":"030552b9dba664409946d5f895cdda030bf7bad8dc7ce085ffb93dbfa54ef2dbfc","524288":"0276c4ca58705002ae7319b33c63e4fcd0aca83e4bf731a1a047c64d4ca3fedd8d","536870912":"028263d89b6ca5fa838a37db6ab35606b2c2955aa717956afc872b9ed3f31c48c5","64":"03966b40fb692370864afe4f161909247b589f4c572a5aa0895b0f297fe00dc894","65536":"03434e6c95715e2cce9f09a40125cbf1dec8247784c22fc5d2629092401b177835","67108864":"03c3ac346a9b0671caffcc3a16e18fbf679b024a4e5f85d7edebc2ca0152b97b7b","8":"0360bb9c61e60f998585768a8893f89963da5699d6ee76c938d148ec3815ed5419","8192":"022cc0be442980edb83fa46771dc3c4303cc572b03d3b174879ca2e10b071f2b4b","8388608":"032818f6e7d6d6dec4bd349df6e609f6c2a9555012e924356c911ee2dbfa8a3d98"},"input_fee_ppk":0}]}"#;
        println!("keys: {}", serde_json::to_string(&keys.clone()).unwrap());

        assert_eq!(expected_keys, serde_json::to_string(&keys.clone()).unwrap());
    }

    #[tokio::test]
    async fn test_start_stop_lifecycle() {
        let mut supported_units = HashMap::new();
        let amounts: Vec<u64> = (0..32).map(|i| 2u64.pow(i)).collect();
        supported_units.insert(CurrencyUnit::default(), (0, amounts));
        let config = MintConfig::<'_> {
            supported_units,
            ..Default::default()
        };
        let mint = create_mint(config).await;

        // Start should succeed (async)
        mint.start().await.expect("Failed to start mint");

        // Starting again should fail (already running)
        assert!(mint.start().await.is_err());

        // Stop should succeed (still async)
        mint.stop().await.expect("Failed to stop mint");

        // Stopping again should succeed (idempotent)
        mint.stop().await.expect("Second stop should be fine");

        // Should be able to start again after stopping
        mint.start().await.expect("Should be able to restart");
        mint.stop().await.expect("Final stop should work");
    }

    /// A second `start()` on a running mint is rejected before saga recovery
    /// runs, so recovery never acts on the running mint's operations.
    #[tokio::test]
    async fn start_on_running_mint_does_not_run_saga_recovery() {
        let mint = create_test_mint().await.unwrap();
        let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
        let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
        let melt_request = create_test_melt_request(&proofs, &quote);

        let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
        let saga = MeltSaga::new(Arc::clone(&mint), mint.localstore(), mint.pubsub_manager());
        let setup_saga = saga
            .setup_melt(
                &melt_request,
                verification,
                PaymentMethod::Known(KnownMethod::Bolt11),
            )
            .await
            .unwrap();
        let operation_id = assert_single_melt_saga_operation_id(&mint).await;

        // Recovery only claims a saga whose lease has lapsed. Expire it, so
        // that recovery would resolve this saga if it ran.
        drop(setup_saga);
        crate::test_helpers::mint::expire_melt_leases(&mint).await;

        assert!(matches!(mint.start().await, Err(Error::Internal)));

        assert_eq!(
            assert_single_melt_saga_operation_id(&mint).await,
            operation_id
        );

        // Recovery does resolve this saga when it runs, so the saga surviving
        // `start()` above shows that recovery was skipped.
        mint.recover_from_incomplete_melt_sagas().await.unwrap();
        let sagas = mint
            .localstore
            .get_incomplete_sagas(OperationKind::Melt)
            .await
            .unwrap();
        assert!(sagas.is_empty());
    }

    /// Closing admission ahead of a stop rejects new operations while the mint
    /// is still running, and the stop and restart that follow work as usual.
    #[tokio::test]
    async fn begin_stop_rejects_new_operations_until_restart() {
        let mint = create_test_mint().await.unwrap();
        let inputs = mint_test_proofs(&mint, Amount::from(64)).await.unwrap();
        let (outputs, _) = create_test_blinded_messages(&mint, Amount::from(64))
            .await
            .unwrap();
        let request = SwapRequest::new(inputs, outputs);

        mint.begin_stop().await;

        let err = mint
            .process_swap_request(request.clone())
            .await
            .expect_err("a mint that began stopping must reject a swap");
        assert!(matches!(err, Error::ShuttingDown));
        // The background services are still up, so this is not a stopped mint.
        assert!(mint.start().await.is_err());

        let report = mint
            .stop_with_timeout(Duration::from_secs(60))
            .await
            .expect("mint should stop");
        assert_eq!(report.aborted, 0);

        mint.start().await.expect("mint should restart");
        mint.process_swap_request(request)
            .await
            .expect("restarted mint must accept the swap");
        mint.stop().await.expect("mint should stop");
    }

    /// A stopped mint rejects new swaps and melts without reserving anything,
    /// and accepts them again after a restart.
    #[tokio::test]
    async fn stopped_mint_rejects_swaps_and_melts_until_restart() {
        let mint = create_test_mint().await.unwrap();
        let swap_inputs = mint_test_proofs(&mint, Amount::from(64)).await.unwrap();
        let (swap_outputs, _) = create_test_blinded_messages(&mint, Amount::from(64))
            .await
            .unwrap();
        let swap_request = SwapRequest::new(swap_inputs, swap_outputs);
        let melt_inputs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
        let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
        let melt_request = create_test_melt_request(&melt_inputs, &quote);

        mint.stop().await.expect("mint should stop");

        let err = mint
            .process_swap_request(swap_request.clone())
            .await
            .expect_err("stopped mint must reject a swap");
        assert!(matches!(err, Error::ShuttingDown));

        let err = mint
            .melt(&melt_request)
            .await
            .expect_err("stopped mint must reject a melt");
        assert!(matches!(err, Error::ShuttingDown));

        // The rejected melt did not get as far as reserving its inputs.
        let sagas = mint
            .localstore
            .get_incomplete_sagas(OperationKind::Melt)
            .await
            .unwrap();
        assert!(sagas.is_empty());
        assert_eq!(mint.operations.active(), 0);

        mint.start().await.expect("mint should restart");

        mint.process_swap_request(swap_request)
            .await
            .expect("restarted mint must accept the swap");
        mint.melt(&melt_request)
            .await
            .expect("restarted mint must accept the melt")
            .await
            .expect("melt should complete");

        // Finished operations are no longer tracked.
        assert_eq!(mint.operations.active(), 0);

        mint.stop().await.expect("mint should stop");
    }

    /// Repeated stop/start cycles leave the mint fully usable each time, and
    /// no cycle leaves an operation or a connection tracked.
    #[tokio::test]
    async fn stop_start_cycles_keep_the_mint_usable() {
        let mint = create_test_mint().await.unwrap();

        let amount = Amount::from(64);
        for cycle in 0..3 {
            let inputs = mint_test_proofs(&mint, amount).await.unwrap();
            let (outputs, _) = create_test_blinded_messages(&mint, amount).await.unwrap();
            let request = SwapRequest::new(inputs, outputs);
            let connection = mint
                .track_connection()
                .expect("running mint accepts connections");

            let stop = tokio::spawn({
                let mint = Arc::clone(&mint);
                async move { mint.stop_with_timeout(Duration::from_secs(60)).await }
            });

            // The stop tells the connection to close and waits for its guard.
            connection.closed().await;
            drop(connection);
            let report = stop.await.expect("stop joins").expect("stop succeeds");
            // The issuance above may still be publishing its notification,
            // which the stop drains. Nothing may need aborting.
            assert_eq!(report.aborted, 0, "cycle {cycle}");

            assert!(matches!(
                mint.process_swap_request(request.clone()).await,
                Err(Error::ShuttingDown)
            ));
            assert!(matches!(mint.track_connection(), Err(Error::ShuttingDown)));
            assert_eq!(mint.operations.active(), 0);
            assert_eq!(mint.connections.active(), 0);

            mint.start().await.expect("mint restarts");
            mint.process_swap_request(request)
                .await
                .expect("restarted mint accepts the swap");
        }

        mint.stop().await.expect("mint stops");
    }

    /// A connection whose guard outlives the close signal fails the stop, but
    /// the payment processors are stopped all the same, and a retry succeeds
    /// once the guard is dropped.
    #[tokio::test]
    async fn stop_with_lingering_connection_still_stops_payment_processors() {
        let backend = Arc::new(LifecycleBackend::default());
        let mut payment_processors: HashMap<PaymentProcessorKey, DynMintPayment> = HashMap::new();
        payment_processors.insert(
            PaymentProcessorKey::new(CurrencyUnit::Sat, PaymentMethod::Known(KnownMethod::Bolt11)),
            backend.clone(),
        );
        let mint = create_mint(MintConfig {
            payment_processors,
            ..Default::default()
        })
        .await;
        mint.start().await.unwrap();
        let supervisor = mint.task_state.lock().await.shutdown.clone().unwrap();
        let connection = mint.track_connection().unwrap();

        tokio::time::pause();
        assert!(mint.stop().await.is_err());
        assert!(supervisor.is_cancelled());
        assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
        assert!(mint.start().await.is_err());

        drop(connection);
        mint.stop().await.unwrap();
        tokio::time::resume();
        mint.start().await.unwrap();
        mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn stop_finishes_after_caller_cancellation() {
        let mint = create_test_mint().await.unwrap();
        let old_supervisor = mint.task_state.lock().await.shutdown.clone().unwrap();
        let connection = mint.track_connection().unwrap();
        let stop = tokio::spawn({
            let mint = mint.clone();
            async move { mint.stop().await }
        });
        connection.closed().await;
        stop.abort();
        assert!(stop.await.unwrap_err().is_cancelled());
        drop(connection);

        // start waits on the shutdown worker's lifecycle lock.
        mint.start().await.unwrap();
        assert!(old_supervisor.is_cancelled());
        mint.stop().await.unwrap();
    }

    #[derive(Default)]
    struct LifecycleBackend {
        fail_second_attempt: Option<Arc<AtomicUsize>>,
        starts: AtomicUsize,
        stops: AtomicUsize,
        stops_finished: AtomicUsize,
        stop_gate: Option<(Notify, Notify)>,
        events: Option<tokio::sync::broadcast::Sender<payment::Event>>,
    }

    #[async_trait::async_trait]
    impl MintPayment for LifecycleBackend {
        type Err = payment::Error;

        async fn start(&self) -> Result<(), Self::Err> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            if let Some(attempts) = &self.fail_second_attempt {
                if attempts.fetch_add(1, Ordering::SeqCst) == 1 {
                    return Err(payment::Error::Custom("start failed".to_string()));
                }
            }
            Ok(())
        }

        async fn stop(&self) -> Result<(), Self::Err> {
            if self.stops.fetch_add(1, Ordering::SeqCst) == 0 {
                if let Some((entered, release)) = &self.stop_gate {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            self.stops_finished.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn get_settings(&self) -> Result<payment::SettingsResponse, Self::Err> {
            unimplemented!()
        }

        async fn create_incoming_payment_request(
            &self,
            _options: payment::IncomingPaymentOptions,
        ) -> Result<payment::CreateIncomingPaymentResponse, Self::Err> {
            unimplemented!()
        }

        async fn get_payment_quote(
            &self,
            _unit: &CurrencyUnit,
            _options: payment::OutgoingPaymentOptions,
        ) -> Result<payment::PaymentQuoteResponse, Self::Err> {
            unimplemented!()
        }

        async fn make_payment(
            &self,
            _unit: &CurrencyUnit,
            _options: payment::OutgoingPaymentOptions,
        ) -> Result<MakePaymentResponse, Self::Err> {
            unimplemented!()
        }

        async fn wait_payment_event(
            &self,
        ) -> Result<Pin<Box<dyn Stream<Item = payment::Event> + Send>>, Self::Err> {
            match &self.events {
                Some(events) => {
                    let rx = events.subscribe();
                    Ok(Box::pin(futures::stream::unfold(rx, |mut rx| async move {
                        loop {
                            match rx.recv().await {
                                Ok(event) => return Some((event, rx)),
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    continue
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                    return None
                                }
                            }
                        }
                    })))
                }
                None => Ok(Box::pin(futures::stream::pending())),
            }
        }

        fn is_payment_event_stream_active(&self) -> bool {
            false
        }

        fn cancel_payment_event_stream(&self) {}

        async fn check_incoming_payment_status(
            &self,
            _payment_identifier: &PaymentIdentifier,
        ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
            unimplemented!()
        }

        async fn check_outgoing_payment(
            &self,
            _payment_identifier: &PaymentIdentifier,
        ) -> Result<MakePaymentResponse, Self::Err> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn failed_start_stops_only_attempted_payment_processors() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let mut backends = Vec::new();
        let mut payment_processors: HashMap<PaymentProcessorKey, DynMintPayment> = HashMap::new();
        for unit in [CurrencyUnit::Sat, CurrencyUnit::Msat, CurrencyUnit::Usd] {
            let backend = Arc::new(LifecycleBackend {
                fail_second_attempt: Some(Arc::clone(&attempts)),
                ..Default::default()
            });
            backends.push(Arc::clone(&backend));
            payment_processors.insert(
                PaymentProcessorKey::new(unit, PaymentMethod::Known(KnownMethod::Bolt11)),
                backend,
            );
        }
        let mint = create_mint(MintConfig {
            payment_processors,
            ..Default::default()
        })
        .await;

        assert!(mint.start().await.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        for backend in backends {
            assert_eq!(
                backend.stops.load(Ordering::SeqCst),
                backend.starts.load(Ordering::SeqCst)
            );
        }
    }

    /// An operation that does not end after it is aborted fails the stop, but
    /// the payment processors are stopped all the same, and a retry succeeds
    /// once the operation is gone.
    #[tokio::test]
    async fn stop_with_stuck_operation_still_stops_payment_processors() {
        let backend = Arc::new(LifecycleBackend::default());
        let mut payment_processors: HashMap<PaymentProcessorKey, DynMintPayment> = HashMap::new();
        payment_processors.insert(
            PaymentProcessorKey::new(CurrencyUnit::Sat, PaymentMethod::Known(KnownMethod::Bolt11)),
            backend.clone(),
        );
        let mint = create_mint(MintConfig {
            payment_processors,
            ..Default::default()
        })
        .await;
        mint.start().await.unwrap();
        let supervisor = mint.task_state.lock().await.shutdown.clone().unwrap();

        // Follow-up work that ignores the abort.
        let stuck = mint.operations.track();

        tokio::time::pause();
        assert!(mint.stop_with_timeout(Duration::ZERO).await.is_err());
        assert!(supervisor.is_cancelled());
        assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
        assert!(mint.start().await.is_err());

        drop(stuck);
        mint.stop().await.unwrap();
        tokio::time::resume();
        mint.start().await.unwrap();
        mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn stop_retains_aborted_background_tasks_until_retry_joins_them() {
        let mint = create_mint(MintConfig::default()).await;
        mint.start().await.unwrap();
        {
            let mut state = mint.task_state.lock().await;
            if let Some(old) = state
                .supervisor_handle
                .replace(tokio::spawn(std::future::pending()))
            {
                old.abort();
            }
            if let Some(old) = state
                .keyset_drain_handle
                .replace(tokio::spawn(std::future::pending()))
            {
                old.abort();
            }
        }

        tokio::time::pause();
        assert!(mint.stop_with_timeout(Duration::ZERO).await.is_err());
        {
            let state = mint.task_state.lock().await;
            assert!(state.supervisor_handle.is_some());
            assert!(state.keyset_drain_handle.is_some());
        }
        assert!(mint.start().await.is_err());

        mint.stop().await.unwrap();
        {
            let state = mint.task_state.lock().await;
            assert!(state.supervisor_handle.is_none());
            assert!(state.keyset_drain_handle.is_none());
        }
        tokio::time::resume();
        mint.start().await.unwrap();
        mint.stop().await.unwrap();
    }

    /// A payment processor whose stop outlasts the limit fails the stop, but
    /// its stop is not cut off: it runs to the end in the background.
    #[tokio::test]
    async fn stop_retry_waits_for_the_original_processor_stop() {
        let backend = Arc::new(LifecycleBackend {
            stop_gate: Some((Notify::new(), Notify::new())),
            ..Default::default()
        });
        let mut payment_processors: HashMap<PaymentProcessorKey, DynMintPayment> = HashMap::new();
        payment_processors.insert(
            PaymentProcessorKey::new(CurrencyUnit::Sat, PaymentMethod::Known(KnownMethod::Bolt11)),
            backend.clone(),
        );
        let mint = create_mint(MintConfig {
            payment_processors,
            ..Default::default()
        })
        .await;
        mint.start().await.unwrap();

        tokio::time::pause();
        assert!(mint.stop().await.is_err());
        assert!(mint.stop().await.is_err());
        assert!(mint.start().await.is_err());
        assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
        assert_eq!(backend.stops_finished.load(Ordering::SeqCst), 0);

        let (_, release) = backend.stop_gate.as_ref().unwrap();
        release.notify_one();
        mint.stop().await.unwrap();
        assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
        assert_eq!(backend.stops_finished.load(Ordering::SeqCst), 1);
        tokio::time::resume();
        mint.start().await.unwrap();
        mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn keyset_refresh_follows_mint_lifecycle() {
        let store = Arc::new(
            cdk_sqlite::mint::memory::empty()
                .await
                .expect("in-memory db"),
        );
        let seed = b"shared-seed-for-refresh-lifecycle";
        let peer = DbSignatory::new(
            store.clone(),
            seed,
            HashMap::from([(CurrencyUnit::Sat, (0, vec![1, 2, 4, 8]))]),
            HashMap::new(),
        )
        .await
        .expect("peer signatory");

        let mint = MintBuilder::new(store.clone())
            .with_keyset_refresh_interval(Some(Duration::from_millis(25)))
            .build_with_seed(store, seed)
            .await
            .expect("build mint");

        assert!(mint.task_state.lock().await.keyset_refresh_handle.is_none());

        let before_start = peer
            .rotate_keyset(RotateKeyArguments {
                unit: CurrencyUnit::Sat,
                amounts: vec![1, 2, 4, 8],
                input_fee_ppk: 0,
                keyset_id_type: cdk_common::nut02::KeySetVersion::Version00,
                final_expiry: None,
            })
            .await
            .expect("rotation before first start");

        mint.start().await.expect("mint starts");
        assert!(mint.task_state.lock().await.keyset_refresh_handle.is_some());
        assert!(
            mint.keysets.load().iter().any(|k| k.id == before_start.id),
            "first start reconciles rotations made since construction"
        );

        let first = peer
            .rotate_keyset(RotateKeyArguments {
                unit: CurrencyUnit::Sat,
                amounts: vec![1, 2, 4, 8],
                input_fee_ppk: 0,
                keyset_id_type: cdk_common::nut02::KeySetVersion::Version00,
                final_expiry: None,
            })
            .await
            .expect("first rotation");

        tokio::time::timeout(Duration::from_secs(2), async {
            while !mint.keysets.load().iter().any(|k| k.id == first.id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("running mint picks up peer rotation");

        mint.stop().await.expect("mint stops");
        assert!(mint.task_state.lock().await.keyset_refresh_handle.is_none());

        let second = peer
            .rotate_keyset(RotateKeyArguments {
                unit: CurrencyUnit::Sat,
                amounts: vec![1, 2, 4, 8],
                input_fee_ppk: 0,
                keyset_id_type: cdk_common::nut02::KeySetVersion::Version00,
                final_expiry: None,
            })
            .await
            .expect("second rotation while stopped");

        // Look at the signatory's own snapshot: `mint.keysets` is only written
        // by the drain task, which `stop()` has already joined.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let stopped_snapshot = mint.signatory.keysets().await.expect("signatory keysets");
        assert!(
            !stopped_snapshot.keysets.iter().any(|k| k.id == second.id),
            "stopped mint must not poll the database"
        );

        mint.start().await.expect("mint restarts");
        assert!(
            mint.keysets.load().iter().any(|k| k.id == second.id),
            "restarted mint reconciles rotations made while stopped"
        );
        mint.stop().await.expect("mint stops");
    }

    #[tokio::test]
    async fn restart_waits_for_processor_stop_after_caller_cancellation() {
        let backend = Arc::new(LifecycleBackend {
            stop_gate: Some((Notify::new(), Notify::new())),
            ..Default::default()
        });
        let mut payment_processors: HashMap<PaymentProcessorKey, DynMintPayment> = HashMap::new();
        payment_processors.insert(
            PaymentProcessorKey::new(CurrencyUnit::Sat, PaymentMethod::Known(KnownMethod::Bolt11)),
            backend.clone(),
        );
        let mint = create_mint(MintConfig {
            payment_processors,
            ..Default::default()
        })
        .await;
        mint.start().await.unwrap();

        let stop = tokio::spawn({
            let mint = Arc::clone(&mint);
            async move { mint.stop().await }
        });
        let (entered, release) = backend.stop_gate.as_ref().unwrap();
        entered.notified().await;
        stop.abort();
        assert!(stop.await.unwrap_err().is_cancelled());

        assert!(mint.task_state.try_lock().is_err());
        let restart = mint.start();
        tokio::pin!(restart);
        assert!(futures::poll!(&mut restart).is_pending());
        assert_eq!(backend.starts.load(Ordering::SeqCst), 1);
        release.notify_one();
        restart.await.unwrap();
        assert_eq!(backend.starts.load(Ordering::SeqCst), 2);
        mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn payment_delivery_resumes_after_stop_start_cycle() {
        use std::collections::HashSet;

        use cdk_fake_wallet::FakeWallet;

        use crate::types::FeeReserve;

        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let backend = Arc::new(FakeWallet::new(
            FeeReserve {
                min_fee_reserve: 1.into(),
                percent_fee_reserve: 0.0,
            },
            HashMap::new(),
            HashSet::new(),
            0,
            CurrencyUnit::Sat,
        ));

        let mut mint_builder = MintBuilder::new(db.clone());
        mint_builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Bolt11),
                MintMeltLimits::new(1, 10_000),
                backend.clone(),
            )
            .await
            .unwrap();

        let mint = mint_builder
            .build_with_seed(db, b"payment-delivery-stop-start-cycle-seed")
            .await
            .unwrap();
        mint.set_quote_ttl(QuoteTTL::new(10_000, 10_000))
            .await
            .unwrap();

        for amount in [10, 20] {
            mint.start().await.unwrap();

            let quote = mint
                .get_mint_quote(
                    MintQuoteBolt11Request {
                        amount: Amount::from(amount),
                        unit: CurrencyUnit::Sat,
                        description: None,
                        pubkey: None,
                    }
                    .into(),
                )
                .await
                .unwrap();
            let quote_id = match quote {
                MintQuoteResponse::Bolt11(response) => response.quote,
                other => panic!("expected bolt11 quote response, got {other:?}"),
            };

            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(quote) = mint.localstore.get_mint_quote(&quote_id).await.unwrap() {
                        if quote.state() == MintQuoteState::Paid {
                            return;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("payment must be delivered via event stream");
            assert!(backend.is_payment_event_stream_active());

            mint.stop().await.unwrap();
            assert!(
                !backend.is_payment_event_stream_active(),
                "stopping the mint must clear the backend active stream flag"
            );
        }
    }

    struct BlockingMintDatabase {
        inner: DynMintDatabase,
        block_begin_tx: std::sync::atomic::AtomicBool,
        tx_blocked: Notify,
    }

    #[async_trait::async_trait]
    impl database::mint::KVStoreDatabase for BlockingMintDatabase {
        type Err = database::Error;

        async fn kv_read(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
        ) -> Result<Option<Vec<u8>>, Self::Err> {
            self.inner
                .kv_read(primary_namespace, secondary_namespace, key)
                .await
        }

        async fn kv_list(&self, _: &str, _: &str) -> Result<Vec<String>, Self::Err> {
            unimplemented!()
        }
    }

    #[async_trait::async_trait]
    impl database::mint::QuotesDatabase for BlockingMintDatabase {
        type Err = database::Error;

        async fn get_mint_quote(&self, quote_id: &QuoteId) -> Result<Option<MintQuote>, Self::Err> {
            self.inner.get_mint_quote(quote_id).await
        }

        async fn try_update_mint_quote_last_checked(
            &self,
            _: &QuoteId,
            _: u64,
            _: u64,
        ) -> Result<bool, Self::Err> {
            unimplemented!()
        }

        async fn get_mint_quotes_by_ids(
            &self,
            _: &[QuoteId],
        ) -> Result<Vec<Option<MintQuote>>, Self::Err> {
            unimplemented!()
        }

        async fn get_mint_quote_by_request(&self, _: &str) -> Result<Option<MintQuote>, Self::Err> {
            unimplemented!()
        }

        async fn get_mint_quote_by_request_lookup_id(
            &self,
            _: &PaymentIdentifier,
        ) -> Result<Option<MintQuote>, Self::Err> {
            unimplemented!()
        }

        async fn get_mint_quotes(&self) -> Result<Vec<MintQuote>, Self::Err> {
            unimplemented!()
        }

        async fn get_melt_quote(&self, _: &QuoteId) -> Result<Option<MeltQuote>, Self::Err> {
            unimplemented!()
        }

        async fn get_melt_quotes(&self) -> Result<Vec<MeltQuote>, Self::Err> {
            unimplemented!()
        }
    }

    #[async_trait::async_trait]
    impl database::mint::ProofsDatabase for BlockingMintDatabase {
        type Err = database::Error;

        async fn get_proofs_by_ys(&self, _: &[PublicKey]) -> Result<Vec<Option<Proof>>, Self::Err> {
            unimplemented!()
        }

        async fn get_proof_ys_by_quote_id(&self, _: &QuoteId) -> Result<Vec<PublicKey>, Self::Err> {
            unimplemented!()
        }

        async fn get_proofs_states(
            &self,
            _: &[PublicKey],
        ) -> Result<Vec<Option<State>>, Self::Err> {
            unimplemented!()
        }

        async fn get_proofs_by_keyset_id(
            &self,
            _: &Id,
        ) -> Result<(Proofs, Vec<Option<State>>), Self::Err> {
            unimplemented!()
        }

        async fn get_total_redeemed(&self) -> Result<HashMap<Id, Amount>, Self::Err> {
            unimplemented!()
        }

        async fn get_proof_ys_by_operation_id(
            &self,
            _: &uuid::Uuid,
        ) -> Result<Vec<PublicKey>, Self::Err> {
            unimplemented!()
        }
    }

    #[async_trait::async_trait]
    impl database::mint::SignaturesDatabase for BlockingMintDatabase {
        type Err = database::Error;

        async fn get_blind_signatures(
            &self,
            _: &[PublicKey],
        ) -> Result<Vec<Option<BlindSignature>>, Self::Err> {
            unimplemented!()
        }

        async fn get_blind_signatures_for_keyset(
            &self,
            _: &Id,
        ) -> Result<Vec<BlindSignature>, Self::Err> {
            unimplemented!()
        }

        async fn get_blind_signatures_for_quote(
            &self,
            _: &QuoteId,
        ) -> Result<Vec<BlindSignature>, Self::Err> {
            unimplemented!()
        }

        async fn get_blind_signatures_and_secret_for_quote(
            &self,
            _: &QuoteId,
        ) -> Result<Vec<(BlindSignature, PublicKey)>, Self::Err> {
            unimplemented!()
        }

        async fn get_total_issued(&self) -> Result<HashMap<Id, Amount>, Self::Err> {
            unimplemented!()
        }

        async fn get_blinded_secrets_by_operation_id(
            &self,
            _: &uuid::Uuid,
        ) -> Result<Vec<PublicKey>, Self::Err> {
            unimplemented!()
        }
    }

    #[async_trait::async_trait]
    impl database::mint::SagaDatabase for BlockingMintDatabase {
        type Err = database::Error;

        async fn get_melt_saga_by_quote_id(
            &self,
            _: &QuoteId,
        ) -> Result<Option<cdk_common::mint::Saga>, Self::Err> {
            unimplemented!()
        }

        async fn get_incomplete_sagas(
            &self,
            operation_kind: OperationKind,
        ) -> Result<Vec<cdk_common::mint::Saga>, Self::Err> {
            self.inner.get_incomplete_sagas(operation_kind).await
        }
    }

    #[async_trait::async_trait]
    impl database::mint::CompletedOperationsDatabase for BlockingMintDatabase {
        type Err = database::Error;

        async fn get_completed_operation(
            &self,
            _: &uuid::Uuid,
        ) -> Result<Option<cdk_common::mint::Operation>, Self::Err> {
            unimplemented!()
        }

        async fn get_completed_operations_by_kind(
            &self,
            _: OperationKind,
        ) -> Result<Vec<cdk_common::mint::Operation>, Self::Err> {
            unimplemented!()
        }

        async fn get_completed_operations(
            &self,
        ) -> Result<Vec<cdk_common::mint::Operation>, Self::Err> {
            unimplemented!()
        }
    }

    #[async_trait::async_trait]
    impl database::mint::Database<database::Error> for BlockingMintDatabase {
        async fn begin_transaction(
            &self,
        ) -> Result<
            Box<dyn database::mint::Transaction<database::Error> + Send + Sync>,
            database::Error,
        > {
            if self.block_begin_tx.load(Ordering::SeqCst) {
                self.tx_blocked.notify_one();
                std::future::pending::<()>().await;
            }
            self.inner.begin_transaction().await
        }
    }

    #[tokio::test]
    async fn stop_cancels_blocked_incoming_payment_database_operation() {
        let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let blocking_db = Arc::new(BlockingMintDatabase {
            inner: sqlite.clone(),
            block_begin_tx: std::sync::atomic::AtomicBool::new(false),
            tx_blocked: Notify::new(),
        });

        let mut supported_units = HashMap::new();
        supported_units.insert(CurrencyUnit::Sat, (0, vec![1, 2, 4, 8]));
        let signatory = Arc::new(
            DbSignatory::new(
                sqlite,
                b"blocked-incoming-payment-shutdown-test",
                supported_units,
                HashMap::new(),
            )
            .await
            .unwrap(),
        );

        let (events, _) = tokio::sync::broadcast::channel(16);
        let backend = Arc::new(LifecycleBackend {
            events: Some(events.clone()),
            ..Default::default()
        });
        let mut payment_processors: HashMap<PaymentProcessorKey, DynMintPayment> = HashMap::new();
        payment_processors.insert(
            PaymentProcessorKey::new(CurrencyUnit::Sat, PaymentMethod::Known(KnownMethod::Bolt11)),
            backend.clone(),
        );

        let mint = Arc::new(
            Mint::new(
                MintInfo::default(),
                signatory,
                blocking_db.clone(),
                payment_processors,
                1000,
                1000,
            )
            .await
            .unwrap(),
        );

        let lookup_id = PaymentIdentifier::PaymentHash([7u8; 32]);
        let mint_quote = MintQuote::new(
            None,
            "lnbc10n1test".to_string(),
            CurrencyUnit::Sat,
            Some(cdk_common::Amount::new(10, CurrencyUnit::Sat)),
            9_999_999_999,
            lookup_id.clone(),
            None,
            cdk_common::Amount::new(0, CurrencyUnit::Sat),
            cdk_common::Amount::new(0, CurrencyUnit::Sat),
            PaymentMethod::Known(KnownMethod::Bolt11),
            0,
            0,
            vec![],
            vec![],
            None,
        );
        let quote_id = mint_quote.id.clone();
        {
            let mut tx = blocking_db.inner.begin_transaction().await.unwrap();
            tx.add_mint_quote(mint_quote).await.unwrap();
            tx.commit().await.unwrap();
        }

        let wait_for_subscriber = |events: tokio::sync::broadcast::Sender<payment::Event>| async move {
            tokio::time::timeout(Duration::from_secs(2), async {
                while events.receiver_count() == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("payment waiter must subscribe to event stream");
        };

        mint.start().await.unwrap();
        wait_for_subscriber(events.clone()).await;

        blocking_db.block_begin_tx.store(true, Ordering::SeqCst);
        let payment_event = payment::Event::PaymentReceived(WaitPaymentResponse {
            payment_identifier: lookup_id,
            payment_amount: Amount::new(10, CurrencyUnit::Sat),
            payment_id: "pay-blocked-db".to_string(),
        });
        events.send(payment_event.clone()).unwrap();

        // Wait until PaymentWaiter::on_message is blocked in begin_transaction().
        tokio::time::timeout(Duration::from_secs(2), blocking_db.tx_blocked.notified())
            .await
            .expect("incoming payment handler must reach begin_transaction");

        // Shutdown must cancel the stalled incoming payment handler well before
        // STOP_GRACE (5s) and succeed without leaving `stopping = true`.
        let report = tokio::time::timeout(
            Duration::from_secs(2),
            mint.stop_with_timeout(Duration::ZERO),
        )
        .await
        .expect("stop_with_timeout must not stall on a blocked incoming DB operation")
        .expect("stop_with_timeout must succeed cleanly");
        assert_eq!(report.aborted, 0);

        // Unblock the DB, restart the mint, and verify payment delivery works.
        blocking_db.block_begin_tx.store(false, Ordering::SeqCst);
        mint.start()
            .await
            .expect("mint must restart cleanly after cancelled incoming payment");
        wait_for_subscriber(events.clone()).await;

        events.send(payment_event).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(quote) = blocking_db.inner.get_mint_quote(&quote_id).await.unwrap() {
                    if quote.state() == MintQuoteState::Paid {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("incoming payment must be recorded after restart");

        mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn mint_unit_string_collision() {
        let mut supported_units = HashMap::new();
        let amounts: Vec<u64> = (0..32).map(|i| 2_u64.pow(i as u32)).collect();
        supported_units.insert(CurrencyUnit::default(), (0, amounts.clone()));
        let config = MintConfig::<'_> {
            supported_units: supported_units.clone(),
            ..Default::default()
        };
        let mint = create_mint(config).await;

        let currency_unit = CurrencyUnit::custom("sW8W2A_hTH_gapj1_vj5suO3JI_");
        let rotate_argument = RotateKeyArguments {
            unit: currency_unit,
            amounts,
            input_fee_ppk: 100,
            keyset_id_type: cdk_common::nut02::KeySetVersion::Version00,
            final_expiry: None,
        };
        let rotation_result = mint.signatory.rotate_keyset(rotate_argument).await;

        assert!(rotation_result.is_err());

        assert!(matches!(
            rotation_result,
            Err(Error::UnitStringCollision(_currency_unit))
        ));
    }

    #[tokio::test]
    async fn signatory_rotation_propagates_to_mint() {
        let mut supported_units = HashMap::new();
        let amounts: Vec<u64> = (0..8).map(|i| 2u64.pow(i)).collect();
        supported_units.insert(CurrencyUnit::default(), (0, amounts.clone()));
        let config = MintConfig::<'_> {
            supported_units,
            ..Default::default()
        };
        let mint = create_mint(config).await;
        mint.start().await.expect("mint should start");

        let before: Vec<Id> = mint.keysets.load().iter().map(|k| k.id).collect();

        // Rotate directly on the signatory, out of band from the mint. Without
        // the keyset subscription the mint would never see this new keyset.
        let rotated = mint
            .signatory
            .rotate_keyset(RotateKeyArguments {
                unit: CurrencyUnit::default(),
                amounts,
                input_fee_ppk: 0,
                keyset_id_type: cdk_common::nut02::KeySetVersion::Version00,
                final_expiry: None,
            })
            .await
            .expect("rotate_keyset");

        assert!(
            !before.contains(&rotated.id),
            "rotated keyset should be new"
        );

        // The drain task should observe the pushed update and store it, so
        // polling the in-memory keysets eventually sees the rotated keyset.
        let applied = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if mint.keysets.load().iter().any(|k| k.id == rotated.id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        assert!(
            applied.is_ok(),
            "signatory rotation did not propagate to the mint in time"
        );

        mint.stop().await.expect("mint should stop");
    }

    #[tokio::test]
    async fn verify_outputs_keyset_rejects_expired_keyset() {
        use cdk_common::nuts::SecretKey;
        use cdk_common::util::unix_time;

        let mut supported_units = HashMap::new();
        let amounts: Vec<u64> = (0..8).map(|i| 2u64.pow(i)).collect();
        supported_units.insert(CurrencyUnit::default(), (0, amounts));

        let config = MintConfig::<'_> {
            supported_units,
            ..Default::default()
        };
        let mint = create_mint(config).await;

        let current_keysets: Vec<SignatoryKeySet> = mint.keysets.load().as_ref().clone();
        let keyset_id = current_keysets[0].id;

        let expired_keysets: Vec<SignatoryKeySet> = current_keysets
            .into_iter()
            .map(|mut ks| {
                ks.final_expiry = Some(unix_time() - 1);
                ks
            })
            .collect();
        mint.keysets.store(Arc::new(expired_keysets));

        let blinded_secret = SecretKey::generate().public_key();
        let output = BlindedMessage::new(Amount::from(1), keyset_id, blinded_secret);

        let result = mint.verify_outputs_keyset(&[output]);

        assert!(
            matches!(result, Err(Error::ExpiredKeyset)),
            "expected ExpiredKeyset error, got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn verify_inputs_keyset_rejects_expired_keyset() {
        use cdk_common::nuts::{Proof, SecretKey};
        use cdk_common::secret::Secret;
        use cdk_common::util::unix_time;

        let mut supported_units = HashMap::new();
        let amounts: Vec<u64> = (0..8).map(|i| 2u64.pow(i)).collect();
        supported_units.insert(CurrencyUnit::default(), (0, amounts));

        let config = MintConfig::<'_> {
            supported_units,
            ..Default::default()
        };
        let mint = create_mint(config).await;

        let current_keysets: Vec<SignatoryKeySet> = mint.keysets.load().as_ref().clone();
        let keyset_id = current_keysets[0].id;

        let expired_keysets: Vec<SignatoryKeySet> = current_keysets
            .into_iter()
            .map(|mut ks| {
                ks.final_expiry = Some(unix_time() - 1);
                ks
            })
            .collect();
        mint.keysets.store(Arc::new(expired_keysets));

        // Expiry check runs before crypto, so an unsigned proof is fine here.
        let c = SecretKey::generate().public_key();
        let proof = Proof::new(Amount::from(1), keyset_id, Secret::generate(), c);

        let result = mint.verify_inputs_keyset(&vec![proof]).await;

        assert!(
            matches!(result, Err(Error::ExpiredKeyset)),
            "expected ExpiredKeyset error, got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn verify_inputs_rejects_duplicate_inputs() {
        let mint = create_test_mint().await.unwrap();
        let mut proofs = mint_test_proofs(&mint, Amount::from(8)).await.unwrap();
        let duplicate = proofs[0].clone();
        proofs.push(duplicate);

        let ys = proofs.ys().unwrap();
        assert!(matches!(
            Mint::check_inputs_unique(&ys),
            Err(Error::DuplicateInputs)
        ));

        let result = mint.verify_inputs(&proofs).await;
        assert!(
            matches!(result, Err(Error::DuplicateInputs)),
            "expected DuplicateInputs error, got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn verify_inputs_returns_ys_in_input_order() {
        let mint = create_test_mint().await.unwrap();
        let mut proofs = mint_test_proofs(&mint, Amount::from(15)).await.unwrap();
        assert!(proofs.len() > 1, "test needs several proofs");
        // Use an order that differs from how the proofs were minted.
        proofs.reverse();

        let verification = mint.verify_inputs(&proofs).await.unwrap();

        assert_eq!(verification.ys().len(), proofs.len());
        for (proof, y) in proofs.iter().zip(verification.ys()) {
            assert_eq!(proof.y().unwrap(), *y);
        }
    }

    #[tokio::test]
    async fn verify_outputs_returns_no_ys() {
        let mint = create_test_mint().await.unwrap();
        let (outputs, _) = create_test_blinded_messages(&mint, Amount::from(3))
            .await
            .unwrap();

        let verification = mint.verify_outputs(&outputs).unwrap();

        assert!(verification.ys().is_empty());
    }
}
