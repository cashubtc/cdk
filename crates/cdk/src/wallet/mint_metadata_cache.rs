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

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use cdk_common::database::{self, WalletDatabase};
use cdk_common::mint_url::MintUrl;
use cdk_common::nuts::{nut02, KeySetInfo, Keys};
use cdk_common::parking_lot::RwLock;
use cdk_common::{CurrencyUnit, KeySet, MintInfo};
use tokio::sync::Mutex;
use web_time::Instant;

use crate::nuts::Id;
use crate::wallet::util::escape_log_value;
use crate::wallet::{AuthMintConnector, AuthWallet, MintConnector};
use crate::{Error, Wallet};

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
    /// Mint server information (name, description, supported features, etc.)
    pub mint_info: MintInfo,

    /// All keysets indexed by their ID (includes both active and inactive)
    pub keysets: HashMap<Id, Arc<KeySetInfo>>,

    /// Cryptographic keys for each keyset, indexed by keyset ID
    pub keys: HashMap<Id, Arc<Keys>>,

    /// Subset of keysets that are currently active (cached for convenience)
    pub active_keysets: Vec<Arc<KeySetInfo>>,

    /// Freshness tracking for regular (non-auth) mint data
    pub(crate) status: FreshnessStatus,

    /// Freshness tracking for blind auth keysets
    auth_status: FreshnessStatus,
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
}

/// Verify that a keyset's listed ID is derived from `keys`, that its unit and
/// key curve match the keyset version, and that IDs that commit to metadata
/// match it.
fn verify_keyset_info(keyset_info: &KeySetInfo, keys: &Keys) -> Result<(), Error> {
    if keyset_info.hybrid != keys.hybrid_commitment() {
        return Err(nut02::Error::IncorrectKeysetId.into());
    }
    KeySet::verify_parts(
        keyset_info.id,
        &keyset_info.unit,
        keys,
        keyset_info.input_fee_ppk,
        keyset_info.final_expiry,
    )?;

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

    /// Tracks which database instances have been synced to which cache version.
    /// Key: pointer identity of storage Arc, Value: last synced cache version
    db_sync_versions: Arc<RwLock<HashMap<usize, usize>>>,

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
            ttl: Arc::new(RwLock::new(Some(Duration::from_secs(3600)))),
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
    pub async fn load_cached(
        &self,
        storage: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
    ) -> Result<Arc<MintMetadata>, Error> {
        if let Some(cached) = self.get_cached() {
            return Ok(cached);
        }

        let from_db = self.load_from_db(storage).await?;
        if from_db.status.is_populated {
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
    /// Use this when you need guaranteed fresh data from the mint.
    ///
    /// # Arguments
    ///
    /// * `storage` - Database to persist metadata to (async background write)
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

        // Check if another caller already updated the cache while we waited
        let current_metadata = self.metadata.load().clone();
        if current_metadata.status.is_populated && current_metadata.status.version > current_version
        {
            // Cache was just updated by another caller - return it
            tracing::debug!(
                "Cache was updated while waiting for fetch lock, returning cached data"
            );
            return Ok(current_metadata);
        }

        if !current_metadata.status.is_populated {
            let _ = self.load_from_db(storage).await;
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
    /// Uses a mutex to ensure only one load runs at a time. If multiple
    /// callers request a load simultaneously, only one reads from the database
    /// while others wait for the lock, then return the updated cache.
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
        let mut new_metadata = (*self.metadata.load().clone()).clone();

        // Load mint info
        if let Some(mint_info) = storage.get_mint(self.mint_url.clone()).await? {
            new_metadata.mint_info = mint_info;
        }

        // Load keysets and their keys
        if let Some(keysets) = storage.get_mint_keysets(self.mint_url.clone()).await? {
            new_metadata.active_keysets.clear();
            for mut keyset_info in keysets {
                let keys = storage.get_keys(&keyset_info.id).await?;

                // Stored rows may predate keyset verification, so never serve
                // a keyset that does not match its stored keys, or the keys
                // and unit already verified in memory
                let cached_keys = new_metadata.keys.get(&keyset_info.id).cloned();
                let known = cached_keys
                    .as_ref()
                    .and_then(|_| new_metadata.keysets.get(&keyset_info.id).cloned());

                let is_unit_changed = known
                    .as_ref()
                    .is_some_and(|known| known.unit != keyset_info.unit);
                let is_mismatched = keys
                    .as_ref()
                    .or(cached_keys.as_deref())
                    .is_some_and(|keys| verify_keyset_info(&keyset_info, keys).is_err());

                if is_unit_changed || is_mismatched {
                    tracing::warn!(
                        "Ignoring stored keyset {} for {}: it does not match its keys",
                        keyset_info.id,
                        self.mint_url
                    );

                    // Keep the verified keyset listed as active
                    if let Some(known) = known.filter(|known| known.active) {
                        new_metadata.active_keysets.push(known);
                    }
                    continue;
                }

                normalize_final_expiry(&mut keyset_info);

                let keyset_arc = Arc::new(keyset_info.clone());
                new_metadata
                    .keysets
                    .insert(keyset_info.id, keyset_arc.clone());

                if keyset_info.active {
                    new_metadata.active_keysets.push(keyset_arc);
                }

                if let Some(keys) = keys {
                    tracing::trace!("Loaded keys for keyset {} from database", keyset_info.id);
                    new_metadata.keys.insert(keyset_info.id, Arc::new(keys));
                }
            }
        }

        // Only mark as populated if we actually loaded keysets.
        // Don't update `updated_at` — the TTL should reflect when we last
        // fetched from the mint, not when we read from the local DB.
        new_metadata.status.is_populated = !new_metadata.keysets.is_empty();
        new_metadata.status.version += 1;

        tracing::info!(
            "Loaded cache from database for {} with {} keysets (version {})",
            self.mint_url,
            new_metadata.keysets.len(),
            new_metadata.status.version
        );

        // Atomically update cache
        let metadata_arc = Arc::new(new_metadata);
        self.metadata.store(metadata_arc.clone());

        // Mark DB as synced (data came from DB, no need to write back)
        let storage_id = Self::arc_pointer_id(storage);
        self.db_sync_versions
            .write()
            .insert(storage_id, metadata_arc.status.version);

        Ok(metadata_arc)
    }

    /// Load metadata from cache or fetch if not available
    ///
    /// Returns cached metadata if available and it is still valid, otherwise fetches from the mint.
    /// If cache is stale relative to the database, spawns a background sync task.
    ///
    /// This is the primary method for normal operations - it balances freshness
    /// with performance by returning cached data when available.
    ///
    /// # Arguments
    ///
    /// * `storage` - Database to persist metadata to (if fetched or stale)
    /// * `client` - HTTP client for fetching from mint (only if cache empty)
    /// * `ttl` - Optional TTL, if not provided it is assumed that any cached data is good enough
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
        let cached_metadata = self.metadata.load().clone();
        let storage_id = Self::arc_pointer_id(storage);
        let ttl = *self.ttl.read();

        // Check what version of cache this database has seen
        let db_synced_version = self
            .db_sync_versions
            .read()
            .get(&storage_id)
            .cloned()
            .unwrap_or_default();

        if cached_metadata.status.is_populated
            && ttl
                .map(|ttl| cached_metadata.status.updated_at + ttl > Instant::now())
                .unwrap_or(true)
        {
            // Cache is ready - check if database needs updating
            if db_synced_version != cached_metadata.status.version {
                // Database is stale - sync before returning
                self.database_sync(storage.clone(), cached_metadata.clone())
                    .await;
            }
            return Ok(cached_metadata);
        }

        // In-memory cache was empty (not just stale) — try database before network
        if !cached_metadata.status.is_populated {
            if let Ok(metadata) = self.load_from_db(storage).await {
                if metadata.status.is_populated {
                    return Ok(metadata);
                }
            }
        }

        // Cache was stale (TTL expired) or neither cache nor DB had data — fetch from mint
        match self.load_from_mint(storage, client).await {
            Ok(metadata) => Ok(metadata),
            Err(e) if cached_metadata.status.is_populated => {
                // Network failed but we have usable stale data — return it
                tracing::warn!(
                    "Failed to refresh metadata from mint {}, using stale cache: {}",
                    self.mint_url,
                    e
                );
                Ok(cached_metadata)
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
    /// # Arguments
    ///
    /// * `storage` - Database to persist metadata to
    /// * `auth_client` - Auth-capable HTTP client for fetching blind auth keysets
    /// * `ttl` - Optional TTL; if not provided, any populated cached data is
    ///   considered fresh and no HTTP fetch is performed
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
            .cloned()
            .unwrap_or_default();

        // Check if auth data is populated in cache and still fresh
        if cached_metadata.auth_status.is_populated
            && ttl
                .map(|ttl| cached_metadata.auth_status.updated_at + ttl > Instant::now())
                .unwrap_or(true)
        {
            if db_synced_version != cached_metadata.status.version {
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
    /// Saves mint info, keysets, and keys to the database. Checks version
    /// before writing to avoid redundant work if a newer version has already
    /// been persisted.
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
        db_sync_versions: Arc<RwLock<HashMap<usize, usize>>>,
    ) {
        let storage_id = Self::arc_pointer_id(&storage);

        // Check if this write is still needed
        {
            let mut versions = db_sync_versions.write();

            let current_synced_version = versions.get(&storage_id).cloned().unwrap_or_default();

            if metadata.status.version <= current_synced_version {
                // A newer version has already been persisted - skip this write
                return;
            }

            // Mark this version as being synced
            versions.insert(storage_id, metadata.status.version);
        }

        // Save mint info
        storage
            .add_mint(mint_url.clone(), Some(metadata.mint_info.clone()))
            .await
            .inspect_err(|e| tracing::warn!("Failed to save mint info for {}: {}", mint_url, e))
            .ok();

        // Save all keysets
        let keysets: Vec<_> = metadata.keysets.values().map(|ks| (**ks).clone()).collect();

        if !keysets.is_empty() {
            storage
                .add_mint_keysets(mint_url.clone(), keysets)
                .await
                .inspect_err(|e| tracing::warn!("Failed to save keysets for {}: {}", mint_url, e))
                .ok();
        }

        // Save keys for each keyset
        for (keyset_id, keys) in &metadata.keys {
            if let Some(keyset_info) = metadata.keysets.get(keyset_id) {
                // Check if keys already exist in database to avoid duplicate insertion
                if storage.get_keys(keyset_id).await.ok().flatten().is_some() {
                    tracing::trace!(
                        "Keys for keyset {} already in database, skipping insert",
                        keyset_id
                    );
                    continue;
                }

                let keyset = KeySet {
                    id: *keyset_id,
                    unit: keyset_info.unit.clone(),
                    active: Some(keyset_info.active),
                    input_fee_ppk: keyset_info.input_fee_ppk,
                    final_expiry: keyset_info.final_expiry,
                    keys: (**keys).clone(),
                };

                storage
                    .add_keys(keyset)
                    .await
                    .inspect_err(|e| {
                        tracing::warn!(
                            "Failed to save keys for keyset {} at {}: {}",
                            keyset_id,
                            mint_url,
                            e
                        )
                    })
                    .ok();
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
    async fn fetch_from_http(
        &self,
        client: Option<&Arc<dyn MintConnector + Send + Sync>>,
        auth_client: Option<&Arc<dyn AuthMintConnector + Send + Sync>>,
    ) -> Result<Arc<MintMetadata>, Error> {
        tracing::debug!(
            "Fetching mint metadata from HTTP for {}",
            escape_log_value(&self.mint_url)
        );

        // Start with current cache to preserve data from other sources
        let mut new_metadata = (*self.metadata.load().clone()).clone();
        let mut keysets_to_fetch = Vec::new();

        // Fetch regular mint data
        if let Some(client) = client.as_ref() {
            // Get mint information
            new_metadata.mint_info = client.get_mint_info().await.inspect_err(|err| {
                tracing::error!(
                    "Failed to fetch mint info for {}: {}",
                    escape_log_value(&self.mint_url),
                    escape_log_value(err)
                );
            })?;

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

            keysets_to_fetch.extend(keysets);
        }

        // Fetch auth keysets if auth client provided
        if let Some(auth_client) = auth_client.as_ref() {
            let keysets = auth_client.get_mint_blind_auth_keysets().await?.keysets;

            // The auth endpoints only serve blind auth keysets
            if keysets.iter().any(|k| k.unit != CurrencyUnit::Auth) {
                return Err(Error::UnsupportedUnit);
            }

            keysets_to_fetch.extend(keysets);
        }

        tracing::debug!(
            "Fetched {} keysets for {}",
            keysets_to_fetch.len(),
            escape_log_value(&self.mint_url)
        );

        // Fetch keys for each keyset
        new_metadata.active_keysets.clear();
        for mut keyset_info in keysets_to_fetch {
            // Skip a keyset that violates its version's unit rules rather than
            // failing the whole refresh, so the mint's other keysets stay usable.
            if let Err(err) = keyset_info
                .id
                .get_version()
                .validate_unit(&keyset_info.unit)
            {
                tracing::warn!(
                    "Skipping keyset {} from {}: {}",
                    keyset_info.id,
                    escape_log_value(&self.mint_url),
                    escape_log_value(&err)
                );
                continue;
            }

            normalize_final_expiry(&mut keyset_info);

            // A keyset with cached keys never changes unit. Its keys are not
            // fetched again, and v1 IDs do not commit to the unit, so this is
            // the only check that holds for them. Without cached keys the
            // unit is checked against the fetched keyset below instead
            if new_metadata.keys.contains_key(&keyset_info.id) {
                if let Some(known) = new_metadata.keysets.get(&keyset_info.id) {
                    if known.unit != keyset_info.unit {
                        return Err(nut02::Error::IncorrectKeysetId.into());
                    }
                }
            }
            let keyset_arc = Arc::new(keyset_info.clone());
            new_metadata
                .keysets
                .insert(keyset_info.id, keyset_arc.clone());

            // Track active keysets separately for quick access
            if keyset_info.active {
                new_metadata.active_keysets.push(keyset_arc);
            }

            // Only fetch keys if we don't already have them cached
            let keys = match new_metadata.keys.get(&keyset_info.id) {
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
            verify_keyset_info(&keyset_info, &keys)?;

            new_metadata.keys.insert(keyset_info.id, keys);
        }

        // Update freshness status based on what was fetched
        if client.is_some() {
            new_metadata.status.is_populated = true;
            new_metadata.status.updated_at = Instant::now();
            new_metadata.status.version += 1;
        }

        if auth_client.is_some() {
            new_metadata.auth_status.is_populated = true;
            new_metadata.auth_status.updated_at = Instant::now();
            new_metadata.auth_status.version += 1;
        }

        tracing::info!(
            "Updated cache for {} with {} keysets (version {})",
            self.mint_url,
            new_metadata.keysets.len(),
            new_metadata.status.version
        );

        // Atomically update cache
        let metadata_arc = Arc::new(new_metadata);
        self.metadata.store(metadata_arc.clone());
        Ok(metadata_arc)
    }

    /// Get the mint URL this cache manages
    pub fn mint_url(&self) -> &MintUrl {
        &self.mint_url
    }
}

#[cfg(test)]
mod tests {
    use cdk_common::nuts::nut02::KeySetVersion;

    use super::*;
    use crate::wallet::test_utils::{
        create_test_db, make_inactive_keyset, test_keyset, test_mint_url, MockMintConnector,
    };

    fn keyset_info(keyset: &KeySet) -> KeySetInfo {
        KeySetInfo {
            hybrid: None,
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

    fn bls_keys() -> Keys {
        serde_json::from_str(
            r#"{
                "1": "8d0273f6bf31ed37c3b8d68083ec3d8e20b5f2cc170fa24b9b5be35b34ed013f9a921f1cad1644d4bdb14674247234c8049cd1dbb2d2c3581e54c088135fef36505a6823d61b859437bfc79b617030dc8b40e32bad1fa85b9c0f368af6d38d3c"
            }"#,
        )
        .expect("valid BLS keys")
    }

    #[test]
    fn verify_keyset_info_rejects_mismatched_key_curve() {
        let secp_keys = test_keyset().keys;
        let bls_keys = bls_keys();

        // v3 ID derived over secp256k1 keys
        let v3_with_secp = KeySetInfo {
            hybrid: None,
            id: Id::v3_from_data(&secp_keys, &CurrencyUnit::Sat, 0),
            unit: CurrencyUnit::Sat,
            active: true,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        assert!(matches!(
            verify_keyset_info(&v3_with_secp, &secp_keys),
            Err(Error::NUT02(nut02::Error::InvalidPublicKeyVersion {
                version: KeySetVersion::Version02
            }))
        ));

        // v1 ID derived over BLS keys
        let v1_with_bls = KeySetInfo {
            hybrid: None,
            id: Id::v1_from_keys(&bls_keys),
            unit: CurrencyUnit::Sat,
            active: true,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        assert!(matches!(
            verify_keyset_info(&v1_with_bls, &bls_keys),
            Err(Error::NUT02(nut02::Error::InvalidPublicKeyVersion {
                version: KeySetVersion::Version00
            }))
        ));

        // v2 ID derived over BLS keys
        let v2_with_bls = KeySetInfo {
            hybrid: None,
            id: Id::v2_from_data(&bls_keys, &CurrencyUnit::Sat, 0, None),
            unit: CurrencyUnit::Sat,
            active: true,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        assert!(matches!(
            verify_keyset_info(&v2_with_bls, &bls_keys),
            Err(Error::NUT02(nut02::Error::InvalidPublicKeyVersion {
                version: KeySetVersion::Version01
            }))
        ));

        // v3 ID derived over an invalid unit
        let invalid_unit = CurrencyUnit::custom("usd cents");
        let v3_with_invalid_unit = KeySetInfo {
            hybrid: None,
            id: Id::v3_from_data(&bls_keys, &invalid_unit, 0),
            unit: invalid_unit,
            active: true,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        assert!(matches!(
            verify_keyset_info(&v3_with_invalid_unit, &bls_keys),
            Err(Error::NUT02(nut02::Error::InvalidUnit { .. }))
        ));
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

        let metadata = cache
            .load_from_mint(&storage, &client)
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

        let metadata = cache.load_cached(&storage).await.expect("load from db");

        let cached = metadata.keysets.get(&keyset.id).expect("keyset");
        assert_eq!(cached.input_fee_ppk, keyset.input_fee_ppk);
        assert_eq!(metadata.active_keysets.len(), 1);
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
            metadata.keysets.get(&keyset.id).map(|k| (**k).clone()),
            Some(keyset_info(&keyset))
        );
        assert!(metadata.keys.contains_key(&keyset.id));
    }
}
