//! CDK Postgres

use std::fmt;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cdk_common::database::Error;
use cdk_sql_common::database::{DatabaseConnector, DatabaseExecutor, GenericTransactionHandler};
use cdk_sql_common::mint::SQLMintAuthDatabase;
use cdk_sql_common::pool::{DatabasePool, PoolBackend};
use cdk_sql_common::stmt::{Column, Statement};
use cdk_sql_common::{SQLMintDatabase, SQLWalletDatabase};
use db::{pg_batch, pg_execute, pg_fetch_all, pg_fetch_one, pg_pluck, PgSession};
use tokio::sync::{Mutex, Notify};
use tokio::time::timeout;
use tokio_postgres::{Client, Error as PgError, NoTls};

use crate::statement_cache::StatementCache;

mod config;
mod db;
mod statement_cache;
mod tls;
mod value;

use self::config::ConfigError;
pub use self::config::PgConfig;

#[derive(Debug)]
/// Postgres connection pool
pub struct PgConnectionPool;

#[derive(Clone)]
/// SSL Mode
pub enum SslMode {
    /// No TLS
    NoTls(NoTls),
    /// Native TLS
    NativeTls(postgres_native_tls::MakeTlsConnector),
}
impl Default for SslMode {
    fn default() -> Self {
        SslMode::NoTls(NoTls {})
    }
}

impl fmt::Debug for SslMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let debug_text = match self {
            Self::NoTls(_) => "NoTls",
            Self::NativeTls(_) => "NativeTls",
        };

        write!(f, "SslMode::{debug_text}")
    }
}

impl DatabasePool for PgConnectionPool {
    type Config = PgConfig;

    type Connection = PostgresConnection;

    type Error = PgError;

    fn new_resource(
        config: &Self::Config,
        stale: Arc<AtomicBool>,
        timeout: Duration,
    ) -> Result<Self::Connection, cdk_sql_common::pool::Error<Self::Error>> {
        Ok(PostgresConnection::new(config.to_owned(), timeout, stale))
    }
}

/// A postgres connection
#[derive(Debug)]
pub struct PostgresConnection {
    timeout: Duration,
    error: Arc<Mutex<Option<cdk_common::database::Error>>>,
    result: Arc<OnceLock<Client>>,
    notify: Arc<Notify>,
    statements: StatementCache,
}

impl PostgresConnection {
    /// Creates a new instance
    pub fn new(config: PgConfig, timeout: Duration, stale: Arc<AtomicBool>) -> Self {
        let failed = Arc::new(Mutex::new(None));
        let result = Arc::new(OnceLock::new());
        let notify = Arc::new(Notify::new());
        let error_clone = failed.clone();
        let result_clone = result.clone();
        let notify_clone = notify.clone();

        async fn select_schema(
            conn: &Client,
            schema: &str,
            legacy_schema: Option<&str>,
        ) -> Result<(), Error> {
            if let Some(legacy_schema) = legacy_schema {
                // Never start against a new, empty schema while existing data
                // remains under the name earlier releases used.
                let exists: bool = conn
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)",
                        &[&legacy_schema],
                    )
                    .await
                    .map_err(|e| Error::Database(Box::new(e)))?
                    .get(0);
                if exists {
                    return Err(ConfigError::LegacySchema.into());
                }
            }
            let identifier = format!("\"{}\"", schema.replace('"', "\"\""));
            conn.batch_execute(&format!(
                "CREATE SCHEMA IF NOT EXISTS {identifier}; SET search_path TO {identifier}"
            ))
            .await
            .map_err(|e| Error::Database(Box::new(e)))
        }

        tokio::spawn(async move {
            let (connection_config, tls) = match config.driver_config() {
                Ok(config) => config,
                Err(err) => {
                    *error_clone.lock().await = Some(err);
                    stale.store(true, std::sync::atomic::Ordering::Release);
                    notify_clone.notify_waiters();
                    return;
                }
            };
            match tls {
                SslMode::NoTls(tls) => {
                    let (client, connection) = match connection_config.connect(tls).await {
                        Ok((client, connection)) => (client, connection),
                        Err(err) => {
                            *error_clone.lock().await =
                                Some(cdk_common::database::Error::Database(Box::new(err)));
                            stale.store(true, std::sync::atomic::Ordering::Release);
                            notify_clone.notify_waiters();
                            return;
                        }
                    };

                    let stale_for_spawn = stale.clone();
                    tokio::spawn(async move {
                        let _ = connection.await;
                        stale_for_spawn.store(true, std::sync::atomic::Ordering::Release);
                    });

                    if let Some(schema) = config.schema.as_ref() {
                        if let Err(err) =
                            select_schema(&client, schema, config.legacy_schema.as_deref()).await
                        {
                            *error_clone.lock().await = Some(err);
                            stale.store(true, std::sync::atomic::Ordering::Release);
                            notify_clone.notify_waiters();
                            return;
                        }
                    }

                    let _ = result_clone.set(client);
                    notify_clone.notify_waiters();
                }
                SslMode::NativeTls(tls) => {
                    let (client, connection) = match connection_config.connect(tls).await {
                        Ok((client, connection)) => (client, connection),
                        Err(err) => {
                            *error_clone.lock().await =
                                Some(cdk_common::database::Error::Database(Box::new(err)));
                            stale.store(true, std::sync::atomic::Ordering::Release);
                            notify_clone.notify_waiters();
                            return;
                        }
                    };

                    let stale_for_spawn = stale.clone();
                    tokio::spawn(async move {
                        let _ = connection.await;
                        stale_for_spawn.store(true, std::sync::atomic::Ordering::Release);
                    });

                    if let Some(schema) = config.schema.as_ref() {
                        if let Err(err) =
                            select_schema(&client, schema, config.legacy_schema.as_deref()).await
                        {
                            *error_clone.lock().await = Some(err);
                            stale.store(true, std::sync::atomic::Ordering::Release);
                            notify_clone.notify_waiters();
                            return;
                        }
                    }

                    let _ = result_clone.set(client);
                    notify_clone.notify_waiters();
                }
            }
        });

        Self {
            error: failed,
            timeout,
            result,
            notify,
            statements: StatementCache::default(),
        }
    }

    /// Gets the wrapped instance or the connection error. The connection is returned as reference,
    /// and the actual error is returned once, next times a generic error would be returned
    async fn inner(&self) -> Result<PgSession<'_>, cdk_common::database::Error> {
        if let Some(client) = self.result.get() {
            return Ok(PgSession::new(client, &self.statements));
        }

        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if let Some(client) = self.result.get() {
            return Ok(PgSession::new(client, &self.statements));
        }

        if let Some(error) = self.error.lock().await.take() {
            return Err(error);
        }

        if timeout(self.timeout, notified).await.is_err() {
            return Err(cdk_common::database::Error::Internal("Timeout".to_owned()));
        }

        // Check result again
        if let Some(client) = self.result.get() {
            Ok(PgSession::new(client, &self.statements))
        } else if let Some(error) = self.error.lock().await.take() {
            Err(error)
        } else {
            Err(cdk_common::database::Error::Internal(
                "Failed connection".to_owned(),
            ))
        }
    }
}

#[async_trait::async_trait]
impl DatabaseConnector for PostgresConnection {
    type Transaction = GenericTransactionHandler<Self>;
}

#[async_trait::async_trait]
impl DatabaseExecutor for PostgresConnection {
    fn name() -> &'static str {
        "postgres"
    }

    async fn execute(&self, statement: Statement) -> Result<usize, Error> {
        pg_execute(self.inner().await?, statement).await
    }

    async fn fetch_one(&self, statement: Statement) -> Result<Option<Vec<Column>>, Error> {
        pg_fetch_one(self.inner().await?, statement).await
    }

    async fn fetch_all(&self, statement: Statement) -> Result<Vec<Vec<Column>>, Error> {
        pg_fetch_all(self.inner().await?, statement).await
    }

    async fn pluck(&self, statement: Statement) -> Result<Option<Column>, Error> {
        pg_pluck(self.inner().await?, statement).await
    }

    async fn batch(&self, statement: Statement) -> Result<(), Error> {
        pg_batch(self.inner().await?, statement).await
    }
}

/// Mint DB implementation with PostgreSQL
pub type MintPgDatabase = SQLMintDatabase<PoolBackend<PgConnectionPool>>;

/// Mint Auth database with Postgres
pub type MintPgAuthDatabase = SQLMintAuthDatabase<PoolBackend<PgConnectionPool>>;

/// Wallet DB implementation with PostgreSQL
pub type WalletPgDatabase = SQLWalletDatabase<PoolBackend<PgConnectionPool>>;

/// Convenience free functions (cannot add inherent impls for a foreign type).
/// These mirror the Mint patterns and call through to the generic constructors.
pub async fn new_wallet_pg_database(conn_str: &str) -> Result<WalletPgDatabase, Error> {
    <SQLWalletDatabase<PoolBackend<PgConnectionPool>>>::new(conn_str).await
}

#[cfg(test)]
mod test {
    use cdk_common::{mint_db_test, wallet_db_test, QuoteId};
    use cdk_sql_common::stmt::query;
    use cdk_sql_common::value::Value;

    use super::*;

    async fn provide_mint_db(test_id: String) -> MintPgDatabase {
        let db_url = std::env::var("CDK_MINTD_DATABASE_URL")
            .or_else(|_| std::env::var("PG_DB_URL")) // Fallback for compatibility
            .unwrap_or(
                "host=localhost user=cdk_user password=cdk_password dbname=cdk_mint port=5432"
                    .to_owned(),
            );

        let db_url = format!("{db_url} schema={test_id}");

        MintPgDatabase::new(db_url.as_str())
            .await
            .expect("database")
    }

    mint_db_test!(provide_mint_db);

    /// Matches on the probe literal, which only the probe statement carries.
    async fn cached_statements_like(conn: &PostgresConnection, pattern: &str) -> i64 {
        let count = query(
            "SELECT count(*) FROM pg_prepared_statements
             WHERE statement LIKE :pattern AND from_sql = false",
        )
        .expect("count statement")
        .bind("pattern", pattern)
        .pluck(conn)
        .await
        .expect("count cached statements");

        match count {
            Some(Value::Integer(count)) => count,
            other => panic!("expected a count, got {other:?}"),
        }
    }

    fn probe_connection() -> PostgresConnection {
        let db_url = std::env::var("CDK_MINTD_DATABASE_URL")
            .or_else(|_| std::env::var("PG_DB_URL"))
            .unwrap_or(
                "host=localhost user=cdk_user password=cdk_password dbname=cdk_mint port=5432"
                    .to_owned(),
            );

        PostgresConnection::new(
            PgConfig::from(db_url.as_str()),
            Duration::from_secs(10),
            Arc::new(AtomicBool::new(false)),
        )
    }

    #[tokio::test]
    async fn repeated_statement_is_parsed_once() {
        let conn = probe_connection();

        for _ in 0..3 {
            query("SELECT :probe WHERE 'reuse_probe' = 'reuse_probe'")
                .expect("probe statement")
                .bind("probe", "probe")
                .fetch_one(&conn)
                .await
                .expect("probe query");
        }

        assert_eq!(
            cached_statements_like(&conn, "%reuse_probe%").await,
            1,
            "three executions should leave exactly one parsed statement on the connection"
        );
    }

    #[tokio::test]
    async fn cached_statement_outlives_a_rolled_back_transaction() {
        let conn = probe_connection();

        query("START TRANSACTION")
            .expect("begin")
            .execute(&conn)
            .await
            .expect("begin transaction");
        query("SELECT :probe WHERE 'rollback_probe' = 'rollback_probe'")
            .expect("probe statement")
            .bind("probe", "probe")
            .fetch_one(&conn)
            .await
            .expect("probe query inside the transaction");
        query("ROLLBACK")
            .expect("rollback")
            .execute(&conn)
            .await
            .expect("rollback transaction");

        query("SELECT :probe WHERE 'rollback_probe' = 'rollback_probe'")
            .expect("probe statement")
            .bind("probe", "probe")
            .fetch_one(&conn)
            .await
            .expect("statement first parsed inside a rolled back transaction stays usable");
    }

    #[tokio::test]
    async fn variable_arity_statement_is_not_cached() {
        let conn = probe_connection();

        for arity in 1..=3_i64 {
            query(
                "SELECT count(*) FROM unnest(ARRAY[:ids]::BIGINT[]) AS t(id)
                 WHERE 'arity_probe' = 'arity_probe'",
            )
            .expect("arity statement")
            .bind_vec("ids", (1..=arity).collect::<Vec<_>>())
            .expect("bind ids")
            .pluck(&conn)
            .await
            .expect("arity query");
        }

        assert_eq!(
            cached_statements_like(&conn, "%arity_probe%").await,
            0,
            "a set placeholder renders different SQL per call and must not be cached"
        );
    }

    #[tokio::test]
    async fn inner_does_not_lose_wakeup_during_initialization() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let conn = PostgresConnection {
            error: Arc::new(Mutex::new(None)),
            timeout: Duration::from_secs(5),
            result: Arc::new(OnceLock::new()),
            notify: Arc::new(Notify::new()),
            statements: StatementCache::default(),
        };

        // Hold `error` so `inner()` registers its notification waiter and then
        // suspends before awaiting `notified`, reproducing the race window
        // where the background connect task calls `notify_waiters()`.
        let guard = conn.error.lock().await;
        let mut fut = Box::pin(conn.inner());
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));

        conn.notify.notify_waiters();
        drop(guard);

        let result = tokio::time::timeout(Duration::from_millis(500), fut)
            .await
            .expect("inner() must not lose wakeup and hang until timeout");
        assert!(
            matches!(
                result,
                Err(cdk_common::database::Error::Internal(ref msg)) if msg == "Failed connection"
            ),
            "expected immediate wake-up without Timeout, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn mint_pool_accepts_single_connection_configuration() {
        use cdk_common::database::MintDatabase;

        let test_id = format!("test_single_connection_pool_{}", uuid::Uuid::new_v4());
        let db_url = std::env::var("CDK_MINTD_DATABASE_URL")
            .or_else(|_| std::env::var("PG_DB_URL"))
            .unwrap_or(
                "host=localhost user=cdk_user password=cdk_password dbname=cdk_mint port=5432"
                    .to_owned(),
            );
        let config = PgConfig::new(
            &format!("{db_url} schema={test_id}"),
            None,
            Some(1),
            Some(10),
        );

        let db = MintPgDatabase::new(config)
            .await
            .expect("single-connection mint pool should remain supported");
        let regular = MintDatabase::begin_transaction(&db)
            .await
            .expect("regular transaction");
        regular.rollback().await.expect("regular rollback");
    }

    #[tokio::test]
    async fn quote_lock_batch_excludes_concurrent_transaction() {
        use std::sync::Arc;
        use std::time::Duration;

        use cdk_common::database::MintDatabase;

        let test_id = format!("test_quote_lock_batch_{}", uuid::Uuid::new_v4());
        let db = Arc::new(provide_mint_db(test_id).await);
        let first = QuoteId::new();
        let second = QuoteId::new();

        let mut holder = MintDatabase::begin_transaction(&*db).await.expect("tx");
        holder
            .lock_quotes(&[first.clone(), second.clone()])
            .await
            .expect("lock");

        let waiter = tokio::spawn({
            let db = db.clone();
            async move {
                let mut tx = MintDatabase::begin_transaction(&*db).await.expect("tx");
                tx.lock_quotes(&[second, first]).await.expect("lock");
                tx.commit().await.expect("commit");
            }
        });

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !waiter.is_finished(),
            "reversed quote batch did not wait for the holder"
        );

        holder.commit().await.expect("commit");
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("reversed quote batch remained blocked")
            .expect("waiter task");
    }

    #[tokio::test]
    async fn kvstore_compare_and_swap() {
        let test_id = format!("test_kvstore_compare_and_swap_{}", uuid::Uuid::new_v4());
        cdk_common::database::mint::test::kvstore_compare_and_swap(provide_mint_db(test_id).await)
            .await;
    }

    #[tokio::test]
    async fn stale_mint_quote_write_waits_for_lock_then_is_refused() {
        let test_id = format!("test_stale_mint_quote_write_{}", uuid::Uuid::new_v4());
        cdk_common::database::mint::test::stale_mint_quote_write_waits_for_lock_then_is_refused(
            Arc::new(provide_mint_db(test_id).await),
        )
        .await;
    }

    #[tokio::test]
    async fn concurrent_mint_quote_batches_use_consistent_lock_order() {
        let test_id = format!(
            "test_concurrent_mint_quote_batches_{}",
            uuid::Uuid::new_v4()
        );
        cdk_common::database::mint::test::concurrent_mint_quote_batches_use_consistent_lock_order(
            Arc::new(provide_mint_db(test_id).await),
        )
        .await;
    }

    /// Resolves once a blind signature insert is waiting on a row lock held
    /// by another transaction
    async fn blind_signature_insert_waiting_on_lock() {
        let db_url = std::env::var("CDK_MINTD_DATABASE_URL")
            .or_else(|_| std::env::var("PG_DB_URL"))
            .unwrap_or(
                "host=localhost user=cdk_user password=cdk_password dbname=cdk_mint port=5432"
                    .to_owned(),
            );
        let (client, connection) = tokio_postgres::connect(&db_url, NoTls)
            .await
            .expect("monitor connection");
        tokio::spawn(connection);

        for _ in 0..400 {
            let waiting: i64 = client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE datname = current_database()
                       AND wait_event_type = 'Lock'
                       AND query LIKE '%INSERT INTO blind_signature%'",
                    &[],
                )
                .await
                .expect("pg_stat_activity")
                .get(0);
            if waiting > 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("no blind signature insert started waiting on a lock");
    }

    #[tokio::test]
    async fn concurrent_reservation_of_output_reports_pending() {
        let test_id = format!(
            "test_concurrent_reservation_pending_{}",
            uuid::Uuid::new_v4()
        );
        cdk_common::database::mint::test::concurrent_reservation_of_output_reports_pending(
            Arc::new(provide_mint_db(test_id).await),
            blind_signature_insert_waiting_on_lock(),
        )
        .await;
    }

    #[tokio::test]
    async fn concurrent_multi_keyset_spends_use_consistent_lock_order() {
        let test_id = format!(
            "test_concurrent_multi_keyset_spends_{}",
            uuid::Uuid::new_v4()
        );
        cdk_common::database::mint::test::concurrent_multi_keyset_spends_use_consistent_lock_order(
            Arc::new(provide_mint_db(test_id).await),
        )
        .await;
    }

    async fn provide_wallet_db(test_id: String) -> WalletPgDatabase {
        let db_url = std::env::var("CDK_MINTD_DATABASE_URL")
            .or_else(|_| std::env::var("PG_DB_URL")) // Fallback for compatibility
            .unwrap_or(
                "host=localhost user=cdk_user password=cdk_password dbname=cdk_mint port=5432"
                    .to_owned(),
            );

        let db_url = format!("{db_url} schema={test_id}");

        WalletPgDatabase::new(db_url.as_str())
            .await
            .expect("database")
    }

    #[tokio::test]
    async fn wallet_transaction_ys_migration() {
        let db_url = std::env::var("CDK_MINTD_DATABASE_URL")
            .or_else(|_| std::env::var("PG_DB_URL"))
            .unwrap_or(
                "host=localhost user=cdk_user password=cdk_password dbname=cdk_mint port=5432"
                    .to_owned(),
            );
        let (mut client, connection) = tokio_postgres::connect(&db_url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(async move {
            connection.await.unwrap();
        });
        // Temporary tables keep this migration fixture isolated from other tests.
        client.batch_execute("CREATE TEMP TABLE transactions (id BYTEA PRIMARY KEY, ys BYTEA NOT NULL, memo TEXT);").await.unwrap();
        let first = cdk_common::SecretKey::generate().public_key().to_bytes();
        let second = cdk_common::SecretKey::generate().public_key().to_bytes();
        let points = [first, second, first];
        client
            .execute(
                "INSERT INTO transactions VALUES ($1, $2, 'retained'), ($3, $4, 'empty')",
                &[&vec![1u8], &points.concat(), &vec![2u8], &Vec::<u8>::new()],
            )
            .await
            .unwrap();
        // The migration's child table is temporary too, so all fixture data is removed on disconnect.
        let migration = include_str!("../../cdk-sql-common/src/wallet/migrations/postgres/20260924000000_normalize_transaction_ys.sql")
            .replace("CREATE TABLE transaction_ys", "CREATE TEMP TABLE transaction_ys");
        let tx = client.transaction().await.unwrap();
        tx.batch_execute(&migration).await.unwrap();
        tx.commit().await.unwrap();
        let rows = client
            .query(
                "SELECT y FROM transaction_ys WHERE transaction_id = $1 ORDER BY position",
                &[&vec![1u8]],
            )
            .await
            .unwrap();
        let stored: Vec<Vec<u8>> = rows.iter().map(|row| row.get(0)).collect();
        assert_eq!(stored, points);
        let empty_count: i64 = client
            .query_one(
                "SELECT count(*) FROM transaction_ys WHERE transaction_id = $1",
                &[&vec![2u8]],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(empty_count, 0);
        let memo: String = client
            .query_one("SELECT memo FROM transactions WHERE id = $1", &[&vec![1u8]])
            .await
            .unwrap()
            .get(0);
        assert_eq!(memo, "retained");
        assert!(client
            .query("SELECT ys FROM transactions", &[])
            .await
            .is_err());

        client.batch_execute("DROP TABLE transaction_ys; DROP TABLE transactions; CREATE TEMP TABLE transactions (id BYTEA PRIMARY KEY, ys BYTEA NOT NULL);").await.unwrap();
        client
            .execute(
                "INSERT INTO transactions VALUES ($1, $2)",
                &[&vec![1u8], &vec![2u8; 34]],
            )
            .await
            .unwrap();
        let tx = client.transaction().await.unwrap();
        assert!(tx.batch_execute(&migration).await.is_err());
        tx.rollback().await.unwrap();
        let stored: Vec<u8> = client
            .query_one("SELECT ys FROM transactions", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(stored, vec![2u8; 34]);
    }

    /// Returns the backend blocked by `blocker`, once one is waiting on a lock.
    async fn backend_blocked_by(client: &Client, blocker: i32, query_like: &str) -> i32 {
        for _ in 0..400 {
            let row = client
                .query_opt(
                    "SELECT pid FROM pg_stat_activity
                     WHERE wait_event_type = 'Lock'
                       AND $1 = ANY(pg_blocking_pids(pid))
                       AND query LIKE $2",
                    &[&blocker, &query_like],
                )
                .await
                .expect("pg_stat_activity");
            if let Some(row) = row {
                return row.get(0);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no backend matching {query_like} became blocked by {blocker}");
    }

    #[tokio::test]
    async fn concurrent_transaction_update_and_removal_do_not_deadlock() {
        use cdk_common::database::WalletDatabase;
        use cdk_common::wallet::{Transaction, TransactionDirection, TransactionStatus};
        use cdk_common::{Amount, CurrencyUnit, SecretKey};

        let test_id = format!(
            "test_transaction_lock_order_{}",
            uuid::Uuid::new_v4().simple()
        );
        let db = Arc::new(provide_wallet_db(test_id.clone()).await);
        let db_url = std::env::var("CDK_MINTD_DATABASE_URL")
            .or_else(|_| std::env::var("PG_DB_URL"))
            .unwrap_or(
                "host=localhost user=cdk_user password=cdk_password dbname=cdk_mint port=5432"
                    .to_owned(),
            );
        let (client, connection) = tokio_postgres::connect(&db_url, NoTls)
            .await
            .expect("control connection");
        tokio::spawn(connection);

        let original = Transaction {
            mint_url: "https://mint.example".parse().expect("mint url"),
            direction: TransactionDirection::Incoming,
            amount: Amount::from(1),
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![
                SecretKey::generate().public_key(),
                SecretKey::generate().public_key(),
            ],
            timestamp: 123,
            memo: None,
            metadata: Default::default(),
            quote_id: None,
            payment_request: None,
            payment_proof: None,
            payment_method: None,
            saga_id: Some(uuid::Uuid::new_v4()),
            status: TransactionStatus::Pending,
        };
        let id = original.id();
        db.add_transaction(original.clone())
            .await
            .expect("add transaction");

        // Pause updates after they lock the parent row and before they touch
        // its points, the window in which a deletion previously locked points.
        // Advisory locks are database-wide, so use a key unique to this test run.
        let lock_key = uuid::Uuid::new_v4().as_u64_pair().0 as i64;
        client
            .batch_execute(&format!(
                r#"SET search_path TO "{test_id}";
                CREATE FUNCTION pause_transaction_update() RETURNS trigger AS $$
                BEGIN
                    PERFORM pg_advisory_xact_lock_shared({lock_key});
                    RETURN NEW;
                END $$ LANGUAGE plpgsql;
                CREATE TRIGGER pause_transaction_update AFTER UPDATE ON transactions
                    FOR EACH ROW EXECUTE FUNCTION pause_transaction_update();
                SELECT pg_advisory_lock({lock_key});"#
            ))
            .await
            .expect("install pause trigger");
        let control_pid: i32 = client
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("control pid")
            .get(0);

        let mut updated = original.clone();
        updated.ys = vec![SecretKey::generate().public_key()];
        let update = tokio::spawn({
            let db = Arc::clone(&db);
            async move { db.add_transaction(updated).await }
        });
        let update_pid =
            backend_blocked_by(&client, control_pid, "%INSERT INTO transactions%").await;

        let removal = tokio::spawn({
            let db = Arc::clone(&db);
            async move { db.remove_transaction(id).await }
        });
        backend_blocked_by(&client, update_pid, "%DELETE FROM transactions%").await;

        client
            .execute("SELECT pg_advisory_unlock($1)", &[&lock_key])
            .await
            .expect("release update");
        let (update, removal) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(update, removal)
        })
        .await
        .expect("operations finished");
        update.expect("update task").expect("update succeeds");
        removal.expect("removal task").expect("removal succeeds");

        assert!(db
            .get_transaction(id)
            .await
            .expect("get transaction")
            .is_none());
        let points: i64 = client
            .query_one(
                "SELECT count(*) FROM transaction_ys WHERE transaction_id = $1",
                &[&id.as_slice().to_vec()],
            )
            .await
            .expect("count points")
            .get(0);
        assert_eq!(points, 0);
    }

    wallet_db_test!(provide_wallet_db);

    #[tokio::test]
    async fn large_wallet_balance_filter_uses_one_snapshot() {
        use cdk_common::database::{BalanceKeysetFilter, WalletDatabase};
        use cdk_common::{Id, State};

        let schema = format!("test_balance_snapshot_{}", uuid::Uuid::new_v4().simple());
        let db = provide_wallet_db(schema.clone()).await;
        let writer = raw_client().await;
        writer
            .batch_execute(&format!(
                "SET search_path TO {schema};
                 INSERT INTO proof (y, mint_url, state, unit, amount, keyset_id, secret, c)
                 VALUES ('\\x01', 'https://mint.example.com', 'UNSPENT', 'sat',
                         100, '0000000000000001', 'kept', '\\x01'),
                        ('\\x02', 'https://mint.example.com', 'UNSPENT', 'sat',
                         200, '00ffffffffff0000', 'excluded', '\\x02');
                 ALTER TABLE proof RENAME TO proof_rows;
                 CREATE VIEW proof AS
                     SELECT mint_url, state, unit, amount,
                            CASE WHEN keyset_id = '00ffffffffff0000'
                                 THEN keyset_id || (SELECT '' FROM pg_advisory_xact_lock(
                                     hashtextextended(current_schema(), 0)))
                                 ELSE keyset_id END AS keyset_id
                     FROM proof_rows;
                 SELECT pg_advisory_lock(hashtextextended(current_schema(), 0));"
            ))
            .await
            .unwrap();

        let excluded = (0..501)
            .map(|i| format!("00ffffffffff{i:04x}").parse::<Id>().unwrap())
            .collect();
        let balance = db.get_balance(
            None,
            None,
            Some(vec![State::Unspent]),
            Some(BalanceKeysetFilter::Exclude(excluded)),
        );
        let move_proof_out_of_balance = async {
            // Wait until the balance query reaches the excluded row.
            // Commit the update before letting the query finish.
            loop {
                let waiting: bool = writer
                    .query_one(
                        "SELECT EXISTS (
                             SELECT FROM pg_locks
                             WHERE locktype = 'advisory' AND NOT granted
                               AND pg_backend_pid() = ANY(pg_blocking_pids(pid))
                         )",
                        &[],
                    )
                    .await
                    .unwrap()
                    .get(0);
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            writer
                .batch_execute("UPDATE proof_rows SET state = 'SPENT' WHERE secret = 'excluded'")
                .await
                .unwrap();
            writer
                .batch_execute("SELECT pg_advisory_unlock(hashtextextended(current_schema(), 0))")
                .await
                .unwrap();
        };
        let (balance, ()) = timeout(Duration::from_secs(10), async {
            tokio::join!(balance, move_proof_out_of_balance)
        })
        .await
        .expect("the balance query and concurrent update finish");

        writer
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
        assert_eq!(balance.unwrap(), 100);
    }

    #[tokio::test]
    async fn wallet_update_proofs_duplicate_y() {
        let test_id = format!(
            "test_wallet_update_proofs_duplicate_y_{}",
            uuid::Uuid::new_v4().simple()
        );
        cdk_common::database::wallet::test::update_proofs_duplicate_y(
            provide_wallet_db(test_id).await,
        )
        .await;
    }

    #[tokio::test]
    async fn wallet_filter_proofs_combined() {
        let test_id = format!(
            "test_wallet_filter_proofs_combined_{}",
            uuid::Uuid::new_v4().simple()
        );
        cdk_common::database::wallet::test::filter_proofs_combined(
            provide_wallet_db(test_id).await,
        )
        .await;
    }

    #[tokio::test]
    async fn wallet_filter_proofs_empty_state() {
        let test_id = format!(
            "test_wallet_filter_proofs_empty_state_{}",
            uuid::Uuid::new_v4().simple()
        );
        cdk_common::database::wallet::test::filter_proofs_empty_state(
            provide_wallet_db(test_id).await,
        )
        .await;
    }

    #[tokio::test]
    async fn failed_initial_connect_marks_connection_stale() {
        let stale = Arc::new(AtomicBool::new(false));
        let config = PgConfig::from("host=127.0.0.1 port=1 user=cdk dbname=cdk connect_timeout=1");
        let conn = PostgresConnection::new(config, Duration::from_secs(5), stale.clone());

        assert!(
            conn.inner().await.is_err(),
            "connect to refused port should fail"
        );
        tokio::task::yield_now().await;

        assert!(
            stale.load(std::sync::atomic::Ordering::SeqCst),
            "failed initial connect should mark the pooled connection stale"
        );
    }

    #[test]
    fn pgconfig_debug_does_not_leak_password() {
        let config = PgConfig::from("host=localhost user=u password=hunter2secret dbname=d");
        let rendered = format!("{config:?}");

        assert!(
            !rendered.contains("hunter2secret"),
            "PgConfig Debug leaked the DB password: {rendered}"
        );
    }

    fn test_db_url() -> String {
        std::env::var("CDK_MINTD_DATABASE_URL")
            .or_else(|_| std::env::var("PG_DB_URL"))
            .unwrap_or(
                "host=localhost user=cdk_user password=cdk_password dbname=cdk_mint port=5432"
                    .to_owned(),
            )
    }

    async fn raw_client() -> Client {
        let (client, connection) = tokio_postgres::connect(&test_db_url(), NoTls)
            .await
            .expect("connect");
        tokio::spawn(connection);
        client
    }

    async fn schema_exists(client: &Client, name: &str) -> bool {
        client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)",
                &[&name],
            )
            .await
            .expect("query schema")
            .get(0)
    }

    #[tokio::test]
    async fn schema_names_with_quotes_select_exactly_that_schema() {
        let name = format!(r#"a,"b; c_{}"#, uuid::Uuid::new_v4().simple());
        let config = PgConfig::from(format!("{} schema='{name}'", test_db_url()).as_str());
        MintPgDatabase::new(config)
            .await
            .expect("a schema name with quotes should be usable");

        let client = raw_client().await;
        let tables: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM pg_tables WHERE schemaname = $1",
                &[&name],
            )
            .await
            .expect("count tables")
            .get(0);
        assert!(tables > 0, "migrations should run inside the named schema");

        let identifier = name.replace('"', "\"\"");
        client
            .batch_execute(&format!("DROP SCHEMA \"{identifier}\" CASCADE"))
            .await
            .expect("drop schema");
    }

    #[tokio::test]
    async fn quoted_schema_refuses_to_start_while_its_legacy_literal_exists() {
        let name = format!("legacy_{}", uuid::Uuid::new_v4().simple());
        let literal = format!("'{name}'");
        let client = raw_client().await;
        client
            .batch_execute(&format!("CREATE SCHEMA \"{literal}\""))
            .await
            .expect("create legacy schema");

        let config = PgConfig::from(format!("{} schema='{name}'", test_db_url()).as_str());
        let error = MintPgDatabase::new(config.clone())
            .await
            .expect_err("legacy schema must block startup");
        assert!(error.to_string().contains("literal name"), "{error}");
        // The decoded schema must not have been created as an empty replacement.
        assert!(!schema_exists(&client, &name).await);

        // Without the legacy schema, the same configuration starts normally.
        client
            .batch_execute(&format!("DROP SCHEMA \"{literal}\""))
            .await
            .expect("drop legacy schema");
        MintPgDatabase::new(config)
            .await
            .expect("quoted schema without a legacy literal");
        assert!(schema_exists(&client, &name).await);
        client
            .batch_execute(&format!("DROP SCHEMA \"{name}\" CASCADE"))
            .await
            .expect("drop schema");
    }
}
