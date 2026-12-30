use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::cache::{CacheLookup, HttpCacheKey, HttpCacheStorage};

/// Upper bound on one cache call, reconnection included.
///
/// The clients' response timeout covers a single attempt. After a dropped
/// connection, calls wait on the client's reconnection with backoff, which can
/// take minutes. A lookup that times out is [`CacheLookup::Unavailable`]. A
/// write that times out is retried in the background, because its request has
/// already committed.
const REDIS_CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Pause between attempts to write a response Redis did not take.
const WRITE_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Responses kept in memory while Redis has not taken them. Past this, a
/// response gets a single write attempt, so an outage cannot exhaust memory.
const MAX_PENDING_WRITES: usize = 1_000;

/// Responses of committed requests that Redis has not taken yet.
#[derive(Clone, Default)]
struct PendingWrites(Arc<Mutex<HashMap<HttpCacheKey, Vec<u8>>>>);

impl PendingWrites {
    fn lock(&self) -> MutexGuard<'_, HashMap<HttpCacheKey, Vec<u8>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep a response until [`Self::remove`]. Returns whether there was room.
    fn insert(&self, key: &HttpCacheKey, value: &[u8]) -> bool {
        let mut pending = self.lock();
        if pending.len() >= MAX_PENDING_WRITES {
            return false;
        }
        pending.insert(key.clone(), value.to_vec());
        true
    }

    fn get(&self, key: &HttpCacheKey) -> Option<Vec<u8>> {
        self.lock().get(key).cloned()
    }

    fn remove(&self, key: &HttpCacheKey) {
        self.lock().remove(key);
    }
}

/// Redis client enum to handle both single-node and cluster Redis clients.
///
/// Both variants store a connection manager that automatically handles
/// reconnection. The manager is cheaply cloneable (internally `Arc`-backed),
/// so each cache operation simply clones it rather than opening a new TCP
/// connection.
#[derive(Clone)]
pub enum RedisClient {
    /// Single-node Redis client via [`redis::aio::ConnectionManager`].
    Single(redis::aio::ConnectionManager),
    /// Redis Cluster client via [`redis::cluster_async::ClusterConnection`].
    Cluster(redis::cluster_async::ClusterConnection),
}

impl RedisClient {
    /// Write a value once, within [`REDIS_CALL_TIMEOUT`].
    async fn write(&self, key: &[u8], value: &[u8], ttl: u64) -> Result<(), String> {
        let result: Result<redis::RedisResult<()>, _> = match self {
            Self::Single(conn) => {
                tokio::time::timeout(REDIS_CALL_TIMEOUT, conn.clone().set_ex(key, value, ttl)).await
            }
            Self::Cluster(conn) => {
                tokio::time::timeout(REDIS_CALL_TIMEOUT, conn.clone().set_ex(key, value, ttl)).await
            }
        };
        match result {
            Ok(result) => result.map_err(|err| err.to_string()),
            Err(_) => Err("timed out".to_string()),
        }
    }

    /// Write a value, retrying until `deadline`.
    async fn write_until(&self, key: &[u8], value: &[u8], ttl: u64, deadline: Instant) {
        let mut warned = false;
        while let Err(err) = self.write(key, value, ttl).await {
            if Instant::now() + WRITE_RETRY_DELAY >= deadline {
                tracing::error!("Giving up on setting value in redis: {}", err);
                return;
            }
            if !warned {
                tracing::warn!("Failed to set value in redis, retrying: {}", err);
                warned = true;
            }
            tokio::time::sleep(WRITE_RETRY_DELAY).await;
        }
    }
}

impl std::fmt::Debug for RedisClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Single(_) => write!(f, "Single"),
            Self::Cluster(_) => write!(f, "Cluster"),
        }
    }
}

/// Redis cache storage for the HTTP cache.
///
/// This cache storage backend uses Redis to store the cache.
///
/// A cached response belongs to a request that has already committed, and a
/// retry of that request can only be answered from the cache. A response Redis
/// does not take is therefore kept in memory, where it answers retries that
/// reach this instance, and written in the background until it would expire.
pub struct HttpCacheRedis {
    cache_ttl: Duration,
    prefix: Option<Vec<u8>>,
    client: RedisClient,
    pending: PendingWrites,
}

impl std::fmt::Debug for HttpCacheRedis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpCacheRedis")
            .field("cache_ttl", &self.cache_ttl)
            .field("prefix", &self.prefix)
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

/// Configuration for the Redis cache storage.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    /// Common key prefix
    pub key_prefix: Option<String>,

    /// Connection string to the Redis server (for single node).
    #[serde(default)]
    pub connection_string: String,

    /// Use Redis Cluster.
    #[serde(default)]
    pub use_cluster: bool,

    /// Redis Cluster nodes (for cluster).
    pub cluster_nodes: Option<Vec<String>>,
}

impl HttpCacheRedis {
    /// Create a new Redis cache.
    pub fn new(client: RedisClient) -> Self {
        Self {
            client,
            prefix: None,
            cache_ttl: Duration::from_secs(60),
            pending: PendingWrites::default(),
        }
    }

    /// Set a prefix for the cache keys.
    ///
    /// This is useful to have all the HTTP cache keys under a common prefix,
    /// some sort of namespace, to make management of the database easier.
    pub fn set_prefix(mut self, prefix: Vec<u8>) -> Self {
        self.prefix = Some(prefix);
        self
    }
}

#[async_trait::async_trait]
impl HttpCacheStorage for HttpCacheRedis {
    fn set_expiration_times(&mut self, cache_ttl: Duration, _cache_tti: Duration) {
        self.cache_ttl = cache_ttl;
    }

    async fn get(&self, key: &HttpCacheKey) -> Option<Vec<u8>> {
        match self.lookup(key).await {
            CacheLookup::Hit(value) => Some(value),
            CacheLookup::Miss | CacheLookup::Unavailable => None,
        }
    }

    async fn lookup(&self, key: &HttpCacheKey) -> CacheLookup {
        if let Some(value) = self.pending.get(key) {
            return CacheLookup::Hit(value);
        }

        let mut db_key = self.prefix.clone().unwrap_or_default();
        db_key.extend(&**key);

        let result: Result<redis::RedisResult<Option<Vec<u8>>>, _> = match &self.client {
            RedisClient::Single(conn) => {
                tokio::time::timeout(REDIS_CALL_TIMEOUT, conn.clone().get(db_key)).await
            }
            RedisClient::Cluster(conn) => {
                tokio::time::timeout(REDIS_CALL_TIMEOUT, conn.clone().get(db_key)).await
            }
        };
        match result {
            Ok(Ok(Some(value))) => CacheLookup::Hit(value),
            Ok(Ok(None)) => CacheLookup::Miss,
            Ok(Err(err)) => {
                tracing::error!("Failed to get value from redis: {}", err);
                CacheLookup::Unavailable
            }
            Err(_) => {
                tracing::error!("Timed out getting value from redis");
                CacheLookup::Unavailable
            }
        }
    }

    async fn set(&self, key: HttpCacheKey, value: Vec<u8>) {
        let mut db_key = self.prefix.clone().unwrap_or_default();
        db_key.extend(&*key);

        let ttl = self.cache_ttl.as_secs();
        let client = self.client.clone();
        if !self.pending.insert(&key, &value) {
            if let Err(err) = client.write(&db_key, &value, ttl).await {
                tracing::error!("Failed to set value in redis: {}", err);
            }
            return;
        }

        // Spawned, so the write also outlives a client that disconnects.
        let deadline = Instant::now() + self.cache_ttl;
        let pending = self.pending.clone();
        let write = tokio::spawn(async move {
            client.write_until(&db_key, &value, ttl, deadline).await;
            pending.remove(&key);
        });
        // Peers read the response from Redis, so give it a chance to arrive
        // before the client can retry against one of them.
        let _ = tokio::time::timeout(REDIS_CALL_TIMEOUT, write).await;
    }
}
