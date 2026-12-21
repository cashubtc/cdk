//! Per-mint cryptographic key and metadata cache
//!
//! Provides on-demand fetching and caching of mint metadata (info, keysets, and keys)
//! with atomic in-memory cache updates and database persistence.
//!
//! # Architecture
//!
//! - **Pull-based loading**: Keys fetched on-demand from mint HTTP API
//! - **Atomic cache**: Single `MintMetadata` snapshot updated via `ArcSwap`
//! - **Synchronous persistence**: Database writes happen after cache update
//! - **Multi-database support**: Tracks sync status per storage instance via pointer identity
//!
//! # Usage
//!
//! ```ignore
//! // Create manager (cheap, no I/O)
//! let manager = Arc::new(MintMetadataCache::new(mint_url));
//!
//! // Load metadata (returns cached if available, fetches if not)
//! let metadata = manager.load(&storage, &client).await?;
//! let info = metadata.keysets.get(&keyset_id).ok_or(Error::UnknownKeySet)?;
//! // Public keys are loaded on demand through `Wallet` keyset lookup methods.
//!
//! // Force refresh from mint
//! let fresh = manager.load_from_mint(&storage, &client).await?;
//! ```

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::{Arc, Weak};
use std::time::Duration;

use arc_swap::ArcSwap;
use cdk_common::database::{self, WalletDatabase};
use cdk_common::mint_url::MintUrl;
use cdk_common::nuts::nut02::{self, KeySetVersion};
use cdk_common::nuts::{KeySetInfo, Keys};
use cdk_common::parking_lot::RwLock;
use cdk_common::{CurrencyUnit, KeySet, MintInfo};
use tokio::sync::Mutex;
use web_time::Instant;

use crate::nuts::Id;
use crate::wallet::util::escape_log_value;
use crate::wallet::{AuthMintConnector, AuthWallet, MintConnector};
use crate::{Error, Wallet};

/// Outcome of an optional network refresh attempt during cache loading.
#[derive(Debug)]
pub(super) enum RefreshOutcome {
    NotAttempted,
    Succeeded,
    Failed(Error),
}

/// Metadata freshness and versioning information
///
/// Tracks when data was last fetched and which version is currently cached.
/// Used to determine if cache is ready and if database sync is needed.
#[derive(Clone, Debug)]
pub struct FreshnessStatus {
    /// Whether this data has been successfully fetched at least once
    pub is_populated: bool,

    /// A future time when the cache would be considered as staled.
    pub updated_at: Instant,

    /// Monotonically increasing version number (for database sync tracking)
    version: usize,
}

impl FreshnessStatus {
    /// Whether this data has been fetched from the mint in this cache
    /// (as opposed to only loaded from local storage).
    pub(crate) fn fetched_from_mint(&self) -> bool {
        self.version > 0
    }

    /// Monotonic version of the regular mint listing.
    pub(super) fn version(&self) -> usize {
        self.version
    }
}

impl Default for FreshnessStatus {
    fn default() -> Self {
        Self {
            is_populated: false,
            updated_at: Instant::now(),
            version: 0,
        }
    }
}

/// Complete metadata snapshot for a single mint
///
/// Contains all cryptographic keys, keyset metadata, and mint information
/// fetched from a mint server. This struct is atomically swapped as a whole
/// to ensure readers always see a consistent view.
///
/// Cloning is cheap due to `Arc` wrapping of large data structures.
#[derive(Clone, Debug, Default)]
pub struct MintMetadata {
    /// Mint server information, `None` until a fetch or a database read has
    /// supplied it.
    pub mint_info: Option<MintInfo>,

    /// All keysets indexed by their ID (includes both active and inactive)
    pub keysets: HashMap<Id, Arc<KeySetInfo>>,

    /// Verified keys for the subset of listed keysets requested so far.
    pub keys: HashMap<Id, Arc<Keys>>,

    /// Freshness tracking for regular (non-auth) mint data
    pub(crate) status: FreshnessStatus,

    /// Freshness tracking for blind auth keysets
    auth_status: FreshnessStatus,

    /// Changes from database reads and individual key fetches. These require
    /// persistence without counting as a refresh of the mint listing.
    local_changes: usize,

    /// True when a fetch supplied `mint_info`, which a database read must not
    /// replace. A read replaces info another read supplied, because no
    /// database outranks another.
    mint_info_from_mint: bool,
}

/// What a database has been written up to, one counter per source of change.
///
/// Compared as a tuple because a persist writes the whole snapshot, so a single
/// counter cannot say what a database holds. No component ever decreases, so
/// the derived lexicographic order agrees with "at least as new as".
///
/// `local` advances when a database read or key lookup extends the snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct SnapshotVersions {
    status: usize,
    auth: usize,
    local: usize,
}

/// How long mint data is used before it is fetched again, unless the app sets its own TTL.
pub(crate) const DEFAULT_METADATA_CACHE_TTL: Duration = Duration::from_secs(3600);

/// First wait a database earns by rejecting a write, doubled on each further
/// rejection up to [`MAX_PERSIST_RETRY_DELAY`].
const FIRST_PERSIST_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Longest wait between retries of a rejected persist.
const MAX_PERSIST_RETRY_DELAY: Duration = Duration::from_secs(60);

/// How long a database that rejected a write is left alone.
///
/// Bounds the retry `load` would otherwise make on every call for as long as a
/// snapshot stays unpersisted. A snapshot newer than `failed` is written as
/// soon as it exists, because what produces one is already rate limited by the
/// TTL.
struct Backoff {
    /// Snapshot whose persist was rejected.
    failed: SnapshotVersions,

    /// When a persist of `failed` or older may run again.
    next_attempt: Instant,

    /// Wait this backoff was given, which the next rejection doubles.
    delay: Duration,
}

/// What one database has been written up to, with a handle that keeps its
/// address from being reused.
///
/// The map is keyed by the storage `Arc`'s address, so a record has to outlive
/// the strong pointers it was made for: the `Weak` holds the allocation open,
/// which stops a later database from being allocated on top of a stale record.
struct SyncRecord {
    storage: Weak<dyn WalletDatabase<database::Error> + Send + Sync>,

    /// `None` while nothing has been written to this database, which is not
    /// the same as version zero: a snapshot read out of another database stays
    /// at zero and still has to be persisted.
    versions: Option<SnapshotVersions>,

    /// Which claim last recorded `versions`, so a claim on its way out can
    /// tell itself apart both from a claim taken after it and from a database
    /// read that raised only `local` under it.
    claim_seq: u64,

    /// Set while this database is being left alone after rejecting a write.
    backoff: Option<Backoff>,

    /// Held across the writes of one persist, because the claim lets a newer
    /// snapshot take over from a persist still in flight and the older writes
    /// would otherwise land last.
    persist_lock: Arc<Mutex<()>>,
}

impl SyncRecord {
    /// A record for a database nothing has been written to yet.
    fn new(storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>) -> Self {
        Self {
            storage: Arc::downgrade(storage),
            versions: None,
            claim_seq: 0,
            backoff: None,
            persist_lock: Arc::new(Mutex::new(())),
        }
    }
}

/// How a persist ended, which decides what its claim does on the way out.
enum ClaimOutcome {
    /// The caller was dropped before the persist finished.
    Cancelled,

    /// Every write succeeded.
    Kept,

    /// The database rejected at least one write.
    Rejected,
}

/// A claimed snapshot version, given back unless the persist holding it wrote
/// everything.
///
/// The claim is taken before the writes start, so a concurrent persist of the
/// same snapshot does not duplicate them, and released from `Drop` rather than
/// at the end of the persist, because a caller dropped mid-write never reaches
/// that point and would leave the snapshot recorded as stored.
///
/// Giving it back restores what the record held before, raised to any `local`
/// a database read merged while the persist was in flight, because that read
/// did reach the database even though the writes did not.
struct SyncClaim {
    db_sync_versions: Arc<RwLock<HashMap<usize, SyncRecord>>>,
    storage_id: usize,
    claim_seq: u64,
    claimed: SnapshotVersions,
    previous: Option<SnapshotVersions>,
    outcome: ClaimOutcome,
}

impl SyncClaim {
    /// Records `versions` against `storage`, or returns `None` when that
    /// database already holds them or is still inside the backoff a rejected
    /// write earned it.
    fn take(
        db_sync_versions: Arc<RwLock<HashMap<usize, SyncRecord>>>,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        versions: SnapshotVersions,
    ) -> Option<Self> {
        let storage_id = MintMetadataCache::arc_pointer_id(storage);

        let (previous, claim_seq) = {
            let mut records = db_sync_versions.write();

            records.retain(|_, record| record.storage.strong_count() > 0);

            match records.entry(storage_id) {
                Entry::Occupied(mut entry) => {
                    let record = entry.get_mut();

                    if record.versions.is_some_and(|held| versions <= held) {
                        return None;
                    }

                    if record.backoff.as_ref().is_some_and(|backoff| {
                        versions <= backoff.failed && Instant::now() < backoff.next_attempt
                    }) {
                        return None;
                    }

                    record.claim_seq += 1;

                    (record.versions.replace(versions), record.claim_seq)
                }
                Entry::Vacant(entry) => {
                    entry.insert(SyncRecord {
                        versions: Some(versions),
                        claim_seq: 1,
                        ..SyncRecord::new(storage)
                    });

                    (None, 1)
                }
            }
        };

        Some(Self {
            db_sync_versions,
            storage_id,
            claim_seq,
            claimed: versions,
            previous,
            outcome: ClaimOutcome::Cancelled,
        })
    }

    /// Keeps the claim, which only a persist whose every write succeeded has
    /// earned.
    fn keep(mut self) {
        self.outcome = ClaimOutcome::Kept;
    }

    /// Gives the claim back and leaves the database alone for a while, after
    /// it rejected a write.
    fn reject(mut self) {
        self.outcome = ClaimOutcome::Rejected;
    }
}

impl Drop for SyncClaim {
    fn drop(&mut self) {
        let mut records = self.db_sync_versions.write();

        let Some(record) = records.get_mut(&self.storage_id) else {
            return;
        };

        if let ClaimOutcome::Kept = self.outcome {
            if record
                .backoff
                .as_ref()
                .is_some_and(|backoff| backoff.failed <= self.claimed)
            {
                record.backoff = None;
            }

            return;
        }

        if record.claim_seq != self.claim_seq {
            return;
        }

        let read_local = record
            .versions
            .map(|held| held.local)
            .filter(|local| *local > self.claimed.local);

        record.versions = match (self.previous, read_local) {
            (Some(previous), Some(local)) => Some(SnapshotVersions { local, ..previous }),
            (Some(previous), None) => Some(previous),
            (None, Some(local)) => Some(SnapshotVersions {
                local,
                ..Default::default()
            }),
            (None, None) => None,
        };

        if let ClaimOutcome::Rejected = self.outcome {
            let delay = record
                .backoff
                .as_ref()
                .map_or(FIRST_PERSIST_RETRY_DELAY, |backoff| {
                    (backoff.delay * 2).min(MAX_PERSIST_RETRY_DELAY)
                });

            record.backoff = Some(Backoff {
                failed: self.claimed,
                next_attempt: Instant::now() + delay,
                delay,
            });
        }
    }
}

impl MintMetadata {
    /// Calculate input fees from keyset information, even without cached keys.
    pub(crate) fn proofs_fee(
        &self,
        proofs_per_keyset: &HashMap<Id, u64>,
    ) -> Result<crate::fees::ProofsFeeBreakdown, Error> {
        let fee_rates = proofs_per_keyset
            .keys()
            .map(|id| {
                self.keysets
                    .get(id)
                    .map(|info| (*id, info.input_fee_ppk))
                    .ok_or(Error::UnknownKeySet)
            })
            .collect::<Result<HashMap<_, _>, _>>()?;
        crate::fees::calculate_fee(proofs_per_keyset, &fee_rates)
    }

    /// Every freshness counter, for comparing against what a database holds.
    fn versions(&self) -> SnapshotVersions {
        SnapshotVersions {
            status: self.status.version,
            auth: self.auth_status.version,
            local: self.local_changes,
        }
    }

    /// Keysets the mint is currently signing ecash with.
    ///
    /// Derived on call rather than stored, because two writers merging into
    /// the same snapshot would each rebuild a stored list from their own
    /// partial view.
    ///
    /// Blind auth keysets share the snapshot and are not ecash, so a caller
    /// asking what the mint signs must not be handed one.
    pub fn active_keysets(&self) -> Vec<Arc<KeySetInfo>> {
        self.keysets
            .values()
            .filter(|keyset| keyset.active && keyset.unit != CurrencyUnit::Auth)
            .cloned()
            .collect()
    }

    /// Keyset listings in this snapshot belonging to `unit`.
    pub(super) fn keysets_for_unit<'a>(
        &'a self,
        unit: &'a CurrencyUnit,
    ) -> impl Iterator<Item = &'a Arc<KeySetInfo>> {
        self.keysets.values().filter(move |ks| ks.unit == *unit)
    }
}

/// Verify that a keyset's listed ID is derived from `keys` and, for IDs that
/// commit to it, the listed metadata.
fn verify_keyset_info(keyset_info: &KeySetInfo, keys: &Keys) -> Result<(), Error> {
    let derived_id = match keyset_info.id.get_version() {
        KeySetVersion::Version00 => Id::v1_from_keys(keys),
        KeySetVersion::Version01 => Id::v2_from_data(
            keys,
            &keyset_info.unit,
            keyset_info.input_fee_ppk,
            keyset_info.final_expiry,
        ),
    };

    if derived_id != keyset_info.id {
        return Err(nut02::Error::IncorrectKeysetId.into());
    }

    Ok(())
}

/// Verify a fetched keyset matches its listed metadata and return shared keys.
fn verify_fetched_keyset(listed: &KeySetInfo, keyset: KeySet) -> Result<Arc<Keys>, Error> {
    if keyset.id != listed.id || keyset.unit != listed.unit {
        return Err(nut02::Error::IncorrectKeysetId.into());
    }
    keyset.verify_id()?;
    verify_keyset_info(listed, &keyset.keys)?;
    Ok(Arc::new(keyset.keys))
}

/// Store a zero final expiry as no expiry.
///
/// A v2 keyset ID is the same for both, so the listed value alone must not
/// decide whether the wallet treats the keyset as expired.
fn normalize_final_expiry(keyset_info: &mut KeySetInfo) {
    if keyset_info.final_expiry == Some(0) {
        keyset_info.final_expiry = None;
    }
}

/// On-demand mint metadata cache with database persistence
///
/// Manages a single mint's cryptographic keys and metadata. Fetches data from
/// the mint's HTTP API on-demand and caches it in memory. Database writes
/// occur synchronously to ensure persistence.
///
/// # Thread Safety
///
/// All methods are safe to call concurrently. The cache uses `ArcSwap` for
/// lock-free reads and atomic updates. A `Mutex` ensures only one fetch
/// operation runs at a time, with other callers waiting and re-reading cache.
///
/// # Cloning
///
/// Cheap to clone - all data is behind `Arc`. Clones share the same cache.
#[derive(Clone)]
pub struct MintMetadataCache {
    /// The mint server URL this cache manages
    mint_url: MintUrl,

    /// Atomically-updated metadata snapshot (lock-free reads)
    metadata: Arc<ArcSwap<MintMetadata>>,

    /// How long cached metadata is considered fresh before re-fetching.
    /// `None` means cached data never expires (unless manually refreshed).
    /// Default: 1 hour (3600 seconds).
    ttl: Arc<RwLock<Option<Duration>>>,

    /// What each database has been written up to, keyed by the pointer
    /// identity of its storage `Arc`.
    ///
    /// A missing entry means nothing is known about that database at all;
    /// a record is also what carries the backoff a rejected write earns.
    db_sync_versions: Arc<RwLock<HashMap<usize, SyncRecord>>>,

    /// Mutex to ensure only one fetch operation runs at a time
    /// Other callers wait for the lock, then re-read the updated cache
    fetch_lock: Arc<Mutex<()>>,

    /// Listing version last prefetched for each currency unit, so a failed
    /// best-effort prefetch is not retried on every cached `load_mint_info`.
    prefetched_unit_versions: Arc<RwLock<HashMap<CurrencyUnit, usize>>>,
}

impl std::fmt::Debug for MintMetadataCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MintMetadataCache")
            .field("mint_url", &self.mint_url)
            .field("is_populated", &self.metadata.load().status.is_populated)
            .field("keyset_count", &self.metadata.load().keysets.len())
            .finish()
    }
}

impl Wallet {
    /// Sets the metadata cache TTL.
    ///
    /// The TTL determines how often the wallet re-fetches keysets and mint info.
    /// Because the cache is shared, this affects all wallets using the same mint.
    ///
    /// `None` means cached data never expires. Default: 1 hour.
    pub fn set_metadata_cache_ttl(&self, ttl: Option<Duration>) {
        self.metadata_cache.set_ttl(ttl);
    }

    /// Get information about metadata cache info
    pub fn get_metadata_cache_info(&self) -> FreshnessStatus {
        self.metadata_cache.metadata.load().status.clone()
    }
}

impl AuthWallet {
    /// Get information about metadata cache info
    pub fn get_metadata_cache_info(&self) -> FreshnessStatus {
        self.metadata_cache.metadata.load().auth_status.clone()
    }
}

impl MintMetadataCache {
    /// Compute a unique identifier for an Arc pointer
    ///
    /// Used to track which storage instances have been synced. We use pointer
    /// identity rather than a counter because wallets may use multiple storage
    /// backends simultaneously (e.g., different databases for different mints).
    /// Each record keeps a `Weak` to its `Arc`, because an address the
    /// allocator recycles would otherwise let a new database inherit the sync
    /// state of a dropped one.
    fn arc_pointer_id<T>(arc: &Arc<T>) -> usize
    where
        T: ?Sized,
    {
        Arc::as_ptr(arc) as *const () as usize
    }

    /// Create a new metadata cache for the given mint
    ///
    /// This is a cheap operation that only allocates memory. No network or
    /// database I/O occurs until `load()` or `load_from_mint()` is called.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let cache = MintMetadataCache::new(mint_url);
    /// // No data loaded yet - call load() to fetch
    /// ```
    pub fn new(mint_url: MintUrl) -> Self {
        Self {
            mint_url,
            metadata: Arc::new(ArcSwap::default()),
            ttl: Arc::new(RwLock::new(Some(DEFAULT_METADATA_CACHE_TTL))),
            db_sync_versions: Arc::new(Default::default()),
            fetch_lock: Arc::new(Mutex::new(())),
            prefetched_unit_versions: Arc::new(Default::default()),
        }
    }

    /// Returns whether active-key prefetch has already been attempted for
    /// `unit` at or above `version`.
    fn is_unit_prefetched(&self, unit: &CurrencyUnit, version: usize) -> bool {
        self.prefetched_unit_versions
            .read()
            .get(unit)
            .is_some_and(|prefetched| *prefetched >= version)
    }

    /// Record that active-key prefetch completed (or failed) for `unit` at
    /// `version`.
    fn mark_unit_prefetched(&self, unit: &CurrencyUnit, version: usize) {
        let mut versions = self.prefetched_unit_versions.write();
        versions
            .entry(unit.clone())
            .and_modify(|prefetched| *prefetched = (*prefetched).max(version))
            .or_insert(version);
    }

    /// Set the TTL for cached metadata.
    ///
    /// `None` means cached data never expires.
    pub fn set_ttl(&self, ttl: Option<Duration>) {
        *self.ttl.write() = ttl;
    }

    /// Get the current TTL.
    pub fn ttl(&self) -> Option<Duration> {
        *self.ttl.read()
    }

    /// Return cached metadata if populated, without fetching or TTL checks.
    pub fn get_cached(&self) -> Option<Arc<MintMetadata>> {
        let m = self.metadata.load().clone();
        if m.status.is_populated {
            Some(m)
        } else {
            None
        }
    }

    /// Load metadata from in-memory cache or database, without network access.
    ///
    /// Checks the in-memory cache first. If not populated, loads from the
    /// database. Returns an error if neither source has data.
    ///
    /// What the read supplies decides the result, not `status`, because the
    /// auth wallet reads its keysets through this path. An auth fetch leaves
    /// `status` unpopulated, so a gate on `status` alone would answer the auth
    /// wallet with `UnknownKeySet`, and a gate that accepts `auth_status`
    /// would hand a regular caller an auth-only snapshot and never reach the
    /// keysets the database holds. The merge keeps the auth keysets, so the
    /// read answers both callers.
    pub async fn load_cached(
        &self,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
    ) -> Result<Arc<MintMetadata>, Error> {
        if let Some(cached) = self.get_cached() {
            return Ok(cached);
        }

        let from_db = self.load_from_db(storage).await?;
        if !from_db.keysets.is_empty() {
            return Ok(from_db);
        }

        Err(Error::UnknownKeySet)
    }

    /// Load metadata from mint server and update cache
    ///
    /// Always performs an HTTP fetch from the mint server to get fresh data.
    /// Updates the in-memory cache and persists to the database.
    ///
    /// Uses a mutex to ensure only one fetch runs at a time. If multiple
    /// callers request a fetch simultaneously, only one performs the HTTP
    /// request while others wait for the lock, then return the updated cache.
    ///
    /// Waiting for that lock returns early only when another caller fetched the
    /// regular mint data. `status.version` moves for no other reason, so
    /// neither a database read nor an auth fetch can downgrade a forced refresh
    /// to a local read.
    ///
    /// That early return writes to `storage` first, because the fetch it waited
    /// for can have been cancelled before its own write, or can have persisted
    /// to another database.
    ///
    /// Use this when you need guaranteed fresh data from the mint.
    ///
    /// A database read seeds any keys available locally. Failure is logged
    /// and ignored because keys can still be fetched individually.
    ///
    /// # Arguments
    ///
    /// * `storage` - Database the fetched metadata is written to before returning
    /// * `client` - HTTP client for fetching from mint server
    ///
    /// # Returns
    ///
    /// Fresh metadata from the mint server
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Force refresh from mint (ignores cache)
    /// let fresh = cache.load_from_mint(&storage, &client).await?;
    /// ```
    pub async fn load_from_mint(
        &self,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        client: &Arc<dyn MintConnector + Send + Sync>,
    ) -> Result<Arc<MintMetadata>, Error> {
        // Acquire lock to ensure only one fetch at a time
        let current_version = self.metadata.load().status.version;
        let _guard = self.fetch_lock.lock().await;

        let current_metadata = self.metadata.load().clone();
        if current_metadata.status.is_populated && current_metadata.status.version > current_version
        {
            // Cache was just updated by another caller - return it
            tracing::debug!(
                "Cache was updated while waiting for fetch lock, returning cached data"
            );
            self.database_sync(storage.clone(), current_metadata.clone())
                .await;
            return Ok(current_metadata);
        }

        if !current_metadata.status.is_populated {
            self.load_from_db(storage)
                .await
                .inspect_err(|err| {
                    tracing::debug!(
                        "No usable database metadata for {} before fetching: {}",
                        self.mint_url,
                        err
                    )
                })
                .ok();
        }

        // Refresh listings independently of regular key material.
        let metadata = self.fetch_from_http(Some(client), None).await?;

        // Persist to database
        self.database_sync(storage.clone(), metadata.clone()).await;

        Ok(metadata)
    }

    /// Load metadata from database and update cache
    ///
    /// Populates the in-memory cache from persisted database data without
    /// making any HTTP requests. Useful for offline scenarios or fast startup
    /// when the wallet can work with previously-fetched data.
    ///
    /// Reads every row first, then merges once, so nothing is held across the
    /// database round trips. The merge only fills what the snapshot lacks: the
    /// mint is authoritative, so a read landing after a concurrent fetch must
    /// not put an older `final_expiry` back, which a later load would then
    /// write over a database that held the real thing.
    ///
    /// Mint info a fetch supplied is held the same way, but mint info an
    /// earlier read supplied is replaced, because no database outranks
    /// another. Without that, a database holding only old info would pin the
    /// NUT settings every other database then reads, and a snapshot that
    /// counts as populated on another database's keysets is served with no
    /// refresh until the TTL expires, which with the TTL off is never.
    ///
    /// A mint row whose info columns are all null reads back as an empty
    /// `MintInfo` rather than as nothing, so it is skipped outright: it carries
    /// no information, and taking the empty slot would keep a real read out of
    /// it.
    ///
    /// Leaves `status.version` and `updated_at` untouched, because data out of a
    /// database is not a new version and claiming it was made a concurrent
    /// fetch look already persisted. A read that added something counts in
    /// `local` instead, and the database read from is recorded there, so the
    /// snapshot it supplied is not written straight back to it on the next
    /// load, which would cost a round trip per keyset and could undo a fresher
    /// write by another wallet on the same database. A database that supplied
    /// nothing, or only part of what the snapshot ends up holding, stays below
    /// that count and is still written. The count comes from the snapshot this
    /// read merged rather than from a later load, so a concurrent read of
    /// another database cannot make this one look caught up. Any later fetch
    /// rises above status version zero and so reaches every database either
    /// way.
    ///
    /// Blind auth keysets do not populate the regular status: a database
    /// holding only those would otherwise make `load` serve a snapshot with no
    /// keyset for the wallet's unit until the TTL expires.
    ///
    /// # Arguments
    ///
    /// * `storage` - Database to load metadata from
    ///
    /// # Returns
    ///
    /// Metadata loaded from the database
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Load from database (no HTTP)
    /// let metadata = cache.load_from_db(&storage).await?;
    /// ```
    async fn load_from_db(
        &self,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
    ) -> Result<Arc<MintMetadata>, Error> {
        let mint_info = storage
            .get_mint(self.mint_url.clone())
            .await?
            .filter(|mint_info| *mint_info != MintInfo::default());

        let stored = storage
            .get_mint_keysets(self.mint_url.clone())
            .await?
            .unwrap_or_default();

        let mut stored_keys = HashMap::with_capacity(stored.len());
        let mut verified = Vec::with_capacity(stored.len());
        for mut keyset_info in stored {
            let keys = storage.get_keys(&keyset_info.id).await?;

            // Stored rows may predate keyset verification, so never serve a
            // keyset that does not match its stored keys. A keyset already
            // verified in memory wins without a check, because the merge
            // below only fills what the snapshot lacks
            let is_mismatched = keys
                .as_ref()
                .is_some_and(|keys| verify_keyset_info(&keyset_info, keys).is_err());

            if is_mismatched {
                tracing::warn!(
                    "Ignoring stored keyset {} for {}: it does not match its keys",
                    keyset_info.id,
                    self.mint_url
                );
                continue;
            }

            normalize_final_expiry(&mut keyset_info);

            if let Some(keys) = keys {
                tracing::trace!("Loaded keys for keyset {} from database", keyset_info.id);
                stored_keys.insert(keyset_info.id, Arc::new(keys));
            }

            verified.push(keyset_info);
        }
        let stored = verified;

        let mut merged = None;

        self.metadata.rcu(|current| {
            let mut next = (**current).clone();
            let mut supplied = false;

            let can_take_read_info =
                !next.mint_info_from_mint && mint_info.is_some() && next.mint_info != mint_info;

            if can_take_read_info {
                next.mint_info = mint_info.clone();
                supplied = true;
            }

            for info in &stored {
                if let Entry::Vacant(entry) = next.keysets.entry(info.id) {
                    entry.insert(Arc::new(info.clone()));
                    supplied = true;
                }
                let Some(keys) = stored_keys.get(&info.id) else {
                    continue;
                };
                if let Entry::Vacant(entry) = next.keys.entry(info.id) {
                    // A concurrent listing may have arrived since this read
                    // began. Its metadata must agree with the stored keys too.
                    if current.keysets.get(&info.id).is_some_and(|listed| {
                        listed.unit != info.unit || verify_keyset_info(listed, keys).is_err()
                    }) {
                        continue;
                    }
                    entry.insert(keys.clone());
                    supplied = true;
                }
            }

            if supplied {
                next.local_changes += 1;
            }

            next.status.is_populated = next
                .keysets
                .values()
                .any(|keyset| keyset.unit != CurrencyUnit::Auth);

            let next = Arc::new(next);
            merged = Some(next.clone());

            next
        });

        let metadata = merged.unwrap_or_else(|| self.metadata.load().clone());

        {
            let storage_id = Self::arc_pointer_id(storage);
            let mut versions = self.db_sync_versions.write();

            versions.retain(|_, record| record.storage.strong_count() > 0);

            let record = versions
                .entry(storage_id)
                .or_insert_with(|| SyncRecord::new(storage));

            let local = metadata.local_changes;

            record.versions = Some(match record.versions {
                Some(held) => SnapshotVersions {
                    local: held.local.max(local),
                    ..held
                },
                None => SnapshotVersions {
                    local,
                    ..Default::default()
                },
            });
        }

        tracing::info!(
            "Loaded cache from database for {} with {} keysets (version {})",
            self.mint_url,
            metadata.keysets.len(),
            metadata.status.version
        );

        Ok(metadata)
    }

    /// Load metadata from cache or fetch if not available
    ///
    /// Returns cached metadata if available and it is still valid, otherwise fetches from the mint.
    /// A database behind the cache is written before returning.
    ///
    /// A read that satisfies the call is written back too, because the snapshot
    /// it merges into can carry auth keysets, or data another fetch produced,
    /// that this database never received.
    ///
    /// This is the primary method for normal operations - it balances freshness
    /// with performance by returning cached data when available.
    ///
    /// # Arguments
    ///
    /// * `storage` - Database to persist metadata to (if fetched or stale)
    /// * `client` - HTTP client for fetching from mint (only if cache empty)
    ///
    /// # Returns
    ///
    /// Metadata from cache if available, otherwise fresh from mint
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Use cached data if available, fetch if not
    /// let metadata = cache.load(&storage, &client).await?;
    /// ```
    pub async fn load(
        &self,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        client: &Arc<dyn MintConnector + Send + Sync>,
    ) -> Result<Arc<MintMetadata>, Error> {
        self.load_with_refresh_status(storage, client)
            .await
            .map(|(metadata, _)| metadata)
    }

    /// Return metadata and the outcome of any network refresh attempt.
    pub(super) async fn load_with_refresh_status(
        &self,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        client: &Arc<dyn MintConnector + Send + Sync>,
    ) -> Result<(Arc<MintMetadata>, RefreshOutcome), Error> {
        let cached_metadata = self.metadata.load().clone();
        let storage_id = Self::arc_pointer_id(storage);
        let ttl = *self.ttl.read();

        // Check what version of cache this database has seen
        let db_synced_version = self
            .db_sync_versions
            .read()
            .get(&storage_id)
            .and_then(|record| record.versions);

        if cached_metadata.status.is_populated
            && ttl
                .map(|ttl| cached_metadata.status.updated_at + ttl > Instant::now())
                .unwrap_or(true)
        {
            // Cache is ready - check if database needs updating
            if db_synced_version != Some(cached_metadata.versions()) {
                // Database is stale - sync before returning
                self.database_sync(storage.clone(), cached_metadata.clone())
                    .await;
            }
            return Ok((cached_metadata, RefreshOutcome::NotAttempted));
        }

        // In-memory cache was empty (not just stale) — try database before network
        if !cached_metadata.status.is_populated {
            match self.load_from_db(storage).await {
                Ok(metadata) if metadata.status.is_populated => {
                    self.database_sync(storage.clone(), metadata.clone()).await;
                    return Ok((metadata, RefreshOutcome::NotAttempted));
                }
                Ok(_) => {}
                Err(err) => tracing::debug!(
                    "No usable database metadata for {} before fetching: {}",
                    self.mint_url,
                    err
                ),
            }
        }

        // Cache was stale (TTL expired) or neither cache nor DB had data — fetch from mint
        match self.load_from_mint(storage, client).await {
            Ok(metadata) => Ok((metadata, RefreshOutcome::Succeeded)),
            Err(e) if cached_metadata.status.is_populated => {
                // Network failed but we have usable stale data — return it with the error
                tracing::warn!(
                    "Failed to refresh metadata from mint {}, using stale cache: {}",
                    self.mint_url,
                    e
                );
                Ok((cached_metadata, RefreshOutcome::Failed(e)))
            }
            Err(e) => Err(e),
        }
    }

    /// Load auth keysets and keys (auth feature only)
    ///
    /// Returns cached blind authentication keysets if they are populated and
    /// still fresh according to `ttl`; otherwise fetches them from the mint over
    /// HTTP and updates the cache.
    ///
    /// A caller that returns on the fetch lock writes to `storage` first, for
    /// the reason `load_from_mint` gives.
    ///
    /// # Arguments
    ///
    /// * `storage` - Database to persist metadata to
    /// * `auth_client` - Auth-capable HTTP client for fetching blind auth keysets
    ///
    /// # Returns
    ///
    /// Metadata containing auth keysets and keys
    pub async fn load_auth(
        &self,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        auth_client: &Arc<dyn AuthMintConnector + Send + Sync>,
    ) -> Result<Arc<MintMetadata>, Error> {
        let cached_metadata = self.metadata.load().clone();
        let storage_id = Self::arc_pointer_id(storage);
        let ttl = *self.ttl.read();

        let db_synced_version = self
            .db_sync_versions
            .read()
            .get(&storage_id)
            .and_then(|record| record.versions);

        // Check if auth data is populated in cache and still fresh
        if cached_metadata.auth_status.is_populated
            && ttl
                .map(|ttl| cached_metadata.auth_status.updated_at + ttl > Instant::now())
                .unwrap_or(true)
        {
            if db_synced_version != Some(cached_metadata.versions()) {
                // Database needs updating - sync before returning
                self.database_sync(storage.clone(), cached_metadata.clone())
                    .await;
            }
            return Ok(cached_metadata);
        }

        // Acquire fetch lock to ensure only one auth fetch at a time
        let _guard = self.fetch_lock.lock().await;

        // Re-check if auth data was updated while waiting for lock
        let current_metadata = self.metadata.load().clone();
        if current_metadata.auth_status.is_populated
            && ttl
                .map(|ttl| current_metadata.auth_status.updated_at + ttl > Instant::now())
                .unwrap_or(true)
        {
            tracing::debug!(
                "Auth cache was updated while waiting for fetch lock, returning cached data"
            );
            self.database_sync(storage.clone(), current_metadata.clone())
                .await;
            return Ok(current_metadata);
        }

        // Auth data not in cache - fetch from mint
        let metadata = self.fetch_from_http(None, Some(auth_client)).await?;

        // Persist to database
        self.database_sync(storage.clone(), metadata.clone()).await;

        Ok(metadata)
    }

    /// Sync metadata to database
    ///
    /// This will:
    /// 1. Check if this sync is still needed (version may be superseded)
    /// 2. Save mint info, keysets, and keys to the database
    /// 3. Update the sync tracking to record this storage has been updated
    async fn database_sync(
        &self,
        storage: Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        metadata: Arc<MintMetadata>,
    ) {
        let mint_url = self.mint_url.clone();
        let db_sync_versions = self.db_sync_versions.clone();

        Self::persist_to_database(mint_url, storage, metadata, db_sync_versions).await
    }

    /// Persist metadata to database
    ///
    /// Saves mint info, keys, and keysets to the database, writing keys before
    /// keyset metadata and skipping keyset rows if any key write fails so
    /// storage is never left with keyless keyset rows. Checks version
    /// before writing to avoid redundant work if a newer version has already
    /// been persisted. The version is claimed before the writes start, so a
    /// concurrent persist of the same snapshot does not duplicate them. A
    /// database with no record of its own is always written to, because a
    /// snapshot read out of another database leaves the status version at
    /// zero; what records the read is the database it was read from.
    ///
    /// A snapshot carrying no regular data is not written at all, because the
    /// mint row its keysets need may not exist yet and the first regular
    /// persist carries the auth keysets anyway.
    ///
    /// Mint info is written only when the snapshot carries it. `add_mint`
    /// assigns every column, so persisting a snapshot read out of a database
    /// with no mint row would erase what is stored. A database holding no row
    /// at all gets an empty one, because the keyset foreign key points at it.
    ///
    /// Writes are best effort: a wallet stays usable on its in-memory snapshot
    /// when the database rejects them, so each failure is logged rather than
    /// returned. Recording an incomplete write as done is not tolerable though,
    /// so the claim is given back unless every write succeeded, including when
    /// the caller is dropped between two of them. A rejection also puts the
    /// database on a growing backoff, because the claim coming back otherwise
    /// has every later `load` retry the write.
    ///
    /// One database takes the writes of one persist at a time, because the
    /// claim lets a newer snapshot take over from a persist still in flight.
    /// Without that order an older snapshot could write last and leave rows a
    /// newer version is recorded against. A caller that waited finds its own
    /// snapshot already held and writes nothing.
    ///
    /// # Arguments
    ///
    /// * `mint_url` - Mint URL for database keys
    /// * `storage` - Database to write to
    /// * `metadata` - Metadata to persist
    /// * `db_sync_versions` - Shared version tracker
    async fn persist_to_database(
        mint_url: MintUrl,
        storage: Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        metadata: Arc<MintMetadata>,
        db_sync_versions: Arc<RwLock<HashMap<usize, SyncRecord>>>,
    ) {
        if !metadata.status.is_populated {
            return;
        }

        let persist_lock = {
            let mut records = db_sync_versions.write();

            records.retain(|_, record| record.storage.strong_count() > 0);

            records
                .entry(Self::arc_pointer_id(&storage))
                .or_insert_with(|| SyncRecord::new(&storage))
                .persist_lock
                .clone()
        };

        let _serialized = persist_lock.lock().await;

        let Some(claim) = SyncClaim::take(db_sync_versions, &storage, metadata.versions()) else {
            return;
        };

        let mut persisted = true;

        // Save mint info first because `keyset.mint_url` references `mint.mint_url`
        match &metadata.mint_info {
            Some(mint_info) => {
                persisted &= storage
                    .add_mint(mint_url.clone(), Some(mint_info.clone()))
                    .await
                    .inspect_err(|e| {
                        tracing::warn!("Failed to save mint info for {}: {}", mint_url, e)
                    })
                    .is_ok();
            }
            None => persisted &= Self::seed_mint_row(&mint_url, &storage).await,
        }

        // Persist keys before keyset metadata so an interrupted write or failed
        // key insert cannot leave a keyset row without its public keys.
        let mut all_keys_persisted = true;
        for (keyset_id, keys) in &metadata.keys {
            let Some(keyset_info) = metadata.keysets.get(keyset_id) else {
                continue;
            };

            // Check if keys already exist in database to avoid duplicate insertion
            match storage.get_keys(keyset_id).await {
                Ok(Some(_)) => {
                    tracing::trace!(
                        "Keys for keyset {} already in database, skipping insert",
                        keyset_id
                    );
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(
                        "Failed to read back keys for keyset {} at {}: {}",
                        keyset_id,
                        mint_url,
                        e
                    );
                    all_keys_persisted = false;
                    continue;
                }
            }

            let keyset = KeySet {
                id: *keyset_id,
                unit: keyset_info.unit.clone(),
                active: Some(keyset_info.active),
                input_fee_ppk: keyset_info.input_fee_ppk,
                final_expiry: keyset_info.final_expiry,
                keys: (**keys).clone(),
            };

            if let Err(e) = storage.add_keys(keyset).await {
                // Another cache instance sharing this database may have inserted
                // the same immutable keys concurrently.
                if storage.get_keys(keyset_id).await.ok().flatten().is_none() {
                    tracing::warn!(
                        "Failed to save keys for keyset {} at {}: {}",
                        keyset_id,
                        mint_url,
                        e
                    );
                    all_keys_persisted = false;
                }
            }
        }

        persisted &= all_keys_persisted;

        // Only commit keyset metadata once every key in the snapshot is present
        // in storage, so a failed key write cannot persist a partial snapshot or
        // a keyset row without its public keys.
        if all_keys_persisted {
            let keysets: Vec<_> = metadata
                .keysets
                .values()
                .filter(|ks| metadata.keys.contains_key(&ks.id))
                .map(|ks| (**ks).clone())
                .collect();

            if !keysets.is_empty() {
                persisted &= storage
                    .add_mint_keysets(mint_url.clone(), keysets)
                    .await
                    .inspect_err(|e| {
                        tracing::warn!("Failed to save keysets for {}: {}", mint_url, e)
                    })
                    .is_ok();
            }
        }

        if persisted {
            claim.keep();
        } else {
            claim.reject();
        }
    }

    /// Creates the mint row that a snapshot carrying no mint info still needs,
    /// and reports whether the database now holds one.
    ///
    /// Only a database with no row of its own is written to. A row whose info
    /// columns are all null reads back as an empty `MintInfo` rather than as
    /// nothing, so `add_mint` here cannot reach a row that holds the real
    /// thing.
    async fn seed_mint_row(
        mint_url: &MintUrl,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
    ) -> bool {
        match storage.get_mint(mint_url.clone()).await {
            Ok(Some(_)) => true,
            Ok(None) => storage
                .add_mint(mint_url.clone(), None)
                .await
                .inspect_err(|e| {
                    tracing::warn!("Failed to create the mint row for {}: {}", mint_url, e)
                })
                .is_ok(),
            Err(e) => {
                tracing::warn!("Failed to read back the mint row for {}: {}", mint_url, e);
                false
            }
        }
    }

    /// Warm missing public keys for active, unexpired keysets in `unit` at
    /// most once per listing version, coordinated under `fetch_lock`.
    pub(super) async fn prefetch_unit_active_keys(
        &self,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        client: &Arc<dyn MintConnector + Send + Sync>,
        unit: &CurrencyUnit,
        version: usize,
    ) {
        if self.is_unit_prefetched(unit, version) {
            return;
        }

        let _guard = self.fetch_lock.lock().await;
        if self.is_unit_prefetched(unit, version) {
            return;
        }

        let current = self.metadata.load_full();
        let target_version = current.status.version().max(version);

        let mut missing: Vec<_> = current
            .keysets_for_unit(unit)
            .filter(|ks| ks.active && !ks.is_expired() && !current.keys.contains_key(&ks.id))
            .cloned()
            .collect();
        if !missing.is_empty() {
            // A bulk lookup preserves verified keys up to the first failure.
            // Request the preferred output keyset first.
            missing.sort_unstable_by_key(|ks| ks.input_fee_ppk);
            if let Err(err) = self.load_keys_locked(storage, client, &missing).await {
                tracing::warn!("Could not prefetch active wallet keys: {}", err);
            }
        }
        self.mark_unit_prefetched(unit, target_version);
    }

    /// Resolve the requested regular keysets without advancing metadata freshness.
    /// Recheck under the fetch lock so concurrent misses share the verified keys.
    pub(super) async fn load_keys(
        &self,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        client: &Arc<dyn MintConnector + Send + Sync>,
        requested: &[Arc<KeySetInfo>],
    ) -> Result<Arc<MintMetadata>, Error> {
        let _guard = self.fetch_lock.lock().await;
        self.load_keys_locked(storage, client, requested).await
    }

    async fn load_keys_locked(
        &self,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        client: &Arc<dyn MintConnector + Send + Sync>,
        requested: &[Arc<KeySetInfo>],
    ) -> Result<Arc<MintMetadata>, Error> {
        let current = self.metadata.load_full();
        let mut fetched = HashMap::new();
        let result = async {
            for info in requested {
                let id = info.id;
                let listed = current.keysets.get(&id).ok_or(Error::UnknownKeySet)?;
                if listed.unit != info.unit || listed.unit == CurrencyUnit::Auth {
                    return Err(Error::UnknownKeySet);
                }
                if current.keys.contains_key(&id) || fetched.contains_key(&id) {
                    continue;
                }

                let keyset = client.get_mint_keyset(id).await?;
                fetched.insert(id, verify_fetched_keyset(listed, keyset)?);
            }
            Ok::<_, Error>(())
        }
        .await;

        // Preserve successful lookups even if a later ID in a bulk request failed.
        if !fetched.is_empty() {
            self.metadata.rcu(|current| {
                let mut next = (**current).clone();
                next.keys.extend(fetched.clone());
                next.local_changes += 1;
                Arc::new(next)
            });
        }
        let metadata = self.metadata.load_full();
        self.database_sync(storage.clone(), metadata.clone()).await;
        result?;
        Ok(metadata)
    }

    /// Fetch fresh metadata from mint HTTP API and update cache
    ///
    /// Performs the following steps:
    /// 1. Fetches mint info from server
    /// 2. Fetches list of all keysets
    /// 3. Fetches blind auth keys. Regular keys are loaded on demand.
    /// 4. Verifies listings against any keys already available
    /// 5. Atomically updates in-memory cache
    ///
    /// # Arguments
    ///
    /// * `client` - Optional regular mint client (for non-auth operations)
    /// * `auth_client` - Optional auth client (for blind auth keysets)
    ///
    /// # Returns
    ///
    /// Newly fetched and cached metadata
    ///
    /// Fetches everything first, then merges once, so a writer that finished
    /// while this one was in flight is not discarded. Keysets overwrite,
    /// because a `final_expiry` can change without the id changing; keys are
    /// immutable for an id, so whatever is already cached stands.
    async fn fetch_from_http(
        &self,
        client: Option<&Arc<dyn MintConnector + Send + Sync>>,
        auth_client: Option<&Arc<dyn AuthMintConnector + Send + Sync>>,
    ) -> Result<Arc<MintMetadata>, Error> {
        tracing::debug!(
            "Fetching mint metadata from HTTP for {}",
            escape_log_value(&self.mint_url)
        );

        let mut mint_info = None;
        let mut fetched_keysets = Vec::new();

        // Fetch regular mint data
        if let Some(client) = client.as_ref() {
            // Get mint information
            mint_info = Some(client.get_mint_info().await.inspect_err(|err| {
                tracing::error!(
                    "Failed to fetch mint info for {}: {}",
                    escape_log_value(&self.mint_url),
                    escape_log_value(err)
                );
            })?);

            // Get list of keysets
            let keysets = client
                .get_mint_keysets()
                .await
                .inspect_err(|err| {
                    tracing::error!(
                        "Failed to fetch keysets for {}: {}",
                        escape_log_value(&self.mint_url),
                        escape_log_value(err)
                    );
                })?
                .keysets;

            // Blind auth keysets are only served by the auth endpoints
            if keysets.iter().any(|k| k.unit == CurrencyUnit::Auth) {
                return Err(Error::UnsupportedUnit);
            }

            fetched_keysets.extend(keysets);
        }

        // Fetch auth keysets if auth client provided
        if let Some(auth_client) = auth_client.as_ref() {
            let keysets = auth_client.get_mint_blind_auth_keysets().await?.keysets;

            // The auth endpoints only serve blind auth keysets
            if keysets.iter().any(|k| k.unit != CurrencyUnit::Auth) {
                return Err(Error::UnsupportedUnit);
            }

            fetched_keysets.extend(keysets);
        }

        tracing::debug!(
            "Fetched {} keysets for {}",
            fetched_keysets.len(),
            escape_log_value(&self.mint_url)
        );

        let cached = self.metadata.load().clone();
        let mut listed = HashMap::new();
        let mut auth_keys = HashMap::new();
        for info in &mut fetched_keysets {
            normalize_final_expiry(info);
            // Even before keys are available an ID cannot denote two units.
            if let Some(previous) = listed.insert(info.id, info.unit.clone()) {
                if previous != info.unit {
                    return Err(nut02::Error::IncorrectKeysetId.into());
                }
            }
            if cached.keysets.get(&info.id).is_some_and(|known| {
                known.unit != info.unit
                    && (cached.keys.contains_key(&info.id)
                        || known.unit == CurrencyUnit::Auth
                        || info.unit == CurrencyUnit::Auth)
            }) {
                return Err(nut02::Error::IncorrectKeysetId.into());
            }
            if let Some(keys) = cached
                .keys
                .get(&info.id)
                .or_else(|| auth_keys.get(&info.id))
            {
                verify_keyset_info(info, keys)?;
            } else if info.unit == CurrencyUnit::Auth {
                let keyset = auth_client
                    .ok_or(Error::Internal)?
                    .get_mint_blind_auth_keyset(info.id)
                    .await?;
                auth_keys.insert(info.id, verify_fetched_keyset(info, keyset)?);
            }
        }

        self.metadata.rcu(|current| {
            let mut next = (**current).clone();

            if let Some(mint_info) = mint_info.clone() {
                next.mint_info = Some(mint_info);
                next.mint_info_from_mint = true;
            }

            // On first refresh, discard torn database rows the mint no longer
            // lists. Preserve previously advertised metadata for historical proofs.
            if client.is_some() && !next.status.fetched_from_mint() {
                next.keysets.retain(|id, info| {
                    info.unit == CurrencyUnit::Auth
                        || next.keys.contains_key(id)
                        || listed.contains_key(id)
                });
            }
            for keyset_info in &fetched_keysets {
                next.keysets
                    .insert(keyset_info.id, Arc::new(keyset_info.clone()));
            }

            for (id, keys) in &auth_keys {
                next.keys.entry(*id).or_insert_with(|| keys.clone());
            }

            if client.is_some() {
                next.status.is_populated = true;
                next.status.updated_at = Instant::now();
                next.status.version += 1;
            }

            if auth_client.is_some() {
                next.auth_status.is_populated = true;
                next.auth_status.updated_at = Instant::now();
                next.auth_status.version += 1;
            }

            Arc::new(next)
        });

        let metadata = self.metadata.load().clone();

        tracing::info!(
            "Updated cache for {} with {} keysets (version {})",
            self.mint_url,
            metadata.keysets.len(),
            metadata.status.version
        );

        Ok(metadata)
    }

    /// Get the mint URL this cache manages
    pub fn mint_url(&self) -> &MintUrl {
        &self.mint_url
    }

    /// Snapshot a database read produces when it finds keysets and no mint
    /// info, which is what a redb wallet whose mint row was removed loads.
    #[cfg(test)]
    pub(crate) fn seed_keysets_without_mint_info(&self, keysets: Vec<KeySetInfo>) {
        self.metadata.rcu(|current| {
            let mut next = (**current).clone();

            next.mint_info = None;
            next.mint_info_from_mint = false;
            for keyset_info in &keysets {
                next.keysets
                    .insert(keyset_info.id, Arc::new(keyset_info.clone()));
            }
            next.status.is_populated = true;

            Arc::new(next)
        });
    }
}

#[cfg(test)]
mod tests {
    use cdk_common::nuts::KeySetInfo;

    use super::*;
    use crate::wallet::test_utils::{
        create_test_db, make_inactive_keyset, test_auth_keyset, test_keyset, test_keyset_id,
        test_keyset_with_fee, test_mint_info, test_mint_url, AuthKeysetGate, GatedCall,
        GatedWalletDatabase, MockAuthMintConnector, MockMintConnector,
    };

    const OLD_EXPIRY: Option<u64> = Some(1_700_000_000);
    const NEW_EXPIRY: Option<u64> = Some(1_900_000_000);

    type Storage = Arc<dyn WalletDatabase<database::Error> + Send + Sync>;

    fn info(keyset: &KeySet, final_expiry: Option<u64>) -> KeySetInfo {
        KeySetInfo {
            id: keyset.id,
            unit: keyset.unit.clone(),
            active: keyset.active.unwrap_or(true),
            input_fee_ppk: keyset.input_fee_ppk,
            final_expiry,
        }
    }

    async fn storage_with(keysets: Vec<KeySetInfo>) -> Storage {
        let db = create_test_db().await;
        db.add_mint(test_mint_url(), None).await.unwrap();
        if !keysets.is_empty() {
            db.add_mint_keysets(test_mint_url(), keysets).await.unwrap();
        }
        db
    }

    fn unpersisted_snapshot(keyset: &KeySet, version: usize) -> Arc<MintMetadata> {
        let mut snapshot = MintMetadata {
            keysets: [(keyset.id, Arc::new(info(keyset, OLD_EXPIRY)))]
                .into_iter()
                .collect(),
            keys: [(keyset.id, Arc::new(keyset.keys.clone()))]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        snapshot.status.is_populated = true;
        snapshot.status.version = version;

        Arc::new(snapshot)
    }

    /// Brings a database's backoff forward to now, which stands in for waiting
    /// it out, and returns the wait it was serving.
    fn expire_backoff(cache: &MintMetadataCache, storage: &Storage) -> Duration {
        let mut records = cache.db_sync_versions.write();
        let backoff = records
            .get_mut(&MintMetadataCache::arc_pointer_id(storage))
            .and_then(|record| record.backoff.as_mut())
            .expect("a rejected write should have earned a backoff");

        backoff.next_attempt = Instant::now();

        backoff.delay
    }

    async fn stored_keysets(storage: &Storage) -> Vec<KeySetInfo> {
        storage
            .get_mint_keysets(test_mint_url())
            .await
            .unwrap()
            .unwrap_or_default()
    }

    fn mock_auth_client() -> Arc<dyn AuthMintConnector + Send + Sync> {
        Arc::new(MockAuthMintConnector::new())
    }

    async fn fetch_with_keys(
        cache: &MintMetadataCache,
        storage: &Storage,
        client: &Arc<dyn MintConnector + Send + Sync>,
    ) -> Result<Arc<MintMetadata>, Error> {
        let metadata = cache.load_from_mint(storage, client).await?;
        let requested: Vec<_> = metadata
            .keysets
            .values()
            .filter(|ks| ks.unit != CurrencyUnit::Auth)
            .cloned()
            .collect();
        cache.load_keys(storage, client, &requested).await
    }

    fn mock_client(final_expiry: Option<u64>) -> Arc<dyn MintConnector + Send + Sync> {
        let client = MockMintConnector::new();
        let mut keyset = test_keyset();
        keyset.final_expiry = final_expiry;
        client.set_active_keyset(keyset);
        Arc::new(client)
    }

    #[tokio::test]
    async fn a_database_read_is_not_a_new_version() {
        let keyset = test_keyset();
        let storage = storage_with(vec![info(&keyset, OLD_EXPIRY)]).await;
        let cache = MintMetadataCache::new(test_mint_url());
        let before = cache.metadata.load().status.version;

        cache.load_from_db(&storage).await.unwrap();
        cache.load_from_db(&storage).await.unwrap();

        let metadata = cache.metadata.load();
        assert!(
            metadata.status.is_populated,
            "the keyset should have loaded"
        );
        assert_eq!(
            metadata.status.version, before,
            "reading a database is not a new version of the snapshot"
        );
        let recorded = cache
            .db_sync_versions
            .read()
            .get(&MintMetadataCache::arc_pointer_id(&storage))
            .and_then(|record| record.versions)
            .expect("the database that was read should be recorded");
        assert_eq!(
            (recorded.status, recorded.auth),
            (0, 0),
            "a database that was only read from stays at status version zero, so a later fetch still reaches it"
        );
        assert_eq!(
            recorded.local, 1,
            "the read that supplied the snapshot is what the database is recorded at"
        );
    }

    #[tokio::test]
    async fn a_database_read_while_empty_still_receives_the_snapshot() {
        let keyset = test_keyset();
        let source = storage_with(vec![info(&keyset, OLD_EXPIRY)]).await;
        source.add_keys(keyset.clone()).await.unwrap();
        let target = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());

        assert!(
            cache.load_cached(&target).await.is_err(),
            "the second database holds nothing yet"
        );

        cache.load_from_db(&source).await.unwrap();
        cache.load(&target, &mock_client(NEW_EXPIRY)).await.unwrap();

        let stored = stored_keysets(&target).await;
        assert_eq!(
            stored.len(),
            1,
            "a database read while it was empty must still receive what another one supplied"
        );
        assert_eq!(
            stored[0].final_expiry, OLD_EXPIRY,
            "the keyset came from the first database, so no fetch was needed"
        );
        assert!(
            target.get_keys(&keyset.id).await.unwrap().is_some(),
            "the keys should have reached it too"
        );
    }

    #[tokio::test]
    async fn a_database_that_supplied_part_of_the_snapshot_is_still_written() {
        let keyset = test_keyset();
        let target = storage_with(vec![info(&keyset, OLD_EXPIRY)]).await;

        let source = create_test_db().await;
        source
            .add_mint(test_mint_url(), Some(test_mint_info()))
            .await
            .unwrap();
        source
            .add_mint_keysets(test_mint_url(), vec![info(&keyset, OLD_EXPIRY)])
            .await
            .unwrap();
        source.add_keys(keyset.clone()).await.unwrap();

        let cache = MintMetadataCache::new(test_mint_url());

        cache.load_from_db(&target).await.unwrap();
        cache.load_from_db(&source).await.unwrap();
        cache.load(&target, &mock_client(NEW_EXPIRY)).await.unwrap();

        assert!(
            target.get_keys(&keyset.id).await.unwrap().is_some(),
            "a database that supplied only the keyset must still receive the keys"
        );
        assert_eq!(
            target
                .get_mint(test_mint_url())
                .await
                .unwrap()
                .and_then(|stored| stored.name),
            test_mint_info().name,
            "mint info the second database supplied should reach the first"
        );
    }

    #[tokio::test]
    async fn a_fetch_reaches_the_database_after_a_read_found_nothing() {
        let storage = storage_with(vec![]).await;
        let client = mock_client(NEW_EXPIRY);
        let cache = MintMetadataCache::new(test_mint_url());

        cache.load_from_db(&storage).await.unwrap();
        fetch_with_keys(&cache, &storage, &client).await.unwrap();

        let stored = storage
            .get_mint_keysets(test_mint_url())
            .await
            .unwrap()
            .unwrap_or_default();
        assert_eq!(
            stored.len(),
            1,
            "the fetched keyset should have reached the database"
        );
        assert_eq!(stored[0].final_expiry, NEW_EXPIRY);
        assert!(
            storage.get_keys(&stored[0].id).await.unwrap().is_some(),
            "the fetched keys should have reached the database"
        );
    }

    #[tokio::test]
    async fn a_database_read_does_not_overwrite_fetched_keysets() {
        let keyset = test_keyset();
        let storage = storage_with(vec![info(&keyset, OLD_EXPIRY)]).await;
        let client = mock_client(NEW_EXPIRY);
        let cache = MintMetadataCache::new(test_mint_url());

        let fetched = cache.load_from_mint(&storage, &client).await.unwrap();
        assert_eq!(
            fetched.keysets.get(&keyset.id).unwrap().final_expiry,
            NEW_EXPIRY,
            "the mint reported a new expiry on an unchanged keyset id"
        );

        cache.load_from_db(&storage).await.unwrap();

        assert_eq!(
            cache
                .metadata
                .load()
                .keysets
                .get(&keyset.id)
                .unwrap()
                .final_expiry,
            NEW_EXPIRY,
            "the mint is authoritative, so a later database read must not put the old expiry back"
        );
    }

    #[tokio::test]
    async fn a_database_read_does_not_blank_fetched_mint_info() {
        let keyset = test_keyset();
        let fetched_from = storage_with(vec![]).await;
        let bare = storage_with(vec![info(&keyset, OLD_EXPIRY)]).await;
        let cache = MintMetadataCache::new(test_mint_url());

        cache
            .load_from_mint(&fetched_from, &mock_client(NEW_EXPIRY))
            .await
            .unwrap();
        cache.load_from_db(&bare).await.unwrap();

        assert_eq!(
            cache
                .metadata
                .load()
                .mint_info
                .as_ref()
                .and_then(|mint_info| mint_info.name.clone()),
            test_mint_info().name,
            "a mint row with no info columns reads back as an empty MintInfo, which must not \
             replace what the mint reported"
        );
    }

    #[tokio::test]
    async fn a_later_database_replaces_mint_info_an_earlier_one_supplied() {
        let keyset = test_keyset();
        let old = create_test_db().await;
        old.add_mint(
            test_mint_url(),
            Some(test_mint_info().name("from-the-old-database")),
        )
        .await
        .unwrap();

        let current = create_test_db().await;
        current
            .add_mint(test_mint_url(), Some(test_mint_info()))
            .await
            .unwrap();
        current
            .add_mint_keysets(test_mint_url(), vec![info(&keyset, OLD_EXPIRY)])
            .await
            .unwrap();

        let cache = MintMetadataCache::new(test_mint_url());

        cache.load_from_db(&old).await.unwrap();
        let read = cache.load_from_db(&current).await.unwrap();

        assert_eq!(
            read.mint_info
                .as_ref()
                .and_then(|mint_info| mint_info.name.clone()),
            test_mint_info().name,
            "no database outranks another, so the info the second read supplied must stand, or \
             the old NUT settings are served with no refresh"
        );
    }

    #[tokio::test]
    async fn a_second_read_of_the_same_database_is_not_a_new_read() {
        let keyset = test_keyset();
        let storage = create_test_db().await;
        storage
            .add_mint(test_mint_url(), Some(test_mint_info()))
            .await
            .unwrap();
        storage
            .add_mint_keysets(test_mint_url(), vec![info(&keyset, OLD_EXPIRY)])
            .await
            .unwrap();

        let cache = MintMetadataCache::new(test_mint_url());

        let first = cache.load_from_db(&storage).await.unwrap();
        let second = cache.load_from_db(&storage).await.unwrap();

        assert_eq!(
            (first.local_changes, second.local_changes),
            (1, 1),
            "the second read supplied the same mint info, so it must not make every database \
             look behind and earn a write"
        );
    }

    #[tokio::test]
    async fn a_read_of_a_bare_mint_row_is_not_written_to_another_database() {
        let keyset = test_keyset();
        let fetched_from = storage_with(vec![]).await;
        let bare = storage_with(vec![info(&keyset, OLD_EXPIRY)]).await;
        let client = mock_client(NEW_EXPIRY);
        let cache = MintMetadataCache::new(test_mint_url());

        cache.load_from_mint(&fetched_from, &client).await.unwrap();
        cache.load_from_db(&bare).await.unwrap();
        cache.load(&fetched_from, &client).await.unwrap();

        assert_eq!(
            fetched_from
                .get_mint(test_mint_url())
                .await
                .unwrap()
                .and_then(|stored| stored.name),
            test_mint_info().name,
            "the read of the bare row must not leave a snapshot that erases the info already \
             stored elsewhere"
        );
    }

    #[tokio::test]
    async fn a_keyset_that_went_inactive_leaves_the_active_list() {
        let storage = storage_with(vec![]).await;
        let client = mock_client(OLD_EXPIRY);
        let cache = MintMetadataCache::new(test_mint_url());

        let fetched = cache.load_from_mint(&storage, &client).await.unwrap();
        assert_eq!(fetched.active_keysets().len(), 1);

        let mut retired = test_keyset();
        retired.final_expiry = OLD_EXPIRY;
        retired.active = Some(false);
        let retiring = MockMintConnector::new();
        retiring.set_active_keyset(retired);
        let retiring: Arc<dyn MintConnector + Send + Sync> = Arc::new(retiring);

        let refetched = cache.load_from_mint(&storage, &retiring).await.unwrap();

        assert!(
            refetched.active_keysets().is_empty(),
            "active keysets are derived from the merged keysets, so a retired one drops out"
        );
    }

    #[tokio::test]
    async fn a_keyset_the_mint_stops_listing_keeps_its_fee() {
        let storage = storage_with(vec![]).await;
        let listed = test_keyset();
        let dropped = test_keyset_with_fee(7);
        let dropped_proof = HashMap::from([(dropped.id, 1)]);

        let client = MockMintConnector::new();
        *client.keysets.lock().unwrap() = vec![listed.clone(), dropped.clone()];
        let client: Arc<dyn MintConnector + Send + Sync> = Arc::new(client);
        let cache = MintMetadataCache::new(test_mint_url());

        let fetched = cache.load_from_mint(&storage, &client).await.unwrap();
        assert_eq!(fetched.active_keysets().len(), 2);
        let fee_while_listed = fetched.proofs_fee(&dropped_proof).unwrap().total;

        let shrunk = MockMintConnector::new();
        shrunk.set_active_keyset(listed);
        let shrunk: Arc<dyn MintConnector + Send + Sync> = Arc::new(shrunk);

        let refetched = cache.load_from_mint(&storage, &shrunk).await.unwrap();

        assert!(
            refetched
                .active_keysets()
                .iter()
                .any(|keyset| keyset.id == dropped.id),
            "a mint retires a keyset by listing it as inactive, so a keyset left out of the list \
             is not retired"
        );
        assert_eq!(
            refetched.proofs_fee(&dropped_proof).unwrap().total,
            fee_while_listed,
            "the wallet still holds proofs from the keyset, and it cannot spend them without the \
             fee the mint charges for them"
        );
    }

    #[tokio::test]
    async fn an_auth_fetch_does_not_satisfy_a_forced_refresh() {
        let storage = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());

        cache
            .load_from_mint(&storage, &mock_client(OLD_EXPIRY))
            .await
            .unwrap();

        let auth_client = mock_auth_client();
        let fresh_client = mock_client(NEW_EXPIRY);

        // Stand in for a fetch already in flight, so the forced refresh below
        // samples the version and then waits for the lock.
        let in_flight = cache.fetch_lock.lock().await;

        let refresh = cache.load_from_mint(&storage, &fresh_client);
        let auth_then_release = async {
            cache
                .fetch_from_http(None, Some(&auth_client))
                .await
                .unwrap();
            drop(in_flight);
        };

        let (refreshed, ()) = tokio::join!(refresh, auth_then_release);

        assert_eq!(
            refreshed
                .unwrap()
                .keysets
                .get(&test_keyset_id())
                .unwrap()
                .final_expiry,
            NEW_EXPIRY,
            "an auth fetch is not a fetch of the regular keysets, so a forced \
             refresh waiting behind it must still reach the mint"
        );
    }

    #[tokio::test]
    async fn a_waiter_on_the_fetch_lock_writes_what_a_cancelled_persist_did_not() {
        let database = create_test_db().await;
        database.add_mint(test_mint_url(), None).await.unwrap();
        let (gated, suspended) = GatedWalletDatabase::new(database.clone());
        let storage: Storage = gated;
        let cache = MintMetadataCache::new(test_mint_url());
        let client = mock_client(OLD_EXPIRY);

        // Stand in for a fetch already in flight, so the load below samples the
        // version and then waits for the lock.
        cache
            .metadata
            .store(unpersisted_snapshot(&test_keyset(), 0));
        let in_flight = cache.fetch_lock.lock().await;

        let waiter = cache.load_from_mint(&storage, &client);
        let fetch_then_cancel = async {
            let fetched = cache.fetch_from_http(Some(&client), None).await.unwrap();
            let mut persist = Box::pin(cache.database_sync(storage.clone(), fetched));

            tokio::select! {
                _ = &mut persist => panic!("the gated keyset write should not have finished"),
                _ = suspended.notified() => {}
            }

            drop(persist);
            drop(in_flight);
        };

        let (waited, ()) = tokio::join!(waiter, fetch_then_cancel);
        waited.unwrap();

        assert_eq!(
            stored_keysets(&database).await.len(),
            1,
            "the fetch this caller waited for was cancelled before it wrote anything, so \
             the caller returning on the lock has to persist the snapshot itself"
        );
    }

    #[tokio::test]
    async fn a_waiter_on_the_fetch_lock_writes_its_own_database() {
        let fetched_to = storage_with(vec![]).await;
        let waiting_on = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());
        let client = mock_client(OLD_EXPIRY);

        cache
            .metadata
            .store(unpersisted_snapshot(&test_keyset(), 0));
        let in_flight = cache.fetch_lock.lock().await;

        let waiter = cache.load_from_mint(&waiting_on, &client);
        let fetch_then_release = async {
            let fetched = cache.fetch_from_http(Some(&client), None).await.unwrap();
            cache.database_sync(fetched_to.clone(), fetched).await;
            drop(in_flight);
        };

        let (waited, ()) = tokio::join!(waiter, fetch_then_release);
        waited.unwrap();

        assert_eq!(
            stored_keysets(&waiting_on).await.len(),
            1,
            "the fetch this caller waited for went to another database, so the caller \
             returning on the lock still has to write its own"
        );
    }

    #[tokio::test]
    async fn a_waiter_on_the_auth_fetch_lock_writes_its_own_database() {
        let fetched_to = storage_with(vec![]).await;
        let waiting_on = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());
        let auth_client = mock_auth_client();

        cache
            .load_from_mint(&fetched_to, &mock_client(OLD_EXPIRY))
            .await
            .unwrap();

        let in_flight = cache.fetch_lock.lock().await;

        let waiter = cache.load_auth(&waiting_on, &auth_client);
        let auth_then_release = async {
            cache
                .fetch_from_http(None, Some(&auth_client))
                .await
                .unwrap();
            drop(in_flight);
        };

        let (waited, ()) = tokio::join!(waiter, auth_then_release);
        waited.unwrap();

        assert!(
            stored_keysets(&waiting_on)
                .await
                .iter()
                .any(|keyset| keyset.id == test_auth_keyset().id),
            "the auth fetch this caller waited for left its database untouched, so the \
             caller returning on the lock still has to write it"
        );
    }

    #[tokio::test]
    async fn a_read_satisfying_a_load_writes_back_what_it_merged_into() {
        let keyset = test_keyset();
        let storage = storage_with(vec![info(&keyset, OLD_EXPIRY)]).await;
        let cache = MintMetadataCache::new(test_mint_url());
        let auth_id = test_auth_keyset().id;

        cache
            .load_auth(&storage, &mock_auth_client())
            .await
            .unwrap();

        assert!(
            !stored_keysets(&storage)
                .await
                .iter()
                .any(|keyset| keyset.id == auth_id),
            "an auth-only snapshot is not persisted, so the auth keyset is in memory alone"
        );

        let loaded = cache
            .load(&storage, &mock_client(NEW_EXPIRY))
            .await
            .unwrap();

        assert_eq!(
            loaded
                .keysets
                .get(&test_keyset_id())
                .map(|keyset| keyset.final_expiry),
            Some(OLD_EXPIRY),
            "the database had usable data, so this load must not have reached the mint"
        );
        assert!(
            stored_keysets(&storage)
                .await
                .iter()
                .any(|keyset| keyset.id == auth_id),
            "the read merged into a snapshot holding unpersisted auth keysets, so the \
             load returning on it has to write them"
        );
        assert!(
            storage.get_keys(&auth_id).await.unwrap().is_some(),
            "the auth keys come with their keyset"
        );
    }

    #[tokio::test]
    async fn a_read_that_supplied_nothing_writes_a_fetch_that_landed_under_it() {
        let database = storage_with(vec![]).await;
        let (gated, read_reached, release_read) =
            GatedWalletDatabase::releasable(database.clone(), GatedCall::KeysetRead);
        let storage: Storage = gated;
        let fetched_to = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());
        let client = mock_client(OLD_EXPIRY);

        let load = cache.load(&storage, &client);
        let fetch_inside_the_read = async {
            read_reached.notified().await;
            fetch_with_keys(&cache, &fetched_to, &client).await.unwrap();
            release_read.notify_one();
        };

        let (loaded, ()) = tokio::join!(load, fetch_inside_the_read);
        loaded.unwrap();

        assert_eq!(
            stored_keysets(&database).await.len(),
            1,
            "the read found nothing and the fetch it merged went to another database, so \
             the load returning on the read has to write its own"
        );
    }

    #[tokio::test]
    async fn a_newer_persist_does_not_write_ahead_of_one_in_flight() {
        let keyset = test_keyset();
        let mut retired = keyset.clone();
        retired.active = Some(false);

        let database = storage_with(vec![]).await;
        let (gated, write_reached, release_write) =
            GatedWalletDatabase::releasable(database.clone(), GatedCall::KeysetWrite);
        let storage: Storage = gated;
        let storage_id = MintMetadataCache::arc_pointer_id(&storage);
        let cache = MintMetadataCache::new(test_mint_url());

        let newer = unpersisted_snapshot(&retired, 2);
        let mut in_flight =
            Box::pin(cache.database_sync(storage.clone(), unpersisted_snapshot(&keyset, 1)));

        tokio::select! {
            _ = &mut in_flight => panic!("the gated keyset write should not have finished"),
            _ = write_reached.notified() => {}
        }

        let mut waiting = Box::pin(cache.database_sync(storage.clone(), newer.clone()));

        for _ in 0..64 {
            tokio::select! {
                _ = &mut waiting => {
                    panic!("the newer persist must wait for the writes already in flight")
                }
                _ = tokio::task::yield_now() => {}
            }
        }

        release_write.notify_one();
        in_flight.await;
        waiting.await;

        assert!(
            !stored_keysets(&database).await[0].active,
            "the persists ran in version order, so the retired keyset is what the \
             database keeps"
        );
        assert_eq!(
            cache
                .db_sync_versions
                .read()
                .get(&storage_id)
                .and_then(|record| record.versions),
            Some(newer.versions()),
            "the record has to name the snapshot the database now holds"
        );
    }

    #[tokio::test]
    async fn an_older_persist_after_a_newer_one_writes_nothing() {
        let keyset = test_keyset();
        let mut retired = keyset.clone();
        retired.active = Some(false);

        let storage = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());

        cache
            .database_sync(storage.clone(), unpersisted_snapshot(&retired, 2))
            .await;
        cache
            .database_sync(storage.clone(), unpersisted_snapshot(&keyset, 1))
            .await;

        assert!(
            !stored_keysets(&storage).await[0].active,
            "the database holds a newer snapshot, so an older persist has nothing to write"
        );
    }

    #[tokio::test]
    async fn an_auth_fetch_keeps_what_a_regular_fetch_stored_while_it_waited() {
        let storage = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());
        let gate = AuthKeysetGate::default();
        let mut parked = MockAuthMintConnector::new();
        let auth_id = parked.keyset.id;
        parked.gate = Some(gate.clone());
        let auth_client: Arc<dyn AuthMintConnector + Send + Sync> = Arc::new(parked);

        let auth_fetch = cache.fetch_from_http(None, Some(&auth_client));
        let regular_fetch = async {
            gate.entered.notified().await;
            fetch_with_keys(&cache, &storage, &mock_client(NEW_EXPIRY))
                .await
                .unwrap();
            gate.release.notify_one();
        };

        let (fetched, ()) = tokio::join!(auth_fetch, regular_fetch);
        let fetched = fetched.unwrap();

        assert!(
            fetched.keysets.contains_key(&auth_id),
            "the auth fetch should have reached the snapshot"
        );
        assert_eq!(
            fetched
                .keysets
                .get(&test_keyset_id())
                .map(|keyset| keyset.final_expiry),
            Some(NEW_EXPIRY),
            "the merge takes the snapshot as it stands when it runs, so a regular \
             fetch that finished while the auth fetch waited must survive it"
        );
        assert!(
            fetched.keys.contains_key(&test_keyset_id()),
            "its keys must survive too"
        );
        assert!(
            fetched.mint_info.is_some(),
            "and so must the mint info it brought"
        );
    }

    #[tokio::test]
    async fn an_auth_only_fetch_waits_for_regular_data() {
        let storage = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());
        let auth_id = test_auth_keyset().id;

        cache
            .load_auth(&storage, &mock_auth_client())
            .await
            .unwrap();

        let stored = storage
            .get_mint_keysets(test_mint_url())
            .await
            .unwrap()
            .unwrap_or_default();
        assert!(
            !stored.iter().any(|keyset| keyset.id == auth_id),
            "an auth-only snapshot leaves the regular status unpopulated, so a \
             restart would read these rows back as regular mint data. The mint row \
             is seeded so a stray write lands here instead of failing the keyset \
             foreign key"
        );
        assert!(
            storage.get_keys(&auth_id).await.unwrap().is_none(),
            "the auth keys wait with their keyset"
        );

        cache
            .load_from_mint(&storage, &mock_client(OLD_EXPIRY))
            .await
            .unwrap();

        let stored = storage
            .get_mint_keysets(test_mint_url())
            .await
            .unwrap()
            .unwrap_or_default();
        assert!(
            stored.iter().any(|keyset| keyset.id == auth_id),
            "the first regular persist carries the auth keyset with it"
        );
        assert!(
            storage.get_keys(&auth_id).await.unwrap().is_some(),
            "the auth keys should have reached the database with it"
        );
    }

    #[tokio::test]
    async fn an_auth_only_fetch_leaves_a_database_without_a_mint_row_usable() {
        let storage = create_test_db().await;
        let cache = MintMetadataCache::new(test_mint_url());
        let auth_id = test_auth_keyset().id;

        cache
            .load_auth(&storage, &mock_auth_client())
            .await
            .unwrap();

        assert!(
            storage.get_mint(test_mint_url()).await.unwrap().is_none(),
            "an auth-only snapshot carries no mint info, so nothing creates the row \
             its keysets need and the write has to wait"
        );

        fetch_with_keys(&cache, &storage, &mock_client(OLD_EXPIRY))
            .await
            .unwrap();

        let stored = storage
            .get_mint_keysets(test_mint_url())
            .await
            .unwrap()
            .unwrap_or_default();
        assert!(
            stored.iter().any(|keyset| keyset.id == auth_id),
            "the regular fetch writes the mint row first, so the auth keyset reaches \
             a database that started without one"
        );
        assert!(
            stored.iter().any(|keyset| keyset.id == test_keyset_id()),
            "the regular keyset reaches it too"
        );
        assert!(
            storage.get_keys(&auth_id).await.unwrap().is_some(),
            "the auth keys come with their keyset"
        );
    }

    #[tokio::test]
    async fn an_auth_fetch_does_not_hide_the_stored_regular_keysets() {
        let keyset = test_keyset();
        let storage = storage_with(vec![info(&keyset, OLD_EXPIRY)]).await;
        storage.add_keys(keyset.clone()).await.unwrap();
        let cache = MintMetadataCache::new(test_mint_url());
        let auth_id = test_auth_keyset().id;

        cache
            .load_auth(&storage, &mock_auth_client())
            .await
            .unwrap();

        let cached = cache.load_cached(&storage).await.unwrap();

        assert!(
            cached.keysets.contains_key(&keyset.id),
            "the auth wallet can load first on a cache the regular wallet shares, \
             and its fetch leaves the regular status unpopulated, so a regular \
             caller must still read what the database holds"
        );
        assert_eq!(
            cached.keysets.get(&keyset.id).unwrap().final_expiry,
            OLD_EXPIRY,
            "the stored row is what answers, not a keyset the auth fetch invented"
        );
        assert!(
            cached.keysets.contains_key(&auth_id),
            "the read merges, so the auth keyset survives the database read"
        );
    }

    #[tokio::test]
    async fn an_auth_fetch_answers_a_cached_load_over_an_empty_database() {
        let storage = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());
        let auth_id = test_auth_keyset().id;

        cache
            .load_auth(&storage, &mock_auth_client())
            .await
            .unwrap();

        let cached = cache.load_cached(&storage).await.unwrap();

        assert!(
            cached.keysets.contains_key(&auth_id),
            "an auth-only snapshot never reaches the database, so the merged read \
             is the only thing that can answer the auth wallet"
        );
    }

    #[tokio::test]
    async fn a_database_holding_only_auth_keysets_is_not_populated() {
        let auth_keyset = test_auth_keyset();
        let storage = storage_with(vec![info(&auth_keyset, None)]).await;
        let cache = MintMetadataCache::new(test_mint_url());

        let loaded = cache.load_from_db(&storage).await.unwrap();

        assert!(
            !loaded.status.is_populated,
            "blind auth keysets are not regular mint data"
        );
        assert!(
            loaded.keysets.contains_key(&auth_keyset.id),
            "the auth keyset stays cached, so a later auth fetch skips its keys"
        );

        let metadata = cache
            .load(&storage, &mock_client(NEW_EXPIRY))
            .await
            .unwrap();

        assert_eq!(
            metadata
                .keysets
                .get(&test_keyset_id())
                .map(|keyset| keyset.final_expiry),
            Some(NEW_EXPIRY),
            "a database with no regular keyset must not keep the wallet off the mint"
        );
    }

    #[tokio::test]
    async fn an_active_auth_keyset_is_not_an_active_keyset() {
        let storage = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());
        let auth_id = test_auth_keyset().id;

        cache
            .load_auth(&storage, &mock_auth_client())
            .await
            .unwrap();
        let metadata = cache
            .load_from_mint(&storage, &mock_client(OLD_EXPIRY))
            .await
            .unwrap();

        assert!(
            metadata.keysets.contains_key(&auth_id),
            "the auth fetch should have reached the snapshot"
        );
        assert_eq!(
            metadata
                .active_keysets()
                .iter()
                .map(|keyset| keyset.id)
                .collect::<Vec<_>>(),
            vec![test_keyset_id()],
            "a blind auth keyset is not ecash, so it is not one of the keysets \
             the mint signs with"
        );
    }

    #[tokio::test]
    async fn a_database_read_reaches_a_second_database() {
        let keyset = test_keyset();
        let source = create_test_db().await;
        source
            .add_mint(test_mint_url(), Some(test_mint_info()))
            .await
            .unwrap();
        source
            .add_mint_keysets(test_mint_url(), vec![info(&keyset, OLD_EXPIRY)])
            .await
            .unwrap();
        source.add_keys(keyset.clone()).await.unwrap();

        let target = create_test_db().await;
        let cache = MintMetadataCache::new(test_mint_url());

        cache.load_from_db(&source).await.unwrap();
        cache.load(&target, &mock_client(NEW_EXPIRY)).await.unwrap();

        let stored = target
            .get_mint_keysets(test_mint_url())
            .await
            .unwrap()
            .unwrap_or_default();
        assert_eq!(
            stored.len(),
            1,
            "a snapshot read out of one database must still reach another"
        );
        assert_eq!(
            stored[0].final_expiry, OLD_EXPIRY,
            "the keyset came from the first database, so no fetch was needed"
        );
        assert!(
            target.get_keys(&keyset.id).await.unwrap().is_some(),
            "the keys should have reached the second database too"
        );
        assert_eq!(
            target
                .get_mint(test_mint_url())
                .await
                .unwrap()
                .and_then(|stored| stored.name),
            test_mint_info().name,
            "mint info the first database supplied should reach the second"
        );
    }

    #[tokio::test]
    async fn a_database_read_is_not_written_back_to_its_source() {
        let keyset = test_keyset();
        let source = storage_with(vec![info(&keyset, OLD_EXPIRY)]).await;
        source.add_keys(keyset.clone()).await.unwrap();
        let cache = MintMetadataCache::new(test_mint_url());
        let client = mock_client(OLD_EXPIRY);

        cache.load_from_db(&source).await.unwrap();

        let mut retired = info(&keyset, OLD_EXPIRY);
        retired.active = false;
        source
            .add_mint_keysets(test_mint_url(), vec![retired])
            .await
            .unwrap();
        cache.load(&source, &client).await.unwrap();

        let stored = source
            .get_mint_keysets(test_mint_url())
            .await
            .unwrap()
            .unwrap_or_default();
        assert!(
            !stored[0].active,
            "a snapshot read out of a database must not be written back to it"
        );
    }

    #[tokio::test]
    async fn a_persisted_snapshot_is_not_written_twice() {
        let keyset = test_keyset();
        let source = storage_with(vec![info(&keyset, OLD_EXPIRY)]).await;
        source.add_keys(keyset.clone()).await.unwrap();
        let target = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());
        let client = mock_client(OLD_EXPIRY);

        cache.load_from_db(&source).await.unwrap();
        cache.load(&target, &client).await.unwrap();

        let mut retired = info(&keyset, OLD_EXPIRY);
        retired.active = false;
        target
            .add_mint_keysets(test_mint_url(), vec![retired])
            .await
            .unwrap();
        cache.load(&target, &client).await.unwrap();

        let stored = target
            .get_mint_keysets(test_mint_url())
            .await
            .unwrap()
            .unwrap_or_default();
        assert!(
            !stored[0].active,
            "the snapshot was already persisted, so a second load must not write it again"
        );
    }

    #[tokio::test]
    async fn a_dropped_database_leaves_no_sync_record() {
        let first = storage_with(vec![]).await;
        let first_id = MintMetadataCache::arc_pointer_id(&first);
        let cache = MintMetadataCache::new(test_mint_url());

        cache
            .load_from_mint(&first, &mock_client(OLD_EXPIRY))
            .await
            .unwrap();
        assert!(
            cache.db_sync_versions.read().contains_key(&first_id),
            "the fetch should have been recorded against the first database"
        );

        drop(first);

        let second = storage_with(vec![]).await;
        cache.load(&second, &mock_client(OLD_EXPIRY)).await.unwrap();

        assert!(
            !cache.db_sync_versions.read().contains_key(&first_id),
            "a dropped database must not leave a record a recycled address could inherit"
        );
    }

    #[tokio::test]
    async fn a_snapshot_without_mint_info_leaves_stored_mint_info_alone() {
        let keyset = test_keyset();
        let storage = create_test_db().await;
        storage
            .add_mint(test_mint_url(), Some(test_mint_info()))
            .await
            .unwrap();
        let cache = MintMetadataCache::new(test_mint_url());

        cache
            .database_sync(storage.clone(), unpersisted_snapshot(&keyset, 1))
            .await;

        assert_eq!(
            storage
                .get_mint(test_mint_url())
                .await
                .unwrap()
                .and_then(|info| info.name),
            test_mint_info().name,
            "a snapshot read out of a database with no mint row carries no mint info, so \
             persisting it must not erase what is stored"
        );
    }

    #[tokio::test]
    async fn a_snapshot_without_mint_info_reaches_a_database_with_no_mint_row() {
        let keyset = test_keyset();
        let bare = storage_with(vec![info(&keyset, OLD_EXPIRY)]).await;
        bare.add_keys(keyset.clone()).await.unwrap();
        let fresh = create_test_db().await;
        let cache = MintMetadataCache::new(test_mint_url());

        let read = cache.load_from_db(&bare).await.unwrap();
        assert!(
            read.mint_info.is_none(),
            "a mint row whose info columns are null carries nothing, so the snapshot \
             carries no mint info either"
        );

        cache.database_sync(fresh.clone(), read).await;

        assert_eq!(
            stored_keysets(&fresh).await.len(),
            1,
            "the keyset foreign key needs the mint row, so a snapshot with no mint info \
             has to create an empty one"
        );
        assert!(
            cache
                .db_sync_versions
                .read()
                .get(&MintMetadataCache::arc_pointer_id(&fresh))
                .is_some_and(|record| record.backoff.is_none()),
            "the writes went through, so this database earned no backoff"
        );
    }

    #[tokio::test]
    async fn a_rejected_write_gives_its_claim_back() {
        let keyset = test_keyset();
        let database = create_test_db().await;
        let rejecting = GatedWalletDatabase::rejecting(database.clone());
        let storage: Storage = rejecting.clone();
        let cache = MintMetadataCache::new(test_mint_url());

        let snapshot = unpersisted_snapshot(&keyset, 1);

        cache.database_sync(storage.clone(), snapshot.clone()).await;

        assert!(
            stored_keysets(&database).await.is_empty(),
            "the database refused the keyset write, so it holds no keysets"
        );

        rejecting.set_rejecting(false);
        expire_backoff(&cache, &storage);

        cache.database_sync(storage.clone(), snapshot).await;

        assert_eq!(
            stored_keysets(&database).await.len(),
            1,
            "a rejected write must not be recorded as done, so the same snapshot is \
             written again once the database can take it"
        );
    }

    #[tokio::test]
    async fn a_rejected_write_waits_out_its_backoff_before_being_retried() {
        let keyset = test_keyset();
        let database = create_test_db().await;
        let rejecting = GatedWalletDatabase::rejecting(database.clone());
        let storage: Storage = rejecting.clone();
        let cache = MintMetadataCache::new(test_mint_url());
        let snapshot = unpersisted_snapshot(&keyset, 1);

        cache.database_sync(storage.clone(), snapshot.clone()).await;

        rejecting.set_rejecting(false);
        cache.database_sync(storage.clone(), snapshot.clone()).await;

        assert!(
            stored_keysets(&database).await.is_empty(),
            "the database has just rejected this snapshot, so the next persist of it \
             has to wait rather than run on every load"
        );

        expire_backoff(&cache, &storage);
        cache.database_sync(storage.clone(), snapshot).await;

        assert_eq!(
            stored_keysets(&database).await.len(),
            1,
            "the retry runs once the backoff has run out"
        );
    }

    #[tokio::test]
    async fn a_second_rejection_doubles_the_backoff() {
        let keyset = test_keyset();
        let storage: Storage = GatedWalletDatabase::rejecting(create_test_db().await);
        let cache = MintMetadataCache::new(test_mint_url());
        let snapshot = unpersisted_snapshot(&keyset, 1);

        cache.database_sync(storage.clone(), snapshot.clone()).await;
        let first = expire_backoff(&cache, &storage);

        cache.database_sync(storage.clone(), snapshot).await;
        let second = expire_backoff(&cache, &storage);

        assert_eq!(
            second,
            first * 2,
            "a database that keeps rejecting writes is left alone for longer each time"
        );
    }

    #[tokio::test]
    async fn a_database_that_took_the_write_is_not_held_off() {
        let keyset = test_keyset();
        let rejecting = GatedWalletDatabase::rejecting(create_test_db().await);
        let storage: Storage = rejecting.clone();
        let storage_id = MintMetadataCache::arc_pointer_id(&storage);
        let cache = MintMetadataCache::new(test_mint_url());
        let snapshot = unpersisted_snapshot(&keyset, 1);

        cache.database_sync(storage.clone(), snapshot.clone()).await;

        rejecting.set_rejecting(false);
        expire_backoff(&cache, &storage);
        cache.database_sync(storage.clone(), snapshot).await;

        assert!(
            cache
                .db_sync_versions
                .read()
                .get(&storage_id)
                .is_some_and(|record| record.backoff.is_none()),
            "the backoff a rejection earned is spent once a persist succeeds"
        );
    }

    #[tokio::test]
    async fn a_success_leaves_the_backoff_of_a_newer_snapshot_alone() {
        let storage = create_test_db().await;
        let cache = MintMetadataCache::new(test_mint_url());
        let older = SnapshotVersions {
            status: 1,
            ..Default::default()
        };
        let newer = SnapshotVersions {
            status: 2,
            ..Default::default()
        };

        let first = SyncClaim::take(cache.db_sync_versions.clone(), &storage, older)
            .expect("an untouched database gives up the first claim");

        SyncClaim::take(cache.db_sync_versions.clone(), &storage, newer)
            .expect("a newer snapshot claims over one still in flight")
            .reject();

        first.keep();

        assert!(
            cache
                .db_sync_versions
                .read()
                .get(&MintMetadataCache::arc_pointer_id(&storage))
                .is_some_and(|record| record.backoff.is_some()),
            "an older persist succeeding says nothing about the newer snapshot the \
             database refused"
        );
    }

    #[tokio::test]
    async fn a_backoff_does_not_hold_back_a_newer_snapshot() {
        let keyset = test_keyset();
        let database = create_test_db().await;
        let rejecting = GatedWalletDatabase::rejecting(database.clone());
        let storage: Storage = rejecting.clone();
        let cache = MintMetadataCache::new(test_mint_url());

        cache
            .database_sync(storage.clone(), unpersisted_snapshot(&keyset, 1))
            .await;

        rejecting.set_rejecting(false);
        cache
            .database_sync(storage.clone(), unpersisted_snapshot(&keyset, 2))
            .await;

        assert_eq!(
            stored_keysets(&database).await.len(),
            1,
            "the backoff bounds retries of the snapshot that failed, not a fetch that \
             has since produced a newer one"
        );
    }

    #[tokio::test]
    async fn a_cancelled_persist_gives_its_claim_back() {
        let keyset = test_keyset();
        let database = create_test_db().await;
        database.add_mint(test_mint_url(), None).await.unwrap();
        let (gated, suspended) = GatedWalletDatabase::new(database.clone());
        let storage: Storage = gated;
        let storage_id = MintMetadataCache::arc_pointer_id(&storage);
        let cache = MintMetadataCache::new(test_mint_url());

        let snapshot = unpersisted_snapshot(&keyset, 1);

        let mut persist = Box::pin(cache.database_sync(storage.clone(), snapshot.clone()));

        tokio::select! {
            _ = &mut persist => panic!("the gated keyset write should not have finished"),
            _ = suspended.notified() => {}
        }

        assert_eq!(
            cache
                .db_sync_versions
                .read()
                .get(&storage_id)
                .and_then(|record| record.versions),
            Some(snapshot.versions()),
            "the version is claimed before the writes, so the suspended persist holds it"
        );

        drop(persist);

        assert_eq!(
            cache
                .db_sync_versions
                .read()
                .get(&storage_id)
                .and_then(|record| record.versions),
            None,
            "a caller dropped mid-write leaves nothing persisted, so the claim has to go \
             back with it"
        );

        cache.database_sync(storage.clone(), snapshot).await;

        let stored = database
            .get_mint_keysets(test_mint_url())
            .await
            .unwrap()
            .unwrap_or_default();
        assert_eq!(
            stored.len(),
            1,
            "a cancelled persist is not a database that rejected anything, so the next \
             persist of the same snapshot retries the writes it never made"
        );
    }

    #[tokio::test]
    async fn a_read_under_a_cancelled_persist_gives_the_claim_back() {
        let keyset = test_keyset();
        let database = create_test_db().await;
        database
            .add_mint(test_mint_url(), Some(test_mint_info()))
            .await
            .unwrap();
        let (gated, suspended) = GatedWalletDatabase::new(database.clone());
        let storage: Storage = gated;
        let storage_id = MintMetadataCache::arc_pointer_id(&storage);
        let cache = MintMetadataCache::new(test_mint_url());

        let snapshot = unpersisted_snapshot(&keyset, 1);

        let mut persist = Box::pin(cache.database_sync(storage.clone(), snapshot.clone()));

        tokio::select! {
            _ = &mut persist => panic!("the gated keyset write should not have finished"),
            _ = suspended.notified() => {}
        }

        cache.load_from_db(&storage).await.unwrap();

        drop(persist);

        assert_eq!(
            cache
                .db_sync_versions
                .read()
                .get(&storage_id)
                .and_then(|record| record.versions),
            Some(SnapshotVersions {
                local: 1,
                ..Default::default()
            }),
            "a read raising the record under a suspended persist leaves the claim to come \
             back, so what the persist never wrote comes off and what the read merged stays"
        );

        cache.database_sync(storage.clone(), snapshot).await;

        assert_eq!(
            stored_keysets(&database).await.len(),
            1,
            "the next persist of the same snapshot still writes the keysets the cancelled \
             one never did"
        );
    }

    #[tokio::test]
    async fn a_read_under_a_rejected_write_does_not_cost_it_its_backoff() {
        let storage = create_test_db().await;
        storage
            .add_mint(test_mint_url(), Some(test_mint_info()))
            .await
            .unwrap();
        let cache = MintMetadataCache::new(test_mint_url());
        let claimed = SnapshotVersions {
            status: 1,
            ..Default::default()
        };

        let claim = SyncClaim::take(cache.db_sync_versions.clone(), &storage, claimed)
            .expect("an untouched database gives up the first claim");

        cache.load_from_db(&storage).await.unwrap();

        claim.reject();

        assert!(
            cache
                .db_sync_versions
                .read()
                .get(&MintMetadataCache::arc_pointer_id(&storage))
                .is_some_and(|record| record.backoff.is_some()),
            "a read moving the record under a rejected write says nothing about the write, \
             which still has to be held off"
        );
    }

    fn keyset_info(keyset: &KeySet) -> KeySetInfo {
        KeySetInfo {
            id: keyset.id,
            unit: keyset.unit.clone(),
            active: keyset.active.unwrap_or(true),
            input_fee_ppk: keyset.input_fee_ppk,
            final_expiry: keyset.final_expiry,
        }
    }

    #[test]
    fn verify_keyset_info_accepts_matching_keys() {
        for keyset in [test_keyset(), make_inactive_keyset()] {
            verify_keyset_info(&keyset_info(&keyset), &keyset.keys).expect("matching keyset");
        }
    }

    #[test]
    fn verify_keyset_info_rejects_keys_of_another_keyset() {
        for keyset in [test_keyset(), make_inactive_keyset()] {
            // Dropping a key yields a different keyset under either ID version
            let other_keys = Keys::new(keyset.keys.iter().skip(1).map(|(a, k)| (*a, *k)).collect());

            let result = verify_keyset_info(&keyset_info(&keyset), &other_keys);
            assert!(matches!(
                result,
                Err(Error::NUT02(nut02::Error::IncorrectKeysetId))
            ));
        }
    }

    #[test]
    fn verify_keyset_info_rejects_metadata_not_bound_to_v2_id() {
        let keyset = make_inactive_keyset();
        assert_eq!(keyset.id.get_version(), KeySetVersion::Version01);

        let mut fee_changed = keyset_info(&keyset);
        fee_changed.input_fee_ppk += 1;

        let mut expiry_changed = keyset_info(&keyset);
        expiry_changed.final_expiry = Some(keyset.final_expiry.unwrap_or_default() + 1);

        let mut unit_changed = keyset_info(&keyset);
        unit_changed.unit = CurrencyUnit::Msat;

        for info in [fee_changed, expiry_changed, unit_changed] {
            let result = verify_keyset_info(&info, &keyset.keys);
            assert!(matches!(
                result,
                Err(Error::NUT02(nut02::Error::IncorrectKeysetId))
            ));
        }
    }

    fn active_v2_keyset() -> KeySet {
        let mut keyset = make_inactive_keyset();
        keyset.active = Some(true);
        keyset
    }

    fn cache_and_mock(keyset: KeySet) -> (MintMetadataCache, Arc<MockMintConnector>) {
        let mock = Arc::new(MockMintConnector::new());
        mock.set_active_keyset(keyset);
        (MintMetadataCache::new(test_mint_url()), mock)
    }

    fn assert_incorrect_keyset_id<T>(result: Result<T, Error>) {
        assert!(matches!(
            result,
            Err(Error::NUT02(nut02::Error::IncorrectKeysetId))
        ));
    }

    #[tokio::test]
    async fn failed_bulk_lookup_preserves_verified_keys_and_listing_freshness() {
        let storage = create_test_db().await;
        let active = test_keyset();
        let inactive = make_inactive_keyset();
        let (cache, mock) = cache_and_mock(active.clone());
        mock.set_mint_keyset_response(Ok(inactive.clone()));
        let client: Arc<dyn MintConnector + Send + Sync> = mock.clone();
        let listing = cache.load_from_mint(&storage, &client).await.unwrap();
        let requested = [
            listing.keysets[&active.id].clone(),
            listing.keysets[&inactive.id].clone(),
        ];
        mock.set_mint_keyset_override(Some(active.clone()));

        assert_incorrect_keyset_id(cache.load_keys(&storage, &client, &requested).await);

        let after = cache.get_cached().unwrap();
        assert_eq!(after.status.version, listing.status.version);
        assert_eq!(after.status.updated_at, listing.status.updated_at);
        assert_eq!(after.keys.len(), 1);
        assert_eq!(
            storage.get_keys(&active.id).await.unwrap(),
            Some(active.keys)
        );
        assert!(storage.get_keys(&inactive.id).await.unwrap().is_none());
        assert_eq!(stored_keysets(&storage).await.len(), 1);
    }

    #[tokio::test]
    async fn load_keys_succeeds_after_concurrent_keyset_rotation() {
        let storage = create_test_db().await;
        let active = test_keyset();
        let (cache, mock) = cache_and_mock(active.clone());
        let client: Arc<dyn MintConnector + Send + Sync> = mock.clone();

        let initial = cache.load_from_mint(&storage, &client).await.unwrap();
        let stale_info = initial.keysets[&active.id].clone();
        assert!(stale_info.active);

        // Mint rotates the keyset to inactive before `load_keys` runs.
        let mut rotated = active.clone();
        rotated.active = Some(false);
        mock.set_mint_keys_response(Ok(vec![rotated]));
        cache.load_from_mint(&storage, &client).await.unwrap();

        let resolved = cache
            .load_keys(&storage, &client, std::slice::from_ref(&stale_info))
            .await
            .expect("rotation must not reject key lookup for the same unit");
        assert!(!resolved.keysets[&active.id].active);
        assert_eq!(
            resolved.keys.get(&active.id).map(|k| (**k).clone()),
            Some(active.keys)
        );
    }

    #[tokio::test]
    async fn concurrent_failed_prefetches_do_not_repeat_network_requests() {
        let storage = create_test_db().await;
        let active = test_keyset();
        let (cache, mock) = cache_and_mock(active.clone());
        let client: Arc<dyn MintConnector + Send + Sync> = mock.clone();
        let listing = cache.load_from_mint(&storage, &client).await.unwrap();
        mock.set_keysets_unavailable(true);

        // Hold `fetch_lock` so both callers pass the lock-free fast path
        // before either runs `load_keys_locked` or marks the version prefetched.
        let gate = cache.fetch_lock.lock().await;
        let mut first = Box::pin(cache.prefetch_unit_active_keys(
            &storage,
            &client,
            &CurrencyUnit::Sat,
            listing.status.version(),
        ));
        let mut second = Box::pin(cache.prefetch_unit_active_keys(
            &storage,
            &client,
            &CurrencyUnit::Sat,
            listing.status.version(),
        ));

        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        drop(gate);

        tokio::join!(first, second);
        assert_eq!(mock.get_mint_keyset_requests(), vec![active.id]);
    }

    #[tokio::test]
    async fn fetch_rejects_other_keyset_under_requested_id() {
        let storage = create_test_db().await;
        let (cache, mock) = cache_and_mock(test_keyset());
        // Self-consistent, but not the keyset that was asked for
        mock.set_mint_keyset_override(Some(active_v2_keyset()));
        let client: Arc<dyn MintConnector + Send + Sync> = mock;

        assert_incorrect_keyset_id(fetch_with_keys(&cache, &storage, &client).await);

        assert!(cache.get_cached().unwrap().keys.is_empty());
        assert!(storage
            .get_keys(&test_keyset().id)
            .await
            .expect("get keys")
            .is_none());
    }

    #[tokio::test]
    async fn fetch_rejects_listed_metadata_not_matching_keys() {
        let keyset = active_v2_keyset();

        let mut fee_changed = keyset.clone();
        fee_changed.input_fee_ppk += 1;

        let mut expiry_changed = keyset.clone();
        expiry_changed.final_expiry = Some(keyset.final_expiry.unwrap_or_default() + 1);

        let mut unit_changed = keyset.clone();
        unit_changed.unit = CurrencyUnit::Msat;

        for listed in [fee_changed, expiry_changed, unit_changed] {
            let storage = create_test_db().await;
            let (cache, mock) = cache_and_mock(listed);
            mock.set_mint_keyset_override(Some(keyset.clone()));
            let client: Arc<dyn MintConnector + Send + Sync> = mock;

            assert_incorrect_keyset_id(fetch_with_keys(&cache, &storage, &client).await);
            assert!(cache.get_cached().unwrap().keys.is_empty());
        }
    }

    #[tokio::test]
    async fn fetch_rejects_unit_change_for_v1_keyset() {
        let storage = create_test_db().await;
        let keyset = test_keyset();
        assert_eq!(keyset.id.get_version(), KeySetVersion::Version00);

        let mut listed = keyset.clone();
        listed.unit = CurrencyUnit::Msat;

        let (cache, mock) = cache_and_mock(listed);
        mock.set_mint_keyset_override(Some(keyset));
        let client: Arc<dyn MintConnector + Send + Sync> = mock;

        assert_incorrect_keyset_id(fetch_with_keys(&cache, &storage, &client).await);
    }

    #[tokio::test]
    async fn fetch_requests_keys_once_for_a_repeated_keyset_id() {
        let storage = create_test_db().await;
        let keyset = active_v2_keyset();
        let (cache, mock) = cache_and_mock(keyset.clone());
        mock.keysets.lock().unwrap().push(keyset.clone());
        let client: Arc<dyn MintConnector + Send + Sync> = mock.clone();

        fetch_with_keys(&cache, &storage, &client)
            .await
            .expect("a repeated keyset loads");

        assert_eq!(mock.get_mint_keyset_requests(), vec![keyset.id]);
        let cached = cache.get_cached().expect("snapshot");
        assert!(cached.keys.contains_key(&keyset.id));
    }

    #[tokio::test]
    async fn fetch_rejects_a_repeated_v1_keyset_id_under_another_unit() {
        let storage = create_test_db().await;
        let keyset = test_keyset();
        assert_eq!(keyset.id.get_version(), KeySetVersion::Version00);

        let mut other_unit = keyset.clone();
        other_unit.unit = CurrencyUnit::Msat;

        let (cache, mock) = cache_and_mock(keyset);
        mock.keysets.lock().unwrap().push(other_unit);
        let client: Arc<dyn MintConnector + Send + Sync> = mock;

        assert_incorrect_keyset_id(cache.load_from_mint(&storage, &client).await);
        assert!(cache.get_cached().is_none());
    }

    #[tokio::test]
    async fn refresh_rejects_changed_metadata_for_cached_keys() {
        let storage = create_test_db().await;
        let keyset = active_v2_keyset();
        let (cache, mock) = cache_and_mock(keyset.clone());
        let client: Arc<dyn MintConnector + Send + Sync> = mock.clone();

        fetch_with_keys(&cache, &storage, &client)
            .await
            .expect("honest keyset loads");

        let mut listed = keyset.clone();
        listed.unit = CurrencyUnit::Msat;
        mock.set_active_keyset(listed);

        assert_incorrect_keyset_id(cache.load_from_mint(&storage, &client).await);

        let cached = cache.get_cached().expect("previous snapshot kept");
        assert_eq!(
            cached.keysets.get(&keyset.id).expect("keyset").unit,
            keyset.unit
        );
    }

    #[tokio::test]
    async fn refresh_rejects_unit_change_for_cached_v1_keyset() {
        let storage = create_test_db().await;
        let keyset = test_keyset();
        assert_eq!(keyset.id.get_version(), KeySetVersion::Version00);
        let (cache, mock) = cache_and_mock(keyset.clone());
        let client: Arc<dyn MintConnector + Send + Sync> = mock.clone();

        fetch_with_keys(&cache, &storage, &client)
            .await
            .expect("honest keyset loads");

        let mut listed = keyset.clone();
        listed.unit = CurrencyUnit::Msat;
        mock.set_active_keyset(listed);

        assert_incorrect_keyset_id(cache.load_from_mint(&storage, &client).await);

        let cached = cache.get_cached().expect("previous snapshot kept");
        assert_eq!(
            cached.keysets.get(&keyset.id).expect("keyset").unit,
            keyset.unit
        );
    }

    #[tokio::test]
    async fn fetch_rejects_auth_keyset_from_keysets_endpoint() {
        let storage = create_test_db().await;
        let mut keyset = test_keyset();
        keyset.unit = CurrencyUnit::Auth;
        let (cache, mock) = cache_and_mock(keyset);
        let client: Arc<dyn MintConnector + Send + Sync> = mock;

        let result = cache.load_from_mint(&storage, &client).await;

        assert!(matches!(result, Err(Error::UnsupportedUnit)));
        assert!(cache.get_cached().is_none());
    }

    #[derive(Debug)]
    struct AuthKeysetsConnector {
        keyset: KeySet,
    }

    #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
    #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
    impl AuthMintConnector for AuthKeysetsConnector {
        async fn get_auth_token(&self) -> Result<cdk_common::AuthToken, Error> {
            Err(Error::Internal)
        }

        async fn set_auth_token(&self, _token: cdk_common::AuthToken) -> Result<(), Error> {
            Ok(())
        }

        async fn get_mint_info(&self) -> Result<MintInfo, Error> {
            Ok(MintInfo::default())
        }

        async fn get_mint_blind_auth_keyset(&self, _keyset_id: Id) -> Result<KeySet, Error> {
            Ok(self.keyset.clone())
        }

        async fn get_mint_blind_auth_keysets(&self) -> Result<crate::nuts::KeysetResponse, Error> {
            Ok(crate::nuts::KeysetResponse {
                keysets: vec![keyset_info(&self.keyset)],
            })
        }

        async fn post_mint_blind_auth(
            &self,
            _request: crate::nuts::MintAuthRequest,
        ) -> Result<crate::nuts::MintResponse, Error> {
            Err(Error::Internal)
        }
    }

    #[tokio::test]
    async fn auth_fetch_rejects_non_auth_keyset() {
        let storage = create_test_db().await;
        let keyset = test_keyset();
        let (cache, mock) = cache_and_mock(keyset.clone());
        let client: Arc<dyn MintConnector + Send + Sync> = mock;

        fetch_with_keys(&cache, &storage, &client)
            .await
            .expect("honest keyset loads");

        // The auth endpoint lists the cached ecash keyset, under either unit
        let mut relabeled = keyset.clone();
        relabeled.unit = CurrencyUnit::Auth;

        for (listed, is_expected) in [
            (
                keyset.clone(),
                (|r| matches!(r, Err(Error::UnsupportedUnit))) as fn(&Result<_, Error>) -> bool,
            ),
            (relabeled, |r| {
                matches!(r, Err(Error::NUT02(nut02::Error::IncorrectKeysetId)))
            }),
        ] {
            let auth_client: Arc<dyn AuthMintConnector + Send + Sync> =
                Arc::new(AuthKeysetsConnector { keyset: listed });

            let result = cache.load_auth(&storage, &auth_client).await;
            assert!(is_expected(&result));

            let cached = cache.get_cached().expect("previous snapshot kept");
            assert_eq!(
                cached.keysets.get(&keyset.id).expect("keyset").unit,
                keyset.unit
            );
        }
    }

    fn non_expiring_v2_keyset() -> KeySet {
        let mut keyset = active_v2_keyset();
        keyset.final_expiry = None;
        keyset.id = Id::v2_from_data(&keyset.keys, &keyset.unit, keyset.input_fee_ppk, None);
        keyset
    }

    #[tokio::test]
    async fn fetch_stores_zero_final_expiry_as_none() {
        let storage = create_test_db().await;
        let keyset = non_expiring_v2_keyset();

        // Same ID as the non-expiring keyset, but listed as expired at epoch 0
        let mut listed = keyset.clone();
        listed.final_expiry = Some(0);

        let (cache, mock) = cache_and_mock(listed);
        mock.set_mint_keyset_override(Some(keyset.clone()));
        let client: Arc<dyn MintConnector + Send + Sync> = mock;

        let metadata = cache
            .load_from_mint(&storage, &client)
            .await
            .expect("keyset loads");

        assert_eq!(
            metadata
                .keysets
                .get(&keyset.id)
                .expect("keyset")
                .final_expiry,
            None
        );
    }

    #[tokio::test]
    async fn load_from_db_ignores_stored_keyset_not_matching_keys() {
        let storage = create_test_db().await;
        let keyset = non_expiring_v2_keyset();
        let v1_keyset = test_keyset();

        // A stored row whose metadata is not what the ID commits to
        let mut stored = keyset_info(&keyset);
        stored.input_fee_ppk += 1;

        storage
            .add_mint(test_mint_url(), None)
            .await
            .expect("add mint");
        storage
            .add_mint_keysets(test_mint_url(), vec![stored, keyset_info(&v1_keyset)])
            .await
            .expect("add keysets");
        storage.add_keys(keyset.clone()).await.expect("add keys");
        storage.add_keys(v1_keyset.clone()).await.expect("add keys");

        let cache = MintMetadataCache::new(test_mint_url());
        let metadata = cache.load_cached(&storage).await.expect("load from db");

        assert!(!metadata.keysets.contains_key(&keyset.id));
        assert!(!metadata.keys.contains_key(&keyset.id));
        assert!(metadata.keysets.contains_key(&v1_keyset.id));
        assert!(metadata.keys.contains_key(&v1_keyset.id));
    }

    #[tokio::test]
    async fn refresh_recovers_from_stored_keyset_without_keys() {
        let storage = create_test_db().await;
        let keyset = non_expiring_v2_keyset();

        // A stored row with a unit the ID does not commit to, and no keys
        let mut stored = keyset_info(&keyset);
        stored.unit = CurrencyUnit::Msat;

        storage
            .add_mint(test_mint_url(), None)
            .await
            .expect("add mint");
        storage
            .add_mint_keysets(test_mint_url(), vec![stored])
            .await
            .expect("add keysets");

        let (cache, mock) = cache_and_mock(keyset.clone());
        let client: Arc<dyn MintConnector + Send + Sync> = mock;

        let metadata = fetch_with_keys(&cache, &storage, &client)
            .await
            .expect("refresh recovers");

        assert_eq!(
            metadata.keysets.get(&keyset.id).expect("keyset").unit,
            keyset.unit
        );
        assert!(metadata.keys.contains_key(&keyset.id));
    }

    #[tokio::test]
    async fn load_from_db_keeps_verified_keyset_over_stored_row_without_keys() {
        let mut keyset = non_expiring_v2_keyset();
        keyset.unit = CurrencyUnit::Auth;
        keyset.id = Id::v2_from_data(&keyset.keys, &keyset.unit, keyset.input_fee_ppk, None);

        // Verified auth keyset in memory, regular metadata not yet loaded
        let cache = MintMetadataCache::new(test_mint_url());
        let auth_client: Arc<dyn AuthMintConnector + Send + Sync> =
            Arc::new(AuthKeysetsConnector {
                keyset: keyset.clone(),
            });
        cache
            .load_auth(&create_test_db().await, &auth_client)
            .await
            .expect("auth keyset loads");

        // Another database holds the same ID with other metadata and no keys
        let mut stored = keyset_info(&keyset);
        stored.input_fee_ppk += 1;

        let storage = create_test_db().await;
        storage
            .add_mint(test_mint_url(), None)
            .await
            .expect("add mint");
        storage
            .add_mint_keysets(test_mint_url(), vec![stored])
            .await
            .expect("add keysets");

        let metadata = cache.load_from_db(&storage).await.expect("load from db");

        let cached = metadata.keysets.get(&keyset.id).expect("keyset");
        assert_eq!(cached.input_fee_ppk, keyset.input_fee_ppk);
        assert_eq!(metadata.keysets.len(), 1);
    }

    #[tokio::test]
    async fn refresh_replaces_stored_keyset_not_matching_keys() {
        let storage = create_test_db().await;
        let keyset = non_expiring_v2_keyset();

        // A stored row whose unit and expiry are not what the ID commits to
        let mut stored = keyset_info(&keyset);
        stored.unit = CurrencyUnit::Msat;
        stored.final_expiry = Some(1);

        storage
            .add_mint(test_mint_url(), None)
            .await
            .expect("add mint");
        storage
            .add_mint_keysets(test_mint_url(), vec![stored])
            .await
            .expect("add keysets");

        let (cache, mock) = cache_and_mock(keyset.clone());
        let client: Arc<dyn MintConnector + Send + Sync> = mock;
        fetch_with_keys(&cache, &storage, &client)
            .await
            .expect("refresh recovers");

        // A cold start now finds the verified keyset in the database
        let metadata = MintMetadataCache::new(test_mint_url())
            .load_cached(&storage)
            .await
            .expect("load from db");

        assert_eq!(
            metadata.keysets.get(&keyset.id).map(|k| (**k).clone()),
            Some(keyset_info(&keyset))
        );
        assert!(metadata.keys.contains_key(&keyset.id));
    }

    #[tokio::test]
    async fn persist_writes_keys_before_keysets_and_retries_after_key_write_failure() {
        let active = test_keyset();
        let inactive = make_inactive_keyset();
        let raw_db = create_test_db().await;
        let gated = GatedWalletDatabase::failing_key_write_once(raw_db.clone(), inactive.id);
        let storage: Storage = gated.clone();

        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![active.clone(), inactive.clone()]));
        let client: Arc<dyn MintConnector + Send + Sync> = mock.clone();
        let cache = MintMetadataCache::new(test_mint_url());

        fetch_with_keys(&cache, &storage, &client).await.unwrap();

        // When any key write fails, keyset metadata is not committed yet so a
        // partial snapshot cannot be persisted.
        assert!(stored_keysets(&raw_db).await.is_empty());
        assert!(raw_db.get_keys(&active.id).await.unwrap().is_some());
        assert!(raw_db.get_keys(&inactive.id).await.unwrap().is_none());

        // Reopening immediately after the failed write (even with TTL disabled)
        // must detect the uncommitted state and fetch the complete snapshot.
        let reopened_cache = MintMetadataCache::new(test_mint_url());
        reopened_cache.set_ttl(None);
        let reopened_metadata = fetch_with_keys(&reopened_cache, &raw_db, &client)
            .await
            .unwrap();
        assert_eq!(reopened_metadata.keysets.len(), 2);
        assert_eq!(reopened_metadata.keys.len(), 2);
        assert_eq!(stored_keysets(&raw_db).await.len(), 2);
        assert!(raw_db.get_keys(&inactive.id).await.unwrap().is_some());

        // Also verify write ordering and in-memory retry without restart on a fresh DB.
        let retry_raw_db = create_test_db().await;
        let retry_gated =
            GatedWalletDatabase::failing_key_write_once(retry_raw_db.clone(), inactive.id);
        let retry_storage: Storage = retry_gated.clone();
        let retry_mock = Arc::new(MockMintConnector::new());
        retry_mock.set_mint_keys_response(Ok(vec![active.clone(), inactive.clone()]));
        let retry_client: Arc<dyn MintConnector + Send + Sync> = retry_mock.clone();
        let retry_cache = MintMetadataCache::new(test_mint_url());

        fetch_with_keys(&retry_cache, &retry_storage, &retry_client)
            .await
            .unwrap();
        assert!(stored_keysets(&retry_raw_db).await.is_empty());

        // Because the failed sync gave its claim back with backoff, once the
        // backoff expires the next cache hit retries DB sync without making
        // another HTTP request, persisting keys strictly before keysets.
        expire_backoff(&retry_cache, &retry_storage);
        retry_cache
            .load(&retry_storage, &retry_client)
            .await
            .unwrap();
        assert_eq!(
            retry_mock
                .keyset_list_requests
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        let ops = retry_gated.ops();
        let keysets_pos = ops
            .iter()
            .position(|op| op == "add_mint_keysets")
            .expect("add_mint_keysets should have been called on retry");
        let last_key_pos = ops
            .iter()
            .rposition(|op| op.starts_with("add_keys:"))
            .expect("keys should have been persisted");
        assert!(last_key_pos < keysets_pos);
        assert_eq!(stored_keysets(&retry_raw_db).await.len(), 2);
        assert!(retry_raw_db.get_keys(&inactive.id).await.unwrap().is_some());
    }
}
