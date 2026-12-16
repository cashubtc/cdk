//! Database traits definition

use std::fmt::Debug;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cdk_common::database::Error;

use crate::pool::{DatabasePool, PooledResource};
use crate::stmt::{query, Column, Statement};

/// Upper bound for best-effort rollback of a dropped transaction. A rollback that
/// does not finish in time discards the connection instead of holding its pool slot.
const ROLLBACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Database Executor
///
/// This trait defines the expectations of a database execution
#[async_trait::async_trait]
pub trait DatabaseExecutor: Debug + Sync + Send {
    /// Database driver name
    fn name() -> &'static str;

    /// Whether several processes may share this database and coordinate through it.
    ///
    /// Backends that return true must provide a database clock shared by all
    /// processes and transaction-scoped row locking. Mints then coordinate swap
    /// recovery with leases written against that clock.
    fn supports_shared_access() -> bool {
        false
    }

    /// Statement that serializes migrations of the current schema across processes.
    ///
    /// It runs first inside the migration transaction, and its lock must be held
    /// until that transaction ends. Backends whose transactions already exclude
    /// concurrent writers return `None`.
    fn migration_lock_statement() -> Option<&'static str> {
        None
    }

    /// Executes a query and returns the affected rows
    async fn execute(&self, statement: Statement) -> Result<usize, Error>;

    /// Runs the query and returns the first row or None
    async fn fetch_one(&self, statement: Statement) -> Result<Option<Vec<Column>>, Error>;

    /// Runs the query and returns the first row or None
    async fn fetch_all(&self, statement: Statement) -> Result<Vec<Vec<Column>>, Error>;

    /// Fetches the first row and column from a query
    async fn pluck(&self, statement: Statement) -> Result<Option<Column>, Error>;

    /// Batch execution
    async fn batch(&self, statement: Statement) -> Result<(), Error>;
}

/// An owned SQL transaction. The backend is responsible for rollback on drop.
#[async_trait::async_trait]
pub trait SqlTransaction: DatabaseExecutor + Sized + 'static {
    /// Commit and release this transaction's connection.
    async fn commit(self) -> Result<(), Error>;

    /// Roll back and release this transaction's connection.
    async fn rollback(self) -> Result<(), Error>;
}

/// An owned connection checked out from a library-managed pool.
#[async_trait::async_trait]
pub trait SqlConnection: DatabaseExecutor + Sized + 'static {
    /// Transaction owning this connection.
    type Transaction: SqlTransaction;

    /// Begin a transaction without acquiring another connection.
    async fn begin_transaction(self) -> Result<Self::Transaction, Error>;
}

/// Backend adapter for a library-managed SQL pool.
///
/// Implementations delegate all connection capacity, waiting, and recycling to
/// their pool library. This interface only connects that library to CDK's SQL.
#[async_trait::async_trait]
pub trait SqlBackend: Clone + Debug + Send + Sync + 'static {
    /// Backend configuration accepted by database constructors.
    type Config;
    /// Owned connection returned by the pool adapter.
    ///
    /// Its [`DatabaseExecutor::name`] must return the driver name (`"sqlite"`
    /// or `"postgres"`). The stores use it to choose migrations, SQL dialect,
    /// and the Postgres-only advisory locks. Any other value skips those locks.
    type Connection: SqlConnection<Transaction = Self::Transaction>;
    /// Owned transaction returned by the backend.
    type Transaction: SqlTransaction;

    /// Construct the library pool, validating configuration without connecting.
    fn new(config: Self::Config) -> Result<Self, Error>;

    /// Acquire an owned connection using the library's timeout policy.
    async fn acquire(&self) -> Result<Self::Connection, Error>;

    /// Permanently close the pool shared by this backend and all its clones.
    ///
    /// Rejects new checkouts, then waits until every checked-out connection has
    /// been returned and closed. Release borrowed connections before awaiting.
    async fn close(&self) -> Result<(), Error>;

    /// Acquire a connection and begin a transaction.
    async fn begin_transaction(&self) -> Result<Self::Transaction, Error> {
        self.acquire().await?.begin_transaction().await
    }

    /// Begin a transaction for bootstrap and migrations.
    async fn begin_migration(&self) -> Result<Self::Transaction, Error> {
        self.begin_transaction().await
    }

    /// Open the backend's stream of committed mint state changes, if it has one.
    #[cfg(feature = "mint")]
    async fn subscribe_to_mint_state(
        &self,
    ) -> Result<Option<cdk_common::database::mint::MintStateChanges>, Error> {
        Ok(None)
    }
}

/// Bounded SQL backend identifier for cleanup logs and metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbBackend {
    /// PostgreSQL backend.
    Postgres,
    /// SQLite backend.
    Sqlite,
}

impl DbBackend {
    fn label(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Sqlite => "sqlite",
        }
    }

    #[cfg(feature = "prometheus")]
    fn prometheus_label(self) -> cdk_prometheus::DbBackend {
        match self {
            Self::Postgres => cdk_prometheus::DbBackend::Postgres,
            Self::Sqlite => cdk_prometheus::DbBackend::Sqlite,
        }
    }
}

/// Result of cleaning up a connection that a transaction or statement left dirty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CleanupOutcome {
    /// Rollback was acknowledged and the connection returned to the pool.
    RolledBack,
    /// The connection was removed from the pool instead of returned.
    Discarded(DiscardReason),
}

/// Bounded reasons for removing a dirty connection from the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscardReason {
    /// The cleanup deadline elapsed.
    Timeout,
    /// The database rejected rollback or its connection was lost.
    RollbackError,
    /// No runtime was available to schedule cleanup.
    RuntimeUnavailable,
    /// The runtime cancelled the cleanup task before completion.
    TaskCancelled,
}

impl DiscardReason {
    fn label(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::RollbackError => "rollback_error",
            Self::RuntimeUnavailable => "runtime_unavailable",
            Self::TaskCancelled => "task_cancelled",
        }
    }

    #[cfg(feature = "prometheus")]
    fn prometheus_label(self) -> cdk_prometheus::DbDiscardReason {
        match self {
            Self::Timeout => cdk_prometheus::DbDiscardReason::Timeout,
            Self::RollbackError => cdk_prometheus::DbDiscardReason::RollbackError,
            Self::RuntimeUnavailable => cdk_prometheus::DbDiscardReason::RuntimeUnavailable,
            Self::TaskCancelled => cdk_prometheus::DbDiscardReason::TaskCancelled,
        }
    }
}

impl CleanupOutcome {
    /// Record the outcome exactly once, when the connection is returned or detached.
    pub fn record(self, backend: DbBackend) {
        match self {
            Self::RolledBack => {
                #[cfg(feature = "prometheus")]
                cdk_prometheus::METRICS
                    .record_db_connection_rolled_back(backend.prometheus_label());
            }
            Self::Discarded(reason) => {
                tracing::warn!(
                    backend = backend.label(),
                    reason = reason.label(),
                    "Discarding connection after unsuccessful cleanup"
                );
                #[cfg(feature = "prometheus")]
                cdk_prometheus::METRICS.record_db_connection_discarded(
                    backend.prometheus_label(),
                    reason.prometheus_label(),
                );
            }
        }
    }
}

/// Metrics for the lifetime of a successful connection checkout.
///
/// Move this guard with the connection into asynchronous cleanup so cleanup is
/// included in the checkout duration. It does not manage pooled resources.
#[derive(Debug)]
pub struct ConnectionMetrics {
    #[cfg(feature = "prometheus")]
    started: std::time::Instant,
}

impl ConnectionMetrics {
    /// Record a successful checkout.
    pub fn acquired() -> Self {
        #[cfg(feature = "prometheus")]
        {
            cdk_prometheus::METRICS.increment_db_connections_active();
            Self {
                started: std::time::Instant::now(),
            }
        }
        #[cfg(not(feature = "prometheus"))]
        Self {}
    }
}

impl Drop for ConnectionMetrics {
    fn drop(&mut self) {
        #[cfg(feature = "prometheus")]
        {
            cdk_prometheus::METRICS.decrement_db_connections_active();
            cdk_prometheus::METRICS
                .record_db_operation(self.started.elapsed().as_secs_f64(), "drop");
        }
    }
}

/// Database transaction trait
#[async_trait::async_trait]
pub trait DatabaseTransaction<DB>
where
    DB: DatabaseExecutor,
{
    /// Consumes the current transaction committing the changes
    async fn commit(conn: &mut DB) -> Result<(), Error>;

    /// Begin a transaction
    async fn begin(conn: &mut DB) -> Result<(), Error>;

    /// Consumes the transaction rolling back all changes
    async fn rollback(conn: &mut DB) -> Result<(), Error>;
}

/// Database connection with a transaction
#[derive(Debug)]
pub struct ConnectionWithTransaction<DB, W>
where
    DB: DatabaseConnector + 'static,
    W: Debug + Deref<Target = DB> + DerefMut<Target = DB> + Send + Sync + 'static,
{
    inner: Option<W>,
    stale: Arc<AtomicBool>,
}

impl<DB, RM> ConnectionWithTransaction<DB, PooledResource<RM>>
where
    DB: DatabaseConnector + 'static,
    RM: DatabasePool<Connection = DB> + 'static,
{
    /// Creates a transaction using the pooled connection's existing stale flag.
    pub async fn new(inner: PooledResource<RM>) -> Result<Self, Error> {
        // Own the connection before awaiting BEGIN: cancellation can leave the
        // database operation running and it may still succeed. Drop must retain
        // the connection until rollback completes before returning it to the pool.
        let mut transaction = Self {
            stale: inner.stale(),
            inner: Some(inner),
        };
        let conn = transaction
            .inner
            .as_mut()
            .ok_or(Error::Internal("Missing connection".to_owned()))?;
        DB::Transaction::begin(conn.deref_mut()).await?;
        Ok(transaction)
    }
}

impl<DB, W> ConnectionWithTransaction<DB, W>
where
    DB: DatabaseConnector,
    W: Debug + Deref<Target = DB> + DerefMut<Target = DB> + Send + Sync + 'static,
{
    /// Commits the transaction consuming it and releasing the connection back to the pool (or
    /// disconnecting)
    pub async fn commit(mut self) -> Result<(), Error> {
        let conn = self
            .inner
            .as_mut()
            .ok_or(Error::Internal("Missing connection".to_owned()))?;

        DB::Transaction::commit(conn.deref_mut()).await?;
        self.inner.take();

        Ok(())
    }

    /// Rollback the transaction consuming it and releasing the connection back to the pool (or
    /// disconnecting)
    pub async fn rollback(mut self) -> Result<(), Error> {
        let conn = self
            .inner
            .as_mut()
            .ok_or(Error::Internal("Missing connection".to_owned()))?;

        DB::Transaction::rollback(conn.deref_mut()).await?;
        self.inner.take();

        Ok(())
    }
}

impl<DB, W> Drop for ConnectionWithTransaction<DB, W>
where
    DB: DatabaseConnector,
    W: Debug + Deref<Target = DB> + DerefMut<Target = DB> + Send + Sync + 'static,
{
    fn drop(&mut self) {
        if let Some(conn) = self.inner.take() {
            // Construct before spawning so even an unpolled cleanup future
            // owns the guard that fences failed or cancelled rollback.
            let cleanup = RollbackGuard {
                inner: Some(conn),
                stale: self.stale.clone(),
            };
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(cleanup.rollback());
            }
        }
    }
}

struct RollbackGuard<DB, W>
where
    DB: DatabaseConnector + 'static,
    W: Debug + Deref<Target = DB> + DerefMut<Target = DB> + Send + Sync + 'static,
{
    inner: Option<W>,
    stale: Arc<AtomicBool>,
}

impl<DB, W> RollbackGuard<DB, W>
where
    DB: DatabaseConnector,
    W: Debug + Deref<Target = DB> + DerefMut<Target = DB> + Send + Sync + 'static,
{
    async fn rollback(mut self) {
        if let Some(conn) = self.inner.as_mut() {
            if let Ok(Ok(())) = tokio::time::timeout(
                ROLLBACK_TIMEOUT,
                DB::Transaction::rollback(conn.deref_mut()),
            )
            .await
            {
                self.inner.take();
            }
        }
    }
}

impl<DB, W> Drop for RollbackGuard<DB, W>
where
    DB: DatabaseConnector,
    W: Debug + Deref<Target = DB> + DerefMut<Target = DB> + Send + Sync + 'static,
{
    fn drop(&mut self) {
        if self.inner.is_some() {
            self.stale.store(true, Ordering::SeqCst);
        }
    }
}

#[async_trait::async_trait]
impl<DB, W> DatabaseExecutor for ConnectionWithTransaction<DB, W>
where
    DB: DatabaseConnector,
    W: Debug + Deref<Target = DB> + DerefMut<Target = DB> + Send + Sync + 'static,
{
    fn name() -> &'static str {
        "Transaction"
    }

    fn supports_shared_access() -> bool {
        DB::supports_shared_access()
    }

    fn migration_lock_statement() -> Option<&'static str> {
        DB::migration_lock_statement()
    }

    /// Executes a query and returns the affected rows
    async fn execute(&self, statement: Statement) -> Result<usize, Error> {
        self.inner
            .as_ref()
            .ok_or(Error::Internal("Missing internal connection".to_owned()))?
            .execute(statement)
            .await
    }

    /// Runs the query and returns the first row or None
    async fn fetch_one(&self, statement: Statement) -> Result<Option<Vec<Column>>, Error> {
        self.inner
            .as_ref()
            .ok_or(Error::Internal("Missing internal connection".to_owned()))?
            .fetch_one(statement)
            .await
    }

    /// Runs the query and returns the first row or None
    async fn fetch_all(&self, statement: Statement) -> Result<Vec<Vec<Column>>, Error> {
        self.inner
            .as_ref()
            .ok_or(Error::Internal("Missing internal connection".to_owned()))?
            .fetch_all(statement)
            .await
    }

    /// Fetches the first row and column from a query
    async fn pluck(&self, statement: Statement) -> Result<Option<Column>, Error> {
        self.inner
            .as_ref()
            .ok_or(Error::Internal("Missing internal connection".to_owned()))?
            .pluck(statement)
            .await
    }

    /// Batch execution
    async fn batch(&self, statement: Statement) -> Result<(), Error> {
        self.inner
            .as_ref()
            .ok_or(Error::Internal("Missing internal connection".to_owned()))?
            .batch(statement)
            .await
    }
}

/// Generic transaction handler for SQLite
#[allow(missing_debug_implementations)]
pub struct GenericTransactionHandler<W>(PhantomData<W>);

#[async_trait::async_trait]
impl<W> DatabaseTransaction<W> for GenericTransactionHandler<W>
where
    W: DatabaseExecutor,
{
    /// Consumes the current transaction committing the changes
    async fn commit(conn: &mut W) -> Result<(), Error> {
        query("COMMIT")?.execute(conn).await?;
        Ok(())
    }

    /// Begin a transaction
    async fn begin(conn: &mut W) -> Result<(), Error> {
        query("START TRANSACTION")?.execute(conn).await?;
        Ok(())
    }

    /// Consumes the transaction rolling back all changes
    async fn rollback(conn: &mut W) -> Result<(), Error> {
        query("ROLLBACK")?.execute(conn).await?;
        Ok(())
    }
}

/// Database connector
#[async_trait::async_trait]
pub trait DatabaseConnector: Debug + DatabaseExecutor + Send + Sync {
    /// Database static trait for the database
    type Transaction: DatabaseTransaction<Self>
    where
        Self: Sized;
}
