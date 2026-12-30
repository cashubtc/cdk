//! Incoming LND invoice streaming, settlement cursor CAS, and zero-settle
//! bootstrap reconciliation.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use async_trait::async_trait;
use cdk_common::amount::Amount;
use cdk_common::database::DynKVStore;
use cdk_common::nuts::CurrencyUnit;
use cdk_common::payment::{Event, PaymentIdentifier, WaitPaymentResponse};
use cdk_common::stream::{BackoffPolicy, SupervisedStream};
use cdk_common::util::hex;
use futures::{Stream, StreamExt};
use tokio_util::sync::CancellationToken;

use crate::error::Error;
use crate::lnrpc::invoice::InvoiceState;
use crate::{client, kv_write_monotonic, lnrpc, LND_KV_PRIMARY_NAMESPACE, RPC_TIMEOUT};

pub(crate) const LND_KV_SECONDARY_NAMESPACE: &str = "payment_indices";
pub(crate) const PENDING_REPLAY_KV_SECONDARY_NAMESPACE: &str = "pending_incoming_replay";
pub(crate) const LEGACY_LAST_ADD_INDEX_KV_KEY: &str = "last_add_index";
pub(crate) const LAST_SETTLE_INDEX_KV_KEY: &str = "last_settle_index";
pub(crate) const BOOTSTRAP_ADD_INDEX_KV_KEY: &str = "bootstrap_add_index";

/// Maximum invoices requested per page during zero-settle bootstrap reconciliation.
#[cfg(not(test))]
const LIST_INVOICES_PAGE_SIZE: u64 = 1_000;
#[cfg(test)]
const LIST_INVOICES_PAGE_SIZE: u64 = 2;

/// Bounded number of recently acknowledged incoming `payment_id`s retained in
/// memory as a fallback for settlements without a positive `settle_index` (or
/// when disjoint settlement gaps exceed [`MAX_ACKED_SETTLE_RANGES`]).
const RECENT_ACKED_CAPACITY: usize = 256;

/// Maximum number of disjoint acknowledged `settle_index` intervals retained in
/// memory. Contiguous settlements coalesce into a single interval; if
/// non-contiguous gaps exceed this cap, the oldest interval is evicted rather
/// than merged across an unacknowledged gap.
const MAX_ACKED_SETTLE_RANGES: usize = 1_024;

#[cfg(not(test))]
const INCOMING_RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
#[cfg(not(test))]
const INCOMING_RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Bounded grace period to finish an in-flight incoming KV write after
/// cancellation fires so healthy writes become durable without delaying
/// `Lnd::stop()` past `Mint::stop`'s 5s grace window.
#[cfg(not(test))]
const INCOMING_KV_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(test)]
const INCOMING_RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_millis(25);
#[cfg(test)]
const INCOMING_RECONNECT_MAX_BACKOFF: Duration = Duration::from_millis(250);
#[cfg(test)]
const INCOMING_KV_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Debug, Clone)]
struct UnackedIncomingInvoice {
    wait_response: WaitPaymentResponse,
    settle_index: u64,
    /// `false` for zero-settle reconciled items whose durable cursor commit is
    /// deferred until `SubscribeInvoices` succeeds and reconciliation completes.
    persist_cursor: bool,
    /// `true` once this item is persisted in `pending_incoming_replay` KV
    /// storage so crash recovery can replay it even when `last_settle_index`
    /// is already at or above `settle_index`.
    persisted_replay: bool,
}

impl UnackedIncomingInvoice {
    fn encode_replay(&self) -> Option<[u8; 48]> {
        let PaymentIdentifier::PaymentHash(hash) = self.wait_response.payment_identifier else {
            return None;
        };
        let mut bytes = [0u8; 48];
        bytes[..32].copy_from_slice(&hash);
        bytes[32..40].copy_from_slice(&self.wait_response.payment_amount.value().to_be_bytes());
        bytes[40..48].copy_from_slice(&self.settle_index.to_be_bytes());
        Some(bytes)
    }

    fn decode_replay(bytes: &[u8]) -> Option<Self> {
        let raw: [u8; 48] = bytes.try_into().ok()?;
        let hash: [u8; 32] = raw[..32].try_into().ok()?;
        let amt_paid_msat = u64::from_be_bytes(raw[32..40].try_into().ok()?);
        let settle_index = u64::from_be_bytes(raw[40..48].try_into().ok()?);
        if amt_paid_msat == 0 {
            return None;
        }
        Some(Self {
            wait_response: WaitPaymentResponse {
                payment_identifier: PaymentIdentifier::PaymentHash(hash),
                payment_amount: Amount::new(amt_paid_msat, CurrencyUnit::Msat),
                payment_id: hex::encode(hash),
            },
            settle_index,
            persist_cursor: false,
            persisted_replay: true,
        })
    }
}

/// Sorted, disjoint, non-adjacent inclusive `(start, end)` intervals of
/// acknowledged positive `settle_index` values.
#[derive(Debug, Default)]
struct AckedSettleRanges {
    ranges: Vec<(u64, u64)>,
}

impl AckedSettleRanges {
    fn contains(&self, settle_index: u64) -> bool {
        if settle_index == 0 {
            return false;
        }
        let idx = self
            .ranges
            .partition_point(|&(start, _)| start <= settle_index);
        idx > 0 && settle_index <= self.ranges[idx - 1].1
    }

    fn insert(&mut self, settle_index: u64) {
        if settle_index == 0 {
            return;
        }
        let idx = self
            .ranges
            .partition_point(|&(start, _)| start <= settle_index);

        if idx > 0 && settle_index <= self.ranges[idx - 1].1 {
            return;
        }

        let touches_prev = idx > 0 && self.ranges[idx - 1].1.saturating_add(1) == settle_index;
        let touches_next =
            idx < self.ranges.len() && settle_index.saturating_add(1) == self.ranges[idx].0;

        match (touches_prev, touches_next) {
            (true, true) => {
                let next_end = self.ranges.remove(idx).1;
                self.ranges[idx - 1].1 = next_end;
            }
            (true, false) => {
                self.ranges[idx - 1].1 = settle_index;
            }
            (false, true) => {
                self.ranges[idx].0 = settle_index;
            }
            (false, false) => {
                self.ranges.insert(idx, (settle_index, settle_index));
                if self.ranges.len() > MAX_ACKED_SETTLE_RANGES {
                    self.ranges.remove(0);
                }
            }
        }
    }
}

/// Per-`payment_id` coordination state shared across concurrent incoming
/// subscribers while durable replay writes or acknowledgement deletions are in
/// flight.
#[derive(Debug, Default)]
struct ReplayKeyState {
    /// Confirmed durable in `pending_incoming_replay` KV storage.
    persisted: bool,
    /// A replay KV write has been initiated and may have committed even if it
    /// errored or timed out, so acknowledgement must execute `kv_remove`.
    maybe_persisted: bool,
    /// Acknowledgement won for this payment; no further replay writes may run.
    acked: bool,
}

type ReplayKeyLock = Arc<tokio::sync::Mutex<ReplayKeyState>>;

enum ReplayEnqueueOutcome {
    NotNeeded,
    AlreadyPersisted,
    NeedsPersist(ReplayKeyLock),
}

enum PersistReplayOutcome {
    Persisted,
    AlreadyAcked,
    Aborted,
}

/// Shared monotonic incoming settlement cursor and unacknowledged replay queue.
///
/// Retaining the high-water `settle_index` in memory preserves progress across
/// reconnects even if KV persistence temporarily fails, while unacknowledged
/// invoices are replayed if a subscription is cancelled before the consumer
/// finishes handling them. Durable `last_settle_index` persistence never
/// advances past any unacknowledged settlement that is not backed by durable
/// replay storage, and out-of-order settlements at or below the high-water
/// cursor are persisted durably before delivery until acknowledged. Before the
/// first settlement is checkpointed, `bootstrap_add_index` holds an immutable
/// lower-bound `add_index` floor so reconnects can reconcile missed settlements
/// via `ListInvoices` without scanning pre-mint LND history.
#[derive(Debug, Default)]
pub(crate) struct IncomingCursorState {
    high_water_settle: u64,
    bootstrap_add_index: Option<u64>,
    unacked: VecDeque<UnackedIncomingInvoice>,
    recent_acked: VecDeque<String>,
    /// Coalesced intervals of acknowledged positive `settle_index` values.
    /// Contiguous acknowledgements collapse into one interval so slow
    /// concurrent subscribers cannot re-queue or durably persist stale
    /// settlements even when lagging far beyond `RECENT_ACKED_CAPACITY`, and
    /// failed zero-settle bootstrap attempts do not redeliver large backlogs,
    /// while unseen lower settlement indices remain eligible for recovery.
    acked_settle_ranges: AckedSettleRanges,
    /// Per-`payment_id` async locks serializing out-of-order replay writes
    /// against acknowledgement deletions across concurrent subscribers.
    replay_locks: HashMap<String, Weak<tokio::sync::Mutex<ReplayKeyState>>>,
}

impl IncomingCursorState {
    fn is_recently_acked(&self, payment_id: &str) -> bool {
        self.recent_acked.iter().any(|id| id == payment_id)
    }

    fn is_settle_acked(&self, settle_index: u64) -> bool {
        self.acked_settle_ranges.contains(settle_index)
    }

    pub(crate) fn is_acked(&self, payment_id: &str, settle_index: u64) -> bool {
        self.is_recently_acked(payment_id) || self.is_settle_acked(settle_index)
    }

    fn advance_high_water(&mut self, settle_index: u64) {
        self.high_water_settle = self.high_water_settle.max(settle_index);
    }

    fn record_bootstrap_floor(&mut self, floor: u64) {
        self.bootstrap_add_index = Some(
            self.bootstrap_add_index
                .map_or(floor, |existing| existing.min(floor)),
        );
    }

    /// Highest `settle_index` safe to persist durably without skipping any
    /// unacknowledged settlement that is not backed by durable replay storage.
    fn safe_durable_settle(&self) -> u64 {
        let min_unpersisted = self
            .unacked
            .iter()
            .filter(|item| !item.persisted_replay && item.settle_index > 0)
            .map(|item| item.settle_index)
            .min();
        match min_unpersisted {
            Some(min_settle) => self.high_water_settle.min(min_settle.saturating_sub(1)),
            None => self.high_water_settle,
        }
    }

    fn mark_persisted_replay(&mut self, payment_id: &str) {
        if let Some(existing) = self
            .unacked
            .iter_mut()
            .find(|item| item.wait_response.payment_id == payment_id)
        {
            existing.persisted_replay = true;
        }
    }

    fn replay_lock(&mut self, payment_id: &str) -> ReplayKeyLock {
        if let Some(existing) = self.replay_locks.get(payment_id).and_then(Weak::upgrade) {
            return existing;
        }
        self.replay_locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(tokio::sync::Mutex::new(ReplayKeyState::default()));
        self.replay_locks
            .insert(payment_id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    fn has_active_replay_lock(&self, payment_id: &str) -> bool {
        self.replay_locks
            .get(payment_id)
            .is_some_and(|lock| lock.strong_count() > 0)
    }

    /// Record an incoming invoice in the unacknowledged replay queue and return
    /// whether it must be persisted durably before delivery because
    /// `high_water_settle` has already reached or passed its `settle_index`.
    fn enqueue_unacked(&mut self, item: &UnackedIncomingInvoice) -> ReplayEnqueueOutcome {
        let already_acked = self.is_acked(&item.wait_response.payment_id, item.settle_index);
        let existing_persisted = self
            .unacked
            .iter()
            .find(|existing| existing.wait_response.payment_id == item.wait_response.payment_id)
            .map(|existing| existing.persisted_replay);
        if !already_acked && existing_persisted.is_none() {
            self.unacked.push_back(item.clone());
        }
        if already_acked || item.settle_index == 0 || item.settle_index > self.high_water_settle {
            return ReplayEnqueueOutcome::NotNeeded;
        }
        if item.persisted_replay || existing_persisted == Some(true) {
            return ReplayEnqueueOutcome::AlreadyPersisted;
        }
        ReplayEnqueueOutcome::NeedsPersist(self.replay_lock(&item.wait_response.payment_id))
    }

    /// Merge persisted replay entries loaded from KV into `unacked`, prune any
    /// recently acknowledged items, and return the ordered replay snapshot.
    fn merge_persisted_and_snapshot(
        &mut self,
        persisted: Vec<UnackedIncomingInvoice>,
    ) -> Vec<UnackedIncomingInvoice> {
        for item in persisted {
            if self.is_acked(&item.wait_response.payment_id, item.settle_index) {
                continue;
            }
            if let Some(existing) = self
                .unacked
                .iter_mut()
                .find(|u| u.wait_response.payment_id == item.wait_response.payment_id)
            {
                existing.persisted_replay = true;
            } else {
                self.unacked.push_back(item);
            }
        }
        let recent_acked = &self.recent_acked;
        let acked_settle_ranges = &self.acked_settle_ranges;
        self.unacked.retain(|existing| {
            !recent_acked
                .iter()
                .any(|id| id == &existing.wait_response.payment_id)
                && !acked_settle_ranges.contains(existing.settle_index)
        });
        self.unacked.iter().cloned().collect()
    }

    /// Acknowledge `item`, returning `(replay_cleanup, settle_to_persist)`.
    ///
    /// `replay_cleanup` is `Some((lock, was_persisted))` whenever a durable
    /// replay record was already persisted or a concurrent replay write is
    /// active for this payment, ensuring deletion serializes against any
    /// in-flight write.
    fn ack_item(&mut self, item: &UnackedIncomingInvoice) -> (Option<(ReplayKeyLock, bool)>, u64) {
        let prev_safe = self.safe_durable_settle();
        let was_persisted = item.persisted_replay
            || self.unacked.iter().any(|existing| {
                existing.wait_response.payment_id == item.wait_response.payment_id
                    && existing.persisted_replay
            });
        let has_active_write = self.has_active_replay_lock(&item.wait_response.payment_id);
        let replay_cleanup = (was_persisted || has_active_write).then(|| {
            (
                self.replay_lock(&item.wait_response.payment_id),
                was_persisted,
            )
        });
        self.record_acked(
            item.wait_response.payment_id.clone(),
            item.settle_index,
            item.persist_cursor,
        );
        let new_safe = self.safe_durable_settle();
        let should_persist = new_safe > 0 && (item.persist_cursor || new_safe > prev_safe);
        (replay_cleanup, if should_persist { new_safe } else { 0 })
    }

    fn record_acked(&mut self, payment_id: String, settle_index: u64, advance_high_water: bool) {
        if advance_high_water {
            self.advance_high_water(settle_index);
        }
        self.acked_settle_ranges.insert(settle_index);
        self.unacked
            .retain(|existing| existing.wait_response.payment_id != payment_id);
        if !self.is_recently_acked(&payment_id) {
            if self.recent_acked.len() >= RECENT_ACKED_CAPACITY {
                self.recent_acked.pop_front();
            }
            self.recent_acked.push_back(payment_id);
        }
    }
}

fn lock_cursor(cursor: &Mutex<IncomingCursorState>) -> MutexGuard<'_, IncomingCursorState> {
    cursor.lock().expect("incoming cursor lock poisoned")
}

fn db_err(err: impl core::fmt::Display) -> Error {
    Error::Database(err.to_string())
}

pub(crate) fn parse_kv_u64(bytes: &[u8]) -> Option<u64> {
    std::str::from_utf8(bytes).ok()?.parse::<u64>().ok()
}

pub(crate) fn encode_kv_u64(val: u64) -> Vec<u8> {
    val.to_string().into_bytes()
}

/// Read a `u64` cursor value from the LND `payment_indices` KV namespace.
async fn read_kv_u64(kv_store: &DynKVStore, key: &str) -> Result<Option<u64>, Error> {
    let value = kv_store
        .kv_read(LND_KV_PRIMARY_NAMESPACE, LND_KV_SECONDARY_NAMESPACE, key)
        .await
        .map_err(db_err)?
        .and_then(|bytes| parse_kv_u64(&bytes));

    tracing::debug!(key, value = ?value, "LND: Retrieved index from KV store");
    Ok(value)
}

async fn persist_settle_index(kv_store: &DynKVStore, settle_index: u64) -> Result<(), Error> {
    let stored_settle = kv_write_monotonic(
        kv_store,
        LND_KV_SECONDARY_NAMESPACE,
        LAST_SETTLE_INDEX_KV_KEY,
        settle_index,
        parse_kv_u64,
        encode_kv_u64,
    )
    .await?;
    tracing::debug!(
        settle_index = stored_settle,
        "LND: Stored monotonic settle_index",
    );
    Ok(())
}

/// Record the minimum `add_index` floor before the first settlement is
/// checkpointed. Uses monotonic-decreasing CAS so the floor never moves forward
/// past invoices created by this mint.
async fn persist_and_cache_bootstrap_floor(
    kv_store: &DynKVStore,
    incoming_cursor: &Mutex<IncomingCursorState>,
    floor: u64,
) -> Result<u64, Error> {
    let Reverse(stored_floor) = kv_write_monotonic(
        kv_store,
        LND_KV_SECONDARY_NAMESPACE,
        BOOTSTRAP_ADD_INDEX_KV_KEY,
        Reverse(floor),
        |bytes| parse_kv_u64(bytes).map(Reverse),
        |Reverse(val)| encode_kv_u64(val),
    )
    .await?;
    lock_cursor(incoming_cursor).record_bootstrap_floor(stored_floor);
    tracing::debug!(
        bootstrap_add_index = stored_floor,
        "LND: Stored bootstrap_add_index floor",
    );
    Ok(stored_floor)
}

async fn write_or_remove_unacked_replay(
    kv_store: &DynKVStore,
    payment_id: &str,
    encoded: Option<&[u8]>,
) -> Result<(), Error> {
    let mut tx = kv_store.begin_transaction().await.map_err(db_err)?;
    match encoded {
        Some(bytes) => tx
            .kv_write(
                LND_KV_PRIMARY_NAMESPACE,
                PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
                payment_id,
                bytes,
            )
            .await
            .map_err(db_err)?,
        None => tx
            .kv_remove(
                LND_KV_PRIMARY_NAMESPACE,
                PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
                payment_id,
            )
            .await
            .map_err(db_err)?,
    }
    tx.commit().await.map_err(db_err)
}

async fn load_persisted_unacked_replays(
    kv_store: &DynKVStore,
) -> Result<Vec<UnackedIncomingInvoice>, Error> {
    let keys = kv_store
        .kv_list(
            LND_KV_PRIMARY_NAMESPACE,
            PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
        )
        .await
        .map_err(db_err)?;
    let mut items = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(bytes) = kv_store
            .kv_read(
                LND_KV_PRIMARY_NAMESPACE,
                PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
                &key,
            )
            .await
            .map_err(db_err)?
        else {
            continue;
        };
        if let Some(item) = UnackedIncomingInvoice::decode_replay(&bytes) {
            items.push(item);
        } else {
            tracing::warn!(
                key,
                "LND: Ignoring malformed persisted incoming replay entry",
            );
        }
    }
    items.sort_by(|a, b| {
        (a.settle_index, &a.wait_response.payment_id)
            .cmp(&(b.settle_index, &b.wait_response.payment_id))
    });
    Ok(items)
}

/// Ensure a durable `bootstrap_add_index` floor exists while `settle_index == 0`,
/// returning `(effective_floor, need_pass1)`.
///
/// When `bootstrap_add_index` and legacy `last_add_index` are both absent, the
/// backend cannot distinguish an empty cursor store from a fresh mint on a
/// shared LND node (it only holds a `DynKVStore`, not the mint's quote table),
/// so it seeds the current LND tip to avoid scanning pre-mint history; any
/// pre-existing quote without stored cursor keys remains recoverable via
/// `check_incoming_payment_status`.
async fn ensure_bootstrap_floor(
    lnd_client: &mut client::Client,
    kv_store: &DynKVStore,
    incoming_cursor: &Mutex<IncomingCursorState>,
) -> Result<(Option<u64>, bool), Error> {
    let cached_bootstrap = lock_cursor(incoming_cursor).bootstrap_add_index;
    let db_bootstrap = read_kv_u64(kv_store, BOOTSTRAP_ADD_INDEX_KV_KEY).await?;
    let legacy_add = read_kv_u64(kv_store, LEGACY_LAST_ADD_INDEX_KV_KEY).await?;
    // Legacy backends advanced `last_add_index` on open invoice notifications,
    // so open mint invoices at or below `last_add_index` may settle during an
    // upgrade while `last_settle_index` is still unset. Use floor 0 for that
    // one-time legacy upgrade reconciliation so none are excluded.
    let legacy_floor = legacy_add.map(|_| 0);
    let existing_floor = [cached_bootstrap, db_bootstrap, legacy_floor]
        .into_iter()
        .flatten()
        .min();

    match existing_floor {
        Some(floor) => {
            let stored_floor = if db_bootstrap == Some(floor) {
                lock_cursor(incoming_cursor).record_bootstrap_floor(floor);
                floor
            } else {
                persist_and_cache_bootstrap_floor(kv_store, incoming_cursor, floor).await?
            };
            Ok((Some(stored_floor), true))
        }
        None => match list_latest_add_index(lnd_client).await? {
            Some(tip) => {
                let stored_floor =
                    persist_and_cache_bootstrap_floor(kv_store, incoming_cursor, tip).await?;
                Ok((Some(stored_floor), stored_floor < tip))
            }
            None => Ok((None, false)),
        },
    }
}

/// Ensure a durable settlement cursor or `bootstrap_add_index` floor exists
/// BEFORE calling `AddInvoice`, so a newly created invoice can never be missed
/// by reconciliation after a crash/restart while streaming is unavailable.
///
/// Returns `Ok(true)` once a durable floor or settlement cursor is guaranteed,
/// or `Ok(false)` only when LND reports `ListInvoices` unimplemented (in which
/// case the caller must persist `add_index - 1` after `AddInvoice`).
pub(crate) async fn ensure_bootstrap_floor_before_add_invoice(
    lnd_client: &mut client::Client,
    kv_store: &DynKVStore,
    incoming_cursor: &Mutex<IncomingCursorState>,
) -> Result<bool, Error> {
    {
        let cursor = lock_cursor(incoming_cursor);
        if cursor.high_water_settle > 0 || cursor.bootstrap_add_index.is_some() {
            return Ok(true);
        }
    }

    if let Some(db_settle) = read_kv_u64(kv_store, LAST_SETTLE_INDEX_KV_KEY).await? {
        if db_settle > 0 {
            let mut cursor = lock_cursor(incoming_cursor);
            cursor.advance_high_water(db_settle);
            return Ok(true);
        }
    }

    let (floor, _) = ensure_bootstrap_floor(lnd_client, kv_store, incoming_cursor).await?;
    Ok(floor.is_some())
}

/// Fallback used only when `ListInvoices` was unimplemented before `AddInvoice`:
/// durably persist `add_index - 1` and fail invoice creation if persistence fails.
pub(crate) async fn persist_bootstrap_floor_after_add_invoice(
    kv_store: &DynKVStore,
    incoming_cursor: &Mutex<IncomingCursorState>,
    add_index: u64,
) -> Result<(), Error> {
    persist_and_cache_bootstrap_floor(kv_store, incoming_cursor, add_index.saturating_sub(1))
        .await?;
    Ok(())
}

/// Fetch one page from `ListInvoices`, returning `Ok(None)` when LND reports
/// `Unimplemented`.
async fn list_invoices_page(
    lnd_client: &mut client::Client,
    req: lnrpc::ListInvoiceRequest,
) -> Result<Option<lnrpc::ListInvoiceResponse>, Error> {
    match tokio::time::timeout(RPC_TIMEOUT, lnd_client.lightning().list_invoices(req)).await {
        Ok(Ok(resp)) => Ok(Some(resp.into_inner())),
        Ok(Err(status)) if status.code() == tonic::Code::Unimplemented => {
            tracing::debug!("LND ListInvoices unimplemented; skipping zero-settle reconciliation");
            Ok(None)
        }
        Ok(Err(status)) => Err(Error::LndError(status)),
        Err(_) => Err(Error::LndError(tonic::Status::deadline_exceeded(
            "LND ListInvoices timed out",
        ))),
    }
}

/// Query LND's current highest `add_index` in O(1) to establish the bootstrap
/// floor on first startup. Returns `Ok(None)` if `ListInvoices` is
/// unimplemented.
async fn list_latest_add_index(lnd_client: &mut client::Client) -> Result<Option<u64>, Error> {
    let req = lnrpc::ListInvoiceRequest {
        pending_only: false,
        index_offset: 0,
        num_max_invoices: 1,
        reversed: true,
        ..Default::default()
    };
    Ok(list_invoices_page(lnd_client, req)
        .await?
        .map(|page| page.invoices.first().map(|inv| inv.add_index).unwrap_or(0)))
}

/// Paginate forward through `ListInvoices` from `start_offset`, invoking
/// `on_page` for each non-empty page until exhausted or `max_offset` is reached.
///
/// If a page exceeds Tonic's gRPC decode limit (`OutOfRange` / `ResourceExhausted`),
/// halves `page_size` down to 1 and retries from the same offset so large invoice
/// payloads with HTLC records cannot wedge reconciliation.
async fn paginate_invoices_forward<F>(
    lnd_client: &mut client::Client,
    start_offset: u64,
    max_offset: Option<u64>,
    mut on_page: F,
) -> Result<(), Error>
where
    F: FnMut(Vec<lnrpc::Invoice>),
{
    let mut index_offset = start_offset;
    let mut page_size = LIST_INVOICES_PAGE_SIZE;

    while max_offset.is_none_or(|cutoff| index_offset < cutoff) {
        let request_limit = match max_offset {
            Some(cutoff) => page_size.min(cutoff.saturating_sub(index_offset).max(1)),
            None => page_size,
        };
        let req = lnrpc::ListInvoiceRequest {
            pending_only: false,
            index_offset,
            num_max_invoices: request_limit,
            reversed: false,
            ..Default::default()
        };

        let page = match list_invoices_page(lnd_client, req).await {
            Ok(Some(page)) => page,
            Ok(None) => break,
            Err(Error::LndError(status))
                if matches!(
                    status.code(),
                    tonic::Code::OutOfRange | tonic::Code::ResourceExhausted
                ) && request_limit > 1 =>
            {
                let next_page_size = (request_limit / 2).max(1);
                tracing::warn!(
                    index_offset,
                    page_size = request_limit,
                    next_page_size,
                    error = %status.message(),
                    "LND ListInvoices page exceeded decode limit; retrying with smaller page size",
                );
                page_size = next_page_size;
                continue;
            }
            Err(err) => return Err(err),
        };
        let count = page.invoices.len();
        if count == 0 {
            break;
        }
        let page_max_add = page
            .invoices
            .iter()
            .map(|inv| inv.add_index)
            .max()
            .unwrap_or(index_offset);
        on_page(page.invoices);

        let next_offset = page.last_index_offset.max(page_max_add);
        if (count as u64) < request_limit || next_offset <= index_offset {
            break;
        }
        index_offset = next_offset;
    }

    Ok(())
}

#[derive(Debug, Clone)]
struct ZeroSettleCursor {
    /// Disjoint `(exclusive_start, inclusive_end)` ranges below `scanned_tip`
    /// that still contained at least one non-terminal invoice on the last scan.
    open_ranges: Vec<(u64, u64)>,
    /// Highest `add_index` scanned across prior passes. Invoices outside
    /// `open_ranges` up to `scanned_tip` are already terminal and acknowledged.
    scanned_tip: u64,
}

impl ZeroSettleCursor {
    fn from_floor(floor: u64) -> Self {
        Self {
            open_ranges: Vec::new(),
            scanned_tip: floor,
        }
    }
}

struct RangeScanResult {
    settled: Vec<lnrpc::Invoice>,
    open_ranges: Vec<(u64, u64)>,
    max_add_seen: u64,
    max_forward_settle: u64,
}

fn push_open_range(ranges: &mut Vec<(u64, u64)>, prev_terminal: u64, add_index: u64) {
    match ranges.last_mut() {
        Some((_, end)) if add_index.saturating_sub(*end) <= LIST_INVOICES_PAGE_SIZE => {
            *end = (*end).max(add_index);
        }
        _ => {
            ranges.push((prev_terminal, add_index));
        }
    }
}

fn merge_open_ranges<I>(target: &mut Vec<(u64, u64)>, incoming: I)
where
    I: IntoIterator<Item = (u64, u64)>,
{
    for (start, end) in incoming {
        match target.last_mut() {
            Some((_, prev_end))
                if start <= *prev_end
                    || end.saturating_sub(*prev_end) <= LIST_INVOICES_PAGE_SIZE =>
            {
                *prev_end = (*prev_end).max(end);
            }
            _ => target.push((start, end)),
        }
    }
}

fn is_deliverable_settled_invoice(inv: &lnrpc::Invoice) -> bool {
    inv.state() == InvoiceState::Settled
        && inv.r_hash.len() == 32
        && matches!(settled_invoice_amount_msat(inv), Ok(Some(_)))
}

/// Scan a contiguous `add_index` range `(start_offset, max_offset]` (or open-ended
/// when `max_offset` is `None`), running a confirmation sweep over earlier
/// non-terminal ranges if a later page observed a settled invoice.
async fn scan_invoice_range(
    lnd_client: &mut client::Client,
    start_offset: u64,
    max_offset: Option<u64>,
) -> Result<RangeScanResult, Error> {
    let mut settled = Vec::new();
    let mut seen_add_indices = HashSet::new();
    let mut earlier_open_ranges: Vec<(u64, u64)> = Vec::new();
    let mut recheck_ranges: Vec<(u64, u64)> = Vec::new();
    let mut max_forward_settle = 0u64;
    let mut open_ranges: Vec<(u64, u64)> = Vec::new();
    let mut prev_terminal_add = start_offset;
    let mut max_add_seen = start_offset;

    paginate_invoices_forward(lnd_client, start_offset, max_offset, |invoices| {
        let mut page_open_ranges: Vec<(u64, u64)> = Vec::new();
        let mut page_saw_settled = false;
        for inv in invoices {
            let add_index = inv.add_index;
            if max_offset.is_some_and(|cutoff| add_index > cutoff) {
                continue;
            }
            max_add_seen = max_add_seen.max(add_index);
            match inv.state() {
                InvoiceState::Settled => {
                    match (inv.r_hash.len() == 32, settled_invoice_amount_msat(&inv)) {
                        (true, Ok(Some(_))) => {
                            page_saw_settled = true;
                            max_forward_settle = max_forward_settle.max(inv.settle_index);
                            if seen_add_indices.insert(add_index) {
                                settled.push(inv);
                            }
                        }
                        (true, Ok(None)) if !inv.htlcs.is_empty() => {
                            tracing::debug!(
                                add_index,
                                settle_index = inv.settle_index,
                                "LND invoice reported SETTLED with unfinalized HTLCs; retaining in open range for recheck",
                            );
                            push_open_range(&mut open_ranges, prev_terminal_add, add_index);
                            push_open_range(&mut page_open_ranges, prev_terminal_add, add_index);
                        }
                        (true, Ok(None)) => {
                            tracing::warn!(
                                add_index,
                                settle_index = inv.settle_index,
                                "LND invoice reported SETTLED with zero finalized amount; skipping without advancing cursor",
                            );
                        }
                        (false, _) => {
                            tracing::error!(
                                add_index,
                                settle_index = inv.settle_index,
                                "LND returned invalid payment hash; discarding malformed invoice without advancing cursor",
                            );
                        }
                        (true, Err(err)) => {
                            tracing::error!(
                                add_index,
                                settle_index = inv.settle_index,
                                amt_paid_msat = inv.amt_paid_msat,
                                error = %err,
                                "LND returned invalid settled invoice amount; discarding malformed invoice without advancing cursor",
                            );
                        }
                    }
                    prev_terminal_add = prev_terminal_add.max(add_index);
                }
                InvoiceState::Canceled => {
                    prev_terminal_add = prev_terminal_add.max(add_index);
                }
                _ => {
                    push_open_range(&mut open_ranges, prev_terminal_add, add_index);
                    push_open_range(&mut page_open_ranges, prev_terminal_add, add_index);
                    prev_terminal_add = prev_terminal_add.max(add_index);
                }
            }
        }
        if page_saw_settled && !earlier_open_ranges.is_empty() {
            recheck_ranges = earlier_open_ranges.clone();
        }
        merge_open_ranges(&mut earlier_open_ranges, page_open_ranges);
    })
    .await?;

    if max_forward_settle > 0 {
        for (start, end) in recheck_ranges {
            paginate_invoices_forward(lnd_client, start, Some(end), |invoices| {
                for inv in invoices {
                    if inv.add_index <= end
                        && inv.settle_index <= max_forward_settle
                        && is_deliverable_settled_invoice(&inv)
                        && seen_add_indices.insert(inv.add_index)
                    {
                        settled.push(inv);
                    }
                }
            })
            .await?;
        }
    }

    Ok(RangeScanResult {
        settled,
        open_ranges,
        max_add_seen,
        max_forward_settle,
    })
}

/// Reconcile settled invoices from `cursor` in ascending `settle_index` order
/// while no `settle_index` has been checkpointed yet.
///
/// Tracks disjoint bounded `open_ranges` for non-terminal invoices alongside
/// `scanned_tip`, so follow-up polls only re-read active open windows plus new
/// invoices above `scanned_tip` and never re-scan settled suffix pages.
async fn list_settled_invoices_for_cursor(
    lnd_client: &mut client::Client,
    cursor: &mut ZeroSettleCursor,
) -> Result<Vec<lnrpc::Invoice>, Error> {
    let mut settled = Vec::new();
    let mut seen_add_indices = HashSet::new();
    let mut next_open_ranges: Vec<(u64, u64)> = Vec::new();
    let mut recheck_ranges: Vec<(u64, u64)> = Vec::new();
    let mut max_forward_settle = 0u64;

    for &(start, end) in &cursor.open_ranges {
        let scan = scan_invoice_range(lnd_client, start, Some(end)).await?;
        if scan.max_forward_settle > 0 {
            max_forward_settle = max_forward_settle.max(scan.max_forward_settle);
            recheck_ranges = next_open_ranges.clone();
        }
        for inv in scan.settled {
            if seen_add_indices.insert(inv.add_index) {
                settled.push(inv);
            }
        }
        merge_open_ranges(&mut next_open_ranges, scan.open_ranges);
    }

    let tail_scan = scan_invoice_range(lnd_client, cursor.scanned_tip, None).await?;
    if tail_scan.max_forward_settle > 0 {
        max_forward_settle = max_forward_settle.max(tail_scan.max_forward_settle);
        recheck_ranges = next_open_ranges.clone();
    }
    for inv in tail_scan.settled {
        if seen_add_indices.insert(inv.add_index) {
            settled.push(inv);
        }
    }
    merge_open_ranges(&mut next_open_ranges, tail_scan.open_ranges);

    if max_forward_settle > 0 {
        for (start, end) in recheck_ranges {
            paginate_invoices_forward(lnd_client, start, Some(end), |invoices| {
                for inv in invoices {
                    if inv.add_index <= end
                        && inv.settle_index <= max_forward_settle
                        && is_deliverable_settled_invoice(&inv)
                        && seen_add_indices.insert(inv.add_index)
                    {
                        settled.push(inv);
                    }
                }
            })
            .await?;
        }
    }

    let scanned_tip = cursor.scanned_tip.max(tail_scan.max_add_seen);
    *cursor = ZeroSettleCursor {
        open_ranges: next_open_ranges,
        scanned_tip,
    };

    settled.sort_by_key(|inv| (inv.settle_index, inv.add_index));
    Ok(settled)
}

async fn list_reconciled_if_cursor(
    lnd_client: &mut client::Client,
    cursor: Option<&mut ZeroSettleCursor>,
) -> Result<Vec<lnrpc::Invoice>, Error> {
    match cursor {
        Some(c) => list_settled_invoices_for_cursor(lnd_client, c).await,
        None => Ok(Vec::new()),
    }
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

enum IncomingItem {
    Reconciled(lnrpc::Invoice),
    ReconciliationComplete,
    Live(lnrpc::Invoice),
}

enum ZeroSettlePhase {
    AwaitingHeaders {
        sub_task: AbortOnDrop<Result<tonic::Streaming<lnrpc::Invoice>, tonic::Status>>,
        backoff: Duration,
        pending: VecDeque<lnrpc::Invoice>,
        run_post_registration_sweep: bool,
    },
    PostRegistration {
        pending: VecDeque<lnrpc::Invoice>,
        live: tonic::Streaming<lnrpc::Invoice>,
    },
    Live(tonic::Streaming<lnrpc::Invoice>),
    Done,
}

impl ZeroSettlePhase {
    fn awaiting_headers(
        sub_task: AbortOnDrop<Result<tonic::Streaming<lnrpc::Invoice>, tonic::Status>>,
        pending: Vec<lnrpc::Invoice>,
        run_post_registration_sweep: bool,
    ) -> Self {
        Self::AwaitingHeaders {
            sub_task,
            backoff: INCOMING_RECONNECT_INITIAL_BACKOFF,
            pending: VecDeque::from(pending),
            run_post_registration_sweep,
        }
    }
}

/// Drive zero-settle reconciliation and transition into the live
/// `SubscribeInvoices` stream.
///
/// While `AwaitingHeaders`, polls `ListInvoices(floor)` with bounded backoff if
/// LND withholds response headers, then runs a final post-registration sweep,
/// emits [`IncomingItem::ReconciliationComplete`], and hands off to `Live`.
fn zero_settle_stream(
    initial: ZeroSettlePhase,
    lnd_client: client::Client,
    cursor: Option<ZeroSettleCursor>,
) -> Pin<Box<dyn Stream<Item = Result<IncomingItem, tonic::Status>> + Send>> {
    Box::pin(futures::stream::unfold(
        (initial, lnd_client, cursor),
        |(mut phase, mut lnd_client, mut cursor)| async move {
            loop {
                match phase {
                    ZeroSettlePhase::AwaitingHeaders {
                        mut sub_task,
                        mut backoff,
                        mut pending,
                        run_post_registration_sweep,
                    } => {
                        if let Some(inv) = pending.pop_front() {
                            return Some((
                                Ok(IncomingItem::Reconciled(inv)),
                                (
                                    ZeroSettlePhase::AwaitingHeaders {
                                        sub_task,
                                        backoff,
                                        pending,
                                        run_post_registration_sweep,
                                    },
                                    lnd_client,
                                    cursor,
                                ),
                            ));
                        }

                        let wake = tokio::select! {
                            biased;
                            res = &mut sub_task.0 => Some(res),
                            _ = tokio::time::sleep(backoff) => None,
                        };

                        match wake {
                            Some(Ok(Ok(live))) => {
                                let pass2 = if run_post_registration_sweep {
                                    match list_reconciled_if_cursor(
                                        &mut lnd_client,
                                        cursor.as_mut(),
                                    )
                                    .await
                                    {
                                        Ok(items) => VecDeque::from(items),
                                        Err(err) => {
                                            return Some((
                                                Err(tonic::Status::unavailable(err.to_string())),
                                                (ZeroSettlePhase::Done, lnd_client, cursor),
                                            ));
                                        }
                                    }
                                } else {
                                    VecDeque::new()
                                };
                                phase = ZeroSettlePhase::PostRegistration {
                                    pending: pass2,
                                    live,
                                };
                            }
                            Some(Ok(Err(status))) => {
                                return Some((
                                    Err(status),
                                    (ZeroSettlePhase::Done, lnd_client, cursor),
                                ));
                            }
                            Some(Err(err)) => {
                                return Some((
                                    Err(tonic::Status::internal(format!(
                                        "LND subscribe_invoices task failed: {err}"
                                    ))),
                                    (ZeroSettlePhase::Done, lnd_client, cursor),
                                ));
                            }
                            None => {
                                backoff = backoff
                                    .saturating_mul(2)
                                    .min(INCOMING_RECONNECT_MAX_BACKOFF);
                                match list_reconciled_if_cursor(&mut lnd_client, cursor.as_mut())
                                    .await
                                {
                                    Ok(items) => {
                                        pending.extend(items);
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            error = %err,
                                            "LND: Follow-up zero-settle ListInvoices poll failed; retrying",
                                        );
                                    }
                                }
                                phase = ZeroSettlePhase::AwaitingHeaders {
                                    sub_task,
                                    backoff,
                                    pending,
                                    run_post_registration_sweep: true,
                                };
                            }
                        }
                    }
                    ZeroSettlePhase::PostRegistration { mut pending, live } => {
                        if let Some(inv) = pending.pop_front() {
                            return Some((
                                Ok(IncomingItem::Reconciled(inv)),
                                (
                                    ZeroSettlePhase::PostRegistration { pending, live },
                                    lnd_client,
                                    cursor,
                                ),
                            ));
                        }
                        return Some((
                            Ok(IncomingItem::ReconciliationComplete),
                            (ZeroSettlePhase::Live(live), lnd_client, cursor),
                        ));
                    }
                    ZeroSettlePhase::Live(mut live) => match live.next().await {
                        Some(res) => {
                            return Some((
                                res.map(IncomingItem::Live),
                                (ZeroSettlePhase::Live(live), lnd_client, cursor),
                            ));
                        }
                        None => return None,
                    },
                    ZeroSettlePhase::Done => return None,
                }
            }
        },
    ))
}

/// Compute the finalized settled amount for a `SETTLED` LND invoice.
///
/// When LND includes HTLC records, sums only `SETTLED` HTLC amounts so
/// non-finalized HTLCs are excluded, returning `Ok(None)` if no positive HTLC
/// amount is settled. Falls back to `amt_paid_msat` when the HTLC list is
/// empty, returning `Ok(None)` if `amt_paid_msat` is zero.
pub(crate) fn settled_invoice_amount_msat(inv: &lnrpc::Invoice) -> Result<Option<u64>, Error> {
    let amt_paid_msat = u64::try_from(inv.amt_paid_msat).map_err(|_| Error::AmountOverflow)?;
    if !inv.htlcs.is_empty() {
        let mut total_msat: u64 = 0;
        for htlc in inv
            .htlcs
            .iter()
            .filter(|htlc| htlc.state() == lnrpc::InvoiceHtlcState::Settled)
        {
            total_msat = total_msat
                .checked_add(htlc.amt_msat)
                .ok_or(Error::AmountOverflow)?;
        }
        return Ok((total_msat > 0).then_some(total_msat));
    }
    Ok((amt_paid_msat > 0).then_some(amt_paid_msat))
}

/// Validate a settled LND invoice and construct its unacknowledged replay entry.
///
/// Invoices with an invalid payment hash, unfinalized HTLCs, or negative/overflowing
/// amounts are discarded without advancing `settle_index` so one corrupt LND
/// record cannot credit invalid funds or permanently wedge replay.
fn parse_settled_invoice(
    inv: lnrpc::Invoice,
    persist_cursor: bool,
) -> Option<UnackedIncomingInvoice> {
    let Ok(hash_slice): Result<[u8; 32], _> = inv.r_hash.as_slice().try_into() else {
        tracing::error!(
            add_index = inv.add_index,
            settle_index = inv.settle_index,
            "LND returned invalid payment hash; discarding malformed invoice without advancing cursor",
        );
        return None;
    };
    let amt_paid_msat = match settled_invoice_amount_msat(&inv) {
        Ok(Some(amt)) => amt,
        Ok(None) => {
            tracing::warn!(
                add_index = inv.add_index,
                settle_index = inv.settle_index,
                "LND invoice reported SETTLED with zero finalized amount; skipping without advancing cursor",
            );
            return None;
        }
        Err(err) => {
            tracing::error!(
                add_index = inv.add_index,
                settle_index = inv.settle_index,
                amt_paid_msat = inv.amt_paid_msat,
                error = %err,
                "LND returned invalid settled invoice amount; discarding malformed invoice without advancing cursor",
            );
            return None;
        }
    };

    let hash = hex::encode(hash_slice);
    Some(UnackedIncomingInvoice {
        wait_response: WaitPaymentResponse {
            payment_identifier: PaymentIdentifier::PaymentHash(hash_slice),
            payment_amount: Amount::new(amt_paid_msat, CurrencyUnit::Msat),
            payment_id: hash,
        },
        settle_index: inv.settle_index,
        persist_cursor,
        persisted_replay: false,
    })
}

/// Run an in-flight KV write, allowing up to [`INCOMING_KV_SHUTDOWN_TIMEOUT`]
/// once cancellation fires so healthy writes finish cleanly without letting a
/// stalled KV backend hang `Lnd::stop()`.
async fn run_with_shutdown_grace<F, T>(task_cancel: &CancellationToken, fut: F) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(fut);
    if !task_cancel.is_cancelled() {
        tokio::select! {
            biased;
            result = &mut fut => return Some(result),
            _ = task_cancel.cancelled() => {}
        }
    }
    tokio::time::timeout(INCOMING_KV_SHUTDOWN_TIMEOUT, &mut fut)
        .await
        .ok()
}

struct IncomingInvoiceSupervisor {
    lnd_client: client::Client,
    tx: tokio::sync::mpsc::Sender<(Event, tokio::sync::oneshot::Sender<()>)>,
    kv_store: DynKVStore,
    incoming_cursor: Arc<Mutex<IncomingCursorState>>,
    task_cancel: CancellationToken,
    pending_reconciled_settle: u64,
    reconciled_settle_indices: HashSet<u64>,
    shutdown_error: Option<Error>,
}

impl IncomingInvoiceSupervisor {
    async fn persist_settle_best_effort(&self, settle_index: u64, context: &str) {
        match run_with_shutdown_grace(
            &self.task_cancel,
            persist_settle_index(&self.kv_store, settle_index),
        )
        .await
        {
            Some(Ok(())) => {}
            Some(Err(err)) => {
                tracing::warn!(
                    settle_index,
                    error = %err,
                    "LND: Failed to persist {context} settle_index; retaining cursor in memory for retry",
                );
            }
            None => {
                tracing::warn!(
                    settle_index,
                    "LND: Timed out persisting {context} settle_index during shutdown; retaining cursor in memory",
                );
            }
        }
    }

    async fn deliver_parsed_invoice(&mut self, parsed: UnackedIncomingInvoice) -> bool {
        tracing::info!(
            "LND: Payment for {} with amount {} msat",
            parsed.wait_response.payment_id,
            parsed.wait_response.payment_amount.value()
        );
        self.deliver_and_checkpoint(parsed).await
    }

    /// Persist an out-of-order incoming replay entry before delivery.
    ///
    /// Coordinates against concurrent acknowledgement deletions via
    /// `replay_lock` so a retry or in-flight write can never leave a durable
    /// replay entry behind after another subscriber acknowledges the same
    /// payment.
    ///
    /// While the task is active, failed writes retry with exponential backoff.
    /// Once cancellation fires, any in-flight write gets at most
    /// [`INCOMING_KV_SHUTDOWN_TIMEOUT`] to finish so a healthy write remains
    /// durable across shutdown without allowing a failing or stalled KV backend
    /// to wedge `Lnd::stop()`. Any failure or timeout during shutdown is
    /// recorded on `self.shutdown_error` so `Lnd::stop()` reports it.
    async fn persist_out_of_order_replay(
        &mut self,
        item: &UnackedIncomingInvoice,
        encoded: &[u8],
        replay_lock: &ReplayKeyLock,
    ) -> PersistReplayOutcome {
        let payment_id = &item.wait_response.payment_id;
        let settle_index = item.settle_index;
        let mut backoff = INCOMING_RECONNECT_INITIAL_BACKOFF;
        loop {
            let attempt = run_with_shutdown_grace(&self.task_cancel, async {
                let mut guard = replay_lock.lock().await;
                if guard.acked
                    || lock_cursor(&self.incoming_cursor).is_acked(payment_id, settle_index)
                {
                    guard.acked = true;
                    return Ok(PersistReplayOutcome::AlreadyAcked);
                }
                if guard.persisted {
                    return Ok(PersistReplayOutcome::Persisted);
                }

                guard.maybe_persisted = true;
                write_or_remove_unacked_replay(&self.kv_store, payment_id, Some(encoded)).await?;

                let acked_during_write = {
                    let mut cursor = lock_cursor(&self.incoming_cursor);
                    if cursor.is_acked(payment_id, settle_index) {
                        true
                    } else {
                        cursor.mark_persisted_replay(payment_id);
                        false
                    }
                };
                if acked_during_write {
                    guard.acked = true;
                    match write_or_remove_unacked_replay(&self.kv_store, payment_id, None).await {
                        Ok(()) => {
                            guard.persisted = false;
                            guard.maybe_persisted = false;
                        }
                        Err(err) => {
                            tracing::warn!(
                                payment_id = %payment_id,
                                error = %err,
                                "LND: Failed to clean up replay entry written concurrently with acknowledgement",
                            );
                        }
                    }
                    return Ok(PersistReplayOutcome::AlreadyAcked);
                }
                guard.persisted = true;
                Ok(PersistReplayOutcome::Persisted)
            })
            .await;

            match attempt {
                Some(Ok(outcome)) => return outcome,
                Some(Err(err)) => {
                    if lock_cursor(&self.incoming_cursor).is_acked(payment_id, settle_index) {
                        return PersistReplayOutcome::AlreadyAcked;
                    }
                    if self.task_cancel.is_cancelled() {
                        tracing::error!(
                            payment_id = %payment_id,
                            settle_index,
                            error = %err,
                            "LND: Failed to persist out-of-order incoming replay entry during shutdown; aborting retry",
                        );
                        self.shutdown_error.get_or_insert(err);
                        return PersistReplayOutcome::Aborted;
                    }
                    let wait = backoff;
                    backoff = backoff
                        .saturating_mul(2)
                        .min(INCOMING_RECONNECT_MAX_BACKOFF);
                    tracing::warn!(
                        payment_id = %payment_id,
                        settle_index,
                        error = %err,
                        "LND: Failed to persist out-of-order incoming replay entry; retrying before delivery",
                    );
                    tokio::select! {
                        biased;
                        _ = self.task_cancel.cancelled() => {
                            if lock_cursor(&self.incoming_cursor).is_acked(payment_id, settle_index) {
                                return PersistReplayOutcome::AlreadyAcked;
                            }
                            tracing::error!(
                                payment_id = %payment_id,
                                settle_index,
                                "LND: Cancelled while waiting to retry out-of-order incoming replay persistence",
                            );
                            self.shutdown_error.get_or_insert(err);
                            return PersistReplayOutcome::Aborted;
                        }
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
                None => {
                    if lock_cursor(&self.incoming_cursor).is_acked(payment_id, settle_index) {
                        return PersistReplayOutcome::AlreadyAcked;
                    }
                    tracing::error!(
                        payment_id = %payment_id,
                        settle_index,
                        "LND: Timed out persisting out-of-order incoming replay entry during shutdown",
                    );
                    self.shutdown_error.get_or_insert_with(|| {
                        Error::Database(format!(
                            "timed out persisting out-of-order incoming replay entry {} during shutdown",
                            payment_id
                        ))
                    });
                    return PersistReplayOutcome::Aborted;
                }
            }
        }
    }

    /// Deliver an incoming settlement and checkpoint `settle_index` once the
    /// consumer polls for the next stream item.
    ///
    /// Because [`cdk_common::payment::MintPayment::wait_payment_event`] returns
    /// a plain `Stream<Item = Event>` without an explicit acknowledgement
    /// callback, polling for the next item is the acknowledgement boundary:
    /// cancellation or drop before the next poll retains the invoice for
    /// replay, whereas a consumer that logs an error and keeps polling will
    /// advance the cursor (and rely on
    /// [`cdk_common::payment::MintPayment::check_incoming_payment_status`] for
    /// recovery).
    async fn deliver_and_checkpoint(&mut self, mut item: UnackedIncomingInvoice) -> bool {
        let enqueue_outcome = lock_cursor(&self.incoming_cursor).enqueue_unacked(&item);

        // If `last_settle_index` has already reached or passed this settlement,
        // LND will not replay it after a crash/restart. Persist a durable
        // replay record BEFORE yielding to the consumer until acknowledged.
        match enqueue_outcome {
            ReplayEnqueueOutcome::NotNeeded => {}
            ReplayEnqueueOutcome::AlreadyPersisted => {
                item.persisted_replay = true;
            }
            ReplayEnqueueOutcome::NeedsPersist(replay_lock) => {
                if let Some(encoded) = item.encode_replay() {
                    match self
                        .persist_out_of_order_replay(&item, &encoded, &replay_lock)
                        .await
                    {
                        PersistReplayOutcome::Persisted => {
                            item.persisted_replay = true;
                        }
                        PersistReplayOutcome::AlreadyAcked => {}
                        PersistReplayOutcome::Aborted => {
                            return false;
                        }
                    }
                    if self.task_cancel.is_cancelled() {
                        return false;
                    }
                }
            }
        }

        let event = Event::PaymentReceived(item.wait_response.clone());
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        tokio::select! {
            biased;
            _ = self.task_cancel.cancelled() => return false,
            res = self.tx.send((event, ack_tx)) => {
                if res.is_err() {
                    self.task_cancel.cancel();
                    return false;
                }
            }
        }
        let acked = tokio::select! {
            biased;
            _ = self.task_cancel.cancelled() => return false,
            res = ack_rx => match res {
                Ok(()) => true,
                Err(_) => {
                    self.task_cancel.cancel();
                    false
                }
            },
        };
        if !acked {
            return false;
        }

        // Atomically record acknowledgement and compute the highest contiguous
        // durable `settle_index` that does not skip any unpersisted unacked
        // lower settlement. Reconciled items defer durable cursor persistence
        // until `IncomingItem::ReconciliationComplete`.
        let (replay_cleanup, settle_to_persist) =
            lock_cursor(&self.incoming_cursor).ack_item(&item);

        if let Some((replay_lock, was_persisted)) = replay_cleanup {
            match run_with_shutdown_grace(&self.task_cancel, async {
                let mut guard = replay_lock.lock().await;
                let already_cleaned = guard.acked && !guard.persisted && !guard.maybe_persisted;
                guard.acked = true;
                if !already_cleaned && (was_persisted || guard.persisted || guard.maybe_persisted) {
                    write_or_remove_unacked_replay(
                        &self.kv_store,
                        &item.wait_response.payment_id,
                        None,
                    )
                    .await?;
                    guard.persisted = false;
                    guard.maybe_persisted = false;
                }
                Ok::<(), Error>(())
            })
            .await
            {
                Some(Ok(())) => {}
                Some(Err(err)) => {
                    tracing::warn!(
                        payment_id = %item.wait_response.payment_id,
                        error = %err,
                        "LND: Failed to delete acknowledged incoming replay entry",
                    );
                }
                None => {
                    tracing::warn!(
                        payment_id = %item.wait_response.payment_id,
                        "LND: Timed out deleting acknowledged incoming replay entry during shutdown",
                    );
                }
            }
        }
        if settle_to_persist > 0 {
            self.persist_settle_best_effort(settle_to_persist, "acknowledged")
                .await;
        }
        !self.task_cancel.is_cancelled()
    }

    async fn commit_reconciled_cursor(&mut self) {
        if self.pending_reconciled_settle == 0 {
            return;
        }
        let settle_to_persist = {
            let mut cursor = lock_cursor(&self.incoming_cursor);
            cursor.advance_high_water(self.pending_reconciled_settle);
            cursor.safe_durable_settle()
        };
        self.pending_reconciled_settle = 0;
        if settle_to_persist > 0 {
            self.persist_settle_best_effort(settle_to_persist, "reconciled")
                .await;
        }
    }

    async fn drain_unacked(&mut self) -> bool {
        if self.task_cancel.is_cancelled() {
            return false;
        }

        let mut backoff = INCOMING_RECONNECT_INITIAL_BACKOFF;
        let persisted = loop {
            let loaded = tokio::select! {
                biased;
                _ = self.task_cancel.cancelled() => return false,
                result = load_persisted_unacked_replays(&self.kv_store) => result,
            };
            match loaded {
                Ok(items) => break items,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "LND: Failed to load persisted incoming replay entries; retrying with backoff",
                    );
                    let wait = backoff;
                    backoff = backoff
                        .saturating_mul(2)
                        .min(INCOMING_RECONNECT_MAX_BACKOFF);
                    tokio::select! {
                        biased;
                        _ = self.task_cancel.cancelled() => return false,
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
            }
        };

        let pending_replay =
            lock_cursor(&self.incoming_cursor).merge_persisted_and_snapshot(persisted);
        for item in pending_replay {
            if !self.deliver_and_checkpoint(item).await {
                return false;
            }
        }
        !self.task_cancel.is_cancelled()
    }
}

#[async_trait]
impl SupervisedStream for IncomingInvoiceSupervisor {
    type Item = IncomingItem;
    type ConnectError = Error;
    type StreamError = tonic::Status;
    type Stream = Pin<Box<dyn Stream<Item = Result<Self::Item, Self::StreamError>> + Send>>;

    fn name(&self) -> &str {
        "lnd incoming invoices"
    }

    fn backoff_policy(&self) -> BackoffPolicy {
        BackoffPolicy {
            initial_connect_backoff: INCOMING_RECONNECT_INITIAL_BACKOFF,
            max_connect_backoff: INCOMING_RECONNECT_MAX_BACKOFF,
        }
    }

    async fn connect(&mut self) -> Result<Self::Stream, Self::ConnectError> {
        let db_settle = read_kv_u64(&self.kv_store, LAST_SETTLE_INDEX_KV_KEY)
            .await?
            .unwrap_or(0);
        let settle_index = {
            let mut cursor = lock_cursor(&self.incoming_cursor);
            cursor.advance_high_water(db_settle);
            cursor.safe_durable_settle()
        };

        // Flush any previously acknowledged high-water cursor that failed to
        // persist before reopening LND.
        if settle_index > db_settle {
            self.persist_settle_best_effort(settle_index, "retained")
                .await;
        }

        // Leave `add_index` at 0 so LND replays missed settlements strictly in
        // ascending `settle_index` order when `settle_index > 0`.
        let stream_req = lnrpc::InvoiceSubscription {
            add_index: 0,
            settle_index,
        };

        tracing::debug!(
            "LND: Starting invoice subscription with add_index: {}, settle_index: {}",
            stream_req.add_index,
            stream_req.settle_index
        );

        if settle_index > 0 {
            self.pending_reconciled_settle = 0;
            self.reconciled_settle_indices.clear();
            let live_stream = self
                .lnd_client
                .lightning()
                .subscribe_invoices(stream_req)
                .await
                .map_err(Error::LndError)?
                .into_inner();
            return Ok(Box::pin(live_stream.map(|res| res.map(IncomingItem::Live))));
        }

        // When `settle_index == 0`, LND's `SubscribeInvoices(0, 0)` provides no
        // historical replay and may withhold HTTP/2 response headers until the
        // first invoice event arrives. Start `SubscribeInvoices` in the
        // background before listing so Pass 1 can deliver already-settled
        // invoices immediately, run bounded follow-up polls if headers remain
        // withheld on an idle node, and only commit the reconciled cursor once
        // `SubscribeInvoices` has succeeded and the post-registration sweep
        // finishes.
        let mut sub_client = self.lnd_client.clone();
        let mut sub_task = AbortOnDrop(tokio::spawn(async move {
            sub_client
                .lightning()
                .subscribe_invoices(stream_req)
                .await
                .map(|resp| resp.into_inner())
        }));

        let (effective_floor, need_pass1) =
            ensure_bootstrap_floor(&mut self.lnd_client, &self.kv_store, &self.incoming_cursor)
                .await?;

        let pass1_covered_registration = need_pass1 && sub_task.0.is_finished();
        let mut poll_cursor = effective_floor.map(ZeroSettleCursor::from_floor);
        let mut backlog_pass1 = if need_pass1 {
            list_reconciled_if_cursor(&mut self.lnd_client, poll_cursor.as_mut()).await?
        } else {
            Vec::new()
        };
        // Skip settlements already acknowledged on an earlier failed bootstrap
        // attempt so reconnects neither redeliver large backlogs nor defeat
        // connect backoff, while still delivering previously unseen indices.
        {
            let cursor = lock_cursor(&self.incoming_cursor);
            backlog_pass1.retain(|inv| {
                if inv.settle_index > 0
                    && (self.reconciled_settle_indices.contains(&inv.settle_index)
                        || cursor.is_settle_acked(inv.settle_index))
                {
                    self.reconciled_settle_indices.insert(inv.settle_index);
                    self.pending_reconciled_settle =
                        self.pending_reconciled_settle.max(inv.settle_index);
                    false
                } else {
                    true
                }
            });
        }

        // When Pass 1 found no backlog, wait briefly for `SubscribeInvoices` so
        // immediate RPC failures (e.g. Unavailable) surface as `connect()`
        // errors with exponential backoff. If headers are still withheld on an
        // idle LND node, hand off to bounded follow-up polling without blocking
        // indefinitely on headers.
        let initial_phase = if backlog_pass1.is_empty() {
            let wake = tokio::select! {
                biased;
                res = &mut sub_task.0 => Some(res),
                _ = tokio::time::sleep(INCOMING_RECONNECT_INITIAL_BACKOFF) => None,
            };

            match wake {
                Some(res) => {
                    let live = res
                        .map_err(|err| {
                            Error::LndError(tonic::Status::internal(format!(
                                "LND subscribe_invoices task failed: {err}"
                            )))
                        })?
                        .map_err(Error::LndError)?;
                    let pass2 = if !pass1_covered_registration {
                        list_reconciled_if_cursor(&mut self.lnd_client, poll_cursor.as_mut())
                            .await?
                    } else {
                        Vec::new()
                    };
                    ZeroSettlePhase::PostRegistration {
                        pending: VecDeque::from(pass2),
                        live,
                    }
                }
                None => {
                    let followup =
                        list_reconciled_if_cursor(&mut self.lnd_client, poll_cursor.as_mut())
                            .await?;
                    ZeroSettlePhase::awaiting_headers(sub_task, followup, true)
                }
            }
        } else {
            ZeroSettlePhase::awaiting_headers(sub_task, backlog_pass1, !pass1_covered_registration)
        };

        Ok(zero_settle_stream(
            initial_phase,
            self.lnd_client.clone(),
            poll_cursor,
        ))
    }

    async fn on_message(&mut self, item: Self::Item) {
        match item {
            IncomingItem::Reconciled(inv) => {
                if inv.settle_index > 0
                    && self.reconciled_settle_indices.contains(&inv.settle_index)
                {
                    self.pending_reconciled_settle =
                        self.pending_reconciled_settle.max(inv.settle_index);
                    return;
                }
                let Some(parsed) = parse_settled_invoice(inv, false) else {
                    return;
                };
                let settle_index = parsed.settle_index;
                let already_acked = lock_cursor(&self.incoming_cursor)
                    .is_acked(&parsed.wait_response.payment_id, settle_index);
                let delivered = already_acked || self.deliver_parsed_invoice(parsed).await;
                if delivered && settle_index > 0 {
                    self.reconciled_settle_indices.insert(settle_index);
                    self.pending_reconciled_settle =
                        self.pending_reconciled_settle.max(settle_index);
                }
            }
            IncomingItem::ReconciliationComplete => {
                self.commit_reconciled_cursor().await;
            }
            IncomingItem::Live(msg) => {
                if msg.state() == InvoiceState::Settled {
                    if msg.settle_index > 0
                        && self.reconciled_settle_indices.remove(&msg.settle_index)
                    {
                        tracing::debug!(
                            settle_index = msg.settle_index,
                            "LND: Skipping settled invoice already delivered during zero-settle reconciliation",
                        );
                        return;
                    }
                    if let Some(parsed) = parse_settled_invoice(msg, true) {
                        self.deliver_parsed_invoice(parsed).await;
                    }
                } else {
                    tracing::debug!(
                        "LND: Received non-settled invoice, continuing to wait for settled invoices"
                    );
                }
            }
        }
    }

    async fn on_shutdown(&mut self) {
        tracing::info!("Waiting for lnd invoice ending");
    }
}

/// Cloneable handle for a background incoming invoice supervisor task.
///
/// Backed by a `watch` channel so multiple concurrent or retried `Lnd::stop()`
/// callers can all await the same in-flight task without losing completion
/// status if an earlier `stop()` future is dropped.
#[derive(Debug, Clone)]
pub(crate) struct IncomingTaskHandle {
    done: tokio::sync::watch::Receiver<Option<Result<(), String>>>,
    runtime_id: tokio::runtime::Id,
}

impl IncomingTaskHandle {
    pub(crate) fn is_finished(&self) -> bool {
        self.done.borrow().is_some() || self.done.has_changed().is_err()
    }

    pub(crate) fn is_finished_ok(&self) -> bool {
        matches!(self.done.borrow().as_ref(), Some(Ok(())))
    }

    pub(crate) fn same_task(&self, other: &Self) -> bool {
        self.done.same_channel(&other.done)
    }

    pub(crate) async fn join(&self) -> Result<(), Error> {
        let mut rx = self.done.clone();
        if let Some(result) = rx.borrow().as_ref() {
            return match result {
                Ok(()) => Ok(()),
                Err(msg) => Err(Error::Database(msg.clone())),
            };
        }
        let foreign_runtime = tokio::runtime::Handle::try_current()
            .is_ok_and(|handle| handle.id() != self.runtime_id);
        let wait = rx.wait_for(|state| state.is_some());
        let waited = if foreign_runtime {
            match tokio::time::timeout(INCOMING_KV_SHUTDOWN_TIMEOUT, wait).await {
                Ok(res) => res,
                Err(_) => {
                    return Err(Error::Database(
                        "incoming invoice task on another runtime did not finish during shutdown"
                            .to_owned(),
                    ));
                }
            }
        } else {
            wait.await
        };
        let result = match waited {
            Ok(guard) => match guard.as_ref() {
                Some(Ok(())) => Ok(()),
                Some(Err(msg)) => Err(Error::Database(msg.clone())),
                None => Ok(()),
            },
            Err(_) => Err(Error::Database(
                "incoming invoice task failed during shutdown".to_owned(),
            )),
        };
        result
    }
}

/// Drive incoming `SubscribeInvoices` in an independent reconnecting task so
/// idle streams, KV checkpoints, and transport errors do not block
/// `wait_payment_event()`.
pub(crate) fn spawn_incoming_invoice_stream(
    lnd_client: client::Client,
    kv_store: DynKVStore,
    incoming_cursor: Arc<Mutex<IncomingCursorState>>,
    cancel: CancellationToken,
) -> (
    Pin<Box<dyn Stream<Item = Event> + Send>>,
    IncomingTaskHandle,
) {
    let (tx, rx) = tokio::sync::mpsc::channel::<(Event, tokio::sync::oneshot::Sender<()>)>(1);
    let (done_tx, done_rx) = tokio::sync::watch::channel(None::<Result<(), String>>);
    let runtime_id = tokio::runtime::Handle::current().id();
    let mut supervisor = IncomingInvoiceSupervisor {
        lnd_client,
        tx,
        kv_store,
        incoming_cursor,
        task_cancel: cancel.clone(),
        pending_reconciled_settle: 0,
        reconciled_settle_indices: HashSet::new(),
        shutdown_error: None,
    };

    tokio::spawn(async move {
        if supervisor.drain_unacked().await {
            let shutdown = supervisor.task_cancel.clone();
            supervisor.supervise(shutdown.cancelled()).await;
        }
        let result = match supervisor.shutdown_error {
            Some(err) => Err(err.to_string()),
            None => Ok(()),
        };
        let _ = done_tx.send(Some(result));
    });
    let handle = IncomingTaskHandle {
        done: done_rx,
        runtime_id,
    };

    // Polling for the next item acknowledges the previously yielded item (the
    // strongest boundary available under `MintPayment::wait_payment_event`'s
    // `Stream<Item = Event>` contract).
    let stream = Box::pin(futures::stream::unfold(
        (rx, cancel, None::<tokio::sync::oneshot::Sender<()>>),
        |(mut rx, cancel, previous_ack)| async move {
            if let Some(ack) = previous_ack {
                let _ = ack.send(());
            }
            let (event, ack) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return None,
                item = rx.recv() => item?,
            };
            Some((event, (rx, cancel, Some(ack))))
        },
    ));
    (stream, handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unacked_item(
        hash_byte: u8,
        settle_index: u64,
        persisted_replay: bool,
    ) -> UnackedIncomingInvoice {
        let hash = [hash_byte; 32];
        UnackedIncomingInvoice {
            wait_response: WaitPaymentResponse {
                payment_identifier: PaymentIdentifier::PaymentHash(hash),
                payment_amount: Amount::new(1_000, CurrencyUnit::Msat),
                payment_id: hex::encode(hash),
            },
            settle_index,
            persist_cursor: true,
            persisted_replay,
        }
    }

    #[test]
    fn safe_durable_settle_caps_cursor_below_unpersisted_unacked_settlement() {
        let mut cursor = IncomingCursorState::default();
        let inv_10 = unacked_item(10, 10, false);
        let inv_20 = unacked_item(20, 20, false);
        cursor.unacked.push_back(inv_10.clone());
        cursor.unacked.push_back(inv_20.clone());

        // Acking higher settle_index 20 while 10 is still unacked and
        // unpersisted must cap durable cursor at 9 so LND replays 10 on crash.
        cursor.record_acked(inv_20.wait_response.payment_id, 20, true);
        assert_eq!(cursor.high_water_settle, 20);
        assert_eq!(cursor.safe_durable_settle(), 9);

        // Once 10 is acknowledged, durable cursor unblocks to 20.
        cursor.record_acked(inv_10.wait_response.payment_id, 10, true);
        assert_eq!(cursor.safe_durable_settle(), 20);

        // A lower settlement backed by durable replay KV does not drag the
        // durable cursor backwards.
        cursor.unacked.push_back(unacked_item(1, 1, true));
        assert_eq!(cursor.safe_durable_settle(), 20);
    }

    #[test]
    fn unacked_replay_round_trips_through_binary_encoding() {
        let item = unacked_item(77, 42, false);
        let encoded = item.encode_replay().expect("payment hash encodes");
        let decoded = UnackedIncomingInvoice::decode_replay(&encoded).expect("valid replay bytes");
        assert_eq!(
            decoded.wait_response.payment_id,
            item.wait_response.payment_id
        );
        assert_eq!(
            decoded.wait_response.payment_identifier,
            item.wait_response.payment_identifier
        );
        assert_eq!(
            decoded.wait_response.payment_amount,
            item.wait_response.payment_amount
        );
        assert_eq!(decoded.settle_index, 42);
        assert!(decoded.persisted_replay);
        assert!(!decoded.persist_cursor);

        let mut zero_amount = encoded;
        zero_amount[32..40].copy_from_slice(&0u64.to_be_bytes());
        assert!(UnackedIncomingInvoice::decode_replay(&zero_amount).is_none());
    }

    #[test]
    fn settled_invoice_amount_uses_only_settled_htlcs_when_present() {
        use lnrpc::InvoiceHtlcState::{Accepted, Canceled, Settled};

        let htlc = |state: lnrpc::InvoiceHtlcState, amt_msat| lnrpc::InvoiceHtlc {
            state: state as i32,
            amt_msat,
            ..Default::default()
        };
        let amount = |amt_paid_msat, htlcs| {
            settled_invoice_amount_msat(&lnrpc::Invoice {
                amt_paid_msat,
                htlcs,
                ..Default::default()
            })
        };

        let mixed = vec![
            htlc(Settled, 2_000),
            htlc(Accepted, 5_000),
            htlc(Settled, 1_000),
            htlc(Canceled, 1_000),
        ];
        for (paid, htlcs, expected) in [
            (9_000, mixed, Some(3_000)),
            (5_000, vec![htlc(Accepted, 5_000)], None),
            (4_200, vec![], Some(4_200)),
            (0, vec![], None),
            (0, vec![htlc(Settled, 0)], None),
        ] {
            assert_eq!(amount(paid, htlcs).unwrap(), expected, "paid {paid} msat");
        }

        for (paid, htlcs) in [
            (5_000, vec![htlc(Settled, u64::MAX), htlc(Settled, 1)]),
            (-1, vec![]),
            (-1, vec![htlc(Settled, 2_000)]),
        ] {
            assert!(matches!(amount(paid, htlcs), Err(Error::AmountOverflow)));
        }
    }

    #[test]
    fn acked_settle_ranges_coalesce_and_preserve_unseen_gaps() {
        let mut ranges = AckedSettleRanges::default();
        ranges.insert(0);
        assert!(!ranges.contains(0));
        assert!(ranges.ranges.is_empty());

        // Contiguous inserts beyond RECENT_ACKED_CAPACITY collapse into one range.
        for i in 3..=300 {
            ranges.insert(i);
        }
        assert_eq!(ranges.ranges, vec![(3, 300)]);
        assert!(!ranges.contains(1));
        assert!(!ranges.contains(2));
        assert!(ranges.contains(3));
        assert!(ranges.contains(300));
        assert!(!ranges.contains(301));

        // Duplicate and lower disjoint inserts keep gaps explicit until bridged.
        ranges.insert(150);
        ranges.insert(1);
        assert_eq!(ranges.ranges, vec![(1, 1), (3, 300)]);
        assert!(ranges.contains(1));
        assert!(!ranges.contains(2));

        // Bridging the gap merges adjacent intervals.
        ranges.insert(2);
        assert_eq!(ranges.ranges, vec![(1, 300)]);
        assert!(ranges.contains(2));

        // Upper u64::MAX boundary does not overflow.
        ranges.insert(u64::MAX);
        ranges.insert(u64::MAX - 2);
        ranges.insert(u64::MAX - 1);
        assert_eq!(ranges.ranges, vec![(1, 300), (u64::MAX - 2, u64::MAX)]);
        assert!(ranges.contains(u64::MAX));
        assert!(!ranges.contains(u64::MAX - 3));
    }

    #[test]
    fn acked_settle_ranges_evicts_oldest_interval_without_bridging_gaps() {
        let mut ranges = AckedSettleRanges::default();
        // Insert non-adjacent even indices to exceed MAX_ACKED_SETTLE_RANGES.
        for i in 1..=(MAX_ACKED_SETTLE_RANGES as u64 + 5) {
            ranges.insert(i * 2);
        }
        assert_eq!(ranges.ranges.len(), MAX_ACKED_SETTLE_RANGES);
        // Oldest disjoint intervals were evicted, newest remain tracked, and no
        // odd (unseen) index was ever falsely marked acknowledged.
        assert!(!ranges.contains(2));
        assert!(ranges.contains((MAX_ACKED_SETTLE_RANGES as u64 + 5) * 2));
        for i in 0..=(MAX_ACKED_SETTLE_RANGES as u64 + 5) {
            assert!(!ranges.contains(i * 2 + 1));
        }
    }
}
