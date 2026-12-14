//! Simple SQLite
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use cdk_common::database::Error;
use cdk_sql_common::database::{DatabaseConnector, DatabaseExecutor, DatabaseTransaction};
use cdk_sql_common::run_db_operation_sync;
use cdk_sql_common::stmt::{Column, SqlPart, Statement};
use rusqlite::{ffi, CachedStatement, Connection, Error as SqliteError, ErrorCode};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::common::{from_sqlite, to_sqlite};

/// Async Sqlite wrapper
#[derive(Debug)]
pub struct AsyncSqlite {
    inner: Mutex<Connection>,
    write_gate: Arc<Mutex<()>>,
    transaction_guard: Option<OwnedMutexGuard<()>>,
    stale: Arc<AtomicBool>,
}

impl AsyncSqlite {
    pub fn new(inner: Connection, write_gate: Arc<Mutex<()>>, stale: Arc<AtomicBool>) -> Self {
        Self {
            inner: inner.into(),
            write_gate,
            transaction_guard: None,
            stale,
        }
    }

    fn mark_stale(&self) {
        self.stale.store(true, Ordering::SeqCst);
    }

    fn get_stmt<'a>(
        &self,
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

    async fn execute_without_write_gate(&self, statement: Statement) -> Result<usize, Error> {
        let conn = self.inner.lock().await;

        let (sql, mut stmt) = self
            .get_stmt(&conn, statement)
            .map_err(|e| Error::Database(Box::new(e)))?;

        run_db_operation_sync(&sql, || stmt.raw_execute(), to_sqlite_error)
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
        if matches!(code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) {
            Error::Locked
        } else if code == ErrorCode::ConstraintViolation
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
        let sqlite = conn.inner.get_mut();
        let result =
            run_db_operation_sync("COMMIT", || sqlite.execute_batch("COMMIT"), to_sqlite_error);
        if result.is_ok() || sqlite.is_autocommit() {
            conn.transaction_guard.take();
        }
        result
    }

    /// Begin a transaction
    async fn begin(conn: &mut AsyncSqlite) -> Result<(), Error> {
        let guard = Arc::clone(&conn.write_gate).lock_owned().await;
        let sqlite = conn.inner.get_mut();
        run_db_operation_sync(
            "BEGIN IMMEDIATE",
            || sqlite.execute_batch("BEGIN IMMEDIATE"),
            to_sqlite_error,
        )?;
        conn.transaction_guard = Some(guard);
        Ok(())
    }

    /// Consumes the transaction rolling back all changes
    async fn rollback(conn: &mut AsyncSqlite) -> Result<(), Error> {
        let sqlite = conn.inner.get_mut();
        if sqlite.is_autocommit() {
            conn.transaction_guard.take();
            return Ok(());
        }

        let result = run_db_operation_sync(
            "ROLLBACK",
            || sqlite.execute_batch("ROLLBACK"),
            to_sqlite_error,
        );
        if result.is_ok() || sqlite.is_autocommit() {
            conn.transaction_guard.take();
        } else {
            conn.mark_stale();
            conn.transaction_guard.take();
        }
        result
    }

    fn rollback_on_drop(conn: &mut AsyncSqlite) -> Result<bool, Error> {
        if conn.transaction_guard.is_none() {
            return Ok(true);
        }

        let sqlite = conn.inner.get_mut();
        if sqlite.is_autocommit() {
            conn.transaction_guard.take();
            return Ok(true);
        }

        let result = run_db_operation_sync(
            "ROLLBACK",
            || sqlite.execute_batch("ROLLBACK"),
            to_sqlite_error,
        );
        if result.is_ok() || sqlite.is_autocommit() {
            conn.transaction_guard.take();
            return Ok(true);
        }

        conn.mark_stale();
        conn.transaction_guard.take();
        Ok(true)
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
        let _write_guard = match self.transaction_guard.is_some() {
            true => None,
            false => Some(self.write_gate.lock().await),
        };
        self.execute_without_write_gate(statement).await
    }

    async fn fetch_one(&self, statement: Statement) -> Result<Option<Vec<Column>>, Error> {
        let conn = self.inner.lock().await;
        let (sql, mut stmt) = self
            .get_stmt(&conn, statement)
            .map_err(|e| Error::Database(Box::new(e)))?;

        run_db_operation_sync(
            &sql,
            || {
                let columns = stmt.column_count();

                let mut rows = stmt.raw_query();
                rows.next()?
                    .map(|row| {
                        (0..columns)
                            .map(|i| row.get_ref(i).map(from_sqlite))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .transpose()
            },
            to_sqlite_error,
        )
    }

    async fn fetch_all(&self, statement: Statement) -> Result<Vec<Vec<Column>>, Error> {
        let conn = self.inner.lock().await;
        let (sql, mut stmt) = self
            .get_stmt(&conn, statement)
            .map_err(|e| Error::Database(Box::new(e)))?;

        let columns = stmt.column_count();

        run_db_operation_sync(
            &sql,
            || {
                let mut rows = stmt.raw_query();
                let mut results = vec![];

                while let Some(row) = rows.next()? {
                    results.push(
                        (0..columns)
                            .map(|i| row.get_ref(i).map(from_sqlite))
                            .collect::<Result<Vec<_>, _>>()?,
                    )
                }

                Ok(results)
            },
            to_sqlite_error,
        )
    }

    async fn pluck(&self, statement: Statement) -> Result<Option<Column>, Error> {
        let conn = self.inner.lock().await;
        let (sql, mut stmt) = self
            .get_stmt(&conn, statement)
            .map_err(|e| Error::Database(Box::new(e)))?;

        run_db_operation_sync(
            &sql,
            || {
                let mut rows = stmt.raw_query();
                rows.next()?
                    .map(|row| row.get_ref(0usize).map(from_sqlite))
                    .transpose()
            },
            to_sqlite_error,
        )
    }

    async fn batch(&self, mut statement: Statement) -> Result<(), Error> {
        let sql = {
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
                sql
            } else {
                unreachable!()
            }
        };
        let _write_guard = match self.transaction_guard.is_some() {
            true => None,
            false => Some(self.write_gate.lock().await),
        };
        let conn = self.inner.lock().await;

        run_db_operation_sync(&sql, || conn.execute_batch(&sql), to_sqlite_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_contention_errors_are_typed_as_locked() {
        for code in [ffi::SQLITE_BUSY, ffi::SQLITE_LOCKED] {
            let error = SqliteError::SqliteFailure(ffi::Error::new(code), None);
            assert!(matches!(to_sqlite_error(error), Error::Locked));
        }
    }

    #[test]
    fn sqlite_non_contention_error_remains_database_error() {
        let error = SqliteError::SqliteFailure(ffi::Error::new(ffi::SQLITE_IOERR), None);
        assert!(matches!(to_sqlite_error(error), Error::Database(_)));
    }

    #[tokio::test]
    async fn rollback_after_autocommit_releases_write_gate() {
        let write_gate = Arc::new(Mutex::new(()));
        let stale = Arc::new(AtomicBool::new(false));
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        let mut async_conn = AsyncSqlite::new(conn, Arc::clone(&write_gate), stale);

        SQLiteTransactionHandler::begin(&mut async_conn)
            .await
            .expect("begin succeeds");
        // Simulate SQLite auto-rollback leaving the connection in autocommit mode.
        async_conn
            .inner
            .get_mut()
            .execute_batch("ROLLBACK")
            .expect("raw rollback");

        SQLiteTransactionHandler::rollback(&mut async_conn)
            .await
            .expect("rollback releases guard cleanly");

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            SQLiteTransactionHandler::begin(&mut async_conn),
        )
        .await
        .expect("begin should not deadlock")
        .expect("subsequent begin succeeds");
        SQLiteTransactionHandler::rollback(&mut async_conn)
            .await
            .expect("cleanup rollback");
    }

    #[tokio::test]
    async fn rollback_on_drop_after_autocommit_releases_write_gate() {
        let write_gate = Arc::new(Mutex::new(()));
        let stale = Arc::new(AtomicBool::new(false));
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        let mut async_conn = AsyncSqlite::new(conn, Arc::clone(&write_gate), stale);

        SQLiteTransactionHandler::begin(&mut async_conn)
            .await
            .expect("begin succeeds");
        async_conn
            .inner
            .get_mut()
            .execute_batch("ROLLBACK")
            .expect("raw rollback");

        assert!(SQLiteTransactionHandler::rollback_on_drop(&mut async_conn)
            .expect("rollback_on_drop succeeds"));
        assert!(write_gate.try_lock().is_ok());
    }

    #[tokio::test]
    async fn cancelled_begin_does_not_leak_write_gate() {
        let write_gate = Arc::new(Mutex::new(()));
        let stale = Arc::new(AtomicBool::new(false));
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        let mut async_conn = AsyncSqlite::new(conn, Arc::clone(&write_gate), stale);

        let held_guard = Arc::clone(&write_gate).lock_owned().await;
        {
            let begin_fut = SQLiteTransactionHandler::begin(&mut async_conn);
            tokio::pin!(begin_fut);
            // Poll once while write_gate is held, then drop to simulate cancellation.
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            assert!(std::future::Future::poll(begin_fut.as_mut(), &mut cx).is_pending());
        }
        drop(held_guard);

        assert!(async_conn.transaction_guard.is_none());
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            SQLiteTransactionHandler::begin(&mut async_conn),
        )
        .await
        .expect("begin should not deadlock")
        .expect("begin succeeds after cancellation");
        SQLiteTransactionHandler::rollback(&mut async_conn)
            .await
            .expect("cleanup rollback");
    }
}
