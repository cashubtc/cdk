use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use cdk_common::database::Error;
use cdk_sql_common::database::{DatabaseExecutor, SqlBackend, SqlConnection, SqlTransaction};
use cdk_sql_common::stmt::query;
use cdk_sql_common::value::Value;
use tokio::runtime::Builder;
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::test_utils::TestTempDir;
use crate::{SqliteBackend, SqliteConfig};

fn without_runtime<F>(future: F) -> F::Output
where
    F: Future,
{
    assert!(tokio::runtime::Handle::try_current().is_err());
    let mut context = Context::from_waker(Waker::noop());
    match std::pin::pin!(future).poll(&mut context) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("operation without a runtime should fail immediately"),
    }
}

#[tokio::test]
#[cfg(not(feature = "sqlcipher"))]
async fn key_that_sqlite_does_not_apply_fails_to_open() {
    // Plain SQLite ignores the key pragma, so the key is never applied.
    let config = SqliteConfig::memory().with_password("key".parse().expect("non-empty key"));
    let backend = SqliteBackend::new(config).expect("backend");

    let error = backend
        .acquire()
        .await
        .expect_err("a key that was not applied must not open the database");
    assert!(
        error
            .to_string()
            .contains("did not accept the database key"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn missing_parent_directory_fails_to_open() {
    let missing = std::env::temp_dir()
        .join(format!("cdk-missing-parent-{}", uuid::Uuid::new_v4()))
        .join("wallet.sqlite");
    let backend =
        SqliteBackend::new(SqliteConfig::file(missing).expect("valid path")).expect("backend");

    let error = backend
        .acquire()
        .await
        .expect_err("missing parent directory must fail");
    assert!(!error.to_string().is_empty());
    assert_eq!(backend.inner.pool().status().size, 0);
}

#[test]
fn acquire_without_runtime_returns_error_before_constructing_or_waiting() {
    // Pool construction does not require a Tokio runtime.
    let backend = SqliteBackend::new(SqliteConfig::memory()).unwrap();

    let error = without_runtime(backend.acquire()).unwrap_err();
    assert!(
        error.to_string().contains("Tokio runtime"),
        "unexpected error: {error}"
    );
    assert_eq!(backend.inner.pool().status().size, 0);

    // The exhausted-pool path must not reach Tokio's timer without a runtime.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _conn = runtime.block_on(backend.acquire()).unwrap();
    let error = without_runtime(backend.acquire()).unwrap_err();
    assert!(
        error.to_string().contains("Tokio runtime"),
        "unexpected error: {error}"
    );
    assert_eq!(backend.inner.pool().status().size, 1);
}

#[test]
fn statement_without_runtime_returns_error_and_keeps_connection_usable() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let backend = SqliteBackend::new(SqliteConfig::memory()).unwrap();
    let conn = runtime.block_on(backend.acquire()).unwrap();

    let error = without_runtime(conn.pluck(query("SELECT 1").unwrap())).unwrap_err();
    assert!(
        error.to_string().contains("Tokio runtime"),
        "unexpected error: {error}"
    );
    assert_eq!(
        runtime
            .block_on(conn.pluck(query("SELECT 1").unwrap()))
            .unwrap(),
        Some(Value::Integer(1))
    );
}

#[test]
fn transaction_without_runtime_returns_error_and_keeps_connection_usable() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let backend = SqliteBackend::new(SqliteConfig::memory()).unwrap();
    let conn = runtime.block_on(backend.acquire()).unwrap();

    let error = without_runtime(conn.begin_transaction()).unwrap_err();
    assert!(
        matches!(
            error,
            Error::Internal(ref message)
                if message == "SQLite operations require a Tokio runtime"
        ),
        "unexpected error: {error}"
    );

    runtime.block_on(async {
        let tx = backend.begin_transaction().await.unwrap();
        assert_eq!(
            tx.pluck(query("SELECT 1").unwrap()).await.unwrap(),
            Some(Value::Integer(1))
        );
        tx.commit().await.unwrap();
        backend.close().await.unwrap();
    });

    // Also verify the contended path checks for a runtime before touching
    // Tokio's timer.
    let dir = TestTempDir::new("cdk-sqlite-no-runtime");
    let file_backend =
        SqliteBackend::new(SqliteConfig::file(dir.path().join("tx.sqlite")).expect("valid path"))
            .unwrap();
    let (held_tx, second) = runtime.block_on(async {
        let held_tx = file_backend.begin_transaction().await.unwrap();
        let second = file_backend.acquire().await.unwrap();
        (held_tx, second)
    });

    let error = without_runtime(second.begin_transaction()).unwrap_err();
    assert!(
        matches!(
            error,
            Error::Internal(ref message)
                if message == "SQLite operations require a Tokio runtime"
        ),
        "unexpected error: {error}"
    );

    runtime.block_on(async {
        held_tx.commit().await.unwrap();
        file_backend
            .begin_transaction()
            .await
            .unwrap()
            .commit()
            .await
            .unwrap();
        file_backend.close().await.unwrap();
    });
}

#[test]
fn uncontended_transaction_succeeds_without_tokio_time_driver() {
    let dir = TestTempDir::new("cdk-sqlite-no-timer");
    let timed_runtime = Builder::new_current_thread().enable_time().build().unwrap();
    let backend = SqliteBackend::new(
        SqliteConfig::file(dir.path().join("no-timer.sqlite")).expect("valid path"),
    )
    .unwrap();
    let conn = timed_runtime.block_on(async {
        let conn = backend.acquire().await.unwrap();
        conn.batch(query("CREATE TABLE test (id INTEGER PRIMARY KEY)").unwrap())
            .await
            .unwrap();
        conn
    });

    // Acquiring from Deadpool requires the time driver, but starting and
    // committing an uncontended transaction on an already-acquired connection
    // must take the `try_lock_owned` fast path without constructing a timer.
    let timerless_runtime = Builder::new_current_thread().build().unwrap();
    timerless_runtime.block_on(async {
        let tx = conn.begin_transaction().await.unwrap();
        tx.execute(query("INSERT INTO test VALUES (1)").unwrap())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    });
    drop(timerless_runtime);

    timed_runtime.block_on(async {
        let conn = backend.acquire().await.unwrap();
        assert_eq!(
            conn.pluck(query("SELECT COUNT(*) FROM test").unwrap())
                .await
                .unwrap(),
            Some(Value::Integer(1))
        );
        drop(conn);
        backend.close().await.unwrap();
    });
}

#[test]
fn close_waits_for_in_flight_creation_and_rejects_its_checkout() {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();

    runtime.block_on(async {
        let backend = SqliteBackend::new(SqliteConfig::memory()).unwrap();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        started_rx.await.unwrap();

        let acquire_task = tokio::spawn({
            let backend = backend.clone();
            async move { backend.acquire().await }
        });
        // Let `acquire_task` acquire its lifecycle guard and queue `Manager::create`.
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        assert_eq!(backend.inner.pool().status().size, 0);
        let mut closing = Box::pin(backend.close());
        assert!(
            timeout(Duration::from_millis(20), &mut closing)
                .await
                .is_err(),
            "close must wait for in-flight connection creation"
        );

        let _ = release_tx.send(());
        blocker.await.unwrap();
        let acquire_result = timeout(Duration::from_secs(2), acquire_task)
            .await
            .expect("acquire finished")
            .expect("acquire task");
        assert!(
            acquire_result.is_err(),
            "acquire completing after close must be rejected"
        );

        timeout(Duration::from_secs(2), closing)
            .await
            .expect("close completed")
            .expect("close succeeds");
        assert_eq!(backend.inner.pool().status().size, 0);
        assert!(backend.acquire().await.is_err());
    });
}

#[test]
fn close_waits_for_cancelled_connection_creation() {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();

    runtime.block_on(async {
        let backend = SqliteBackend::new(SqliteConfig::memory()).unwrap();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        started_rx.await.unwrap();

        let acquire_task = tokio::spawn({
            let backend = backend.clone();
            async move { backend.acquire().await }
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        acquire_task.abort();
        assert!(acquire_task.await.unwrap_err().is_cancelled());

        let mut closing = Box::pin(backend.close());
        assert!(
            timeout(Duration::from_millis(20), &mut closing)
                .await
                .is_err(),
            "close must wait for cancelled creation to finish opening and closing"
        );

        let _ = release_tx.send(());
        blocker.await.unwrap();
        timeout(Duration::from_secs(2), closing)
            .await
            .expect("close completed")
            .expect("close succeeds");
        assert_eq!(backend.inner.pool().status().size, 0);
        assert!(backend.acquire().await.is_err());
    });
}

#[tokio::test(flavor = "current_thread")]
async fn close_drains_idle_connection_after_waiter_is_cancelled() {
    let backend = SqliteBackend::new(SqliteConfig::memory()).unwrap();
    let conn = backend.acquire().await.expect("first checkout");
    let mut waiter = Box::pin(backend.acquire());
    assert!(timeout(Duration::from_millis(10), &mut waiter)
        .await
        .is_err());

    // Returning `conn` puts it in Deadpool's idle queue and transfers the sole
    // permit directly to `waiter`, leaving `available_permits() == 0`.
    drop(conn);

    // `Pool::close()` cannot pop the idle connection while `waiter` holds the
    // permit; `close()` must still drain it once `waiter` is cancelled.
    let mut closing = Box::pin(backend.close());
    assert!(timeout(Duration::from_millis(10), &mut closing)
        .await
        .is_err());

    drop(waiter);

    timeout(Duration::from_secs(2), closing)
        .await
        .expect("close must not hang on a stranded idle connection")
        .expect("close succeeds");
    assert_eq!(backend.inner.pool().status().size, 0);
    assert!(backend.acquire().await.is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn close_rejects_checkouts_and_can_resume_after_cancellation() {
    let backend = SqliteBackend::new(SqliteConfig::memory()).unwrap();
    let clone = backend.clone();
    let conn = backend.acquire().await.unwrap();
    conn.batch(query("CREATE TABLE data (id INTEGER PRIMARY KEY)").unwrap())
        .await
        .unwrap();

    let mut waiting = Box::pin(clone.acquire());
    assert!(timeout(Duration::from_millis(20), &mut waiting)
        .await
        .is_err());

    let mut closing = Box::pin(backend.close());
    assert!(timeout(Duration::from_millis(20), &mut closing)
        .await
        .is_err());
    assert!(waiting.await.is_err());
    assert!(clone.acquire().await.is_err());
    drop(closing);

    // Already-borrowed connections must still be able to finish their work.
    conn.execute(query("INSERT INTO data VALUES (1)").unwrap())
        .await
        .unwrap();
    drop(conn);

    timeout(Duration::from_secs(2), clone.close())
        .await
        .unwrap()
        .unwrap();
    backend.close().await.unwrap();
    assert!(clone.acquire().await.is_err());
}

#[test]
fn blocking_statement_enters_the_callers_tracing_span() {
    use tracing_subscriber::prelude::*;

    struct ObserveWorkerSpan {
        caller: std::thread::ThreadId,
        entered: Arc<AtomicBool>,
    }

    impl<S> tracing_subscriber::Layer<S> for ObserveWorkerSpan
    where
        S: tracing::Subscriber,
    {
        fn on_enter(&self, _: &tracing::span::Id, _: tracing_subscriber::layer::Context<'_, S>) {
            if std::thread::current().id() != self.caller {
                self.entered.store(true, Ordering::SeqCst);
            }
        }
    }

    let entered = Arc::new(AtomicBool::new(false));
    let subscriber = tracing_subscriber::registry().with(ObserveWorkerSpan {
        caller: std::thread::current().id(),
        entered: entered.clone(),
    });
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!("sqlite_caller");
        let _entered = span.enter();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let conn = runtime.block_on(async {
            let backend = SqliteBackend::new(SqliteConfig::memory()).unwrap();
            backend.acquire().await.unwrap()
        });
        entered.store(false, Ordering::SeqCst);
        runtime
            .block_on(query("SELECT 1").unwrap().pluck(&conn))
            .unwrap();
        assert!(
            entered.load(Ordering::SeqCst),
            "blocking statement lost its caller's span"
        );
    });
}
