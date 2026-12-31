use std::sync::Arc;

use cdk_sql_common::database::SqlBackend;
use cdk_sql_common::stmt::query;
use cdk_sql_common::value::Value;
use futures_util::poll;

use super::*;
use crate::{PgConfig, PostgresBackend};

fn url() -> String {
    std::env::var("CDK_MINTD_DATABASE_URL")
        .or_else(|_| std::env::var("PG_DB_URL"))
        .unwrap_or_else(|_| {
            "host=localhost user=cdk_user password=cdk_password dbname=cdk_mint port=5432"
                .to_owned()
        })
}

fn backend(schema: Option<String>, capacity: usize) -> PostgresBackend {
    let mut config = PgConfig::new(&url(), None, Some(capacity), Some(10));
    config.schema = schema;
    PostgresBackend::new(config).unwrap()
}

fn backend_without_schema() -> PostgresBackend {
    backend(None, 2)
}

async fn database_in(schema: &str) -> PostgresBackend {
    let backend = backend(Some(schema.to_owned()), 1);
    let tx = backend.begin_migration().await.unwrap();
    tx.batch(query("CREATE TABLE test (id BIGINT PRIMARY KEY)").unwrap())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    backend
}

async fn database() -> PostgresBackend {
    database_in(&format!("pool_{}", uuid::Uuid::new_v4().simple())).await
}

async fn count_from(conn: &PostgresConnection) -> i64 {
    match conn
        .pluck(query("SELECT COUNT(*) FROM test").unwrap())
        .await
        .unwrap()
    {
        Some(Value::Integer(n)) => n,
        other => panic!("unexpected count: {other:?}"),
    }
}

async fn count(backend: &PostgresBackend) -> i64 {
    count_from(&backend.acquire().await.unwrap()).await
}

#[cfg(feature = "prometheus")]
fn cleanup_count(reason: &str) -> f64 {
    cdk_prometheus::METRICS
        .registry()
        .gather()
        .iter()
        .filter(|family| family.name() == "cdk_db_connections_discarded_total")
        .flat_map(|family| family.get_metric())
        .filter(|metric| {
            metric
                .get_label()
                .iter()
                .any(|label| label.name() == "reason" && label.value() == reason)
        })
        .map(|metric| metric.get_counter().value())
        .sum()
}

#[tokio::test]
async fn failed_initial_connection_is_reported_by_constructor() {
    let config = PgConfig::new(
        "host=127.0.0.1 port=1 user=invalid dbname=invalid",
        None,
        Some(1),
        Some(1),
    );
    let backend = PostgresBackend::new(config.clone()).unwrap();
    for _ in 0..2 {
        assert!(backend.acquire().await.is_err());
        assert_eq!(backend.pool().status().size, 0);
    }
    #[cfg(feature = "mint")]
    assert!(crate::MintPgDatabase::new(config).await.is_err());
}

#[tokio::test]
async fn commit_rollback_drop_and_query_error_are_isolated() {
    let backend = database().await;
    for finish in 0_i64..4 {
        let tx = backend.begin_transaction().await.unwrap();
        tx.execute(
            query("INSERT INTO test VALUES (:id)")
                .unwrap()
                .bind("id", finish),
        )
        .await
        .unwrap();
        match finish {
            0 => tx.commit().await.unwrap(),
            1 => tx.rollback().await.unwrap(),
            2 => drop(tx),
            _ => {
                assert!(tx
                    .execute(query("INSERT INTO test VALUES (0)").unwrap())
                    .await
                    .is_err());
                tx.rollback().await.unwrap();
            }
        }
        assert_eq!(count(&backend).await, 1);
    }
}

#[tokio::test]
async fn a_commit_after_a_failed_statement_reports_the_aborted_transaction() {
    let backend = database().await;
    let tx = backend.begin_transaction().await.unwrap();
    tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .expect_err("the second insert violates the primary key");

    let err = tx
        .commit()
        .await
        .expect_err("PostgreSQL answers this commit with the ROLLBACK command tag");
    assert!(
        matches!(&err, Error::Database(err) if matches!(
            err.downcast_ref::<ConnectionError>(),
            Some(ConnectionError::TransactionAborted(_))
        )),
        "{err:?}"
    );
    assert_eq!(
        backend.pool().status().size,
        1,
        "a rejected commit rolls the transaction back in place, so its connection stays pooled"
    );
    assert_eq!(count(&backend).await, 0);
}

#[tokio::test]
async fn an_autocommit_error_does_not_abort_a_later_transaction() {
    // One connection serves both, so a flag that ignored the scope would make
    // the second commit fail on the first statement's error.
    let backend = database().await;
    let conn = backend.acquire().await.unwrap();
    conn.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    conn.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .expect_err("the second insert violates the primary key");
    drop(conn);

    let tx = backend.begin_transaction().await.unwrap();
    tx.execute(query("INSERT INTO test VALUES (2)").unwrap())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(count(&backend).await, 2);
}

/// Returns one row and then fails, because `generate_series` counts down through zero.
const ROW_THEN_ERROR: &str = "SELECT 1::bigint / i FROM generate_series(1, 0, -1) AS i";

#[tokio::test]
async fn a_fetch_one_error_after_the_first_row_aborts_the_transaction() {
    let backend = database().await;
    let tx = backend.begin_transaction().await.unwrap();
    tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    tx.fetch_one(query(ROW_THEN_ERROR).unwrap())
        .await
        .expect_err("the error arrives after the row, and dropping the stream would lose it");

    let err = tx
        .commit()
        .await
        .expect_err("the server aborted the transaction on that error");
    assert!(
        matches!(&err, Error::Database(err) if matches!(
            err.downcast_ref::<ConnectionError>(),
            Some(ConnectionError::TransactionAborted(_))
        )),
        "{err:?}"
    );
    assert_eq!(count(&backend).await, 0);
}

#[tokio::test]
async fn a_pluck_error_after_the_first_row_aborts_the_transaction() {
    let backend = database().await;
    let tx = backend.begin_transaction().await.unwrap();
    tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    tx.pluck(query(ROW_THEN_ERROR).unwrap())
        .await
        .expect_err("the error arrives after the row, and dropping the stream would lose it");

    let err = tx
        .commit()
        .await
        .expect_err("the server aborted the transaction on that error");
    assert!(
        matches!(&err, Error::Database(err) if matches!(
            err.downcast_ref::<ConnectionError>(),
            Some(ConnectionError::TransactionAborted(_))
        )),
        "{err:?}"
    );
    assert_eq!(count(&backend).await, 0);
}

#[tokio::test]
async fn a_read_of_no_rows_leaves_the_connection_usable() {
    let backend = database().await;
    let conn = backend.acquire().await.unwrap();
    assert_eq!(
        conn.fetch_one(query("SELECT id FROM test").unwrap())
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        conn.pluck(query("SELECT id FROM test").unwrap())
            .await
            .unwrap(),
        None,
        "a finished stream that is polled once more reports a closed connection"
    );
    assert_eq!(count_from(&conn).await, 0);
}

#[tokio::test]
async fn cancelled_begin_commit_rollback_never_release_an_open_transaction() {
    let backend = database().await;
    let conn = backend.acquire().await.unwrap();
    let mut begin = Box::pin(conn.begin_transaction());
    assert!(poll!(&mut begin).is_pending());
    drop(begin);
    assert_eq!(count(&backend).await, 0);
    for commit in [false, true] {
        let tx = backend.begin_transaction().await.unwrap();
        tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
            .await
            .unwrap();
        let mut finish = if commit { tx.commit() } else { tx.rollback() };
        assert!(poll!(&mut finish).is_pending());
        drop(finish);
        // A cancelled COMMIT has an uncertain outcome. Either is acceptable;
        // the next borrower must always see a finalized transaction.
        let conn = backend.acquire().await.unwrap();
        let raw = conn.lease.lock().await;
        let messages = raw
            .as_ref()
            .unwrap()
            .client()
            .simple_query(
                "SELECT xact_start = query_start FROM pg_stat_activity \
                 WHERE pid = pg_backend_pid()",
            )
            .await
            .unwrap();
        let row = messages
            .iter()
            .find_map(|message| match message {
                tokio_postgres::SimpleQueryMessage::Row(row) => Some(row),
                _ => None,
            })
            .expect("expected row");
        assert_eq!(
            row.get(0),
            Some("t"),
            "next borrower inherited an open transaction"
        );
        drop(raw);
        let n = count_from(&conn).await;
        assert!(n == 0 || (commit && n == 1));
    }
}

#[tokio::test]
async fn cancelled_acquisition_preserves_capacity() {
    let backend = database().await;
    let held = backend.acquire().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(10), backend.acquire())
            .await
            .is_err()
    );
    drop(held);
    assert_eq!(count(&backend).await, 0);
}

#[tokio::test]
async fn cancelled_blocked_query_keeps_checkout_until_rollback() {
    cancelled_blocked_query(false).await;
}

#[tokio::test]
async fn cleanup_timeout_discards_connection_before_recovery() {
    cancelled_blocked_query(true).await;
}

async fn cancelled_blocked_query(expire_cleanup: bool) {
    #[cfg(feature = "prometheus")]
    let timeouts = cleanup_count("timeout");
    let backend = database().await;
    let control_backend = backend_without_schema();
    let control = control_backend.pool().get().await.unwrap();
    let key = uuid::Uuid::new_v4().as_u128() as i64;
    control.batch_execute("BEGIN").await.unwrap();
    control
        .query_one("SELECT pg_advisory_xact_lock($1)", &[&key])
        .await
        .unwrap();
    let tx = Arc::new(backend.begin_transaction().await.unwrap());
    if expire_cleanup {
        tx.0.lease.lock().await.as_mut().unwrap().timeout = Duration::from_millis(100);
    }
    tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    let task = tokio::spawn({
        let tx = tx.clone();
        async move {
            tx.0.run(Scope::Transaction, move |c, _scope| {
                Box::pin(async move {
                    c.query_one("SELECT pg_advisory_xact_lock($1)", &[&key])
                        .await
                        .map_err(database_error)?;
                    Ok(())
                })
            })
            .await
        }
    });
    // Observe the actual lock wait, rather than assuming the query was sent.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = control
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' \
                     AND NOT granted AND objid = ($1::bigint & 4294967295)::oid)",
                    &[&key],
                )
                .await
                .unwrap()
                .get(0);
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    // The only connection stays checked out while its rollback is pending.
    assert!(
        tokio::time::timeout(Duration::from_millis(30), backend.acquire())
            .await
            .is_err()
    );
    if expire_cleanup {
        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.pool().status().size != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cleanup must remove the connection by its deadline");
        #[cfg(feature = "prometheus")]
        assert_eq!(cleanup_count("timeout"), timeouts + 1.0);
    }
    control.batch_execute("ROLLBACK").await.unwrap();
    assert_eq!(count(&backend).await, 0);
    assert!(tx
        .execute(query("INSERT INTO test VALUES (2)").unwrap())
        .await
        .is_err());
}

#[tokio::test]
async fn terminated_transaction_and_idle_connection_recover_without_replaying_writes() {
    #[cfg(feature = "prometheus")]
    let failures = cleanup_count("rollback_error");
    let backend = database().await;
    let control_backend = backend_without_schema();
    let control = control_backend.pool().get().await.unwrap();
    let tx = backend.begin_transaction().await.unwrap();
    tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    let pid = tx
        .pluck(query("SELECT pg_backend_pid()").unwrap())
        .await
        .unwrap()
        .unwrap();
    let Value::Integer(pid) = pid else {
        panic!("invalid PID")
    };
    control
        .query_one("SELECT pg_terminate_backend($1)", &[&(pid as i32)])
        .await
        .unwrap();
    assert!(tx.commit().await.is_err());
    assert_eq!(count(&backend).await, 0);
    #[cfg(feature = "prometheus")]
    assert_eq!(cleanup_count("rollback_error"), failures + 1.0);

    // An idle connection whose server process ends is not handed out again.
    let object = backend.pool().get().await.unwrap();
    let pid: i32 = object
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    control
        .query_one("SELECT pg_terminate_backend($1)", &[&pid])
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !object.is_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("terminated connection closes");
    drop(object);
    assert_eq!(count(&backend).await, 0);
}

#[tokio::test]
async fn schema_isolation_includes_quoted_identifiers_and_failed_migration() {
    let a = backend(Some(format!("a,\"{}", uuid::Uuid::new_v4().simple())), 2);
    let b = backend(Some(format!("b_{}", uuid::Uuid::new_v4().simple())), 2);
    for (backend, value) in [(&a, 11_i64), (&b, 22_i64)] {
        let tx = backend.begin_migration().await.unwrap();
        tx.batch(query("CREATE TABLE test (id BIGINT PRIMARY KEY)").unwrap())
            .await
            .unwrap();
        assert!(tx.batch(query("SELECT 1 / 0").unwrap()).await.is_err());
        drop(tx); // A failed migration must roll back its DDL before the next startup.
        let tx = backend.begin_migration().await.unwrap();
        tx.batch(query("CREATE TABLE test (id BIGINT PRIMARY KEY)").unwrap())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let conn = backend.acquire().await.unwrap();
        conn.execute(
            query("INSERT INTO test VALUES (:id)")
                .unwrap()
                .bind("id", value),
        )
        .await
        .unwrap();
    }
    for _ in 0..6 {
        for (backend, value) in [(&a, 11_i64), (&b, 22_i64)] {
            let conn = backend.acquire().await.unwrap();
            assert!(conn
                .execute(query("INSERT INTO test SELECT id FROM test").unwrap())
                .await
                .is_err());
            conn.batch(query("UPDATE test SET id = id; SELECT id FROM test").unwrap())
                .await
                .unwrap();
            assert_eq!(
                conn.pluck(query("SELECT id FROM test").unwrap())
                    .await
                    .unwrap(),
                Some(Value::Integer(value))
            );
            drop(conn);
            let tx = backend.begin_transaction().await.unwrap();
            assert_eq!(
                tx.pluck(query("SELECT id FROM test").unwrap())
                    .await
                    .unwrap(),
                Some(Value::Integer(value))
            );
            tx.commit().await.unwrap();
        }
    }
}

#[test]
fn runtime_shutdown_disposes_unfinished_transaction() {
    for queued_cleanup in [false, true] {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (backend, tx) = runtime.block_on(async {
            let backend = database().await;
            let tx = backend.begin_transaction().await.unwrap();
            (backend, tx)
        });
        if queued_cleanup {
            runtime.block_on(async {
                drop(tx);
            });
            drop(runtime);
        } else {
            drop(runtime);
            drop(tx);
        }
        assert_eq!(backend.pool().status().size, 0);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert_eq!(runtime.block_on(count(&backend)), 0);
    }
}

#[tokio::test]
async fn close_waits_for_dirty_drop_rollback_and_rejects_new_checkouts() {
    let backend = database().await;
    let control_backend = backend_without_schema();
    let control = control_backend.pool().get().await.unwrap();
    let key = uuid::Uuid::new_v4().as_u128() as i64;
    control.batch_execute("BEGIN").await.unwrap();
    control
        .query_one("SELECT pg_advisory_xact_lock($1)", &[&key])
        .await
        .unwrap();

    let tx = Arc::new(backend.begin_transaction().await.unwrap());
    tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    let blocked = tokio::spawn({
        let tx = tx.clone();
        async move {
            tx.0.run(Scope::Transaction, move |c, _scope| {
                Box::pin(async move {
                    c.query_one("SELECT pg_advisory_xact_lock($1)", &[&key])
                        .await
                        .map_err(database_error)?;
                    Ok(())
                })
            })
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = control
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' \
                     AND NOT granted AND objid = ($1::bigint & 4294967295)::oid)",
                    &[&key],
                )
                .await
                .unwrap()
                .get(0);
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    blocked.abort();
    assert!(blocked.await.unwrap_err().is_cancelled());
    drop(tx);

    let mut closing = Box::pin(backend.close());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut closing)
            .await
            .is_err(),
        "close must wait for asynchronous rollback cleanup"
    );
    assert!(backend.acquire().await.is_err());

    control.batch_execute("ROLLBACK").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), closing)
        .await
        .expect("close finished after rollback")
        .unwrap();
    assert_eq!(backend.pool().status().size, 0);
    assert!(backend.acquire().await.is_err());
}

/// The literal is unique to one test, so counting the statements that carry it
/// cannot match a statement another test left on the same connection.
fn probe(literal: &str) -> Statement {
    query(&format!("SELECT :probe WHERE '{literal}' = '{literal}'"))
        .unwrap()
        .bind("probe", "probe")
}

async fn cached_statements_like(conn: &PostgresConnection, pattern: &str) -> i64 {
    match conn
        .pluck(
            query(
                "SELECT count(*) FROM pg_prepared_statements
                 WHERE statement LIKE :pattern AND from_sql = false",
            )
            .unwrap()
            .bind("pattern", pattern),
        )
        .await
        .unwrap()
    {
        Some(Value::Integer(n)) => n,
        other => panic!("unexpected count: {other:?}"),
    }
}

#[tokio::test]
async fn repeated_statement_is_parsed_once() {
    let backend = backend_without_schema();
    let conn = backend.acquire().await.unwrap();

    for _ in 0..3 {
        conn.fetch_one(probe("reuse_probe")).await.unwrap();
    }

    assert_eq!(
        cached_statements_like(&conn, "%reuse_probe%").await,
        1,
        "three executions must leave one parsed statement on the connection"
    );
}

#[tokio::test]
async fn cached_statement_outlives_a_rolled_back_transaction() {
    let backend = backend(None, 1);

    let tx = backend
        .acquire()
        .await
        .unwrap()
        .begin_transaction()
        .await
        .unwrap();
    tx.fetch_one(probe("rollback_probe")).await.unwrap();
    tx.rollback().await.unwrap();

    // The pool holds one connection, so this checkout is the same session.
    let conn = backend.acquire().await.unwrap();
    conn.fetch_one(probe("rollback_probe"))
        .await
        .expect("statement first parsed inside a rolled back transaction stays usable");

    assert_eq!(
        cached_statements_like(&conn, "%rollback_probe%").await,
        1,
        "a rollback must not deallocate the statement it parsed"
    );
}

/// `DEALLOCATE` is not transactional, so the implicit transaction around a multi-statement
/// batch does not give the statements back when a later statement fails. The pool holds one
/// connection, so the transaction below gets the session the batch emptied, and a transaction
/// cannot re-parse.
#[tokio::test]
async fn a_failed_batch_clears_the_statement_cache() {
    let backend = backend(None, 1);
    let conn = backend.acquire().await.unwrap();

    conn.fetch_one(probe("failed_batch_probe")).await.unwrap();
    conn.batch(query("DEALLOCATE ALL; SELECT 1 / 0").unwrap())
        .await
        .expect_err("the division by zero fails after DEALLOCATE ALL has run");
    assert_eq!(
        cached_statements_like(&conn, "%failed_batch_probe%").await,
        0,
        "the first statement of the batch ran, so the server kept nothing to re-use"
    );

    drop(conn);
    let tx = backend
        .acquire()
        .await
        .unwrap()
        .begin_transaction()
        .await
        .unwrap();
    tx.fetch_one(probe("failed_batch_probe"))
        .await
        .expect("a failed batch must not leave an entry that names a lost statement");
    tx.rollback().await.unwrap();
}

/// Cancelling a batch mid-flight skips everything after `batch_execute().await`, while
/// `Lease::drop` still rolls back and returns the connection to the pool once the server
/// finishes the enqueued `SimpleQuery`. Clearing the statement cache before awaiting ensures
/// non-transactional statements like `DEALLOCATE ALL` cannot leave stale handles behind.
#[tokio::test]
async fn a_cancelled_batch_clears_the_statement_cache() {
    let backend = backend(None, 1);
    let conn = backend.acquire().await.unwrap();

    conn.fetch_one(probe("cancelled_batch_probe"))
        .await
        .unwrap();

    let mut batch = Box::pin(conn.batch(query("DEALLOCATE ALL").unwrap()));
    assert!(poll!(&mut batch).is_pending());
    drop(batch);
    drop(conn);

    // Capacity is 1, so this checkout gets the same connection once cleanup finishes.
    let conn = backend.acquire().await.unwrap();
    assert_eq!(
        cached_statements_like(&conn, "%cancelled_batch_probe%").await,
        0,
        "the cancelled batch's DEALLOCATE ALL ran on the server"
    );

    let tx = conn.begin_transaction().await.unwrap();
    tx.fetch_one(probe("cancelled_batch_probe"))
        .await
        .expect("a cancelled batch must not leave an entry that names a lost statement");
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn variable_arity_statement_is_not_cached() {
    let backend = backend_without_schema();
    let conn = backend.acquire().await.unwrap();

    for arity in 2..=3_i64 {
        conn.pluck(
            query(
                "SELECT count(*) FROM unnest(ARRAY[:ids]::BIGINT[]) AS t(id)
                 WHERE 'arity_probe' = 'arity_probe'",
            )
            .unwrap()
            .bind_vec("ids", (1..=arity).collect::<Vec<_>>())
            .unwrap(),
        )
        .await
        .unwrap();
    }

    assert_eq!(
        cached_statements_like(&conn, "%arity_probe%").await,
        0,
        "a set placeholder renders different SQL per call and must not be cached"
    );
}

#[tokio::test]
async fn one_element_set_statement_is_cached() {
    let backend = backend_without_schema();
    let conn = backend.acquire().await.unwrap();

    for id in 1..=3_i64 {
        conn.pluck(
            query(
                "SELECT count(*) FROM unnest(ARRAY[:ids]::BIGINT[]) AS t(id)
                 WHERE 'single_arity_probe' = 'single_arity_probe'",
            )
            .unwrap()
            .bind_vec("ids", vec![id])
            .unwrap(),
        )
        .await
        .unwrap();
    }

    assert_eq!(
        cached_statements_like(&conn, "%single_arity_probe%").await,
        1,
        "one id renders the same SQL as a scalar bind, so the statement is parsed once"
    );
}

#[tokio::test]
async fn positional_statement_is_not_cached() {
    let backend = backend_without_schema();
    let conn = backend.acquire().await.unwrap();

    for value in 1..=3_i64 {
        conn.pluck(Statement::from_positional(
            "SELECT $1::BIGINT WHERE 'positional_probe' = 'positional_probe'".to_owned(),
            vec![Value::from(value)],
        ))
        .await
        .unwrap();
    }

    assert_eq!(
        cached_statements_like(&conn, "%positional_probe%").await,
        0,
        "positional SQL is built per call and must not be cached"
    );
}

/// Resets the whole session, which is what an administrator or a pooler sends between
/// clients: the statements go, and `search_path` goes back to the server default.
async fn discard_all(conn: &PostgresConnection) {
    conn.run(Scope::Autocommit, move |c, _session| {
        Box::pin(async move { c.batch_execute("DISCARD ALL").await.map_err(database_error) })
    })
    .await
    .expect("DISCARD ALL is allowed outside a transaction block");
}

/// Drops the server-side statements without touching the cache that names them,
/// which is what a pooler switching backends does to a checkout.
async fn deallocate_all(conn: &PostgresConnection, scope: Scope) {
    conn.run(scope, move |c, _scope| {
        Box::pin(async move {
            c.batch_execute("DEALLOCATE ALL")
                .await
                .map_err(database_error)
        })
    })
    .await
    .expect("DEALLOCATE ALL is allowed inside a transaction block");
}

#[tokio::test]
async fn a_lost_statement_outside_a_transaction_reparses_in_place() {
    let backend = backend(None, 1);
    let conn = backend.acquire().await.unwrap();

    conn.fetch_one(probe("reparse_probe")).await.unwrap();
    deallocate_all(&conn, Scope::Autocommit).await;

    conn.fetch_one(probe("reparse_probe"))
        .await
        .expect("an autocommit statement re-parses once its cached handle is gone");

    drop(conn);
    assert_eq!(
        backend.pool().status().size,
        1,
        "a connection that recovered in place must stay in the pool"
    );
}

#[tokio::test]
async fn a_lost_statement_inside_a_transaction_discards_the_connection() {
    let backend = backend(None, 1);

    let conn = backend.acquire().await.unwrap();
    conn.fetch_one(probe("discard_probe")).await.unwrap();
    drop(conn);

    let tx = backend
        .acquire()
        .await
        .unwrap()
        .begin_transaction()
        .await
        .unwrap();
    deallocate_all(&tx.0, Scope::Transaction).await;

    let err = tx
        .fetch_one(probe("discard_probe"))
        .await
        .expect_err("the cached statement no longer exists on the server");
    assert!(
        matches!(&err, Error::Database(err) if err.is::<SessionStateLost>()),
        "an aborted transaction must report the lost session, not the error of a retry \
         that cannot run: {err:?}"
    );

    drop(tx);
    assert_eq!(
        backend.pool().status().size,
        0,
        "a connection whose session state was lost must leave the pool"
    );
}

#[tokio::test]
async fn a_statement_after_a_lost_session_keeps_the_connection_discarded() {
    let backend = backend(None, 1);

    let conn = backend.acquire().await.unwrap();
    conn.fetch_one(probe("latch_probe")).await.unwrap();
    drop(conn);

    let tx = backend
        .acquire()
        .await
        .unwrap()
        .begin_transaction()
        .await
        .unwrap();
    deallocate_all(&tx.0, Scope::Transaction).await;
    tx.fetch_one(probe("latch_probe"))
        .await
        .expect_err("the cached statement no longer exists on the server");

    let err = tx
        .fetch_one(probe("latch_probe"))
        .await
        .expect_err("the server aborted this transaction with the first error");
    assert!(
        !matches!(&err, Error::Database(err) if err.is::<SessionStateLost>()),
        "the second statement reports the aborted transaction, which is what used to \
         clear the flag: {err:?}"
    );

    tx.rollback()
        .await
        .expect("ROLLBACK succeeds on an aborted transaction");
    assert_eq!(
        backend.pool().status().size,
        0,
        "a later statement must not return a session that lost its state to the pool"
    );
}

#[tokio::test]
async fn a_commit_after_a_lost_session_reports_the_aborted_transaction() {
    let backend = backend(None, 1);

    let conn = backend.acquire().await.unwrap();
    conn.fetch_one(probe("commit_probe")).await.unwrap();
    drop(conn);

    let tx = backend
        .acquire()
        .await
        .unwrap()
        .begin_transaction()
        .await
        .unwrap();
    deallocate_all(&tx.0, Scope::Transaction).await;
    tx.fetch_one(probe("commit_probe"))
        .await
        .expect_err("the cached statement no longer exists on the server");

    tx.commit()
        .await
        .expect_err("a transaction the server aborted cannot commit");
    assert_eq!(
        backend.pool().status().size,
        0,
        "a rejected commit sends nothing to a lost session, whose drop closes the connection"
    );
}

/// A reset session loses `search_path` with its statements, and the pool sets `search_path`
/// only when it creates a connection. The retry must select the schema again, or it parses
/// an unqualified name against `public` and reads a table the pool never migrated.
#[tokio::test]
async fn a_reset_session_selects_the_pools_schema_again() {
    let schema = format!("reselect_{}", uuid::Uuid::new_v4().simple());
    let backend = database_in(&schema).await;
    let conn = backend.acquire().await.unwrap();

    conn.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    assert_eq!(count_from(&conn).await, 1);
    discard_all(&conn).await;

    assert_eq!(
        count_from(&conn).await,
        1,
        "the statement that lost its parsed handle must resolve in the pool's schema"
    );
    assert_eq!(
        conn.pluck(query("SELECT current_schema()").unwrap())
            .await
            .unwrap(),
        Some(Value::Text(schema)),
        "the recovery must leave the session in the schema the pool configured"
    );

    drop(conn);
    assert_eq!(
        backend.pool().status().size,
        1,
        "a connection put back in its schema must stay in the pool"
    );
}

/// A pool with no `schema=` has no `search_path` of its own to restore, so the retry sends
/// nothing extra and recovers on the server default.
#[tokio::test]
async fn a_reset_session_without_a_schema_reparses_in_place() {
    let backend = backend(None, 1);
    let conn = backend.acquire().await.unwrap();

    conn.fetch_one(probe("discard_probe")).await.unwrap();
    discard_all(&conn).await;

    conn.fetch_one(probe("discard_probe"))
        .await
        .expect("an autocommit statement re-parses once its cached handle is gone");

    drop(conn);
    assert_eq!(
        backend.pool().status().size,
        1,
        "a connection that recovered in place must stay in the pool"
    );
}

/// Adding a column invalidates a cached `SELECT *` plan with `0A000`
/// (`FEATURE_NOT_SUPPORTED`: "cached plan must not change result type"). Outside a
/// transaction, the connection clears its cache, re-parses the statement against the new
/// table definition, and stays in the pool.
#[tokio::test]
async fn a_stale_plan_outside_a_transaction_reparses_in_place() {
    let schema = format!("stale_plan_auto_{}", uuid::Uuid::new_v4().simple());
    let ddl_backend = backend(Some(schema.clone()), 1);
    let backend = database_in(&schema).await;

    let conn = backend.acquire().await.unwrap();
    conn.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    assert_eq!(
        conn.fetch_one(query("SELECT * FROM test").unwrap())
            .await
            .unwrap(),
        Some(vec![Value::Integer(1)])
    );

    let ddl_conn = ddl_backend.acquire().await.unwrap();
    ddl_conn
        .execute(query("ALTER TABLE test ADD COLUMN extra BIGINT NOT NULL DEFAULT 2").unwrap())
        .await
        .unwrap();
    drop(ddl_conn);

    assert_eq!(
        conn.fetch_one(query("SELECT * FROM test").unwrap())
            .await
            .unwrap(),
        Some(vec![Value::Integer(1), Value::Integer(2)]),
        "an autocommit statement must re-parse after DDL changes its result type"
    );

    drop(conn);
    assert_eq!(
        backend.pool().status().size,
        1,
        "a connection that recovered from a stale plan in place must stay in the pool"
    );
}

/// Inside a transaction, a `0A000` (`FEATURE_NOT_SUPPORTED`) stale cached plan aborts the
/// transaction before execution, so `should_reparse` reports `SessionStateLost` and discards
/// the connection from the pool.
#[tokio::test]
async fn a_stale_plan_inside_a_transaction_discards_the_connection() {
    let schema = format!("stale_plan_tx_{}", uuid::Uuid::new_v4().simple());
    let ddl_backend = backend(Some(schema.clone()), 1);
    let backend = database_in(&schema).await;

    let conn = backend.acquire().await.unwrap();
    conn.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    assert_eq!(
        conn.fetch_one(query("SELECT * FROM test").unwrap())
            .await
            .unwrap(),
        Some(vec![Value::Integer(1)])
    );
    drop(conn);

    let tx = backend
        .acquire()
        .await
        .unwrap()
        .begin_transaction()
        .await
        .unwrap();

    // Run DDL before `tx` acquires a table lock on `test`, while `tx` still holds the
    // cached 1-column plan for `SELECT * FROM test`.
    let ddl_conn = ddl_backend.acquire().await.unwrap();
    ddl_conn
        .execute(query("ALTER TABLE test ADD COLUMN extra BIGINT NOT NULL DEFAULT 2").unwrap())
        .await
        .unwrap();
    drop(ddl_conn);

    let err = tx
        .fetch_one(query("SELECT * FROM test").unwrap())
        .await
        .expect_err("cached plan must not change result type inside a transaction");
    let source_code = match &err {
        Error::Database(err) => err
            .downcast_ref::<SessionStateLost>()
            .and_then(|lost| std::error::Error::source(lost))
            .and_then(|source| source.downcast_ref::<tokio_postgres::Error>())
            .and_then(|pg_err| pg_err.code())
            .cloned(),
        _ => None,
    };
    assert_eq!(
        source_code,
        Some(tokio_postgres::error::SqlState::FEATURE_NOT_SUPPORTED),
        "expected SessionStateLost wrapping 0A000 (FEATURE_NOT_SUPPORTED), got: {err:?}"
    );

    drop(tx);
    assert_eq!(
        backend.pool().status().size,
        0,
        "a connection whose transaction hit a stale cached plan must leave the pool"
    );
}

/// Parse analysis raises `0A000` (`FEATURE_NOT_SUPPORTED`) for a query the server will never
/// accept, which is the same code a stale cached plan carries after DDL (a lost statement
/// carries `26000`, `INVALID_SQL_STATEMENT_NAME`). Because this error comes from `prepare`
/// rather than executing a cached handle, the connection is healthy, must go back to the pool,
/// and the caller must read the error of the query it sent.
#[tokio::test]
async fn a_query_that_fails_to_parse_keeps_its_connection() {
    let backend = database().await;

    let tx = backend
        .acquire()
        .await
        .unwrap()
        .begin_transaction()
        .await
        .unwrap();
    let err = tx
        .fetch_one(query("SELECT count(*) FROM test FOR UPDATE").unwrap())
        .await
        .expect_err("FOR UPDATE is not allowed with aggregate functions");
    assert!(
        !matches!(&err, Error::Database(err) if err.is::<SessionStateLost>()),
        "a statement the server refused to parse says nothing about the session: {err:?}"
    );

    tx.rollback().await.unwrap();
    assert_eq!(
        backend.pool().status().size,
        1,
        "a connection that only parsed a bad query must stay in the pool"
    );
}

/// Pins the contract a transaction-pooling deployment depends on: a session that
/// loses its statements mid-transaction writes nothing, leaves the pool, and is
/// replaced by a connection whose `search_path` the post-create hook has set.
/// Both inserts render the same SQL on purpose, because only identical text hits
/// the cache entry the second insert has to miss. Parse fails before the primary
/// key can reject the duplicate, so a unique violation here means the cache held.
#[tokio::test]
async fn a_schema_scoped_pool_recovers_after_a_lost_session() {
    let backend = database().await;
    assert_eq!(count(&backend).await, 0);

    let tx = backend
        .acquire()
        .await
        .unwrap()
        .begin_transaction()
        .await
        .unwrap();
    tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    deallocate_all(&tx.0, Scope::Transaction).await;

    let err = tx
        .execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .expect_err("the statement cached by the first insert is gone from the server");
    assert!(
        matches!(&err, Error::Database(err) if err.is::<SessionStateLost>()),
        "a transaction cannot re-parse into work the server already abandoned, so the \
         caller must learn the session is gone: {err:?}"
    );

    drop(tx);
    assert_eq!(
        backend.pool().status().size,
        0,
        "the session that lost its state must not be reused for the next checkout"
    );
    assert_eq!(
        count(&backend).await,
        0,
        "the replacement connection resolves the unqualified name in the pool's schema, \
         and the abandoned transaction committed nothing"
    );
}
