//! Simple SQLite
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use cdk_common::database::Error;
use cdk_sql_common::database::{DatabaseConnector, DatabaseExecutor, DatabaseTransaction};
use cdk_sql_common::run_db_operation_sync;
use cdk_sql_common::stmt::{query, Column, SqlPart, Statement};
use rusqlite::{ffi, CachedStatement, Connection, Error as SqliteError, ErrorCode};
use tokio::sync::{oneshot, Mutex};

use crate::common::{from_sqlite, to_sqlite};

type JobFn = Box<dyn FnOnce(&Connection) + Send + 'static>;

enum WorkerCommand {
    Job(JobFn),
    Drain(mpsc::Sender<()>),
}

/// Async Sqlite wrapper backed by a dedicated per-connection worker thread.
///
/// Running each connection on a dedicated worker preserves strict FIFO ordering
/// across cancelled futures, never blocks Tokio executor threads, and avoids
/// Tokio blocking-pool futex wakeups between consecutive statements in a transaction.
pub struct AsyncSqlite {
    sender: Option<mpsc::Sender<WorkerCommand>>,
    worker: Option<JoinHandle<()>>,
    stale: Arc<AtomicBool>,
    write_lock: Arc<Mutex<()>>,
    write_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    #[cfg(test)]
    hooks: Arc<tests::Hooks>,
}

impl fmt::Debug for AsyncSqlite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncSqlite")
            .field("stale", &self.stale)
            .finish_non_exhaustive()
    }
}

impl AsyncSqlite {
    /// Finish any detached statement before closing the connection.
    /// Called by the pool on a blocking worker, or outside Tokio during teardown.
    pub(crate) fn close(mut self) {
        if let Some(sender) = self.sender.as_ref() {
            let (tx, rx) = mpsc::channel();
            if sender.send(WorkerCommand::Drain(tx)).is_ok() {
                let _ = rx.recv();
            }
        }
        #[cfg(test)]
        self.hooks
            .wait("close", tests::Phase::Before)
            .expect("close test gate");
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    pub fn new(inner: Connection, stale: Arc<AtomicBool>) -> std::io::Result<Self> {
        Self::with_write_lock(inner, stale, Default::default())
    }

    pub(crate) fn with_write_lock(
        inner: Connection,
        stale: Arc<AtomicBool>,
        write_lock: Arc<Mutex<()>>,
    ) -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::channel();
        let worker_stale = stale.clone();
        let worker = thread::Builder::new()
            .name("cdk-sqlite-conn".to_owned())
            .spawn(move || {
                let _panic_guard = PanicGuard(worker_stale);
                for command in receiver {
                    match command {
                        WorkerCommand::Job(job) => job(&inner),
                        WorkerCommand::Drain(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            worker: Some(worker),
            stale,
            write_lock,
            write_guard: None,
            #[cfg(test)]
            hooks: Arc::default(),
        })
    }

    async fn run<T, F>(
        &self,
        statement: Statement,
        allow_stale: bool,
        operation: F,
    ) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&Connection, Statement) -> Result<T, Error> + Send + 'static,
    {
        let _runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| Error::Internal("SQLite operations require a Tokio runtime".to_owned()))?;
        if !allow_stale && self.stale.load(Ordering::SeqCst) {
            return Err(Error::Internal("Discarded SQLite connection".to_owned()));
        }
        let sender = self
            .sender
            .as_ref()
            .ok_or_else(|| Error::Internal("Closed SQLite connection".to_owned()))?;

        let (tx, rx) = oneshot::channel();
        let stale = self.stale.clone();
        #[cfg(test)]
        let hooks = self.hooks.clone();
        let span = tracing::Span::current();

        let job: JobFn = Box::new(move |conn: &Connection| {
            let result = span.in_scope(move || {
                if !allow_stale && stale.load(Ordering::SeqCst) {
                    return Err(Error::Internal("Discarded SQLite connection".to_owned()));
                }
                #[cfg(test)]
                let sql = statement.clone().to_sql()?.0;
                #[cfg(test)]
                hooks.wait(&sql, tests::Phase::Before)?;
                let result = operation(conn, statement);
                #[cfg(test)]
                hooks.wait(&sql, tests::Phase::After)?;
                result
            });
            let _ = tx.send(result);
        });

        sender
            .send(WorkerCommand::Job(job))
            .map_err(|_| Error::Internal("SQLite worker thread exited".to_owned()))?;

        rx.await.map_err(|_| {
            Error::Internal("SQLite worker thread terminated unexpectedly".to_owned())
        })?
    }

    fn run_stmt<T>(
        conn: &Connection,
        statement: Statement,
        operation: impl FnOnce(&mut CachedStatement<'_>) -> Result<T, SqliteError>,
    ) -> Result<T, Error> {
        let (sql, mut stmt) = Self::get_stmt(conn, statement)?;
        run_db_operation_sync(&sql, || operation(&mut stmt), to_sqlite_error)
    }

    fn get_stmt<'a>(
        conn: &'a Connection,
        statement: Statement,
    ) -> Result<(String, CachedStatement<'a>), Error> {
        let (sql, placeholder_values) = statement.to_sql()?;

        let new_sql = sql.trim().trim_end_matches("FOR UPDATE");

        let mut stmt = conn
            .prepare_cached(new_sql)
            .map_err(|e| Error::Database(Box::new(e)))?;

        for (i, value) in placeholder_values.into_iter().enumerate() {
            stmt.raw_bind_parameter(i + 1, to_sqlite(value))
                .map_err(|e| Error::Database(Box::new(e)))?;
        }

        Ok((sql, stmt))
    }
}

struct PanicGuard(Arc<AtomicBool>);

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

#[inline(always)]
fn to_sqlite_error(err: SqliteError) -> Error {
    tracing::error!("Failed query with error {:?}", err);
    if let rusqlite::Error::SqliteFailure(
        ffi::Error {
            code,
            extended_code,
        },
        _,
    ) = err
    {
        if code == ErrorCode::ConstraintViolation
            && (extended_code == ffi::SQLITE_CONSTRAINT_PRIMARYKEY
                || extended_code == ffi::SQLITE_CONSTRAINT_UNIQUE)
        {
            Error::Duplicate
        } else {
            Error::Database(Box::new(err))
        }
    } else {
        Error::Database(Box::new(err))
    }
}

/// SQLite trasanction handler
#[allow(missing_debug_implementations)]
pub struct SQLiteTransactionHandler;

#[async_trait::async_trait]
impl DatabaseTransaction<AsyncSqlite> for SQLiteTransactionHandler {
    /// Consumes the current transaction committing the changes
    async fn commit(conn: &mut AsyncSqlite) -> Result<(), Error> {
        query("COMMIT")?.execute(conn).await?;
        conn.write_guard.take();
        Ok(())
    }

    /// Begin a transaction
    async fn begin(conn: &mut AsyncSqlite) -> Result<(), Error> {
        let guard = tokio::time::timeout(
            crate::common::BUSY_TIMEOUT,
            conn.write_lock.clone().lock_owned(),
        )
        .await
        .map_err(|_| {
            to_sqlite_error(SqliteError::SqliteFailure(
                ffi::Error::new(ffi::SQLITE_BUSY),
                None,
            ))
        })?;
        conn.write_guard = Some(guard);
        if let Err(err) = query("BEGIN IMMEDIATE")?.execute(conn).await {
            conn.write_guard.take();
            return Err(err);
        }
        Ok(())
    }

    /// Consumes the transaction rolling back all changes
    async fn rollback(conn: &mut AsyncSqlite) -> Result<(), Error> {
        let stale = conn.stale.clone();
        conn.run(query("ROLLBACK")?, true, move |conn, statement| {
            // A cancelled COMMIT may already have completed. Never issue a
            // later rollback against a different borrower's transaction.
            if conn.is_autocommit() {
                return Ok(());
            }
            let result =
                AsyncSqlite::run_stmt(conn, statement, |stmt| stmt.raw_execute()).map(|_| ());
            if result.is_err() || !conn.is_autocommit() {
                stale.store(true, Ordering::SeqCst);
            }
            result
        })
        .await?;
        conn.write_guard.take();
        Ok(())
    }
}

impl DatabaseConnector for AsyncSqlite {
    type Transaction = SQLiteTransactionHandler;
}

#[async_trait::async_trait]
impl DatabaseExecutor for AsyncSqlite {
    fn name() -> &'static str {
        "sqlite"
    }

    async fn execute(&self, statement: Statement) -> Result<usize, Error> {
        self.run(statement, false, |conn, statement| {
            Self::run_stmt(conn, statement, |stmt| stmt.raw_execute())
        })
        .await
    }

    async fn fetch_one(&self, statement: Statement) -> Result<Option<Vec<Column>>, Error> {
        self.run(statement, false, |conn, statement| {
            Self::run_stmt(conn, statement, |stmt| {
                let columns = stmt.column_count();
                let mut rows = stmt.raw_query();
                rows.next()?
                    .map(|row| {
                        (0..columns)
                            .map(|i| row.get(i).map(from_sqlite))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .transpose()
            })
        })
        .await
    }

    async fn fetch_all(&self, statement: Statement) -> Result<Vec<Vec<Column>>, Error> {
        self.run(statement, false, |conn, statement| {
            Self::run_stmt(conn, statement, |stmt| {
                let columns = stmt.column_count();
                let mut rows = stmt.raw_query();
                let mut results = vec![];
                while let Some(row) = rows.next()? {
                    results.push(
                        (0..columns)
                            .map(|i| row.get(i).map(from_sqlite))
                            .collect::<Result<Vec<_>, _>>()?,
                    );
                }
                Ok(results)
            })
        })
        .await
    }

    async fn pluck(&self, statement: Statement) -> Result<Option<Column>, Error> {
        self.run(statement, false, |conn, statement| {
            Self::run_stmt(conn, statement, |stmt| {
                let mut rows = stmt.raw_query();
                rows.next()?
                    .map(|row| row.get(0usize).map(from_sqlite))
                    .transpose()
            })
        })
        .await
    }

    async fn batch(&self, statement: Statement) -> Result<(), Error> {
        self.run(statement, false, |conn, mut statement| {
            let part = statement
                .parts
                .pop()
                .ok_or(Error::Internal("Empty SQL".to_owned()))?;
            if !statement.parts.is_empty() || matches!(part, SqlPart::Placeholder(_, _)) {
                return Err(Error::Internal(
                    "Invalid usage, batch does not support placeholders".to_owned(),
                ));
            }
            if let SqlPart::Raw(sql) = part {
                run_db_operation_sync(&sql, || conn.execute_batch(&sql), to_sqlite_error)
            } else {
                Err(Error::Internal("Expected raw SQL batch".to_owned()))
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod connection_contract_tests;
