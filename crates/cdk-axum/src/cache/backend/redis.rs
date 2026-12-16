use std::time::Duration;

use redis::AsyncCommands;
use serde::{Deserialize, Serialize};

use crate::cache::{HttpCacheKey, HttpCacheStorage};

/// Upper bound on one cache call, reconnection included.
///
/// The clients' response timeout covers a single attempt. After a dropped
/// connection, calls wait on the client's reconnection with backoff, which can
/// take minutes. A request whose cache call times out runs uncached.
const REDIS_CALL_TIMEOUT: Duration = Duration::from_secs(5);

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
pub struct HttpCacheRedis {
    cache_ttl: Duration,
    prefix: Option<Vec<u8>>,
    client: RedisClient,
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
        let mut db_key = self.prefix.clone().unwrap_or_default();
        db_key.extend(&**key);

        let result = match &self.client {
            RedisClient::Single(conn) => {
                tokio::time::timeout(REDIS_CALL_TIMEOUT, conn.clone().get(db_key)).await
            }
            RedisClient::Cluster(conn) => {
                tokio::time::timeout(REDIS_CALL_TIMEOUT, conn.clone().get(db_key)).await
            }
        };
        match result {
            Ok(Ok(value)) => value,
            Ok(Err(err)) => {
                tracing::error!("Failed to get value from redis: {}", err);
                None
            }
            Err(_) => {
                tracing::error!("Timed out getting value from redis");
                None
            }
        }
    }

    async fn set(&self, key: HttpCacheKey, value: Vec<u8>) {
        let mut db_key = self.prefix.clone().unwrap_or_default();
        db_key.extend(&*key);

        let ttl = self.cache_ttl.as_secs();
        let result: Result<redis::RedisResult<()>, _> = match &self.client {
            RedisClient::Single(conn) => {
                tokio::time::timeout(REDIS_CALL_TIMEOUT, conn.clone().set_ex(db_key, value, ttl))
                    .await
            }
            RedisClient::Cluster(conn) => {
                tokio::time::timeout(REDIS_CALL_TIMEOUT, conn.clone().set_ex(db_key, value, ttl))
                    .await
            }
        };
        match result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => tracing::error!("Failed to set value in redis: {}", err),
            Err(_) => tracing::error!("Timed out setting value in redis"),
        }
    }
}
