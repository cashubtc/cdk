//! Connections and transactions checked out from the Deadpool pool.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use cdk_common::database::Error;
use cdk_sql_common::database::{
    CleanupOutcome, ConnectionMetrics, DatabaseExecutor, DbBackend, DiscardReason, SqlConnection,
    SqlTransaction,
};
use cdk_sql_common::stmt::{Column, Statement};
use deadpool_postgres::{ClientWrapper, Object};
use tokio::sync::{Mutex, OwnedRwLockReadGuard};
use tokio_postgres::Client;

use super::backend::database_error;
use super::db::{pg_batch, pg_execute, pg_fetch_all, pg_fetch_one, pg_pluck, SessionStateLost};

/// Driver name reported to the SQL stores.
const BACKEND_NAME: &str = "postgres";

#[derive(Debug, thiserror::Error)]
enum ConnectionError {
    #[error("PostgreSQL connection was consumed by a cancelled operation")]
    Consumed,
}

/// What a statement needs to know about the session it runs in, beyond the
/// connection itself.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Session<'a> {
    pub(crate) scope: Scope,
    /// Quoted identifier of the pool's schema, which a recovery selects again
    /// because the pool only sets `search_path` when it creates a connection.
    pub(crate) schema: Option<&'a str>,
}

/// Where a statement runs, which decides what its checkout is left with and
/// whether a lost prepared statement can be recovered in place.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Scope {
    /// Outside a transaction: the statement is finished when it returns.
    Autocommit,
    /// Inside `BEGIN`: the checkout stays dirty until `COMMIT` or `ROLLBACK`.
    Transaction,
}

/// Final statement sent to close an explicit transaction.
#[derive(Debug, Clone, Copy)]
enum FinishCommand {
    Commit,
    Rollback,
}

impl FinishCommand {
    fn as_sql(self) -> &'static str {
        match self {
            Self::Commit => "COMMIT",
            Self::Rollback => "ROLLBACK",
        }
    }
}

/// Owned checkout resources whose drop order releases the pooled connection
/// before updating active-connection metrics and releasing the close barrier.
#[derive(Debug)]
struct CheckedOut {
    object: Object,
    _metrics: ConnectionMetrics,
    // Drop after `object` and `_metrics` so `close` only completes once the
    // pooled connection and active-connection gauge have been released.
    _lifecycle: OwnedRwLockReadGuard<()>,
}

/// One Deadpool checkout.
///
/// A dirty lease may have an open transaction or a statement still running.
/// Dropping it does not return the connection to Deadpool directly: a cleanup
/// task first waits for `ROLLBACK` to be acknowledged, and removes the
/// connection from the pool if that fails or times out.
#[derive(Debug)]
struct Lease {
    checkout: Option<CheckedOut>,
    dirty: bool,
    /// Set when the server lost this session's state, so the connection must
    /// leave the pool instead of being returned with a `search_path` that the
    /// pool only ever sets at creation. Such a lease skips rollback, because
    /// closing the connection ends whatever transaction the server still holds.
    /// It never clears, because a later statement on the transaction the server
    /// already aborted reports `in_failed_sql_transaction` instead.
    discard: bool,
    schema: Option<Arc<str>>,
    timeout: Duration,
}

impl Lease {
    /// The pooled wrapper, not the bare client, because its statement cache is
    /// what lets a statement skip its Parse round trip on a later checkout.
    fn client(&self) -> &ClientWrapper {
        &self
            .checkout
            .as_ref()
            .expect("lease owns its checkout until drop")
            .object
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if !self.dirty && !self.discard {
            return;
        }
        let Some(checkout) = self.checkout.take() else {
            return;
        };
        if self.discard {
            Cleanup::new(checkout)
                .finish(CleanupOutcome::Discarded(DiscardReason::SessionStateLost));
            return;
        }
        let timeout = self.timeout;
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let cleanup = Cleanup::new(checkout);
                runtime.spawn(async move {
                    let outcome = match tokio::time::timeout(
                        timeout,
                        cleanup.client().batch_execute("ROLLBACK"),
                    )
                    .await
                    {
                        Ok(Ok(())) => CleanupOutcome::RolledBack,
                        Ok(Err(_)) => CleanupOutcome::Discarded(DiscardReason::RollbackError),
                        Err(_) => CleanupOutcome::Discarded(DiscardReason::Timeout),
                    };
                    cleanup.finish(outcome);
                });
            }
            Err(_) => {
                // Without a runtime, detach the connection immediately while
                // keeping the `object` -> `_metrics` -> `_lifecycle` drop order.
                Cleanup::new(checkout)
                    .finish(CleanupOutcome::Discarded(DiscardReason::RuntimeUnavailable));
            }
        }
    }
}

/// A dirty connection waiting for asynchronous rollback. Dropping it before
/// [`Self::finish`] detaches the connection from the pool as cancelled.
struct Cleanup {
    object: Option<Object>,
    _metrics: ConnectionMetrics,
    _lifecycle: OwnedRwLockReadGuard<()>,
}

impl Cleanup {
    fn new(checkout: CheckedOut) -> Self {
        Self {
            object: Some(checkout.object),
            _metrics: checkout._metrics,
            _lifecycle: checkout._lifecycle,
        }
    }

    fn client(&self) -> &Client {
        self.object
            .as_ref()
            .expect("cleanup owns its connection until finish or drop")
    }

    fn finish(mut self, outcome: CleanupOutcome) {
        if let Some(object) = self.object.take() {
            outcome.record(DbBackend::Postgres);
            match outcome {
                CleanupOutcome::RolledBack => drop(object),
                CleanupOutcome::Discarded(_) => drop(Object::take(object)),
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(object) = self.object.take() {
            CleanupOutcome::Discarded(DiscardReason::TaskCancelled).record(DbBackend::Postgres);
            drop(Object::take(object));
        }
    }
}

/// Owned connection checked out from Deadpool.
#[derive(Debug)]
pub struct PostgresConnection {
    lease: Mutex<Option<Lease>>,
}

impl PostgresConnection {
    pub(crate) fn new(
        object: Object,
        timeout: Duration,
        schema: Option<Arc<str>>,
        lifecycle: OwnedRwLockReadGuard<()>,
    ) -> Self {
        Self {
            lease: Mutex::new(Some(Lease {
                checkout: Some(CheckedOut {
                    object,
                    _metrics: ConnectionMetrics::acquired(),
                    _lifecycle: lifecycle,
                }),
                dirty: false,
                discard: false,
                schema,
                timeout,
            })),
        }
    }

    async fn run<T, F>(&self, scope: Scope, operation: F) -> Result<T, Error>
    where
        T: Send,
        F: for<'a> FnOnce(
                &'a ClientWrapper,
                Session<'a>,
            )
                -> Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>
            + Send,
    {
        let mut slot = self.lease.lock().await;
        // Taking the lease means cancellation leaves this adapter unusable and
        // hands its connection to rollback, even when the adapter survives.
        let mut lease = slot
            .take()
            .ok_or_else(|| database_error(ConnectionError::Consumed))?;
        lease.dirty = true;
        let result = operation(
            lease.client(),
            Session {
                scope,
                schema: lease.schema.as_deref(),
            },
        )
        .await;
        lease.dirty = match scope {
            Scope::Autocommit => false,
            Scope::Transaction => true,
        };
        lease.discard |=
            matches!(&result, Err(Error::Database(err)) if err.is::<SessionStateLost>());
        *slot = Some(lease);
        result
    }
}

#[async_trait::async_trait]
impl SqlConnection for PostgresConnection {
    type Transaction = PostgresTransaction;

    async fn begin_transaction(mut self) -> Result<Self::Transaction, Error> {
        {
            let lease = self
                .lease
                .get_mut()
                .as_mut()
                .ok_or_else(|| database_error(ConnectionError::Consumed))?;
            // Mark the lease before sending BEGIN: if this future is cancelled,
            // the server may still open the transaction.
            lease.dirty = true;
            lease
                .client()
                .batch_execute("BEGIN")
                .await
                .map_err(database_error)?;
        }
        Ok(PostgresTransaction(self))
    }
}

#[async_trait::async_trait]
impl DatabaseExecutor for PostgresConnection {
    fn name() -> &'static str {
        BACKEND_NAME
    }

    async fn execute(&self, statement: Statement) -> Result<usize, Error> {
        self.run(Scope::Autocommit, move |c, session| {
            Box::pin(pg_execute(c, session, statement))
        })
        .await
    }

    async fn fetch_one(&self, statement: Statement) -> Result<Option<Vec<Column>>, Error> {
        self.run(Scope::Autocommit, move |c, session| {
            Box::pin(pg_fetch_one(c, session, statement))
        })
        .await
    }

    async fn fetch_all(&self, statement: Statement) -> Result<Vec<Vec<Column>>, Error> {
        self.run(Scope::Autocommit, move |c, session| {
            Box::pin(pg_fetch_all(c, session, statement))
        })
        .await
    }

    async fn pluck(&self, statement: Statement) -> Result<Option<Column>, Error> {
        self.run(Scope::Autocommit, move |c, session| {
            Box::pin(pg_pluck(c, session, statement))
        })
        .await
    }

    async fn batch(&self, statement: Statement) -> Result<(), Error> {
        self.run(Scope::Autocommit, move |c, _session| {
            Box::pin(pg_batch(c, statement))
        })
        .await
    }
}

/// Transaction retaining its Deadpool checkout through finalization or cleanup.
#[derive(Debug)]
pub struct PostgresTransaction(PostgresConnection);

impl PostgresTransaction {
    async fn finish(mut self, command: FinishCommand) -> Result<(), Error> {
        let mut lease = self
            .0
            .lease
            .get_mut()
            .take()
            .ok_or_else(|| database_error(ConnectionError::Consumed))?;
        lease
            .client()
            .batch_execute(command.as_sql())
            .await
            .map_err(database_error)?;
        lease.dirty = false;
        Ok(())
    }
}

#[async_trait::async_trait]
impl SqlTransaction for PostgresTransaction {
    async fn commit(self) -> Result<(), Error> {
        self.finish(FinishCommand::Commit).await
    }

    async fn rollback(self) -> Result<(), Error> {
        self.finish(FinishCommand::Rollback).await
    }
}

#[async_trait::async_trait]
impl DatabaseExecutor for PostgresTransaction {
    fn name() -> &'static str {
        BACKEND_NAME
    }

    async fn execute(&self, statement: Statement) -> Result<usize, Error> {
        self.0
            .run(Scope::Transaction, move |c, session| {
                Box::pin(pg_execute(c, session, statement))
            })
            .await
    }

    async fn fetch_one(&self, statement: Statement) -> Result<Option<Vec<Column>>, Error> {
        self.0
            .run(Scope::Transaction, move |c, session| {
                Box::pin(pg_fetch_one(c, session, statement))
            })
            .await
    }

    async fn fetch_all(&self, statement: Statement) -> Result<Vec<Vec<Column>>, Error> {
        self.0
            .run(Scope::Transaction, move |c, session| {
                Box::pin(pg_fetch_all(c, session, statement))
            })
            .await
    }

    async fn pluck(&self, statement: Statement) -> Result<Option<Column>, Error> {
        self.0
            .run(Scope::Transaction, move |c, session| {
                Box::pin(pg_pluck(c, session, statement))
            })
            .await
    }

    async fn batch(&self, statement: Statement) -> Result<(), Error> {
        self.0
            .run(Scope::Transaction, move |c, _session| {
                Box::pin(pg_batch(c, statement))
            })
            .await
    }
}

#[cfg(test)]
mod tests;
