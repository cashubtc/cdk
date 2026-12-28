use std::sync::{Arc, Mutex};

use cdk_common::database::Error;
use cdk_sql_common::database::{
    DatabaseExecutor, DbBackend, SqlBackend, SqlConnection, SqlTransaction,
};
use cdk_sql_common::stmt::{Column, Statement};
use cdk_sql_common::SQLWalletDatabase;
use cdk_sqlite::{
    SqliteBackend, SqliteConfig, SqliteConnection, SqliteTransaction, WalletSqliteDatabase,
};
use tokio::sync::oneshot;

use super::{run, FfiWalletDatabaseWrapper, WakeThread, WalletDatabase};

#[derive(Debug, Clone)]
struct InspectableConfig {
    sqlite: SqliteConfig,
    pause_after_begin: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    backend_slot: Arc<Mutex<Option<SqliteBackend>>>,
}

#[derive(Debug, Clone)]
struct InspectableBackend {
    inner: SqliteBackend,
    pause_after_begin: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

#[async_trait::async_trait]
impl SqlBackend for InspectableBackend {
    type Config = InspectableConfig;
    type Connection = InspectableConnection;
    type Transaction = SqliteTransaction;

    fn new(config: Self::Config) -> Result<Self, Error> {
        let inner = SqliteBackend::new(config.sqlite)?;
        *config.backend_slot.lock().unwrap() = Some(inner.clone());
        Ok(Self {
            inner,
            pause_after_begin: config.pause_after_begin,
        })
    }

    async fn acquire(&self) -> Result<Self::Connection, Error> {
        Ok(InspectableConnection {
            inner: self.inner.acquire().await?,
            pause_after_begin: self.pause_after_begin.clone(),
        })
    }

    async fn close(&self) -> Result<(), Error> {
        self.inner.close().await
    }
}

#[derive(Debug)]
struct InspectableConnection {
    inner: SqliteConnection,
    pause_after_begin: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

#[async_trait::async_trait]
impl SqlConnection for InspectableConnection {
    type Transaction = SqliteTransaction;

    async fn begin_transaction(self) -> Result<Self::Transaction, Error> {
        let tx = self.inner.begin_transaction().await?;
        let entered = self.pause_after_begin.lock().unwrap().take();
        if let Some(entered) = entered {
            let _ = entered.send(());
            std::future::pending::<()>().await;
        }
        Ok(tx)
    }
}

#[async_trait::async_trait]
impl DatabaseExecutor for InspectableConnection {
    const BACKEND: DbBackend = SqliteConnection::BACKEND;

    async fn execute(&self, statement: Statement) -> Result<usize, Error> {
        self.inner.execute(statement).await
    }

    async fn fetch_one(&self, statement: Statement) -> Result<Option<Vec<Column>>, Error> {
        self.inner.fetch_one(statement).await
    }

    async fn fetch_all(&self, statement: Statement) -> Result<Vec<Vec<Column>>, Error> {
        self.inner.fetch_all(statement).await
    }

    async fn pluck(&self, statement: Statement) -> Result<Option<Column>, Error> {
        self.inner.pluck(statement).await
    }

    async fn batch(&self, statement: Statement) -> Result<(), Error> {
        self.inner.batch(statement).await
    }
}

#[test]
fn cancelled_database_trait_call_cleans_up_outside_tokio() {
    let path = std::env::temp_dir().join(format!("cdk-ffi-cancel-{}.sqlite", uuid::Uuid::new_v4()));
    let path = path.to_str().unwrap().to_owned();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let native = runtime
        .block_on(WalletSqliteDatabase::new(
            SqliteConfig::file(&path).expect("valid path"),
        ))
        .unwrap();
    let foreign: Arc<dyn WalletDatabase> = FfiWalletDatabaseWrapper::new(native);
    let blocker = runtime
        .block_on(async { SqliteBackend::new(SqliteConfig::file(&path).expect("valid path")) })
        .unwrap();
    let begin_blocker = || {
        runtime.block_on(async {
            blocker
                .acquire()
                .await
                .unwrap()
                .begin_transaction()
                .await
                .unwrap()
        })
    };
    let transaction = begin_blocker();

    assert!(tokio::runtime::Handle::try_current().is_err());
    let waker = std::task::Waker::from(Arc::new(WakeThread(std::thread::current())));
    let mut context = std::task::Context::from_waker(&waker);
    let mut pending = foreign.update_proofs(vec![], vec![]);
    // The independent writer keeps BEGIN pending until after the foreign
    // caller cancels.
    assert!(pending.as_mut().poll(&mut context).is_pending());
    assert!(tokio::runtime::Handle::try_current().is_err());
    drop(pending);
    assert!(tokio::runtime::Handle::try_current().is_err());
    runtime.block_on(transaction.rollback()).unwrap();

    // Cleanup must end the cancelled transaction once its BEGIN completes. A
    // leaked transaction would keep the write lock and time out this writer.
    runtime.block_on(begin_blocker().commit()).unwrap();
    run(foreign.kv_write(
        "review".to_owned(),
        "".to_owned(),
        "key".to_owned(),
        vec![42],
    ))
    .unwrap();
    assert_eq!(
        run(foreign.kv_read("review".to_owned(), "".to_owned(), "key".to_owned())).unwrap(),
        Some(vec![42])
    );

    drop(foreign);
    drop(blocker);
    drop(runtime);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
}

#[test]
fn cancelled_in_memory_transaction_rolls_back_outside_tokio_without_discarding() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let pause_after_begin = Arc::new(Mutex::new(None));
    let backend_slot = Arc::new(Mutex::new(None));
    let native = runtime
        .block_on(SQLWalletDatabase::<InspectableBackend>::new(
            InspectableConfig {
                sqlite: SqliteConfig::memory(),
                pause_after_begin: pause_after_begin.clone(),
                backend_slot,
            },
        ))
        .unwrap();
    let foreign: Arc<dyn WalletDatabase> = FfiWalletDatabaseWrapper::new(native);

    run(foreign.kv_write(
        "review".to_owned(),
        "".to_owned(),
        "before".to_owned(),
        vec![7],
    ))
    .unwrap();

    let (entered_tx, mut entered_rx) = oneshot::channel();
    *pause_after_begin.lock().unwrap() = Some(entered_tx);

    assert!(tokio::runtime::Handle::try_current().is_err());
    let waker = std::task::Waker::from(Arc::new(WakeThread(std::thread::current())));
    let mut context = std::task::Context::from_waker(&waker);
    let mut pending = foreign.update_proofs(vec![], vec![]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        assert!(pending.as_mut().poll(&mut context).is_pending());
        if entered_rx.try_recv().is_ok() {
            break;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for BEGIN");
        std::thread::park_timeout(std::time::Duration::from_millis(5));
    }

    assert!(tokio::runtime::Handle::try_current().is_err());
    drop(pending);
    assert!(tokio::runtime::Handle::try_current().is_err());

    // Without Tokio during drop, cleanup would discard the sole in-memory
    // connection and permanently close the database.
    assert_eq!(
        run(foreign.kv_read("review".to_owned(), "".to_owned(), "before".to_owned())).unwrap(),
        Some(vec![7])
    );
    drop(foreign);
    drop(runtime);
}

#[test]
fn database_trait_call_with_full_pool_does_not_panic_outside_tokio() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let backend_slot = Arc::new(Mutex::new(None));
    let native = runtime
        .block_on(SQLWalletDatabase::<InspectableBackend>::new(
            InspectableConfig {
                sqlite: SqliteConfig::memory(),
                pause_after_begin: Arc::new(Mutex::new(None)),
                backend_slot: backend_slot.clone(),
            },
        ))
        .unwrap();
    let backend = backend_slot.lock().unwrap().take().expect("backend stored");
    let foreign: Arc<dyn WalletDatabase> = FfiWalletDatabaseWrapper::new(native);

    run(foreign.kv_write(
        "review".to_owned(),
        "".to_owned(),
        "key".to_owned(),
        vec![9],
    ))
    .unwrap();

    // Hold the sole in-memory connection so Deadpool's pool is full.
    let held = runtime.block_on(backend.acquire()).unwrap();

    assert!(tokio::runtime::Handle::try_current().is_err());
    let waker = std::task::Waker::from(Arc::new(WakeThread(std::thread::current())));
    let mut context = std::task::Context::from_waker(&waker);
    let mut waiting = foreign.kv_read("review".to_owned(), "".to_owned(), "key".to_owned());
    // Polling while the pool is full enters Deadpool's wait timeout and must
    // not panic outside a Tokio runtime.
    assert!(waiting.as_mut().poll(&mut context).is_pending());
    assert!(tokio::runtime::Handle::try_current().is_err());

    drop(held);
    assert_eq!(run(waiting).unwrap(), Some(vec![9]));
    drop(foreign);
    drop(backend);
    drop(runtime);
}
