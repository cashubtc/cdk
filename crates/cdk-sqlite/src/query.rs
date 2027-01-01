//! Blocking SQLite query execution, called only on blocking workers.

use cdk_common::database::Error;
use cdk_sql_common::run_db_operation_sync;
use cdk_sql_common::stmt::{Column, SqlPart, Statement};
use sqlite_thin::{ffi, CachedStatement, Connection, Error as SqliteError, ErrorCode};

use crate::common::{from_sqlite, to_sqlite};

fn run_stmt<T, F>(conn: &Connection, statement: Statement, operation: F) -> Result<T, Error>
where
    F: FnOnce(&mut CachedStatement<'_>) -> Result<T, SqliteError>,
{
    let (sql, mut stmt) = get_stmt(conn, statement)?;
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

#[inline(always)]
fn to_sqlite_error(err: SqliteError) -> Error {
    tracing::error!("Failed query with error {:?}", err);
    if let sqlite_thin::Error::SqliteFailure(
        sqlite_thin::SqliteError {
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

/// Construct the database error SQLite returns when a busy wait expires.
pub(crate) fn sqlite_busy() -> Error {
    to_sqlite_error(SqliteError::SqliteFailure(
        sqlite_thin::SqliteError::new(ffi::SQLITE_BUSY),
        None,
    ))
}

pub(crate) fn execute(conn: &Connection, statement: Statement) -> Result<usize, Error> {
    run_stmt(conn, statement, |stmt| stmt.raw_execute())
}

pub(crate) fn fetch_one(
    conn: &Connection,
    statement: Statement,
) -> Result<Option<Vec<Column>>, Error> {
    run_stmt(conn, statement, |stmt| {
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
}

pub(crate) fn fetch_all(
    conn: &Connection,
    statement: Statement,
) -> Result<Vec<Vec<Column>>, Error> {
    run_stmt(conn, statement, |stmt| {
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
}

pub(crate) fn pluck(conn: &Connection, statement: Statement) -> Result<Option<Column>, Error> {
    run_stmt(conn, statement, |stmt| {
        let mut rows = stmt.raw_query();
        rows.next()?
            .map(|row| row.get(0usize).map(from_sqlite))
            .transpose()
    })
}

/// Run SQL without parameters, such as `BEGIN` and `COMMIT`, with the same slow
/// query and error logging as prepared statements.
pub(crate) fn execute_raw(conn: &Connection, sql: &str) -> Result<(), Error> {
    run_db_operation_sync(sql, || conn.execute_batch(sql), to_sqlite_error)
}

pub(crate) fn batch(conn: &Connection, mut statement: Statement) -> Result<(), Error> {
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
        execute_raw(conn, &sql)
    } else {
        Err(Error::Internal("Expected raw SQL batch".to_owned()))
    }
}
