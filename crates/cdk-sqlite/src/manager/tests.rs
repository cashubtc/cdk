use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::mpsc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use cdk_sql_common::database::{DatabaseExecutor, SqlBackend};
use cdk_sql_common::stmt::query;
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::test_utils::TestTempDir;
use crate::{Config, SqliteBackend};

fn single_worker_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
}

/// Occupies the runtime's only blocking worker until the sender is dropped.
async fn block_worker() -> mpsc::Sender<()> {
    let (started, entered) = oneshot::channel();
    let (release, blocked) = mpsc::channel();
    tokio::task::spawn_blocking(move || {
        started.send(()).unwrap();
        let _ = blocked.recv();
    });
    entered.await.unwrap();
    release
}

fn poll_once<F>(future: Pin<&mut F>) -> Poll<F::Output>
where
    F: Future,
{
    future.poll(&mut Context::from_waker(Waker::noop()))
}

fn outstanding_opens(backend: &SqliteBackend) -> usize {
    *backend.inner.pool().manager().open.count()
}

async fn assert_cancelled_opens_are_bounded(backend: SqliteBackend, limit: usize) {
    let worker = block_worker().await;
    for _ in 0..32 {
        assert!(poll_once(pin!(backend.acquire())).is_pending());
        // Refill Tokio's cooperative budget, so every poll gets as far as it can.
        tokio::task::yield_now().await;
    }
    assert_eq!(outstanding_opens(&backend), limit);
    drop(worker);

    // Checkouts recover, and they share one database.
    let conn = backend.acquire().await.unwrap();
    conn.batch(query("CREATE TABLE test (id INTEGER)").unwrap())
        .await
        .unwrap();
    drop(conn);
    let conn = backend.acquire().await.unwrap();
    conn.pluck(query("SELECT COUNT(*) FROM test").unwrap())
        .await
        .unwrap();
    drop(conn);
    timeout(Duration::from_secs(5), backend.close())
        .await
        .expect("close finished")
        .unwrap();
    assert_eq!(outstanding_opens(&backend), 0);
}

#[test]
fn cancelled_checkouts_do_not_pile_up_opens_in_memory() {
    single_worker_runtime().block_on(async {
        let backend = SqliteBackend::new(Config::from(":memory:")).unwrap();
        assert_cancelled_opens_are_bounded(backend, 1).await;
    });
}

#[test]
fn cancelled_checkouts_do_not_pile_up_opens_of_a_file() {
    let directory = TestTempDir::new("cdk-sqlite-opens");
    single_worker_runtime().block_on(async {
        let backend =
            SqliteBackend::new(Config::from(directory.path().join("opens.sqlite"))).unwrap();
        assert_cancelled_opens_are_bounded(backend, 20).await;
    });
}

#[test]
fn close_refuses_checkouts_waiting_behind_a_cancelled_open() {
    single_worker_runtime().block_on(async {
        for cancelled_open_finished in [false, true] {
            let backend = SqliteBackend::new(Config::from(":memory:")).unwrap();
            let mut worker = Some(block_worker().await);
            assert!(poll_once(pin!(backend.acquire())).is_pending());
            let mut waiting = pin!(backend.acquire());
            assert!(poll_once(waiting.as_mut()).is_pending());

            if cancelled_open_finished {
                worker = None;
                // The only worker runs this after the cancelled open, whose
                // permit has then been handed to `waiting`.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
            }

            let mut closing = pin!(backend.close());
            assert!(poll_once(closing.as_mut()).is_pending());
            // Pending here would mean waiting for, or starting, another open.
            let Poll::Ready(Err(error)) = poll_once(waiting.as_mut()) else {
                panic!("close must refuse a checkout that has not started opening");
            };
            assert!(
                error.to_string().contains("closed"),
                "unexpected error: {error}"
            );

            drop(worker);
            timeout(Duration::from_secs(5), closing)
                .await
                .expect("close finished")
                .unwrap();
        }
    });
}

#[test]
fn waiting_behind_a_cancelled_open_ends_at_the_create_timeout() {
    single_worker_runtime().block_on(async {
        let backend = SqliteBackend::new(Config::from(":memory:")).unwrap();
        let worker = block_worker().await;
        assert!(poll_once(pin!(backend.acquire())).is_pending());

        tokio::time::pause();
        let mut waiting = pin!(backend.acquire());
        assert!(poll_once(waiting.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(11)).await;
        let Poll::Ready(Err(error)) = poll_once(waiting.as_mut()) else {
            panic!("the create timeout must cover the wait");
        };
        assert!(
            error
                .to_string()
                .contains("Timeout occurred while creating"),
            "unexpected error: {error}"
        );
        tokio::time::resume();

        // No database was lost, so the pool stays open.
        drop(worker);
        backend.acquire().await.unwrap();
    });
}

/// SQLite moves the WAL into the main file when the last connection closes, so
/// connections closing at the same time must not each count the others as open.
#[tokio::test]
async fn closing_many_connections_leaves_every_commit_in_the_main_file() {
    for round in 0..10 {
        let directory = TestTempDir::new("cdk-sqlite-close");
        let path = directory.path().join("main.sqlite");
        let backend = SqliteBackend::new(Config::from(&path)).unwrap();
        let mut held = Vec::new();
        for _ in 0..8 {
            held.push(backend.acquire().await.unwrap());
        }
        held[0]
            .batch(query("CREATE TABLE test (id INTEGER); INSERT INTO test VALUES (42)").unwrap())
            .await
            .unwrap();
        assert_eq!(outstanding_opens(&backend), 8);

        if round % 2 == 0 {
            drop(held);
            backend.close().await.unwrap();
        } else {
            // These bypass the idle queue: each is closed as it is returned.
            let mut closing = pin!(backend.close());
            assert!(poll_once(closing.as_mut()).is_pending());
            drop(held);
            closing.await.unwrap();
        }

        let wal = directory.path().join("main.sqlite-wal");
        let wal_bytes = std::fs::metadata(wal).map_or(0, |wal| wal.len());
        assert_eq!(wal_bytes, 0, "round {round} left commits in the WAL");
        let backup = directory.path().join("backup.sqlite");
        std::fs::copy(&path, &backup).unwrap();
        let id: i64 = sqlite_thin::Connection::open(&backup)
            .unwrap()
            .query_row("SELECT id FROM test", [], |row| row.get(0))
            .unwrap();
        assert_eq!(id, 42);
    }
}
