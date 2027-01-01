use std::sync::mpsc;

use cdk_sql_common::database::SqlBackend;
use cdk_sql_common::stmt::query;
use cdk_sql_common::value::Value;

use super::*;
use crate::{SqliteBackend, SqliteConfig};

async fn database() -> SqliteBackend {
    let backend = SqliteBackend::new(SqliteConfig::memory()).unwrap();
    backend
        .acquire()
        .await
        .unwrap()
        .batch(query("CREATE TABLE test (id INTEGER PRIMARY KEY)").unwrap())
        .await
        .unwrap();
    backend
}

async fn count(backend: &SqliteBackend) -> i64 {
    let conn = backend.acquire().await.unwrap();
    assert!(conn.run(|c| Ok(c.is_autocommit())).await.unwrap());
    match conn
        .pluck(query("SELECT COUNT(*) FROM test").unwrap())
        .await
        .unwrap()
    {
        Some(Value::Integer(n)) => n,
        other => panic!("unexpected count: {other:?}"),
    }
}

#[tokio::test]
async fn commit_rollback_drop_and_error_do_not_leak_transactions() {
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
                drop(tx);
            }
        }
        assert_eq!(count(&backend).await, 1);
    }
}

#[tokio::test]
async fn failed_commit_leaving_open_transaction_rolls_back_on_drop() {
    let backend = SqliteBackend::new(SqliteConfig::memory()).unwrap();
    let conn = backend.acquire().await.unwrap();
    conn.batch(
        query(
            r#"
            PRAGMA foreign_keys = ON;
            CREATE TABLE parent (id INTEGER PRIMARY KEY);
            CREATE TABLE child (
                parent_id INTEGER NOT NULL
                    REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED
            );
            "#,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    drop(conn);

    let tx = backend.begin_transaction().await.unwrap();
    tx.execute(query("INSERT INTO parent VALUES (1)").unwrap())
        .await
        .unwrap();
    tx.execute(query("INSERT INTO child VALUES (999)").unwrap())
        .await
        .unwrap();
    // Deferred foreign-key failure rejects COMMIT without ending the
    // transaction; dropping `tx` on return must roll back via cleanup.
    assert!(tx.commit().await.is_err());

    let conn = backend.acquire().await.unwrap();
    assert!(conn.run(|c| Ok(c.is_autocommit())).await.unwrap());
    assert_eq!(
        conn.pluck(query("SELECT COUNT(*) FROM parent").unwrap())
            .await
            .unwrap(),
        Some(Value::Integer(0))
    );
    assert_eq!(
        conn.pluck(query("SELECT COUNT(*) FROM child").unwrap())
            .await
            .unwrap(),
        Some(Value::Integer(0))
    );
    drop(conn);

    // Confirm SQLite actually kept the transaction open on COMMIT failure
    // rather than auto-rolling back, so the rollback above came from cleanup.
    let tx = backend.begin_transaction().await.unwrap();
    tx.execute(query("INSERT INTO child VALUES (999)").unwrap())
        .await
        .unwrap();
    let still_open =
        tx.0.run(|conn| {
            assert!(conn.execute_batch("COMMIT").is_err());
            Ok(!conn.is_autocommit())
        })
        .await
        .unwrap();
    assert!(
        still_open,
        "deferred foreign-key failure on COMMIT must leave transaction open"
    );
    assert!(tx.commit().await.is_err());

    // Next checkout must be back in autocommit mode and able to commit cleanly.
    let tx = backend.begin_transaction().await.unwrap();
    tx.execute(query("INSERT INTO parent VALUES (1)").unwrap())
        .await
        .unwrap();
    tx.execute(query("INSERT INTO child VALUES (1)").unwrap())
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let conn = backend.acquire().await.unwrap();
    assert!(conn.run(|c| Ok(c.is_autocommit())).await.unwrap());
    assert_eq!(
        conn.pluck(query("SELECT COUNT(*) FROM child").unwrap())
            .await
            .unwrap(),
        Some(Value::Integer(1))
    );
}

#[tokio::test]
async fn cancelled_blocking_query_retains_checkout_until_rollback() {
    let backend = database().await;
    let tx = Arc::new(backend.begin_transaction().await.unwrap());
    let (started, entered) = oneshot::channel();
    let (release, blocked) = mpsc::channel();
    let task = tokio::spawn({
        let tx = tx.clone();
        async move {
            tx.0.run(move |conn| {
                conn.execute_batch("INSERT INTO test VALUES (1)").unwrap();
                started.send(()).unwrap();
                blocked.recv().unwrap();
                Ok(())
            })
            .await
        }
    });
    entered.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), backend.acquire())
            .await
            .is_err()
    );
    release.send(()).unwrap();
    assert_eq!(count(&backend).await, 0);
    // Even a surviving Arc must not let the cancelled adapter operate again.
    assert!(tx
        .execute(query("INSERT INTO test VALUES (2)").unwrap())
        .await
        .is_err());
}

#[tokio::test]
async fn cancelled_ordinary_query_retains_checkout_until_completion() {
    let backend = database().await;
    let conn = Arc::new(backend.acquire().await.unwrap());
    let (started, entered) = oneshot::channel();
    let (release, blocked) = mpsc::channel();
    let task = tokio::spawn({
        let conn = conn.clone();
        async move {
            conn.run(move |conn| {
                started.send(()).unwrap();
                blocked.recv().unwrap();
                conn.execute_batch("INSERT INTO test VALUES (1)").unwrap();
                Ok(())
            })
            .await
        }
    });
    entered.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    // Checkout stays held while the blocking closure is still running.
    assert!(
        tokio::time::timeout(Duration::from_millis(30), backend.acquire())
            .await
            .is_err()
    );
    release.send(()).unwrap();
    // Next borrower only runs after the cancelled autocommit query finishes.
    assert_eq!(count(&backend).await, 1);
    assert!(conn
        .execute(query("INSERT INTO test VALUES (2)").unwrap())
        .await
        .is_err());
}

#[tokio::test]
async fn cancelled_acquisition_does_not_lose_capacity() {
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
async fn in_memory_connection_is_never_silently_replaced() {
    let backend = database().await;
    let object = backend.inner.pool().get().await.unwrap();
    drop(Object::take(object));
    assert!(backend.acquire().await.is_err());
    assert!(backend.inner.pool().is_closed());
    assert!(backend.acquire().await.is_err());
}

#[tokio::test]
async fn in_memory_poisoned_connection_fails_closed() {
    #[cfg(feature = "prometheus")]
    let failures = cleanup_count("rollback_error");
    let backend = database().await;
    let conn = backend.acquire().await.unwrap();
    assert!(conn
        .run::<(), _>(|_| panic!("controlled worker failure"))
        .await
        .is_err());
    drop(conn);
    assert!(backend.acquire().await.is_err());
    assert!(backend.inner.pool().is_closed());
    #[cfg(feature = "prometheus")]
    assert!(cleanup_count("rollback_error") >= failures + 1.0);
}

#[tokio::test]
async fn cleanup_deadline_discards_memory_connection_with_unfinished_work() {
    #[cfg(feature = "prometheus")]
    let timeouts = cleanup_count("timeout");
    let backend = database().await;
    let tx = backend.begin_transaction().await.unwrap();
    let (started, entered) = oneshot::channel();
    let (release, blocked) = mpsc::channel();
    let task = tokio::spawn(async move {
        tx.0.run(move |_| {
            started.send(()).unwrap();
            blocked.recv().unwrap();
            Ok(())
        })
        .await
    });
    entered.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::pause();
    // Let the rollback task start and register its deadline.
    tokio::task::yield_now().await;
    let past_busy_timeout = Duration::from_millis(BUSY_TIMEOUT_MS) + Duration::from_secs(1);
    tokio::time::advance(past_busy_timeout).await;
    tokio::task::yield_now().await;
    let closed_at_busy_timeout = backend.inner.pool().is_closed();
    tokio::time::advance(CLEANUP_TIMEOUT - past_busy_timeout + Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    let closed = backend.inner.pool().is_closed();
    release.send(()).unwrap();
    assert!(
        !closed_at_busy_timeout,
        "cleanup timeout must leave headroom beyond the busy timeout"
    );
    assert!(closed, "cleanup timeout must close an in-memory backend");
    #[cfg(feature = "prometheus")]
    assert!(cleanup_count("timeout") >= timeouts + 1.0);
}

#[tokio::test]
async fn close_waits_for_discarded_connection_after_cleanup_timeout() {
    let directory = TestDirectory::new();
    let path = directory.file("close-discarded.sqlite");
    let backend = SqliteBackend::new(config_for(&path)).unwrap();
    backend
        .acquire()
        .await
        .unwrap()
        .batch(query("CREATE TABLE test (id INTEGER PRIMARY KEY)").unwrap())
        .await
        .unwrap();

    let tx = backend.begin_transaction().await.unwrap();
    let (started, entered) = oneshot::channel();
    let (release, blocked) = mpsc::channel();
    let task = tokio::spawn(async move {
        tx.0.run(move |conn| {
            conn.execute_batch("INSERT INTO test VALUES (1)").unwrap();
            started.send(()).unwrap();
            blocked.recv().unwrap();
            Ok(())
        })
        .await
    });
    entered.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    tokio::time::pause();
    tokio::task::yield_now().await;
    tokio::time::advance(CLEANUP_TIMEOUT + Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    tokio::time::resume();
    // Cleanup timed out and detached the connection, but its blocking closure
    // still holds the SQLite connection mutex, so `close()` must still wait.
    let mut closing = Box::pin(backend.close());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut closing)
            .await
            .is_err(),
        "close must wait for discarded connection to finish closing"
    );

    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), closing)
        .await
        .expect("close finished after discarded worker exited")
        .unwrap();

    let conn = sqlite_thin::Connection::open(&path).unwrap();
    #[cfg(feature = "sqlcipher")]
    conn.pragma_update(None, "key", "test").unwrap();
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM test", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0, "closing discarded connection must roll back");
}

#[tokio::test]
async fn close_waits_for_dirty_drop_rollback_and_rejects_new_checkouts() {
    let directory = TestDirectory::new();
    let path = directory.file("close-cleanup.sqlite");
    let backend = SqliteBackend::new(config_for(&path)).unwrap();
    backend
        .acquire()
        .await
        .unwrap()
        .batch(query("CREATE TABLE test (id INTEGER PRIMARY KEY)").unwrap())
        .await
        .unwrap();

    let tx = backend.begin_transaction().await.unwrap();
    let (started, entered) = oneshot::channel();
    let (release, blocked) = mpsc::channel();
    let task = tokio::spawn(async move {
        tx.0.run(move |conn| {
            conn.execute_batch("INSERT INTO test VALUES (1)").unwrap();
            started.send(()).unwrap();
            blocked.recv().unwrap();
            Ok(())
        })
        .await
    });
    entered.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    let mut closing = Box::pin(backend.close());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut closing)
            .await
            .is_err(),
        "close must wait for asynchronous rollback cleanup"
    );
    assert!(backend.acquire().await.is_err());

    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), closing)
        .await
        .expect("close finished after rollback")
        .unwrap();
    assert_eq!(backend.inner.pool().status().size, 0);
    assert!(backend.acquire().await.is_err());

    let conn = sqlite_thin::Connection::open(&path).unwrap();
    #[cfg(feature = "sqlcipher")]
    conn.pragma_update(None, "key", "test").unwrap();
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM test", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn transaction_and_backend_can_drop_after_runtime_shutdown() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (backend, tx) = runtime.block_on(async {
        let backend = database().await;
        let tx = backend.begin_transaction().await.unwrap();
        (backend, tx)
    });
    drop(runtime);
    drop(tx);
    assert!(backend.inner.pool().is_closed());
    drop(backend);
}

#[tokio::test]
async fn busy_file_transaction_does_not_block_tokio_and_recovers() {
    let directory = TestDirectory::new();
    let path = directory.file("busy.sqlite");
    let backend = SqliteBackend::new(config_for(&path)).unwrap();
    let first = backend.begin_transaction().await.unwrap();
    let second = backend.acquire().await.unwrap();
    let (started, entered) = oneshot::channel();
    let pending = tokio::spawn(async move {
        second
            .run(move |conn| {
                started.send(()).unwrap();
                conn.execute_batch("BEGIN IMMEDIATE")
                    .map_err(database_error)
            })
            .await
            .unwrap();
        second
            .run(|conn| conn.execute_batch("ROLLBACK").map_err(database_error))
            .await
            .unwrap();
    });
    entered.await.unwrap();
    // A current-thread runtime can get here while the worker waits on SQLite.
    first.rollback().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .unwrap()
        .unwrap();
    backend.close().await.unwrap();
}

// Occupy the actual blocking worker so transaction-control cancellation happens
// after submission but before the command can execute.
async fn block_worker(conn: &SqliteConnection) -> mpsc::Sender<()> {
    use std::future::Future;
    use std::task::Poll;

    let (started, entered) = oneshot::channel();
    let (release, blocked) = mpsc::channel();
    {
        let slot = conn.lease.lock().await;
        let mut work = Box::pin(slot.as_ref().unwrap().object().interact(move |_| {
            started.send(()).unwrap();
            blocked.recv().unwrap();
        }));
        std::future::poll_fn(|cx| {
            assert!(work.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        // The future is gone; its blocking closure still owns the driver lock.
    }
    entered.await.unwrap();
    release
}

async fn cancel_after_submission<F>(future: F)
where
    F: std::future::Future,
{
    let mut future = Box::pin(future);
    std::future::poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
}

#[tokio::test]
async fn cancelled_begin_commit_and_rollback_finish_before_reuse() {
    let backend = database().await;
    let conn = backend.acquire().await.unwrap();
    let release = block_worker(&conn).await;
    cancel_after_submission(conn.begin_transaction()).await;
    release.send(()).unwrap();
    assert_eq!(count(&backend).await, 0);
    for commit in [false, true] {
        let tx = backend.begin_transaction().await.unwrap();
        tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
            .await
            .unwrap();
        let release = block_worker(&tx.0).await;
        if commit {
            cancel_after_submission(tx.commit()).await;
        } else {
            cancel_after_submission(tx.rollback()).await;
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(10), backend.acquire())
                .await
                .is_err()
        );
        release.send(()).unwrap();
        assert_eq!(count(&backend).await, i64::from(commit));
    }
}

#[test]
fn cancelled_cleanup_on_runtime_shutdown_discards_connection() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let backend = runtime.block_on(async {
        let backend = database().await;
        drop(backend.begin_transaction().await.unwrap());
        // The rollback task is queued but has not run on this current thread.
        backend
    });
    drop(runtime);
    assert!(backend.inner.pool().is_closed());
    drop(backend);
}

#[tokio::test]
async fn file_database_recovers_after_worker_failure_and_rolls_back_transaction() {
    #[cfg(feature = "prometheus")]
    let failures = cleanup_count("rollback_error");
    let directory = TestDirectory::new();
    let path = directory.file("worker-failure.sqlite");
    let backend = SqliteBackend::new(config_for(&path)).unwrap();
    let conn = backend.acquire().await.unwrap();
    conn.batch(query("CREATE TABLE test (id INTEGER); INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    drop(conn);

    // Panic inside an open transaction after writing an uncommitted row:
    // cleanup's rollback fails on the poisoned mutex, discards and closes the
    // connection, rolling back row 2 while keeping committed row 1.
    let tx = backend.begin_transaction().await.unwrap();
    tx.execute(query("INSERT INTO test VALUES (2)").unwrap())
        .await
        .unwrap();
    assert!(tx
        .0
        .run::<(), _>(|_| panic!("controlled worker failure"))
        .await
        .is_err());
    drop(tx);

    // Wait for cleanup to discard the poisoned connection and recover.
    assert_eq!(count(&backend).await, 1);
    backend.close().await.unwrap();
    #[cfg(feature = "prometheus")]
    assert!(cleanup_count("rollback_error") >= failures + 1.0);
}

#[cfg(feature = "wallet")]
#[tokio::test]
async fn derivation_reservations_are_atomic_across_independent_pools() {
    use cdk_common::database::WalletDatabase;

    let directory = TestDirectory::new();
    let path = directory.file("counter.sqlite");
    let first = crate::WalletSqliteDatabase::new(config_for(&path))
        .await
        .unwrap();
    let second = crate::WalletSqliteDatabase::new(config_for(&path))
        .await
        .unwrap();
    let (a, b, c, d) = tokio::join!(
        first.reserve_derivation_index("p2pk", 6),
        second.reserve_derivation_index("p2pk", 6),
        first.reserve_derivation_index("p2pk", 6),
        second.reserve_derivation_index("p2pk", 6),
    );
    let mut indexes = [a, b, c, d].map(Result::unwrap);
    indexes.sort_unstable();
    assert_eq!(indexes, [6, 7, 8, 9]);
    first.close().await.unwrap();
    second.close().await.unwrap();
}

#[tokio::test]
async fn autocommit_batch_leaving_open_transaction_rolls_back_on_drop() {
    let backend = database().await;
    let conn = backend.acquire().await.unwrap();
    assert!(conn
        .batch(query("BEGIN; INSERT INTO test VALUES (1); SELECT * FROM missing_table;").unwrap())
        .await
        .is_err());
    drop(conn);

    // Dropping the dirty autocommit connection must roll back the leaked
    // transaction before the next checkout uses the pooled connection.
    assert_eq!(count(&backend).await, 0);
}

#[tokio::test]
async fn rollback_after_sqlite_auto_rollback_succeeds_and_returns_clean_connection() {
    let backend = database().await;
    let tx = backend.begin_transaction().await.unwrap();
    tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    assert!(tx
        .execute(query("INSERT OR ROLLBACK INTO test VALUES (1)").unwrap())
        .await
        .is_err());

    tx.rollback().await.unwrap();
    assert_eq!(count(&backend).await, 0);
}

#[tokio::test]
async fn statements_after_sqlite_auto_rollback_are_rejected() {
    let backend = database().await;
    let tx = backend.begin_transaction().await.unwrap();
    tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();
    assert!(tx
        .execute(query("INSERT OR ROLLBACK INTO test VALUES (1)").unwrap())
        .await
        .is_err());

    // SQLite has left the transaction, so this write would commit on its own.
    assert!(tx
        .execute(query("INSERT INTO test VALUES (2)").unwrap())
        .await
        .is_err());
    assert!(tx.commit().await.is_err());
    assert_eq!(count(&backend).await, 0);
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
            let labels = metric.get_label();
            labels
                .iter()
                .any(|label| label.name() == "backend" && label.value() == "sqlite")
                && labels
                    .iter()
                    .any(|label| label.name() == "reason" && label.value() == reason)
        })
        .map(|metric| metric.get_counter().value())
        .sum()
}

struct TestDirectory(std::path::PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("cdk-sqlite-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config_for(path: &str) -> SqliteConfig {
    let config = SqliteConfig::file(path).expect("valid path");
    #[cfg(feature = "sqlcipher")]
    let config = config.with_password("test".parse().expect("non-empty key"));
    config
}

/// Runs `writers` write transactions at once, each keeping the write lock for
/// `statements` inserts plus an optional suspension.
async fn write_burst(
    writers: usize,
    statements: usize,
    hold: Option<std::time::Duration>,
) -> Vec<Result<(), Error>> {
    let directory = TestDirectory::new();
    let backend = SqliteBackend::new(config_for(&directory.file("write-burst.sqlite"))).unwrap();
    backend
        .acquire()
        .await
        .unwrap()
        .execute(query("CREATE TABLE t (v INTEGER)").unwrap())
        .await
        .unwrap();

    let mut burst = tokio::task::JoinSet::new();
    for _ in 0..writers {
        let backend = backend.clone();
        burst.spawn(async move {
            let tx = backend.begin_transaction().await?;
            if let Some(hold) = hold {
                tokio::time::sleep(hold).await;
            }
            for v in 0..statements {
                query("INSERT INTO t (v) VALUES (:v)")?
                    .bind("v", i64::try_from(v).expect("fits in i64"))
                    .execute(&tx)
                    .await?;
            }
            tx.commit().await
        });
    }

    let mut results = Vec::with_capacity(writers);
    while let Some(joined) = burst.join_next().await {
        results.push(joined.expect("writer task"));
    }
    backend.close().await.unwrap();
    results
}

fn assert_burst_is_clean(results: &[Result<(), Error>], elapsed: std::time::Duration) {
    assert!(
        results.iter().all(Result::is_ok),
        "writers failed: {results:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "burst took {elapsed:?}, the write lock was not released promptly"
    );
}

/// Writers queueing for the write lock must not stop its holder from
/// committing, with a transaction long enough to be suspended part way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_writers_do_not_starve_a_long_transaction() {
    let start = std::time::Instant::now();
    let results = write_burst(16, 130, None).await;
    assert_burst_is_clean(&results, start.elapsed());
}

/// The same guarantee when the holder is suspended for another reason, with
/// fewer runtime workers than writers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_writers_do_not_starve_a_suspended_transaction() {
    let start = std::time::Instant::now();
    let results = write_burst(4, 4, Some(std::time::Duration::from_millis(1))).await;
    assert_burst_is_clean(&results, start.elapsed());
}

/// Explicit close finishes checkpointing off async workers before a file copy.
#[test]
fn closing_backend_completes_checkpoint_before_file_backup() {
    let directory = TestDirectory::new();
    let path = directory.file("close-before-backup.sqlite");
    let backup = directory.file("closed-backup.sqlite");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();

    let values = runtime.block_on(async {
        let backend = SqliteBackend::new(config_for(&path)).unwrap();
        let conn = backend.acquire().await.unwrap();
        conn.execute(query("CREATE TABLE data (id INTEGER)").unwrap())
            .await
            .unwrap();
        conn.fetch_all(query("PRAGMA wal_checkpoint(TRUNCATE)").unwrap())
            .await
            .unwrap();
        conn.execute(query("INSERT INTO data VALUES (42)").unwrap())
            .await
            .unwrap();
        drop(conn);

        // Closing must yield even when the blocking worker is occupied.
        let (release, wait) = mpsc::channel::<()>();
        let (started, entered) = tokio::sync::oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            wait.recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
        });
        entered.await.unwrap();
        let mut closing = Box::pin(backend.close());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut closing)
                .await
                .is_err()
        );
        release.send(()).unwrap();
        worker.await.unwrap();
        closing.await.unwrap();
        // Closing applies to every clone, independently of reference counts.
        assert!(backend.clone().acquire().await.is_err());
        std::fs::copy(&path, &backup).unwrap();

        let conn = sqlite_thin::Connection::open(&backup).unwrap();
        #[cfg(feature = "sqlcipher")]
        conn.pragma_update(None, "key", "test").unwrap();
        let values: Vec<i64> = conn
            .prepare("SELECT id FROM data")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        values
    });

    drop(runtime);
    assert_eq!(values, vec![42]);
}

/// A connection outliving its runtime must not hold up that runtime's shutdown.
#[test]
fn dropping_a_runtime_does_not_hang_on_a_live_connection() {
    let (done, is_done) = mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let backend: &'static SqliteBackend = Box::leak(Box::new(database().await));
            let conn: &'static SqliteConnection =
                Box::leak(Box::new(backend.acquire().await.unwrap()));
            conn.pluck(query("SELECT 1").unwrap()).await.unwrap();
        });
        drop(runtime);
        done.send(()).unwrap();
    });
    is_done
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the runtime shut down while a connection was still alive");
}

#[tokio::test(flavor = "current_thread")]
async fn pooled_writers_serialize_in_fifo_order() {
    let directory = TestDirectory::new();
    let backend = SqliteBackend::new(config_for(&directory.file("fifo.sqlite"))).unwrap();
    backend
        .acquire()
        .await
        .unwrap()
        .batch(query("CREATE TABLE test (seq INTEGER PRIMARY KEY, writer INTEGER)").unwrap())
        .await
        .unwrap();

    let first = backend.begin_transaction().await.unwrap();
    let second = backend.acquire().await.unwrap();
    let third = backend.acquire().await.unwrap();

    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (second_entered, second_entered_rx) = oneshot::channel();
    let (release_second, wait_second) = oneshot::channel::<()>();

    let second_task = tokio::spawn({
        let order = order.clone();
        async move {
            let tx = second.begin_transaction().await.unwrap();
            order.lock().unwrap().push(2_i64);
            second_entered.send(()).unwrap();
            wait_second.await.unwrap();
            tx.execute(query("INSERT INTO test VALUES (2, 2)").unwrap())
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
    });
    // Let `second_task` enqueue on the write lock before `third_task`.
    tokio::task::yield_now().await;

    let third_task = tokio::spawn({
        let order = order.clone();
        async move {
            let tx = third.begin_transaction().await.unwrap();
            order.lock().unwrap().push(3_i64);
            tx.execute(query("INSERT INTO test VALUES (3, 3)").unwrap())
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
    });
    tokio::task::yield_now().await;

    assert!(backend.inner.write_lock().try_lock().is_err());
    first
        .execute(query("INSERT INTO test VALUES (1, 1)").unwrap())
        .await
        .unwrap();
    first.commit().await.unwrap();

    // `second_task` must run before `third_task`, and `third_task` must stay
    // blocked until `second_task` commits.
    tokio::time::timeout(Duration::from_secs(2), second_entered_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*order.lock().unwrap(), vec![2]);
    assert!(backend.inner.write_lock().try_lock().is_err());

    release_second.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), second_task)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), third_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*order.lock().unwrap(), vec![2, 3]);
    assert_eq!(count(&backend).await, 3);
    backend.close().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn pool_writer_wait_is_bounded_and_reports_sqlite_busy() {
    let directory = TestDirectory::new();
    let backend = SqliteBackend::new(config_for(&directory.file("writer.sqlite"))).unwrap();
    let first = backend.begin_transaction().await.unwrap();
    let second = backend.acquire().await.unwrap();

    tokio::time::pause();
    let mut waiting = Box::pin(second.begin_transaction());
    assert!(
        tokio::time::timeout(
            WRITE_LOCK_TIMEOUT.saturating_sub(Duration::from_millis(1)),
            &mut waiting,
        )
        .await
        .is_err(),
        "writer wait must not expire before the busy timeout"
    );
    let err = waiting.await.unwrap_err();
    tokio::time::resume();

    let Error::Database(source) = err else {
        panic!("expected a database error, got: {err:?}");
    };
    let sqlite = source
        .downcast_ref::<sqlite_thin::Error>()
        .expect("database error should wrap sqlite_thin::Error");
    assert_eq!(
        sqlite.sqlite_error_code(),
        Some(sqlite_thin::ErrorCode::DatabaseBusy)
    );

    first.commit().await.unwrap();
    backend
        .begin_transaction()
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    backend.close().await.unwrap();
}

#[tokio::test]
async fn cancelling_begin_holds_write_lock_until_rollback_completes() {
    let directory = TestDirectory::new();
    let backend = SqliteBackend::new(config_for(&directory.file("cancel-begin.sqlite"))).unwrap();
    backend
        .acquire()
        .await
        .unwrap()
        .batch(query("CREATE TABLE test (id INTEGER PRIMARY KEY)").unwrap())
        .await
        .unwrap();

    // Part 1: cancel `begin_transaction` after submission while
    // `BEGIN IMMEDIATE` is blocked on the connection worker.
    let first = backend.acquire().await.unwrap();
    let second = backend.acquire().await.unwrap();
    let release = block_worker(&first).await;
    cancel_after_submission(first.begin_transaction()).await;

    assert!(backend.inner.write_lock().try_lock().is_err());
    let mut next = Box::pin(second.begin_transaction());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut next)
            .await
            .is_err(),
        "second writer must wait until cancelled begin finishes cleanup rollback"
    );

    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), next)
        .await
        .unwrap()
        .unwrap()
        .commit()
        .await
        .unwrap();

    // Part 2: cancel an open transaction while a write query is in flight so
    // SQLite holds the write lock until cleanup finishes `ROLLBACK`.
    let tx = backend.begin_transaction().await.unwrap();
    let second = backend.acquire().await.unwrap();
    let (started, entered) = oneshot::channel();
    let (release, blocked) = mpsc::channel();
    let task = tokio::spawn(async move {
        tx.0.run(move |conn| {
            conn.execute_batch("INSERT INTO test VALUES (1)").unwrap();
            started.send(()).unwrap();
            blocked.recv().unwrap();
            Ok(())
        })
        .await
    });
    entered.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    assert!(backend.inner.write_lock().try_lock().is_err());
    let mut next = Box::pin(second.begin_transaction());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut next)
            .await
            .is_err(),
        "second writer must wait until cancelled transaction rolls back"
    );

    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), next)
        .await
        .unwrap()
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(count(&backend).await, 0);
    backend.close().await.unwrap();
}

#[test]
fn failed_commit_holds_write_lock_until_rollback_completes() {
    let directory = TestDirectory::new();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();

    runtime.block_on(async {
        let backend =
            SqliteBackend::new(config_for(&directory.file("failed-commit.sqlite"))).unwrap();
        let first = backend.acquire().await.unwrap();
        first
            .batch(
                query(
                    r#"
                    PRAGMA foreign_keys = ON;
                    CREATE TABLE parent (id INTEGER PRIMARY KEY);
                    CREATE TABLE child (
                        parent_id INTEGER NOT NULL
                            REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED
                    );
                    "#,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let second = backend.acquire().await.unwrap();

        let tx = first.begin_transaction().await.unwrap();
        tx.execute(query("INSERT INTO parent VALUES (1)").unwrap())
            .await
            .unwrap();
        tx.execute(query("INSERT INTO child VALUES (999)").unwrap())
            .await
            .unwrap();

        // Deferred foreign-key failure leaves SQLite's transaction open;
        // dropping `tx` on return queues asynchronous `ROLLBACK` cleanup.
        assert!(tx.commit().await.is_err());

        // On this single-worker current-thread runtime, claim the sole blocking
        // worker before the spawned cleanup task can execute `ROLLBACK`.
        let (started, entered) = oneshot::channel();
        let (release, blocked) = mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = blocked.recv();
        });
        entered.await.unwrap();

        assert!(backend.inner.write_lock().try_lock().is_err());
        let mut next = Box::pin(second.begin_transaction());
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut next)
                .await
                .is_err(),
            "second writer must wait until failed commit's rollback finishes"
        );

        drop(release);
        blocker.await.unwrap();

        tokio::time::timeout(Duration::from_secs(2), next)
            .await
            .unwrap()
            .unwrap()
            .commit()
            .await
            .unwrap();

        let conn = backend.acquire().await.unwrap();
        assert_eq!(
            conn.pluck(query("SELECT COUNT(*) FROM parent").unwrap())
                .await
                .unwrap(),
            Some(Value::Integer(0))
        );
        assert_eq!(
            conn.pluck(query("SELECT COUNT(*) FROM child").unwrap())
                .await
                .unwrap(),
            Some(Value::Integer(0))
        );
        drop(conn);
        backend.close().await.unwrap();
    });
}

#[tokio::test]
async fn disposal_after_failed_rollback_holds_write_lock_until_close_finishes() {
    let directory = TestDirectory::new();
    let backend = SqliteBackend::new(config_for(&directory.file("discard-close.sqlite"))).unwrap();
    backend
        .acquire()
        .await
        .unwrap()
        .batch(query("CREATE TABLE test (id INTEGER PRIMARY KEY)").unwrap())
        .await
        .unwrap();

    let first = backend.acquire().await.unwrap();
    let second = backend.acquire().await.unwrap();
    assert_eq!(backend.inner.pool().status().size, 2);

    let tx = first.begin_transaction().await.unwrap();
    tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
        .await
        .unwrap();

    // Hold `OpenConnections::closing` on an OS thread so `Closer::drop` pauses
    // right before dropping the physical SQLite connection.
    let (locked_tx, locked_rx) = oneshot::channel();
    let (release_close, wait_close) = mpsc::channel::<()>();
    let close_gate = {
        let backend = backend.clone();
        std::thread::spawn(move || {
            let _closing = backend.inner.pool().manager().lock_closing();
            locked_tx.send(()).unwrap();
            let _ = wait_close.recv();
        })
    };
    locked_rx.await.unwrap();

    // Panicking inside the transaction poisons the connection mutex so cleanup
    // `ROLLBACK` fails and discards the handle via `Closer`.
    assert!(tx
        .0
        .run::<(), _>(|_| panic!("controlled worker failure"))
        .await
        .is_err());
    drop(tx);

    // Wait until cleanup has finished detaching the handle from Deadpool.
    tokio::time::timeout(Duration::from_secs(2), async {
        while backend.inner.pool().status().size != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cleanup detached discarded handle");

    // The handle is gone from Deadpool, yet its physical connection has not
    // closed yet, so the write lock must remain held.
    assert_eq!(backend.inner.pool().manager().open_count(), 2);
    assert!(backend.inner.write_lock().try_lock().is_err());
    let mut next = Box::pin(second.begin_transaction());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut next)
            .await
            .is_err(),
        "second writer must wait until discarded connection finishes closing"
    );

    drop(release_close);
    close_gate.join().unwrap();

    let tx2 = tokio::time::timeout(Duration::from_secs(2), next)
        .await
        .unwrap()
        .unwrap();
    tx2.execute(query("INSERT INTO test VALUES (2)").unwrap())
        .await
        .unwrap();
    tx2.commit().await.unwrap();

    let conn = backend.acquire().await.unwrap();
    assert_eq!(
        conn.fetch_all(query("SELECT id FROM test ORDER BY id").unwrap())
            .await
            .unwrap(),
        vec![vec![Value::Integer(2)]]
    );
    drop(conn);
    backend.close().await.unwrap();
}

#[tokio::test]
async fn cleanup_timeout_holds_write_lock_until_discarded_connection_closes() {
    let directory = TestDirectory::new();
    let backend =
        SqliteBackend::new(config_for(&directory.file("timeout-discard.sqlite"))).unwrap();
    backend
        .acquire()
        .await
        .unwrap()
        .batch(query("CREATE TABLE test (id INTEGER PRIMARY KEY)").unwrap())
        .await
        .unwrap();

    let first = backend.acquire().await.unwrap();
    let second = backend.acquire().await.unwrap();
    let tx = first.begin_transaction().await.unwrap();

    let (started, entered) = oneshot::channel();
    let (release, blocked) = mpsc::channel::<()>();
    let task = tokio::spawn(async move {
        tx.0.run(move |conn| {
            conn.execute_batch("INSERT INTO test VALUES (1)").unwrap();
            started.send(()).unwrap();
            let _ = blocked.recv();
            Ok(())
        })
        .await
    });
    entered.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    tokio::time::pause();
    tokio::task::yield_now().await;
    tokio::time::advance(CLEANUP_TIMEOUT + Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    tokio::time::resume();

    // Cleanup timed out and detached the handle from Deadpool, but the stuck
    // worker still owns the SQLite connection so `Closer` must keep the write
    // lock until that worker exits and closes the connection.
    tokio::time::timeout(Duration::from_secs(2), async {
        while backend.inner.pool().status().size != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cleanup timeout detached handle");

    assert!(backend.inner.write_lock().try_lock().is_err());
    let mut next = Box::pin(second.begin_transaction());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut next)
            .await
            .is_err(),
        "second writer must wait until timed-out discarded connection closes"
    );

    drop(release);
    tokio::time::timeout(Duration::from_secs(2), next)
        .await
        .unwrap()
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(count(&backend).await, 0);
    backend.close().await.unwrap();
}
