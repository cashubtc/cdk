//! Database traits definition

use std::fmt::Debug;

use cdk_common::database::Error;

use crate::stmt::{Column, Statement};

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
    /// The server lost the session state the connection was set up with, so
    /// reuse would run against a session that never had that setup.
    SessionStateLost,
}

impl DiscardReason {
    fn label(self) -> &'static str {
        match self {
            Self::SessionStateLost => "session_state_lost",
            Self::Timeout => "timeout",
            Self::RollbackError => "rollback_error",
            Self::RuntimeUnavailable => "runtime_unavailable",
            Self::TaskCancelled => "task_cancelled",
        }
    }

    #[cfg(feature = "prometheus")]
    fn prometheus_label(self) -> cdk_prometheus::DbDiscardReason {
        match self {
            Self::SessionStateLost => cdk_prometheus::DbDiscardReason::SessionStateLost,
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
