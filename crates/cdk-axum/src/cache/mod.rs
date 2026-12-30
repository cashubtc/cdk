//! HTTP cache.
//!
//! This is mod defines a common trait to define custom backends for the HTTP cache.
//!
//! The HTTP cache is a layer to cache responses from HTTP requests, to avoid hitting
//! the same endpoint multiple times, which can be expensive and slow, or to provide
//! idempotent operations.
//!
//! This mod also provides common backend implementations as well, such as In
//! Memory (default) and Redis.
use std::io;
use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Serialize;
use sha2::{Digest, Sha256};

mod backend;
mod config;

pub use self::backend::*;
pub use self::config::{Backend, Config};

/// Result of a cache lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheLookup {
    /// The cache holds a response.
    Hit(Vec<u8>),
    /// The cache holds no response.
    Miss,
    /// The cache did not answer, so it may still hold a response.
    Unavailable,
}

#[async_trait::async_trait]
/// Cache storage for the HTTP cache.
pub trait HttpCacheStorage {
    /// Sets the expiration times for the cache.
    fn set_expiration_times(&mut self, cache_ttl: Duration, cache_tti: Duration);

    /// Get a value from the cache.
    async fn get(&self, key: &HttpCacheKey) -> Option<Vec<u8>>;

    /// Get a value from the cache, telling a miss from a cache that did not
    /// answer. Storage that can be unreachable should override this.
    async fn lookup(&self, key: &HttpCacheKey) -> CacheLookup {
        match self.get(key).await {
            Some(value) => CacheLookup::Hit(value),
            None => CacheLookup::Miss,
        }
    }

    /// Set a value in the cache.
    async fn set(&self, key: HttpCacheKey, value: Vec<u8>);
}

/// Http cache with a pluggable storage backend.
pub struct HttpCache {
    /// Time to live for the cache.
    pub ttl: Duration,
    /// Time to idle for the cache.
    pub tti: Duration,
    /// Storage backend for the cache.
    storage: Arc<Box<dyn HttpCacheStorage + Send + Sync>>,
}

impl std::fmt::Debug for HttpCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpCache")
            .field("ttl", &self.ttl)
            .field("tti", &self.tti)
            .finish_non_exhaustive()
    }
}

impl Default for HttpCache {
    fn default() -> Self {
        Self::new(
            Duration::from_secs(DEFAULT_TTL_SECS),
            Duration::from_secs(DEFAULT_TTI_SECS),
            None,
        )
    }
}

/// Max payload size for the cache key.
///
/// This is a trade-off between security and performance. A large payload can be used to
/// perform a CPU attack.
const MAX_PAYLOAD_SIZE: usize = 10 * 1024 * 1024;

/// Default TTL for the cache.
const DEFAULT_TTL_SECS: u64 = 60;

/// Default TTI for the cache.
const DEFAULT_TTI_SECS: u64 = 60;

/// Http cache key.
///
/// This type ensures no `Vec<u8>` is used as a key, which is error-prone.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HttpCacheKey([u8; 32]);

impl Deref for HttpCacheKey {
    type Target = [u8; 32];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl HttpCache {
    /// Create an `HttpCache` from the given configuration.
    ///
    /// This is an async constructor because Redis connection setup requires
    /// awaiting async operations. Using a sync `From` trait with
    /// `Handle::current().block_on()` would panic when called from within
    /// an active Tokio runtime.
    pub async fn from_config(config: config::Config) -> anyhow::Result<Self> {
        let ttl = Duration::from_secs(config.ttl.unwrap_or(DEFAULT_TTL_SECS));
        let tti = Duration::from_secs(config.tti.unwrap_or(DEFAULT_TTI_SECS));

        match config.backend {
            config::Backend::Memory => Ok(Self::new(ttl, tti, None)),
            #[cfg(feature = "redis")]
            config::Backend::Redis(redis_config) => {
                let redis_client = if redis_config.use_cluster {
                    match redis_config.cluster_nodes {
                        Some(nodes) => {
                            // Explicit timeouts
                            let builder = redis::cluster::ClusterClientBuilder::new(nodes)
                                .connection_timeout(Duration::from_secs(5))
                                .response_timeout(Duration::from_secs(5))
                                .retries(2);
                            match builder.build() {
                                Ok(cluster_client) => {
                                    match cluster_client.get_async_connection().await {
                                        Ok(conn) => RedisClient::Cluster(conn),
                                        Err(err) => {
                                            tracing::error!(
                                                "Failed to connect to Redis cluster: {}",
                                                err
                                            );
                                            return Err(anyhow::anyhow!(
                                                "Failed to connect to Redis cluster: {}",
                                                err
                                            ));
                                        }
                                    }
                                }
                                Err(err) => {
                                    tracing::error!(
                                        "Failed to create Redis cluster client: {}",
                                        err
                                    );
                                    return Err(anyhow::anyhow!(
                                        "Failed to create Redis cluster client: {}",
                                        err
                                    ));
                                }
                            }
                        }
                        None => {
                            tracing::error!("Redis cluster nodes not provided");
                            return Err(anyhow::anyhow!("Redis cluster nodes not provided"));
                        }
                    }
                } else {
                    let connection_string = redis_config.connection_string.clone();
                    if connection_string.is_empty() {
                        tracing::error!("Redis connection string is empty");
                        return Err(anyhow::anyhow!("Redis connection string is empty"));
                    } else {
                        match redis::Client::open(connection_string) {
                            Ok(single_client) => {
                                // Same explicit timeouts as the cluster client.
                                // Without them a stalled Redis holds every
                                // cached request, even after its work has
                                // committed. Reconnection attempts are at most
                                // 2 s apart, so the cache resumes soon after
                                // Redis returns.
                                let manager_config = redis::aio::ConnectionManagerConfig::new()
                                    .set_connection_timeout(Duration::from_secs(5))
                                    .set_response_timeout(Duration::from_secs(5))
                                    .set_max_delay(2_000);
                                match redis::aio::ConnectionManager::new_with_config(
                                    single_client,
                                    manager_config,
                                )
                                .await
                                {
                                    Ok(conn) => RedisClient::Single(conn),
                                    Err(err) => {
                                        tracing::error!(
                                            "Failed to create Redis connection manager: {}",
                                            err
                                        );
                                        return Err(anyhow::anyhow!(
                                            "Failed to create Redis connection manager: {}",
                                            err
                                        ));
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::error!("Failed to create Redis client: {}", err);
                                return Err(anyhow::anyhow!(
                                    "Failed to create Redis client: {}",
                                    err
                                ));
                            }
                        }
                    }
                };

                let storage = HttpCacheRedis::new(redis_client).set_prefix(
                    redis_config
                        .key_prefix
                        .unwrap_or_default()
                        .as_bytes()
                        .to_vec(),
                );
                Ok(Self::new(ttl, tti, Some(Box::new(storage))))
            }
        }
    }

    /// Create a new HTTP cache.
    pub fn new(
        ttl: Duration,
        tti: Duration,
        storage: Option<Box<dyn HttpCacheStorage + Send + Sync + 'static>>,
    ) -> Self {
        let mut storage = storage.unwrap_or_else(|| Box::<InMemoryHttpCache>::default());
        storage.set_expiration_times(ttl, tti);

        Self {
            ttl,
            tti,
            storage: Arc::new(storage),
        }
    }
}

struct LimitedSha256Writer {
    hasher: Sha256,
    bytes_written: usize,
    max_bytes: usize,
    exceeded: bool,
}

impl io::Write for LimitedSha256Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let next_len = self.bytes_written.saturating_add(buf.len());
        if next_len > self.max_bytes {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cache key payload exceeds maximum size",
            ));
        }
        self.hasher.update(buf);
        self.bytes_written = next_len;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl HttpCache {
    /// Calculate a cache key from a serializable value.
    ///
    /// Usually the input is the request body or query parameters.
    ///
    /// The result is an optional cache key. If the key cannot be calculated, it
    /// will be None, meaning the value cannot be cached, therefore the entire
    /// caching mechanism should be skipped.
    ///
    /// Instead of using the entire serialized input as the key, the key is a
    /// double hash to have a predictable key size, although it may open the
    /// window for CPU attacks with large payloads, but it is a trade-off.
    /// Perhaps upper layer have a protection against large payloads.
    pub fn calculate_key<K>(&self, key: &K) -> Option<HttpCacheKey>
    where
        K: Serialize,
    {
        let mut writer = LimitedSha256Writer {
            hasher: Sha256::new(),
            bytes_written: 0,
            max_bytes: MAX_PAYLOAD_SIZE,
            exceeded: false,
        };

        if let Err(err) = serde_json::to_writer(&mut writer, key) {
            if writer.exceeded {
                tracing::warn!("Key size is too large: > {}", MAX_PAYLOAD_SIZE);
            } else {
                tracing::warn!("Failed to serialize key: {:?}", err);
            }
            return None;
        }

        let first_hash = writer.hasher.finalize();
        let second_hash = Sha256::digest(first_hash);
        Some(HttpCacheKey(second_hash.into()))
    }

    /// Get raw serialized bytes from the cache without deserializing.
    pub async fn get_raw(self: &Arc<Self>, key: &HttpCacheKey) -> Option<Vec<u8>> {
        self.storage.get(key).await
    }

    /// Look up raw serialized bytes, telling a miss from a cache that did not
    /// answer.
    pub async fn lookup_raw(self: &Arc<Self>, key: &HttpCacheKey) -> CacheLookup {
        self.storage.lookup(key).await
    }

    /// Store pre-serialized bytes directly in the cache without re-serializing.
    pub async fn set_raw(self: &Arc<Self>, key: HttpCacheKey, bytes: Vec<u8>) {
        self.storage.set(key, bytes).await;
    }

    /// Get a value from the cache.
    pub async fn get<V>(self: &Arc<Self>, key: &HttpCacheKey) -> Option<V>
    where
        V: DeserializeOwned,
    {
        self.storage.get(key).await.and_then(|value| {
            serde_json::from_slice(&value)
                .map_err(|e| {
                    tracing::warn!("Failed to deserialize value: {:?}", e);
                    e
                })
                .ok()
        })
    }

    /// Set a value in the cache.
    pub async fn set<V: Serialize>(self: &Arc<Self>, key: HttpCacheKey, value: &V) {
        if let Ok(bytes) = serde_json::to_vec(value).map_err(|e| {
            tracing::warn!("Failed to serialize value: {:?}", e);
            e
        }) {
            self.storage.set(key, bytes).await;
        }
    }
}

#[cfg(all(test, feature = "redis", feature = "integration-tests"))]
mod tests {
    use std::sync::Arc;

    use super::config::{Backend, Config};
    use super::{CacheLookup, HttpCache, RedisConfig};

    #[tokio::test]
    async fn redis_single_node_set_get_roundtrip() {
        let url = std::env::var("CDK_MINTD_CACHE_REDIS_URL")
            .unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());

        let cache = Arc::new(
            HttpCache::from_config(Config {
                backend: Backend::Redis(RedisConfig {
                    connection_string: url,
                    use_cluster: false,
                    cluster_nodes: None,
                    key_prefix: None,
                }),
                ttl: Some(60),
                tti: Some(60),
            })
            .await
            .expect("failed to connect to single-node Redis"),
        );

        let key = cache
            .calculate_key(&"redis_single_node_roundtrip")
            .expect("key calculation failed");

        cache.set(key.clone(), &"test_value_single").await;

        let retrieved: Option<String> = cache.get(&key).await;
        assert_eq!(retrieved, Some("test_value_single".to_string()));
    }

    #[tokio::test]
    async fn redis_cluster_set_get_roundtrip() {
        let nodes_str = std::env::var("CDK_MINTD_CACHE_REDIS_CLUSTER_NODES").unwrap_or_else(|_| {
            "redis://127.0.0.1:7001,redis://127.0.0.1:7002,redis://127.0.0.1:7003".to_string()
        });

        let nodes: Vec<String> = nodes_str.split(',').map(|s| s.trim().to_string()).collect();

        let cache = Arc::new(
            HttpCache::from_config(Config {
                backend: Backend::Redis(RedisConfig {
                    connection_string: String::new(),
                    use_cluster: true,
                    cluster_nodes: Some(nodes),
                    key_prefix: None,
                }),
                ttl: Some(60),
                tti: Some(60),
            })
            .await
            .expect("failed to connect to Redis cluster"),
        );

        let key = cache
            .calculate_key(&"redis_cluster_roundtrip")
            .expect("key calculation failed");

        cache.set(key.clone(), &"test_value_cluster").await;

        let retrieved: Option<String> = cache.get(&key).await;
        assert_eq!(retrieved, Some("test_value_cluster".to_string()));
    }

    /// Forwards to Redis until `down` is set, which drops every connection and
    /// refuses new ones.
    async fn interruptible_redis() -> (String, tokio::sync::watch::Sender<bool>) {
        let url = std::env::var("CDK_MINTD_CACHE_REDIS_URL")
            .unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        let target = url
            .trim_start_matches("redis://")
            .trim_end_matches('/')
            .to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind an ephemeral port");
        let addr = listener.local_addr().expect("listen address");
        let (down, status) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let target = target.clone();
                let mut status = status.clone();
                tokio::spawn(async move {
                    if *status.borrow() {
                        return;
                    }
                    let mut server = tokio::net::TcpStream::connect(target)
                        .await
                        .expect("connect to Redis");
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                        _ = status.wait_for(|down| *down) => {}
                    }
                });
            }
        });
        (format!("redis://{addr}"), down)
    }

    async fn single_node_cache(url: String) -> Arc<HttpCache> {
        Arc::new(
            HttpCache::from_config(Config {
                backend: Backend::Redis(RedisConfig {
                    connection_string: url,
                    use_cluster: false,
                    cluster_nodes: None,
                    key_prefix: None,
                }),
                ttl: Some(60),
                tti: Some(60),
            })
            .await
            .expect("failed to connect to single-node Redis"),
        )
    }

    /// The request behind a cached response has already committed, so losing
    /// the response would leave its client with nothing to retry for.
    #[tokio::test]
    async fn redis_outage_does_not_lose_a_committed_response() {
        let (url, down) = interruptible_redis().await;
        let cache = single_node_cache(url.clone()).await;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time since the epoch")
            .as_nanos()
            .to_string();
        let key = cache.calculate_key(&unique).expect("key");

        down.send_replace(true);
        let started = std::time::Instant::now();
        cache.set_raw(key.clone(), b"committed".to_vec()).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(7),
            "the outage held the request for {:?}",
            started.elapsed()
        );
        assert_eq!(
            cache.get_raw(&key).await,
            Some(b"committed".to_vec()),
            "a retry on the same instance is answered during the outage"
        );

        down.send_replace(false);
        let peer = single_node_cache(url).await;
        let replayed = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                if let Some(value) = peer.get_raw(&key).await {
                    return value;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the response reaches Redis after the outage");
        assert_eq!(replayed, b"committed");
    }

    /// A stored response must not look like a miss while Redis is down.
    #[tokio::test]
    async fn redis_outage_is_not_a_cache_miss() {
        let (url, down) = interruptible_redis().await;
        let cache = single_node_cache(url).await;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time since the epoch")
            .as_nanos()
            .to_string();
        let key = cache.calculate_key(&unique).expect("key");
        assert_eq!(cache.lookup_raw(&key).await, CacheLookup::Miss);

        cache.set_raw(key.clone(), b"committed".to_vec()).await;
        let hit = CacheLookup::Hit(b"committed".to_vec());
        assert_eq!(cache.lookup_raw(&key).await, hit);

        down.send_replace(true);
        assert_eq!(cache.lookup_raw(&key).await, CacheLookup::Unavailable);

        down.send_replace(false);
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while cache.lookup_raw(&key).await != hit {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the response is served again after the outage");
    }
}
