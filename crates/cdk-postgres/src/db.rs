use std::future::Future;

use cdk_common::database::Error;
use cdk_sql_common::run_db_operation;
use cdk_sql_common::stmt::{Column, Statement};
use cdk_sql_common::value::Value;
use deadpool_postgres::ClientWrapper;
use futures_util::{pin_mut, TryStreamExt};
use tokio_postgres::error::SqlState;
use tokio_postgres::{Error as PgError, Row, RowStream, Statement as PgStatement};

use crate::connection::{Scope, Session};
use crate::value::PgValue;

/// Raised instead of the bare driver error when a lost statement shows that the server dropped
/// this session's state, which includes the `search_path` the pool sets once at creation.
#[derive(Debug, thiserror::Error)]
#[error("PostgreSQL session state was lost: {0}")]
pub(crate) struct SessionStateLost(#[source] PgError);

fn to_pgsql_error(err: PgError) -> Error {
    if let Some(err) = err.as_db_error() {
        let code = err.code().to_owned();
        if code == SqlState::INTEGRITY_CONSTRAINT_VIOLATION || code == SqlState::UNIQUE_VIOLATION {
            return Error::Duplicate;
        }

        if code == SqlState::T_R_DEADLOCK_DETECTED {
            return Error::Locked;
        }
    }

    Error::Database(Box::new(err))
}

/// Reports the two errors that say the parsed handle is stale rather than the statement wrong:
/// a plan cached before a schema change, and a statement name the server no longer knows.
fn should_reparse(err: &PgError) -> bool {
    matches!(
        err.code(),
        Some(code)
            if *code == SqlState::FEATURE_NOT_SUPPORTED
                || *code == SqlState::INVALID_SQL_STATEMENT_NAME
    )
}

fn pg_values(values: &[Value]) -> Vec<PgValue<'_>> {
    values.iter().map(PgValue::from).collect()
}

/// Reuses the statement Deadpool already parsed on this connection when `cacheable`, which a
/// set placeholder rules out because it renders a different number of parameters per call.
///
/// The cache belongs to the pooled connection, so entries outlive a checkout. That is sound
/// only while the pool recycles with [`RecyclingMethod::Fast`]: a `DISCARD ALL` reset would
/// deallocate these server-side and leave every entry naming a statement that no longer exists.
///
/// [`RecyclingMethod::Fast`]: deadpool_postgres::RecyclingMethod::Fast
async fn prepare(conn: &ClientWrapper, sql: &str, cacheable: bool) -> Result<PgStatement, PgError> {
    if cacheable {
        conn.prepare_cached(sql).await
    } else {
        conn.prepare(sql).await
    }
}

/// Selects the pool's schema again, because whatever took the parsed statement can take the
/// session's `search_path` with it, and then the retry resolves an unqualified name in
/// `public` instead.
///
/// A connection that cannot be put back in its schema is reported as [`SessionStateLost`], so
/// it leaves the pool rather than serve later statements from the wrong schema.
async fn reselect_schema(conn: &ClientWrapper, schema: Option<&str>) -> Result<(), Error> {
    let Some(identifier) = schema else {
        return Ok(());
    };

    conn.batch_execute(&format!("SET search_path TO {identifier}"))
        .await
        .map_err(|err| Error::Database(Box::new(SessionStateLost(err))))
}

/// Runs `operation` against the parsed form of `sql`, recovering once from the errors that
/// show the cached statement no longer exists on the server.
///
/// Those errors mean the whole cache is suspect, not one entry: a `DISCARD ALL` or a pooler
/// that moved this session to another backend takes every statement at once, so a per-entry
/// eviction would fail again on the next statement. The same events reset `search_path`, so
/// the retry selects the pool's schema again before it parses.
///
/// PostgreSQL raises them before it executes, so the retry cannot duplicate a write. Inside a
/// transaction the first error has already aborted it, so there is nothing to retry into:
/// reporting [`SessionStateLost`] lets the caller drop the connection instead of returning a
/// session whose `search_path` may be gone too.
///
/// Only an error from `operation` earns that report. Parse analysis raises the same
/// `0A000` for a query that the server will never accept, so a failure of `prepare` is the
/// statement and not the session.
async fn with_statement<T, F, Fut>(
    conn: &ClientWrapper,
    session: Session<'_>,
    sql: &str,
    cacheable: bool,
    operation: F,
) -> Result<T, Error>
where
    T: Send,
    F: Fn(PgStatement) -> Fut + Send,
    Fut: Future<Output = Result<T, PgError>> + Send,
{
    run_db_operation(
        sql,
        async {
            let statement = prepare(conn, sql, cacheable)
                .await
                .map_err(to_pgsql_error)?;

            match operation(statement).await {
                Err(err) if should_reparse(&err) => {
                    conn.statement_cache.clear();
                    match session.scope {
                        Scope::Autocommit => {
                            reselect_schema(conn, session.schema).await?;

                            let statement = prepare(conn, sql, cacheable)
                                .await
                                .map_err(to_pgsql_error)?;

                            operation(statement).await.map_err(to_pgsql_error)
                        }
                        Scope::Transaction => Err(Error::Database(Box::new(SessionStateLost(err)))),
                    }
                }
                result => result.map_err(to_pgsql_error),
            }
        },
        |err| err,
    )
    .await
}

/// Multi-statement DDL invalidates the plans cached on this connection, so it starts over.
/// Clearing before awaiting `batch_execute` covers failures and mid-flight cancellation too,
/// because `DEALLOCATE` and autocommit DDL are not undone by a cleanup rollback and can leave
/// cached entries pointing at statements or plans the server no longer has.
///
/// This does not restore session-level pool settings such as `search_path`; callers must not
/// run session-resetting commands (like `DISCARD ALL` or `SET search_path`) through `batch`.
pub async fn pg_batch(conn: &ClientWrapper, statement: Statement) -> Result<(), Error> {
    let (sql, _placeholder_values) = statement.to_sql()?;
    conn.statement_cache.clear();

    run_db_operation(&sql, conn.batch_execute(&sql), to_pgsql_error).await
}

pub async fn pg_execute(
    conn: &ClientWrapper,
    session: Session<'_>,
    statement: Statement,
) -> Result<usize, Error> {
    let cacheable = statement.is_cacheable();
    let (sql, placeholder_values) = statement.to_sql()?;
    let values = &placeholder_values;

    with_statement(conn, session, &sql, cacheable, move |prepared| async move {
        conn.execute_raw(&prepared, pg_values(values))
            .await
            .map(|affected| affected as usize)
    })
    .await
}

/// Reads the first row and then drains the stream, because PostgreSQL can raise an error after
/// it sends rows and a dropped stream makes the driver discard that error with the rest of the
/// messages.
///
/// A stream that is already finished must not be polled again: the driver drops the response
/// channel at `ReadyForQuery`, so one more poll reports a closed connection.
async fn first_row(stream: RowStream) -> Result<Option<Row>, PgError> {
    pin_mut!(stream);

    let Some(first) = stream.try_next().await? else {
        return Ok(None);
    };
    while stream.try_next().await?.is_some() {}

    Ok(Some(first))
}

pub async fn pg_fetch_one(
    conn: &ClientWrapper,
    session: Session<'_>,
    statement: Statement,
) -> Result<Option<Vec<Column>>, Error> {
    let cacheable = statement.is_cacheable();
    let (sql, placeholder_values) = statement.to_sql()?;
    let values = &placeholder_values;

    with_statement(conn, session, &sql, cacheable, move |prepared| async move {
        let stream = conn.query_raw(&prepared, pg_values(values)).await?;

        first_row(stream)
            .await?
            .map(|row| {
                (0..row.len())
                    .map(|i| row.try_get::<_, PgValue>(i).map(|value| value.into()))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()
    })
    .await
}

pub async fn pg_fetch_all(
    conn: &ClientWrapper,
    session: Session<'_>,
    statement: Statement,
) -> Result<Vec<Vec<Column>>, Error> {
    let cacheable = statement.is_cacheable();
    let (sql, placeholder_values) = statement.to_sql()?;
    let values = &placeholder_values;

    with_statement(conn, session, &sql, cacheable, move |prepared| async move {
        let stream = conn.query_raw(&prepared, pg_values(values)).await?;

        pin_mut!(stream);

        let mut rows = vec![];
        while let Some(row) = stream.try_next().await? {
            rows.push(
                (0..row.len())
                    .map(|i| row.try_get::<_, PgValue>(i).map(|value| value.into()))
                    .collect::<Result<Vec<_>, _>>()?,
            );
        }

        Ok(rows)
    })
    .await
}

pub async fn pg_pluck(
    conn: &ClientWrapper,
    session: Session<'_>,
    statement: Statement,
) -> Result<Option<Column>, Error> {
    let cacheable = statement.is_cacheable();
    let (sql, placeholder_values) = statement.to_sql()?;
    let values = &placeholder_values;

    with_statement(conn, session, &sql, cacheable, move |prepared| async move {
        let stream = conn.query_raw(&prepared, pg_values(values)).await?;

        first_row(stream)
            .await?
            .map(|row| row.try_get::<_, PgValue>(0).map(|value| value.into()))
            .transpose()
    })
    .await
}
