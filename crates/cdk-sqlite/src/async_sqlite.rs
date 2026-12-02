//! Simple SQLite
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cdk_common::database::Error;
use cdk_sql_common::database::{DatabaseConnector, DatabaseExecutor, DatabaseTransaction};
use cdk_sql_common::run_db_operation_sync;
use cdk_sql_common::stmt::{query, Column, SqlPart, Statement};
use rusqlite::{ffi, CachedStatement, Connection, Error as SqliteError, ErrorCode};
use tokio::sync::{oneshot, Mutex, OwnedMutexGuard};

use crate::common::{from_sqlite, to_sqlite};

/// Short spin window while inside an active SQL transaction so consecutive
/// statements in the same transaction avoid OS futex park/unpark latency.
const TX_SPIN_WINDOW: Duration = Duration::from_micros(400);
/// Short spin window for at most one idle worker per pool after completing work,
/// avoiding OS futex wakeups on back-to-back COMMIT -> BEGIN handoffs without
/// causing multi-connection spin storms during concurrent WAL reads.
const IDLE_SPIN_WINDOW: Duration = Duration::from_micros(120);

struct ConnectionState {
    conn: Connection,
    write_guard: Option<OwnedMutexGuard<()>>,
}

type JobFn = Box<dyn FnOnce(&mut ConnectionState) + Send + 'static>;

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
    write_lock: Arc<Mutex<()>>,
    stale: Arc<AtomicBool>,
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

impl Drop for AsyncSqlite {
    fn drop(&mut self) {
        // Close the command channel so the worker thread exits and drops its Connection.
        // We do not join in Drop so dropping outside close() never blocks an async worker.
        self.sender.take();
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

    pub fn new(inner: Connection, stale: Arc<AtomicBool>) -> Self {
        Self::new_with_shared(
            inner,
            stale,
            Arc::new(Mutex::new(())),
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub(crate) fn new_with_shared(
        inner: Connection,
        stale: Arc<AtomicBool>,
        write_lock: Arc<Mutex<()>>,
        idle_spin_claimed: Arc<AtomicBool>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<WorkerCommand>();
        let worker_stale = stale.clone();

        let worker = thread::Builder::new()
            .name("cdk-sqlite-conn".to_owned())
            .spawn(move || Self::worker_loop(inner, worker_stale, idle_spin_claimed, rx))
            .expect("failed to spawn sqlite connection worker thread");

        Self {
            sender: Some(tx),
            worker: Some(worker),
            write_lock,
            stale,
            #[cfg(test)]
            hooks: Arc::default(),
        }
    }

    fn worker_loop(
        conn: Connection,
        stale: Arc<AtomicBool>,
        idle_spin_claimed: Arc<AtomicBool>,
        rx: mpsc::Receiver<WorkerCommand>,
    ) {
        let mut state = ConnectionState {
            conn,
            write_guard: None,
        };
        let _panic_guard = PanicGuard(stale);

        loop {
            let cmd = match rx.try_recv() {
                Ok(cmd) => cmd,
                Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => {
                    // Spin while inside an open transaction (at most one writer holds
                    // `write_lock`), or allow at most ONE idle worker per pool to spin
                    // briefly for back-to-back handoffs without starving concurrent reads.
                    let in_tx = !state.conn.is_autocommit();
                    let claimed_idle = !in_tx
                        && idle_spin_claimed
                            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                            .is_ok();

                    let received = if in_tx || claimed_idle {
                        let window = if in_tx {
                            TX_SPIN_WINDOW
                        } else {
                            IDLE_SPIN_WINDOW
                        };
                        let deadline = Instant::now() + window;
                        let mut found = None;
                        loop {
                            for _ in 0..64 {
                                match rx.try_recv() {
                                    Ok(cmd) => {
                                        found = Some(Ok(cmd));
                                        break;
                                    }
                                    Err(TryRecvError::Disconnected) => {
                                        found = Some(Err(()));
                                        break;
                                    }
                                    Err(TryRecvError::Empty) => std::hint::spin_loop(),
                                }
                            }
                            if found.is_some() || Instant::now() >= deadline {
                                break;
                            }
                        }
                        if claimed_idle {
                            idle_spin_claimed.store(false, Ordering::Release);
                        }
                        found
                    } else {
                        None
                    };

                    match received {
                        Some(Ok(cmd)) => cmd,
                        Some(Err(())) => break,
                        None => match rx.recv() {
                            Ok(cmd) => cmd,
                            Err(_) => break,
                        },
                    }
                }
            };

            match cmd {
                WorkerCommand::Job(job) => job(&mut state),
                WorkerCommand::Drain(ack) => {
                    let _ = ack.send(());
                }
            }
        }
    }

    async fn run<T, F>(
        &self,
        statement: Statement,
        allow_stale: bool,
        operation: F,
    ) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&mut ConnectionState, Statement) -> Result<T, Error> + Send + 'static,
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

        let job: JobFn = Box::new(move |state: &mut ConnectionState| {
            let result = span.in_scope(move || {
                if !allow_stale && stale.load(Ordering::SeqCst) {
                    return Err(Error::Internal("Discarded SQLite connection".to_owned()));
                }
                #[cfg(test)]
                let sql = statement.clone().to_sql()?.0;
                #[cfg(test)]
                hooks.wait(&sql, tests::Phase::Before)?;
                let result = operation(state, statement);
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
        conn.run(query("COMMIT")?, false, move |state, statement| {
            let result = AsyncSqlite::run_stmt(&state.conn, statement, |stmt| stmt.raw_execute())
                .map(|_| ());
            if state.conn.is_autocommit() {
                state.write_guard = None;
            }
            result
        })
        .await
    }

    /// Begin a transaction
    async fn begin(conn: &mut AsyncSqlite) -> Result<(), Error> {
        // Serialize SQLite write transactions asynchronously in FIFO order before
        // issuing `BEGIN IMMEDIATE`, eliminating `SQLITE_BUSY` sleep storms across
        // pooled connections while leaving read queries concurrent.
        let write_guard = conn.write_lock.clone().lock_owned().await;
        conn.run(query("BEGIN IMMEDIATE")?, false, move |state, statement| {
            let result = AsyncSqlite::run_stmt(&state.conn, statement, |stmt| stmt.raw_execute())
                .map(|_| ());
            if result.is_ok() {
                state.write_guard = Some(write_guard);
            }
            result
        })
        .await
    }

    /// Consumes the transaction rolling back all changes
    async fn rollback(conn: &mut AsyncSqlite) -> Result<(), Error> {
        let stale = conn.stale.clone();
        conn.run(query("ROLLBACK")?, true, move |state, statement| {
            // A cancelled COMMIT may already have completed. Never issue a
            // later rollback against a different borrower's transaction.
            if state.conn.is_autocommit() {
                state.write_guard = None;
                return Ok(());
            }
            let result = AsyncSqlite::run_stmt(&state.conn, statement, |stmt| stmt.raw_execute())
                .map(|_| ());
            if state.conn.is_autocommit() {
                state.write_guard = None;
            }
            if result.is_err() || !state.conn.is_autocommit() {
                stale.store(true, Ordering::SeqCst);
            }
            result
        })
        .await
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
        self.run(statement, false, |state, statement| {
            Self::run_stmt(&state.conn, statement, |stmt| stmt.raw_execute())
        })
        .await
    }

    async fn fetch_one(&self, statement: Statement) -> Result<Option<Vec<Column>>, Error> {
        self.run(statement, false, |state, statement| {
            Self::run_stmt(&state.conn, statement, |stmt| {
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
        self.run(statement, false, |state, statement| {
            Self::run_stmt(&state.conn, statement, |stmt| {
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
        self.run(statement, false, |state, statement| {
            Self::run_stmt(&state.conn, statement, |stmt| {
                let mut rows = stmt.raw_query();
                rows.next()?
                    .map(|row| row.get(0usize).map(from_sqlite))
                    .transpose()
            })
        })
        .await
    }

    async fn batch(&self, statement: Statement) -> Result<(), Error> {
        self.run(statement, false, |state, mut statement| {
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
                run_db_operation_sync(&sql, || state.conn.execute_batch(&sql), to_sqlite_error)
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
