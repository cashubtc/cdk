//! Connections and transactions checked out from the Deadpool pool.

use std::sync::Arc;
use std::time::Duration;

use cdk_common::database::Error;
use cdk_sql_common::database::{
    CleanupOutcome, ConnectionMetrics, DatabaseExecutor, DbBackend, DiscardReason, SqlConnection,
    SqlTransaction,
};
use cdk_sql_common::stmt::{Column, Statement};
use sqlite_thin::Connection;
use tokio::sync::{oneshot, Mutex, OwnedMutexGuard, OwnedRwLockReadGuard};

use super::backend::{database_error, BackendInner};
use super::manager::{Object, BUSY_TIMEOUT_MS};
use super::query;

/// Driver name reported to the SQL stores.
const BACKEND_NAME: &str = "sqlite";

/// Upper bound for waiting on the pool-wide async write lock, matching
/// SQLite's own busy timeout.
const WRITE_LOCK_TIMEOUT: Duration = Duration::from_millis(BUSY_TIMEOUT_MS);

/// Extra time above [`BUSY_TIMEOUT_MS`] to schedule and run `ROLLBACK` after a
/// cancelled blocking operation finishes waiting on SQLite.
const CLEANUP_TIMEOUT_HEADROOM: Duration = Duration::from_secs(5);

/// Upper bound for waiting on a running closure and rolling back a dirty
/// connection on drop.
const CLEANUP_TIMEOUT: Duration =
    Duration::from_millis(BUSY_TIMEOUT_MS).saturating_add(CLEANUP_TIMEOUT_HEADROOM);
const _: () = assert!(CLEANUP_TIMEOUT.as_millis() > BUSY_TIMEOUT_MS as u128);

#[derive(Debug, thiserror::Error)]
enum ConnectionError {
    #[error("SQLite connection was consumed by a cancelled operation")]
    Consumed,
    #[error("SQLite transaction was already rolled back by the database")]
    TransactionEnded,
}

/// Acquire the pool-wide write lock without constructing a Tokio timer when
/// the lock is uncontended, bounding contended waits to [`WRITE_LOCK_TIMEOUT`].
async fn acquire_write_lock(write_lock: &Arc<Mutex<()>>) -> Result<OwnedMutexGuard<()>, Error> {
    if let Ok(guard) = write_lock.clone().try_lock_owned() {
        return Ok(guard);
    }
    tokio::time::timeout(WRITE_LOCK_TIMEOUT, write_lock.clone().lock_owned())
        .await
        .map_err(|_| query::sqlite_busy())
}

/// Owned checkout resources whose drop order releases the pooled connection
/// before releasing the write lock, updating active-connection metrics, and
/// releasing the close barrier.
#[derive(Debug)]
struct CheckedOut {
    object: Object,
    // Keep the pool-wide write permit until SQLite has finished the
    // transaction or closed the discarded connection.
    write_guard: Option<OwnedMutexGuard<()>>,
    _metrics: ConnectionMetrics,
    // Drop after `object`, `write_guard`, and `_metrics` so `close` only
    // completes once the pooled connection, write lock, and active-connection
    // gauge have been released.
    _lifecycle: OwnedRwLockReadGuard<()>,
}

impl CheckedOut {
    fn release(self, owner: &BackendInner, outcome: CleanupOutcome) {
        let Self {
            object,
            write_guard,
            _metrics,
            _lifecycle,
        } = self;
        outcome.record(DbBackend::Sqlite);
        match outcome {
            CleanupOutcome::RolledBack => {
                drop(object);
                drop(write_guard);
            }
            CleanupOutcome::Discarded(_) => {
                owner.discard_memory();
                Object::take(object).close_with_write_guard(write_guard);
            }
        }
        drop(_metrics);
        drop(_lifecycle);
    }
}

/// Lifecycle state of a checked-out Deadpool lease.
#[derive(Debug)]
enum LeaseState {
    /// Connection is in autocommit mode with no blocking closure running.
    Clean,
    /// Connection has (or may have) an open transaction, with no closure running.
    InTransaction,
    /// A blocking closure is currently running on this connection.
    InFlight(oneshot::Receiver<()>),
}

/// One Deadpool checkout.
///
/// A dirty lease may have an open transaction or a blocking closure still
/// running. Dropping it does not return the connection to Deadpool directly:
/// a cleanup task first waits for any running closure, then runs `ROLLBACK` if
/// not in autocommit mode, and removes the connection from the pool if that
/// fails or times out.
#[derive(Debug)]
struct Lease {
    checkout: Option<CheckedOut>,
    state: LeaseState,
    owner: Arc<BackendInner>,
}

impl Lease {
    fn object(&self) -> &Object {
        &self
            .checkout
            .as_ref()
            .expect("lease owns its checkout until drop")
            .object
    }

    fn set_write_guard(&mut self, write_guard: OwnedMutexGuard<()>) {
        let checkout = self
            .checkout
            .as_mut()
            .expect("lease owns its checkout until drop");
        debug_assert!(checkout.write_guard.is_none());
        checkout.write_guard = Some(write_guard);
    }

    fn clear_write_guard(&mut self) {
        if let Some(checkout) = self.checkout.as_mut() {
            checkout.write_guard = None;
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let pending = match std::mem::replace(&mut self.state, LeaseState::Clean) {
            LeaseState::Clean => return,
            LeaseState::InTransaction => None,
            LeaseState::InFlight(pending) => Some(pending),
        };
        let Some(checkout) = self.checkout.take() else {
            return;
        };
        let owner = self.owner.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let cleanup = Cleanup::new(checkout, owner);
                runtime.spawn(async move {
                    let result = tokio::time::timeout(CLEANUP_TIMEOUT, async {
                        // Cancelling `interact` does not cancel its blocking
                        // closure. Wait for that closure before rolling back,
                        // including when it has not started running yet.
                        if let Some(pending) = pending {
                            // The sender signals completion exclusively by dropping.
                            let _ = pending.await;
                        }
                        cleanup
                            .object()
                            .interact(|conn| -> sqlite_thin::Result<bool> {
                                if conn.is_autocommit() {
                                    Ok(true)
                                } else {
                                    conn.execute_batch("ROLLBACK")?;
                                    Ok(conn.is_autocommit())
                                }
                            })
                            .await
                    })
                    .await;
                    let outcome = match result {
                        Ok(Ok(Ok(true))) => CleanupOutcome::RolledBack,
                        Ok(Ok(Ok(false))) | Ok(Ok(Err(_))) | Ok(Err(_)) => {
                            CleanupOutcome::Discarded(DiscardReason::RollbackError)
                        }
                        Err(_) => CleanupOutcome::Discarded(DiscardReason::Timeout),
                    };
                    cleanup.finish(outcome);
                });
            }
            Err(_) => {
                // Without a runtime, detach the connection immediately while
                // keeping the `object` -> `_metrics` -> `_lifecycle` drop order.
                checkout.release(
                    &owner,
                    CleanupOutcome::Discarded(DiscardReason::RuntimeUnavailable),
                );
            }
        }
    }
}

/// A dirty connection waiting for asynchronous rollback. Dropping it before
/// [`Self::finish`] detaches the connection from the pool as cancelled.
struct Cleanup {
    checkout: Option<CheckedOut>,
    owner: Arc<BackendInner>,
}

impl Cleanup {
    fn new(checkout: CheckedOut, owner: Arc<BackendInner>) -> Self {
        Self {
            checkout: Some(checkout),
            owner,
        }
    }

    fn object(&self) -> &Object {
        &self
            .checkout
            .as_ref()
            .expect("cleanup owns its checkout until finish or drop")
            .object
    }

    fn finish(mut self, outcome: CleanupOutcome) {
        if let Some(checkout) = self.checkout.take() {
            checkout.release(&self.owner, outcome);
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(checkout) = self.checkout.take() {
            checkout.release(
                &self.owner,
                CleanupOutcome::Discarded(DiscardReason::TaskCancelled),
            );
        }
    }
}

/// Owned SQLite connection checked out from Deadpool.
#[derive(Debug)]
pub struct SqliteConnection {
    lease: Mutex<Option<Lease>>,
}

impl SqliteConnection {
    pub(crate) fn new(
        object: Object,
        owner: Arc<BackendInner>,
        lifecycle: OwnedRwLockReadGuard<()>,
    ) -> Self {
        Self {
            lease: Mutex::new(Some(Lease {
                checkout: Some(CheckedOut {
                    object,
                    write_guard: None,
                    _metrics: ConnectionMetrics::acquired(),
                    _lifecycle: lifecycle,
                }),
                state: LeaseState::Clean,
                owner,
            })),
        }
    }

    /// Run `operation` on a blocking worker with this checkout's connection.
    ///
    /// SQLite calls block on I/O and on busy waits up to the busy timeout, so
    /// running them on Tokio's blocking pool keeps async workers responsive and
    /// lets a cancelled caller hand the checkout to cleanup.
    ///
    /// SQLite itself reports whether a transaction is still open afterwards, so
    /// the lease never has to guess whether it needs a rollback.
    async fn run<T, F>(&self, operation: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, Error> + Send + 'static,
    {
        self.run_inner(None, operation).await
    }

    async fn run_inner<T, F>(
        &self,
        write_guard: Option<OwnedMutexGuard<()>>,
        operation: F,
    ) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, Error> + Send + 'static,
    {
        tokio::runtime::Handle::try_current()
            .map_err(|_| Error::Internal("SQLite operations require a Tokio runtime".to_owned()))?;
        let mut slot = self.lease.lock().await;
        // Taking the lease means cancellation leaves this adapter unusable and
        // hands its connection to rollback, even when the adapter survives.
        let mut lease = slot
            .take()
            .ok_or_else(|| database_error(ConnectionError::Consumed))?;
        if let Some(write_guard) = write_guard {
            lease.set_write_guard(write_guard);
        }
        let (finished, pending) = oneshot::channel();
        lease.state = LeaseState::InFlight(pending);
        let result = lease
            .object()
            .interact(move |conn| {
                // Dropping the sender signals completion even when operation panics.
                let _finished = finished;
                let output = operation(conn);
                (output, conn.is_autocommit())
            })
            .await;
        lease.state = LeaseState::InTransaction;
        let (output, is_autocommit) = result.map_err(database_error)?;
        if is_autocommit {
            lease.clear_write_guard();
            lease.state = LeaseState::Clean;
        }
        *slot = Some(lease);
        output
    }
}

#[async_trait::async_trait]
impl SqlConnection for SqliteConnection {
    type Transaction = SqliteTransaction;

    async fn begin_transaction(self) -> Result<Self::Transaction, Error> {
        tokio::runtime::Handle::try_current()
            .map_err(|_| Error::Internal("SQLite operations require a Tokio runtime".to_owned()))?;
        let mut conn = self;
        let write_lock = conn
            .lease
            .get_mut()
            .as_ref()
            .ok_or_else(|| database_error(ConnectionError::Consumed))?
            .owner
            .write_lock()
            .clone();
        let write_guard = acquire_write_lock(&write_lock).await?;
        conn.run_inner(Some(write_guard), |conn| {
            query::execute_raw(conn, "BEGIN IMMEDIATE")?;
            assert!(
                !conn.is_autocommit(),
                "BEGIN IMMEDIATE must leave autocommit mode"
            );
            Ok(())
        })
        .await?;
        Ok(SqliteTransaction(conn))
    }
}

#[async_trait::async_trait]
impl DatabaseExecutor for SqliteConnection {
    fn name() -> &'static str {
        BACKEND_NAME
    }

    async fn execute(&self, statement: Statement) -> Result<usize, Error> {
        self.run(move |c| query::execute(c, statement)).await
    }

    async fn fetch_one(&self, statement: Statement) -> Result<Option<Vec<Column>>, Error> {
        self.run(move |c| query::fetch_one(c, statement)).await
    }

    async fn fetch_all(&self, statement: Statement) -> Result<Vec<Vec<Column>>, Error> {
        self.run(move |c| query::fetch_all(c, statement)).await
    }

    async fn pluck(&self, statement: Statement) -> Result<Option<Column>, Error> {
        self.run(move |c| query::pluck(c, statement)).await
    }

    async fn batch(&self, statement: Statement) -> Result<(), Error> {
        self.run(move |c| query::batch(c, statement)).await
    }
}

/// SQLite transaction retaining its Deadpool checkout until finalization or cleanup.
#[derive(Debug)]
pub struct SqliteTransaction(SqliteConnection);

impl SqliteTransaction {
    /// Run `operation` only while the transaction is still open.
    ///
    /// SQLite ends a transaction by itself on some errors, such as a full disk.
    /// Later statements would then commit one by one, so reject them instead.
    async fn run<T, F>(&self, operation: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, Error> + Send + 'static,
    {
        self.0
            .run(move |conn| {
                if conn.is_autocommit() {
                    return Err(database_error(ConnectionError::TransactionEnded));
                }
                operation(conn)
            })
            .await
    }
}

#[async_trait::async_trait]
impl SqlTransaction for SqliteTransaction {
    async fn commit(self) -> Result<(), Error> {
        self.run(|conn| query::execute_raw(conn, "COMMIT")).await
    }

    async fn rollback(self) -> Result<(), Error> {
        self.0
            .run(|conn| {
                // SQLite may have rolled back already, which is what was asked.
                if conn.is_autocommit() {
                    return Ok(());
                }
                query::execute_raw(conn, "ROLLBACK")
            })
            .await
    }
}

#[async_trait::async_trait]
impl DatabaseExecutor for SqliteTransaction {
    fn name() -> &'static str {
        BACKEND_NAME
    }

    async fn execute(&self, statement: Statement) -> Result<usize, Error> {
        self.run(move |c| query::execute(c, statement)).await
    }

    async fn fetch_one(&self, statement: Statement) -> Result<Option<Vec<Column>>, Error> {
        self.run(move |c| query::fetch_one(c, statement)).await
    }

    async fn fetch_all(&self, statement: Statement) -> Result<Vec<Vec<Column>>, Error> {
        self.run(move |c| query::fetch_all(c, statement)).await
    }

    async fn pluck(&self, statement: Statement) -> Result<Option<Column>, Error> {
        self.run(move |c| query::pluck(c, statement)).await
    }

    async fn batch(&self, statement: Statement) -> Result<(), Error> {
        self.run(move |c| query::batch(c, statement)).await
    }
}

#[cfg(test)]
mod tests;
