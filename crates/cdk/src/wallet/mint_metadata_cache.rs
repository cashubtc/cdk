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
//! let keys = metadata.keys.get(&keyset_id).ok_or(Error::UnknownKeySet)?;
//!
//! // Force refresh from mint
//! let fresh = manager.load_from_mint(&storage, &client).await?;
//! ```

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::sync::{Arc, Weak};
use std::time::Duration;

use arc_swap::ArcSwap;
use cdk_common::database::{self, WalletDatabase};
use cdk_common::mint_url::MintUrl;
use cdk_common::nuts::nut02::{self, KeySetVersion};
use cdk_common::nuts::{KeySetInfo, Keys};
use cdk_common::parking_lot::RwLock;
use cdk_common::util::unix_time;
use cdk_common::wallet::WalletKeySetInfo;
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
    pub keysets: HashMap<Id, Arc<WalletKeySetInfo>>,

    /// Cryptographic keys for each keyset, indexed by keyset ID
    pub keys: HashMap<Id, Arc<Keys>>,

    /// Freshness tracking for regular (non-auth) mint data
    pub(crate) status: FreshnessStatus,

    /// Freshness tracking for blind auth keysets
    auth_status: FreshnessStatus,

    /// How many database reads have merged data this snapshot did not already
    /// hold, which is what tells a second database the snapshot is newer than
    /// what it holds even though no fetch happened.
    local_reads: usize,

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
/// `local` counts database reads that added something, so a snapshot assembled
/// out of one database still counts as newer than what another database holds.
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
                    .map(|info| (*id, info.keyset.input_fee_ppk))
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
            local: self.local_reads,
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
    ///
    /// Expiry is checked here and not left to `active` alone, because the two
    /// flags have different writers: a row an external [`WalletDatabase`]
    /// implementation wrote can carry `active = true` beside an unlisted
    /// marker, and the sweep leaves a marked row alone rather than repair it.
    pub fn active_keysets(&self) -> Vec<Arc<WalletKeySetInfo>> {
        self.keysets
            .values()
            .filter(|keyset| {
                keyset.keyset.active
                    && !keyset.is_expired()
                    && keyset.keyset.unit != CurrencyUnit::Auth
            })
            .cloned()
            .collect()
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
        }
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
    /// A database read is attempted first only to seed keys the fetch can then
    /// skip, so its failure is logged and ignored: the mint is about to supply
    /// everything anyway.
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

        // Perform the fetch
        // Note: keys already in cache (e.g. from load_from_db at boot) are
        // skipped by fetch_from_http's Vacant entry check.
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
    /// A read that supplies an auth keyset the snapshot does not list clears
    /// auth freshness, and changes no keyset. The listing is as old as the
    /// last auth fetch. So it cannot tell a keyset the mint dropped from a
    /// keyset that another wallet on the same database stored after that
    /// fetch. An unlisted marker on the second kind writes `active = false`
    /// back for every reader of that database. Cleared freshness makes the
    /// next `load_auth` ask the mint, and that answer sweeps the family.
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
            let keys = storage.get_keys(&keyset_info.keyset.id).await?;

            // Stored rows may predate keyset verification, so never serve a
            // keyset that does not match its stored keys. A keyset already
            // verified in memory wins without a check, because the merge
            // below only fills what the snapshot lacks
            let is_mismatched = keys
                .as_ref()
                .is_some_and(|keys| verify_keyset_info(&keyset_info.keyset, keys).is_err());

            if is_mismatched {
                tracing::warn!(
                    "Ignoring stored keyset {} for {}: it does not match its keys",
                    keyset_info.keyset.id,
                    self.mint_url
                );
                continue;
            }

            normalize_final_expiry(&mut keyset_info.keyset);

            if let Some(keys) = keys {
                tracing::trace!(
                    "Loaded keys for keyset {} from database",
                    keyset_info.keyset.id
                );
                stored_keys.insert(keyset_info.keyset.id, Arc::new(keys));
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

            let listed_auth: Option<HashSet<Id>> = next.auth_status.is_populated.then(|| {
                next.keysets
                    .values()
                    .filter(|keyset| keyset.keyset.unit == CurrencyUnit::Auth)
                    .map(|keyset| keyset.keyset.id)
                    .collect()
            });

            let mut auth_listing_is_stale = false;

            for keyset_info in &stored {
                if let Entry::Vacant(entry) = next.keysets.entry(keyset_info.keyset.id) {
                    entry.insert(Arc::new(keyset_info.clone()));
                    supplied = true;

                    auth_listing_is_stale |= keyset_info.keyset.unit == CurrencyUnit::Auth
                        && listed_auth.as_ref().is_some_and(|listed| {
                            !listed.is_empty() && !listed.contains(&keyset_info.keyset.id)
                        });
                }
            }

            for (id, keys) in &stored_keys {
                if let Entry::Vacant(entry) = next.keys.entry(*id) {
                    entry.insert(keys.clone());
                    supplied = true;
                }
            }

            if auth_listing_is_stale {
                tracing::debug!(
                    "A stored blind auth keyset for {} is outside the cached listing",
                    self.mint_url
                );
                next.auth_status.is_populated = false;
            }

            if supplied {
                next.local_reads += 1;
            }

            next.status.is_populated = next
                .keysets
                .values()
                .any(|keyset| keyset.keyset.unit != CurrencyUnit::Auth);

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

            let local = metadata.local_reads;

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
    /// A database read runs before the fetch, as in `load_from_mint`, because
    /// [`mark_unlisted_keysets`](Self::mark_unlisted_keysets) can only sweep a
    /// keyset the snapshot holds. Without the read, an auth keyset the mint
    /// dropped stays in storage unmarked, and the wallet spends its blind auth
    /// tokens one at a time against a mint that rejects every one.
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

        if !current_metadata.auth_status.is_populated {
            self.load_from_db(storage)
                .await
                .inspect_err(|err| {
                    tracing::debug!(
                        "No usable database metadata for {} before fetching auth keysets: {}",
                        self.mint_url,
                        err
                    )
                })
                .ok();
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
                unit: keyset_info.keyset.unit.clone(),
                active: Some(keyset_info.keyset.active),
                input_fee_ppk: keyset_info.keyset.input_fee_ppk,
                final_expiry: keyset_info.keyset.final_expiry,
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
        // a keyset row without its public keys. A keyset whose row storage
        // already holds is written anyway, because updating it creates nothing.
        if all_keys_persisted {
            let (keyed, keyless): (Vec<_>, Vec<_>) = metadata
                .keysets
                .values()
                .partition(|ks| metadata.keys.contains_key(&ks.keyset.id));

            let mut keysets: Vec<_> = keyed.into_iter().map(|ks| (**ks).clone()).collect();

            if !keyless.is_empty() {
                match Self::stored_keyset_ids(&mint_url, &storage).await {
                    Ok(stored) => keysets.extend(
                        keyless
                            .into_iter()
                            .filter(|ks| stored.contains(&ks.keyset.id))
                            .map(|ks| (**ks).clone()),
                    ),
                    Err(e) => {
                        tracing::warn!(
                            "Failed to read back the stored keysets for {}: {}",
                            mint_url,
                            e
                        );
                        persisted = false;
                    }
                }
            }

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

    /// Ids of the keysets storage already holds a row for.
    ///
    /// A keyset read out of a database that has no keys of its own stays in
    /// the snapshot, so a flag the wallet sets on it, such as the unlisted
    /// marker, has to reach that row or it is lost on the next load. Updating
    /// a row that exists cannot leave storage with a keyset row the keys are
    /// missing from, which is what the strict filter guards.
    ///
    /// A keyset the filter drops still counts as persisted, because a keyset
    /// with no row and no keys has nowhere to go and a rejected claim would
    /// retry the whole write for good. A read that fails is a different case,
    /// so the error reaches the caller and costs the snapshot its claim: the
    /// row can be there, and the backoff gives the marker another attempt.
    async fn stored_keyset_ids(
        mint_url: &MintUrl,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
    ) -> Result<HashSet<Id>, database::Error> {
        Ok(storage
            .get_mint_keysets(mint_url.clone())
            .await?
            .unwrap_or_default()
            .into_iter()
            .map(|keyset_info| keyset_info.keyset.id)
            .collect())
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

    /// Fetch fresh metadata from mint HTTP API and update cache
    ///
    /// Performs the following steps:
    /// 1. Fetches mint info from server
    /// 2. Fetches list of all keysets
    /// 3. Fetches cryptographic keys for each keyset
    /// 4. Verifies keyset IDs match their keys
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
        let mut fetched_regular: Option<HashSet<Id>> = None;
        let mut fetched_auth: Option<HashSet<Id>> = None;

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

            fetched_regular = Some(keysets.iter().map(|keyset| keyset.id).collect());
            fetched_keysets.extend(keysets);
        }

        // Fetch auth keysets if auth client provided
        if let Some(auth_client) = auth_client.as_ref() {
            let keysets = auth_client.get_mint_blind_auth_keysets().await?.keysets;

            // The auth endpoints only serve blind auth keysets
            if keysets.iter().any(|k| k.unit != CurrencyUnit::Auth) {
                return Err(Error::UnsupportedUnit);
            }

            fetched_auth = Some(keysets.iter().map(|keyset| keyset.id).collect());
            fetched_keysets.extend(keysets);
        }

        tracing::debug!(
            "Fetched {} keysets for {}",
            fetched_keysets.len(),
            escape_log_value(&self.mint_url)
        );

        let cached = self.metadata.load().clone();
        let mut verified = HashMap::with_capacity(fetched_keysets.len());
        for keyset_info in &mut fetched_keysets {
            normalize_final_expiry(keyset_info);

            // A mint can list one ID more than once, so the keys fetched for
            // an earlier entry stand for this one and spare a second request
            let fetched_earlier = verified.get(&keyset_info.id);
            let held_keys = fetched_earlier
                .map(|(_, keys)| keys)
                .or_else(|| cached.keys.get(&keyset_info.id));

            // A keyset whose keys are in hand never changes unit. Its keys
            // are not fetched again, and v1 IDs do not commit to the unit, so
            // this is the only check that holds for them. Without those keys
            // the unit is checked against the fetched keyset below instead
            let held_unit = match fetched_earlier {
                Some((unit, _)) => Some(unit),
                None if cached.keys.contains_key(&keyset_info.id) => cached
                    .keysets
                    .get(&keyset_info.id)
                    .map(|known| &known.keyset.unit),
                None => None,
            };
            if let Some(held_unit) = held_unit {
                if *held_unit != keyset_info.unit {
                    return Err(nut02::Error::IncorrectKeysetId.into());
                }
            }

            // Only fetch keys that are not in hand already
            let keys = match held_keys {
                Some(keys) => keys.clone(),
                None => {
                    let keyset = if keyset_info.unit == CurrencyUnit::Auth {
                        auth_client
                            .as_ref()
                            .ok_or(Error::Internal)?
                            .get_mint_blind_auth_keyset(keyset_info.id)
                            .await?
                    } else {
                        client
                            .as_ref()
                            .ok_or(Error::Internal)?
                            .get_mint_keyset(keyset_info.id)
                            .await?
                    };

                    // The returned keyset must be the one that was requested,
                    // and its ID must match its keys
                    if keyset.id != keyset_info.id || keyset.unit != keyset_info.unit {
                        return Err(nut02::Error::IncorrectKeysetId.into());
                    }
                    keyset.verify_id()?;

                    Arc::new(keyset.keys)
                }
            };

            // Verify the listed keyset ID and metadata match the keys before
            // caching them under that ID
            verify_keyset_info(keyset_info, &keys)?;

            verified.insert(keyset_info.id, (keyset_info.unit.clone(), keys));
        }

        self.metadata.rcu(|current| {
            let mut next = (**current).clone();

            if let Some(mint_info) = mint_info.clone() {
                next.mint_info = Some(mint_info);
                next.mint_info_from_mint = true;
            }

            for keyset_info in &fetched_keysets {
                next.keysets.insert(
                    keyset_info.id,
                    Arc::new(WalletKeySetInfo::listed(keyset_info.clone())),
                );
            }

            self.mark_unlisted_keysets(&mut next, fetched_regular.as_ref(), fetched_auth.as_ref());

            for (id, (_, keys)) in &verified {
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

    /// Record which cached keysets the mint has stopped listing.
    ///
    /// A keyset that disappears from `GET /v1/keysets` (mint reset, restored
    /// backup, lost database) is one the mint answers with error 12001 for
    /// anything built on it, inputs included. The entry and its keys stay
    /// cached, so proofs already issued under it still decode and restore.
    ///
    /// Nothing here clears a marker. The caller has already replaced every
    /// keyset in `fetched` with the mint's own record, which carries no
    /// marker, so a mint that restores a backup lifts it by listing the keyset
    /// again. That is also why an entry already marked is left alone: it keeps
    /// the time the wallet first noticed rather than the time of this refresh.
    ///
    /// Both flags are set, because they answer different questions.
    /// `unlisted_at` makes the keyset read as expired
    /// ([`WalletKeySetInfo::is_expired`]), which keeps its proofs out of input
    /// selection, where they would otherwise be preferred: see
    /// [`Wallet::retain_spendable_proofs`](crate::Wallet::retain_spendable_proofs).
    /// `active` keeps it from being picked for new outputs.
    ///
    /// Auth keysets and all other units come from different endpoints and
    /// different callers, so only the family actually fetched is swept. An
    /// empty response is ignored, because a mint serving a momentarily empty
    /// list would otherwise strand the whole balance.
    fn mark_unlisted_keysets(
        &self,
        metadata: &mut MintMetadata,
        fetched_regular: Option<&HashSet<Id>>,
        fetched_auth: Option<&HashSet<Id>>,
    ) {
        for (id, keyset) in metadata.keysets.iter_mut() {
            let fetched = match keyset.keyset.unit {
                CurrencyUnit::Auth => fetched_auth,
                _ => fetched_regular,
            };

            let Some(fetched) = fetched.filter(|ids| !ids.is_empty()) else {
                continue;
            };

            if fetched.contains(id) || keyset.is_unlisted() {
                continue;
            }

            tracing::warn!(
                "Keyset {} is no longer listed by {}, its proofs can no longer be spent",
                id,
                escape_log_value(&self.mint_url)
            );
            let keyset = Arc::make_mut(keyset);
            keyset.unlisted_at = Some(unix_time());
            keyset.keyset.active = false;
        }
    }

    /// Get the mint URL this cache manages
    pub fn mint_url(&self) -> &MintUrl {
        &self.mint_url
    }

    /// Snapshot a database read produces when it finds keysets and no mint
    /// info, which is what a redb wallet whose mint row was removed loads.
    #[cfg(test)]
    pub(crate) fn seed_keysets_without_mint_info(&self, keysets: Vec<WalletKeySetInfo>) {
        self.metadata.rcu(|current| {
            let mut next = (**current).clone();

            next.mint_info = None;
            next.mint_info_from_mint = false;
            for keyset_info in &keysets {
                next.keysets
                    .insert(keyset_info.keyset.id, Arc::new(keyset_info.clone()));
            }
            next.status.is_populated = true;

            Arc::new(next)
        });
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::str::FromStr;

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

    fn info(keyset: &KeySet, final_expiry: Option<u64>) -> WalletKeySetInfo {
        WalletKeySetInfo::listed(KeySetInfo {
            id: keyset.id,
            unit: keyset.unit.clone(),
            active: keyset.active.unwrap_or(true),
            input_fee_ppk: keyset.input_fee_ppk,
            final_expiry,
        })
    }

    async fn storage_with(keysets: Vec<WalletKeySetInfo>) -> Storage {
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

    /// A snapshot that holds a keyset and no keys for it, the way a wallet
    /// that read the row out of a database and never fetched its keys does.
    fn keyless_snapshot(keyset_info: WalletKeySetInfo, version: usize) -> Arc<MintMetadata> {
        let mut snapshot = MintMetadata {
            keysets: [(keyset_info.keyset.id, Arc::new(keyset_info))]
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

    async fn stored_keysets(storage: &Storage) -> Vec<WalletKeySetInfo> {
        storage
            .get_mint_keysets(test_mint_url())
            .await
            .unwrap()
            .unwrap_or_default()
    }

    fn mock_auth_client() -> Arc<dyn AuthMintConnector + Send + Sync> {
        Arc::new(MockAuthMintConnector::new())
    }

    /// A blind auth keyset the mock never lists, which stands for one the mint
    /// dropped.
    ///
    /// A v1 id hashes the pubkeys alone, so the pairing has to change for this
    /// keyset to get an id of its own, the way [`test_auth_keyset`] earns one.
    fn vanished_auth_keyset() -> KeySet {
        let mut keyset = test_auth_keyset();
        let mut pubkeys: Vec<_> = keyset.keys.iter().map(|(_, pk)| *pk).collect();
        pubkeys.rotate_left(1);
        let rotated: BTreeMap<_, _> = keyset
            .keys
            .iter()
            .map(|(amount, _)| *amount)
            .zip(pubkeys)
            .collect();
        keyset.keys = Keys::new(rotated);
        keyset.id = Id::v1_from_keys(&keyset.keys);
        keyset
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
            stored[0].keyset.final_expiry, OLD_EXPIRY,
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
        cache.load_from_mint(&storage, &client).await.unwrap();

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
        assert_eq!(stored[0].keyset.final_expiry, NEW_EXPIRY);
        assert!(
            storage
                .get_keys(&stored[0].keyset.id)
                .await
                .unwrap()
                .is_some(),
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
            fetched.keysets.get(&keyset.id).unwrap().keyset.final_expiry,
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
                .keyset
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
            (first.local_reads, second.local_reads),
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
        let client = mock_client(None);
        let cache = MintMetadataCache::new(test_mint_url());

        let fetched = cache.load_from_mint(&storage, &client).await.unwrap();
        assert_eq!(fetched.active_keysets().len(), 1);

        let mut retired = test_keyset();
        retired.final_expiry = None;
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

        let dropped_entry = refetched
            .keysets
            .get(&dropped.id)
            .expect("a keyset left out of the list stays cached");
        assert!(
            dropped_entry.is_unlisted(),
            "a keyset the mint no longer lists is one it answers with 12001"
        );
        assert!(
            refetched
                .active_keysets()
                .iter()
                .all(|keyset| keyset.keyset.id != dropped.id),
            "an unlisted keyset must not be chosen for new outputs"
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
                .keyset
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
                .any(|keyset| keyset.keyset.id == test_auth_keyset().id),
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
            stored_keysets(&storage)
                .await
                .iter()
                .any(|keyset| keyset.keyset.id == auth_id),
            "the read before the fetch carries the stored regular keyset, so the \
             snapshot is no longer the auth-only one the persist refuses"
        );

        let loaded = cache
            .load(&storage, &mock_client(NEW_EXPIRY))
            .await
            .unwrap();

        assert_eq!(
            loaded
                .keysets
                .get(&test_keyset_id())
                .map(|keyset| keyset.keyset.final_expiry),
            Some(OLD_EXPIRY),
            "the database had usable data, so this load must not have reached the mint"
        );
        assert!(
            stored_keysets(&storage)
                .await
                .iter()
                .any(|keyset| keyset.keyset.id == auth_id),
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
            cache.load_from_mint(&fetched_to, &client).await.unwrap();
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
            !stored_keysets(&database).await[0].keyset.active,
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
            !stored_keysets(&storage).await[0].keyset.active,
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
            cache
                .load_from_mint(&storage, &mock_client(NEW_EXPIRY))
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
                .map(|keyset| keyset.keyset.final_expiry),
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
            !stored.iter().any(|keyset| keyset.keyset.id == auth_id),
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
            stored.iter().any(|keyset| keyset.keyset.id == auth_id),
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
            stored.iter().any(|keyset| keyset.keyset.id == auth_id),
            "the regular fetch writes the mint row first, so the auth keyset reaches \
             a database that started without one"
        );
        assert!(
            stored
                .iter()
                .any(|keyset| keyset.keyset.id == test_keyset_id()),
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

        let fetched = cache
            .load_auth(&storage, &mock_auth_client())
            .await
            .unwrap();

        assert!(
            fetched.keysets.contains_key(&keyset.id),
            "the read before the fetch takes the whole database, and the sweep \
             leaves a unit it did not fetch alone"
        );

        let cached = cache.load_cached(&storage).await.unwrap();

        assert!(
            cached.keysets.contains_key(&keyset.id),
            "the auth wallet can load first on a cache the regular wallet shares, \
             so a regular caller must still get what the database holds"
        );
        assert_eq!(
            cached.keysets.get(&keyset.id).unwrap().keyset.final_expiry,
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

    /// Nothing on the blind auth token path fetches, so a marker the first
    /// fetch does not set is a marker no later call sets either.
    #[tokio::test]
    async fn a_vanished_auth_keyset_is_swept_by_the_first_auth_fetch() {
        let vanished = vanished_auth_keyset();
        let storage = storage_with(vec![info(&vanished, None), info(&test_keyset(), None)]).await;
        let cache = MintMetadataCache::new(test_mint_url());

        let fetched = cache
            .load_auth(&storage, &mock_auth_client())
            .await
            .unwrap();
        let swept = fetched
            .keysets
            .get(&vanished.id)
            .expect("the read before the fetch brings the stored row into the snapshot");

        assert!(
            swept.is_unlisted() && !swept.keyset.active,
            "the mint no longer lists the keyset, so its first answer condemns it"
        );
        assert!(
            stored_keysets(&storage)
                .await
                .iter()
                .any(|keyset| keyset.keyset.id == vanished.id && keyset.is_unlisted()),
            "the marker reaches the database, so a wallet that restarts reads it"
        );
    }

    /// Two wallets write one database, so a keyset absent from this snapshot's
    /// listing can be a keyset the other wallet stored after the auth fetch.
    #[tokio::test]
    async fn a_database_read_keeps_an_auth_keyset_another_wallet_stored() {
        let rotated = vanished_auth_keyset();
        let storage = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());

        cache
            .load_auth(&storage, &mock_auth_client())
            .await
            .unwrap();

        storage
            .add_mint_keysets(test_mint_url(), vec![info(&rotated, None)])
            .await
            .unwrap();

        let cached = cache.load_cached(&storage).await.unwrap();
        let merged = cached
            .keysets
            .get(&rotated.id)
            .expect("the read merges, so the other wallet's row reaches the snapshot");

        assert!(
            !merged.is_unlisted() && merged.keyset.active,
            "a keyset stored after the fetch must stay spendable on this wallet too"
        );

        let rotating_client: Arc<dyn AuthMintConnector + Send + Sync> =
            Arc::new(MockAuthMintConnector {
                keyset: rotated.clone(),
                gate: None,
            });
        let refreshed = cache.load_auth(&storage, &rotating_client).await.unwrap();

        assert!(
            refreshed
                .keysets
                .get(&rotated.id)
                .is_some_and(|keyset| !keyset.is_unlisted() && keyset.keyset.active),
            "the mint lists the rotated keyset, so the fetch leaves it spendable"
        );
        assert!(
            refreshed
                .keysets
                .get(&test_auth_keyset().id)
                .is_some_and(|keyset| keyset.is_unlisted() && !keyset.keyset.active),
            "the mint rotated away from the old keyset, so the fetch condemns that one"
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
                .map(|keyset| keyset.keyset.final_expiry),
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
            .load_from_mint(&storage, &mock_client(None))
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
                .map(|keyset| keyset.keyset.id)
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
            stored[0].keyset.final_expiry, OLD_EXPIRY,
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
        retired.keyset.active = false;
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
            !stored[0].keyset.active,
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
        retired.keyset.active = false;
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
            !stored[0].keyset.active,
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
    async fn a_failed_keyset_read_gives_the_claim_back() {
        let keyset = test_keyset();
        let database = storage_with(vec![info(&keyset, OLD_EXPIRY)]).await;
        let storage: Storage = GatedWalletDatabase::failing_keyset_read_once(database.clone());
        let cache = MintMetadataCache::new(test_mint_url());

        let mut retired = info(&keyset, OLD_EXPIRY);
        retired.keyset.active = false;
        let snapshot = keyless_snapshot(retired, 1);

        cache.database_sync(storage.clone(), snapshot.clone()).await;

        assert!(
            stored_keysets(&database).await[0].keyset.active,
            "the read of the stored keysets failed, so the keyless row was left alone"
        );

        expire_backoff(&cache, &storage);
        cache.database_sync(storage, snapshot).await;

        assert!(
            !stored_keysets(&database).await[0].keyset.active,
            "the row was there all along, so the retry after the backoff has to reach it"
        );
    }

    #[tokio::test]
    async fn a_keyless_keyset_with_no_row_keeps_the_claim() {
        let keyset = test_keyset();
        let storage = storage_with(vec![]).await;
        let cache = MintMetadataCache::new(test_mint_url());
        let snapshot = keyless_snapshot(info(&keyset, OLD_EXPIRY), 1);

        cache.database_sync(storage.clone(), snapshot).await;

        assert!(
            stored_keysets(&storage).await.is_empty(),
            "a keyset with no keys and no row of its own has nowhere to go"
        );
        assert!(
            cache
                .db_sync_versions
                .read()
                .get(&MintMetadataCache::arc_pointer_id(&storage))
                .and_then(|record| record.backoff.as_ref())
                .is_none(),
            "nothing will ever create that row, so the write must not be retried for good"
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
    async fn fetch_rejects_other_keyset_under_requested_id() {
        let storage = create_test_db().await;
        let (cache, mock) = cache_and_mock(test_keyset());
        // Self-consistent, but not the keyset that was asked for
        mock.set_mint_keyset_override(Some(active_v2_keyset()));
        let client: Arc<dyn MintConnector + Send + Sync> = mock;

        assert_incorrect_keyset_id(cache.load_from_mint(&storage, &client).await);

        assert!(cache.get_cached().is_none());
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

            assert_incorrect_keyset_id(cache.load_from_mint(&storage, &client).await);
            assert!(cache.get_cached().is_none());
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

        assert_incorrect_keyset_id(cache.load_from_mint(&storage, &client).await);
    }

    #[tokio::test]
    async fn fetch_requests_keys_once_for_a_repeated_keyset_id() {
        let storage = create_test_db().await;
        let keyset = active_v2_keyset();
        let (cache, mock) = cache_and_mock(keyset.clone());
        mock.keysets.lock().unwrap().push(keyset.clone());
        let client: Arc<dyn MintConnector + Send + Sync> = mock.clone();

        cache
            .load_from_mint(&storage, &client)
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

        cache
            .load_from_mint(&storage, &client)
            .await
            .expect("honest keyset loads");

        let mut listed = keyset.clone();
        listed.unit = CurrencyUnit::Msat;
        mock.set_active_keyset(listed);

        assert_incorrect_keyset_id(cache.load_from_mint(&storage, &client).await);

        let cached = cache.get_cached().expect("previous snapshot kept");
        assert_eq!(
            cached.keysets.get(&keyset.id).expect("keyset").keyset.unit,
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

        cache
            .load_from_mint(&storage, &client)
            .await
            .expect("honest keyset loads");

        let mut listed = keyset.clone();
        listed.unit = CurrencyUnit::Msat;
        mock.set_active_keyset(listed);

        assert_incorrect_keyset_id(cache.load_from_mint(&storage, &client).await);

        let cached = cache.get_cached().expect("previous snapshot kept");
        assert_eq!(
            cached.keysets.get(&keyset.id).expect("keyset").keyset.unit,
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

        cache
            .load_from_mint(&storage, &client)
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
                cached.keysets.get(&keyset.id).expect("keyset").keyset.unit,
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
                .keyset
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
            .add_mint_keysets(
                test_mint_url(),
                vec![
                    WalletKeySetInfo::listed(stored),
                    WalletKeySetInfo::listed(keyset_info(&v1_keyset)),
                ],
            )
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
            .add_mint_keysets(test_mint_url(), vec![WalletKeySetInfo::listed(stored)])
            .await
            .expect("add keysets");

        let (cache, mock) = cache_and_mock(keyset.clone());
        let client: Arc<dyn MintConnector + Send + Sync> = mock;

        let metadata = cache
            .load_from_mint(&storage, &client)
            .await
            .expect("refresh recovers");

        assert_eq!(
            metadata
                .keysets
                .get(&keyset.id)
                .expect("keyset")
                .keyset
                .unit,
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
            .add_mint_keysets(test_mint_url(), vec![WalletKeySetInfo::listed(stored)])
            .await
            .expect("add keysets");

        let metadata = cache.load_from_db(&storage).await.expect("load from db");

        let cached = metadata.keysets.get(&keyset.id).expect("keyset");
        assert_eq!(cached.keyset.input_fee_ppk, keyset.input_fee_ppk);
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
            .add_mint_keysets(test_mint_url(), vec![WalletKeySetInfo::listed(stored)])
            .await
            .expect("add keysets");

        let (cache, mock) = cache_and_mock(keyset.clone());
        let client: Arc<dyn MintConnector + Send + Sync> = mock;
        cache
            .load_from_mint(&storage, &client)
            .await
            .expect("refresh recovers");

        // A cold start now finds the verified keyset in the database
        let metadata = MintMetadataCache::new(test_mint_url())
            .load_cached(&storage)
            .await
            .expect("load from db");

        assert_eq!(
            metadata.keysets.get(&keyset.id).map(|k| k.keyset.clone()),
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

        cache.load_from_mint(&storage, &client).await.unwrap();

        // When any key write fails, keyset metadata is not committed yet so a
        // partial snapshot cannot be persisted.
        assert!(stored_keysets(&raw_db).await.is_empty());
        assert!(raw_db.get_keys(&active.id).await.unwrap().is_some());
        assert!(raw_db.get_keys(&inactive.id).await.unwrap().is_none());

        // Reopening immediately after the failed write (even with TTL disabled)
        // must detect the uncommitted state and fetch the complete snapshot.
        let reopened_cache = MintMetadataCache::new(test_mint_url());
        reopened_cache.set_ttl(None);
        let reopened_metadata = reopened_cache.load(&raw_db, &client).await.unwrap();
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

        retry_cache
            .load_from_mint(&retry_storage, &retry_client)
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

    fn test_cache() -> MintMetadataCache {
        MintMetadataCache::new(MintUrl::from_str("https://test-mint.example.com").unwrap())
    }

    fn wallet_keyset_info(id: Id, unit: CurrencyUnit, active: bool) -> Arc<WalletKeySetInfo> {
        Arc::new(WalletKeySetInfo::listed(KeySetInfo {
            id,
            unit,
            active,
            input_fee_ppk: 0,
            final_expiry: None,
        }))
    }

    fn active_keyset_info(id: Id, unit: CurrencyUnit) -> Arc<WalletKeySetInfo> {
        wallet_keyset_info(id, unit, true)
    }

    fn sat_id() -> Id {
        Id::from_str("0094d5a774c40a32").unwrap()
    }

    fn auth_id() -> Id {
        Id::from_str("009a1f293253e41e").unwrap()
    }

    fn other_id() -> Id {
        Id::from_str("00ad268c4d1f5826").unwrap()
    }

    #[test]
    fn mark_unlisted_keysets_only_sweeps_the_fetched_family() {
        let cache = test_cache();
        let mut metadata = MintMetadata::default();
        metadata
            .keysets
            .insert(sat_id(), active_keyset_info(sat_id(), CurrencyUnit::Sat));
        metadata
            .keysets
            .insert(auth_id(), active_keyset_info(auth_id(), CurrencyUnit::Auth));

        let other = HashSet::from([other_id()]);
        cache.mark_unlisted_keysets(&mut metadata, Some(&other), None);

        assert!(metadata.keysets[&sat_id()].is_unlisted());
        assert!(!metadata.keysets[&sat_id()].keyset.active);
        assert!(
            !metadata.keysets[&auth_id()].is_unlisted(),
            "a regular keyset fetch must not sweep auth keysets"
        );
        assert!(metadata.keysets[&auth_id()].keyset.active);

        cache.mark_unlisted_keysets(&mut metadata, None, Some(&other));

        assert!(metadata.keysets[&auth_id()].is_unlisted());
        assert!(!metadata.keysets[&auth_id()].keyset.active);
    }

    #[test]
    fn mark_unlisted_keysets_leaves_listed_keysets_alone() {
        let cache = test_cache();
        let mut metadata = MintMetadata::default();
        metadata
            .keysets
            .insert(sat_id(), active_keyset_info(sat_id(), CurrencyUnit::Sat));

        let fetched = HashSet::from([sat_id()]);
        cache.mark_unlisted_keysets(&mut metadata, Some(&fetched), None);

        assert!(!metadata.keysets[&sat_id()].is_unlisted());
        assert!(metadata.keysets[&sat_id()].keyset.active);
    }

    #[test]
    fn mark_unlisted_keysets_ignores_empty_response() {
        let cache = test_cache();
        let mut metadata = MintMetadata::default();
        metadata
            .keysets
            .insert(sat_id(), active_keyset_info(sat_id(), CurrencyUnit::Sat));

        cache.mark_unlisted_keysets(&mut metadata, Some(&HashSet::new()), None);

        assert!(
            !metadata.keysets[&sat_id()].is_unlisted(),
            "an empty keyset list must not strand the whole balance"
        );
        assert!(metadata.keysets[&sat_id()].keyset.active);
    }

    /// A keyset rotated out long ago is already inactive, and that is where an
    /// old wallet keeps most of its proofs, so the sweep cannot skip it.
    #[test]
    fn mark_unlisted_keysets_marks_already_inactive_keysets() {
        let cache = test_cache();
        let mut metadata = MintMetadata::default();
        metadata.keysets.insert(
            sat_id(),
            wallet_keyset_info(sat_id(), CurrencyUnit::Sat, false),
        );

        let fetched = HashSet::from([other_id()]);
        cache.mark_unlisted_keysets(&mut metadata, Some(&fetched), None);

        assert!(metadata.keysets[&sat_id()].is_unlisted());
    }

    /// Nothing stops an external database implementation from writing a row
    /// with both flags set, and the sweep skips a row that is already marked,
    /// so the reader cannot trust `active` on its own.
    #[test]
    fn active_keysets_skips_an_active_unlisted_row() {
        let mut metadata = MintMetadata::default();
        let mut stored = wallet_keyset_info(sat_id(), CurrencyUnit::Sat, true);
        Arc::make_mut(&mut stored).unlisted_at = Some(unix_time());
        metadata.keysets.insert(sat_id(), stored);

        assert!(metadata.active_keysets().is_empty());
    }

    #[test]
    fn active_keysets_skips_a_keyset_past_its_final_expiry() {
        let mut metadata = MintMetadata::default();
        let mut stored = wallet_keyset_info(sat_id(), CurrencyUnit::Sat, true);
        Arc::make_mut(&mut stored).keyset.final_expiry = Some(unix_time() - 1);
        metadata.keysets.insert(sat_id(), stored);

        assert!(
            metadata.active_keysets().is_empty(),
            "the mint answers an output on an expired keyset with 12003"
        );
    }

    #[test]
    fn mark_unlisted_keysets_keeps_the_first_timestamp() {
        let cache = test_cache();
        let mut metadata = MintMetadata::default();
        metadata
            .keysets
            .insert(sat_id(), active_keyset_info(sat_id(), CurrencyUnit::Sat));

        let fetched = HashSet::from([other_id()]);
        cache.mark_unlisted_keysets(&mut metadata, Some(&fetched), None);
        let first = metadata.keysets[&sat_id()].unlisted_at;
        assert!(first.is_some());

        cache.mark_unlisted_keysets(&mut metadata, Some(&fetched), None);

        assert_eq!(metadata.keysets[&sat_id()].unlisted_at, first);
    }
}
