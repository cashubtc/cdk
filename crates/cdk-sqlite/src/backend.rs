//! Deadpool-backed [`SqlBackend`] for SQLite.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use cdk_common::database::Error;
use cdk_sql_common::database::SqlBackend;
use deadpool::managed::{TimeoutType, Timeouts};
use deadpool::Runtime;
use tokio::sync::{Mutex, RwLock};

use super::common::{Location, SqliteConfig};
use super::connection::{SqliteConnection, SqliteTransaction};
use super::manager::{Manager, Pool, PoolError};

const IN_MEMORY_POOL_SIZE_MAX: usize = 1;
const FILE_POOL_SIZE_MAX: usize = 20;
const POOL_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const POOL_CREATE_TIMEOUT: Duration = Duration::from_secs(10);

const _: () = assert!(IN_MEMORY_POOL_SIZE_MAX == 1);
const _: () = assert!(FILE_POOL_SIZE_MAX > IN_MEMORY_POOL_SIZE_MAX);

pub(crate) fn database_error<E>(error: E) -> Error
where
    E: std::error::Error + Send + Sync + 'static,
{
    Error::Database(Box::new(error))
}

/// SQLite backend that delegates connection pooling to Deadpool.
///
/// # Runtime
///
/// Needs a Tokio runtime with the time driver enabled. When building the
/// runtime by hand, call [`enable_time`](tokio::runtime::Builder::enable_time)
/// or [`enable_all`](tokio::runtime::Builder::enable_all); otherwise acquiring
/// a connection panics, even if one is free.
///
/// # Connection state
///
/// Connections are reused across checkouts without resetting connection-scoped
/// SQLite state. Changes to `PRAGMA` settings, `TEMP` tables, or `ATTACH`ed
/// databases persist on the underlying connection and may be observed by later
/// borrowers.
#[derive(Clone)]
pub struct SqliteBackend {
    pub(crate) inner: Arc<BackendInner>,
}

#[derive(Debug)]
pub(crate) struct BackendInner {
    pool: Pool,
    // Serializes write transactions across pooled connections in FIFO order
    // before SQLite's busy-wait polling.
    write_lock: Arc<Mutex<()>>,
    // Read guards cover in-flight acquisitions, checked-out leases, and async
    // rollback cleanup. `close` takes the write guard before draining idle
    // connections from Deadpool and waiting for every physical connection to
    // finish closing.
    lifecycle: Arc<RwLock<()>>,
}

impl BackendInner {
    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    pub(crate) fn write_lock(&self) -> &Arc<Mutex<()>> {
        &self.write_lock
    }

    pub(crate) fn discard_memory(&self) {
        if self.pool.manager().is_in_memory() {
            self.pool.close();
        }
    }
}

impl fmt::Debug for SqliteBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteBackend")
            .field("in_memory", &self.inner.pool().manager().is_in_memory())
            .field("status", &self.inner.pool().status())
            .finish()
    }
}

#[async_trait::async_trait]
impl SqlBackend for SqliteBackend {
    type Config = SqliteConfig;
    type Connection = SqliteConnection;
    type Transaction = SqliteTransaction;

    fn new(config: SqliteConfig) -> Result<Self, Error> {
        let max_size = match config.location {
            Location::File(_) => FILE_POOL_SIZE_MAX,
            Location::Memory { .. } => IN_MEMORY_POOL_SIZE_MAX,
        };
        let manager = Manager::new(config, max_size);
        let pool = Pool::builder(manager)
            .runtime(Runtime::Tokio1)
            .max_size(max_size)
            .timeouts(Timeouts {
                wait: Some(POOL_WAIT_TIMEOUT),
                create: Some(POOL_CREATE_TIMEOUT),
                // `Manager::recycle` is synchronous and never yields.
                recycle: None,
            })
            .build()
            .map_err(database_error)?;
        Ok(Self {
            inner: Arc::new(BackendInner {
                pool,
                write_lock: Arc::new(Mutex::new(())),
                lifecycle: Arc::new(RwLock::new(())),
            }),
        })
    }

    async fn acquire(&self) -> Result<Self::Connection, Error> {
        tokio::runtime::Handle::try_current()
            .map_err(|_| Error::Internal("SQLite operations require a Tokio runtime".to_owned()))?;
        if self.inner.pool().is_closed() {
            return Err(database_error(PoolError::Closed));
        }
        let lifecycle = self.inner.lifecycle.clone().read_owned().await;
        if self.inner.pool().is_closed() {
            return Err(database_error(PoolError::Closed));
        }
        let object = match self.inner.pool().get().await {
            Ok(object) => object,
            // `close` refused the open, or ran while it was failing.
            Err(_) if self.inner.pool().is_closed() => {
                return Err(database_error(PoolError::Closed));
            }
            Err(error) => {
                if self.inner.pool().manager().is_memory_initialized()
                    && !matches!(error, PoolError::Timeout(TimeoutType::Wait))
                {
                    self.inner.pool().close();
                }
                return Err(database_error(error));
            }
        };
        if self.inner.pool().is_closed() {
            drop(object);
            return Err(database_error(PoolError::Closed));
        }
        Ok(SqliteConnection::new(object, self.inner.clone(), lifecycle))
    }

    async fn close(&self) -> Result<(), Error> {
        self.inner.pool.close();
        // Fail checkouts still waiting to open a connection, so they neither
        // delay closing nor open one after it.
        self.inner.pool.manager().refuse_opens();
        let _closed = self.inner.lifecycle.write().await;
        // Drain any idle connections that `Pool::close` could not remove while
        // a permit was held by a returning or cancelled borrower.
        self.inner.pool.retain(|_, _| false);
        assert!(self.inner.pool.is_closed());
        assert_eq!(self.inner.pool.status().size, 0);
        // Also wait for connections closing on blocking workers, including
        // connections detached after failed cleanup or cancelled creation.
        self.inner.pool.manager().wait_closed().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
