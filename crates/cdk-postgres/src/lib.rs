//! CDK Postgres
//!
//! Every query goes out as a named prepared statement, so the endpoint must keep session
//! state for those names: a direct connection and a session-mode pooler both work, and
//! PgBouncer in transaction mode needs `max_prepared_statements` above zero. That setting
//! replays the parse and nothing else, and the pool selects `search_path` one time per
//! connection, so `schema=` also needs `search_path` in the pooler's
//! `track_extra_parameters`.

use std::fmt;

use cdk_common::database::Error;
use cdk_sql_common::mint::SQLMintAuthDatabase;
use cdk_sql_common::{SQLMintDatabase, SQLWalletDatabase};
use tokio_postgres::NoTls;

mod backend;
mod bus;
mod config;
mod connection;
mod db;
mod tls;
mod value;

pub use self::backend::PostgresBackend;
pub use self::bus::{PgBus, MAX_NOTIFY_PAYLOAD};
pub use self::config::PgConfig;
pub use self::connection::{PostgresConnection, PostgresTransaction};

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

/// Mint DB implementation with PostgreSQL
pub type MintPgDatabase = SQLMintDatabase<PostgresBackend>;

/// Mint Auth database with Postgres
pub type MintPgAuthDatabase = SQLMintAuthDatabase<PostgresBackend>;

/// Wallet DB implementation with PostgreSQL
pub type WalletPgDatabase = SQLWalletDatabase<PostgresBackend>;

/// Convenience free functions (cannot add inherent impls for a foreign type).
/// These mirror the Mint patterns and call through to the generic constructors.
pub async fn new_wallet_pg_database(conn_str: &str) -> Result<WalletPgDatabase, Error> {
    <SQLWalletDatabase<PostgresBackend>>::new(conn_str).await
}

#[cfg(test)]
mod test {
    use std::sync::Arc;
    use std::time::Duration;

    use cdk_common::{mint_db_test, wallet_db_test, QuoteId};
    use tokio_postgres::Client;

    use super::*;

    fn test_db_config(schema: &str) -> String {
        let db_url = std::env::var("CDK_MINTD_DATABASE_URL")
            .or_else(|_| std::env::var("PG_DB_URL")) // Fallback for compatibility
            .unwrap_or_else(|_| {
                "host=localhost user=cdk_user password=cdk_password dbname=cdk_mint port=5432"
                    .to_owned()
            });
        format!("{db_url} schema={schema}")
    }

    async fn provide_mint_db(test_id: String) -> MintPgDatabase {
        MintPgDatabase::new(test_db_config(&test_id).as_str())
            .await
            .expect("database")
    }

    mint_db_test!(provide_mint_db);

    /// The stores ask the backend's connection and transaction types, so both
    /// have to report the shared-access support.
    #[test]
    fn connections_report_shared_access() {
        use cdk_sql_common::database::DatabaseExecutor;

        assert!(<PostgresConnection as DatabaseExecutor>::supports_shared_access());
        assert!(<PostgresConnection as DatabaseExecutor>::migration_lock_statement().is_some());
        assert!(<PostgresTransaction as DatabaseExecutor>::supports_shared_access());
        assert!(<PostgresTransaction as DatabaseExecutor>::migration_lock_statement().is_some());
    }

    #[tokio::test]
    async fn concurrent_auth_database_initialization_shares_one_migration_ledger() {
        let schema = format!("test_auth_bootstrap_{}", uuid::Uuid::new_v4().simple());
        let config = test_db_config(&schema);
        let (first, second, third, fourth) = tokio::join!(
            MintPgAuthDatabase::new(config.as_str()),
            MintPgAuthDatabase::new(config.as_str()),
            MintPgAuthDatabase::new(config.as_str()),
            MintPgAuthDatabase::new(config.as_str()),
        );
        for res in [first, second, third, fourth] {
            res.expect("auth database initialization");
        }
    }

    /// Mints that start together on a new schema both come up, and each of
    /// them works with what the other one writes.
    #[tokio::test]
    async fn concurrent_mint_database_initialization_shares_one_schema() {
        use cdk_common::database::{KVStoreDatabase, MintDatabase};

        let schema = format!("test_mint_bootstrap_{}", uuid::Uuid::new_v4().simple());
        let config = test_db_config(&schema);
        let (first, second) = tokio::join!(
            MintPgDatabase::new(config.as_str()),
            MintPgDatabase::new(config.as_str()),
        );
        let first = first.expect("first mint database");
        let second = second.expect("second mint database");

        for (writer, reader, key) in [(&first, &second, "first"), (&second, &first, "second")] {
            let mut tx = MintDatabase::begin_transaction(writer)
                .await
                .expect("transaction");
            tx.kv_write("bootstrap", "test", key, key.as_bytes())
                .await
                .expect("write");
            tx.commit().await.expect("commit");
            assert_eq!(
                reader
                    .kv_read("bootstrap", "test", key)
                    .await
                    .expect("read")
                    .as_deref(),
                Some(key.as_bytes())
            );
        }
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
        let (balance, ()) = tokio::time::timeout(Duration::from_secs(10), async {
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

    #[tokio::test]
    async fn keyset_counter_overflow_is_rejected_and_preserves_counter() {
        use cdk_common::database::WalletDatabase;
        use cdk_common::Id;

        let schema = format!("test_counter_bounds_{}", uuid::Uuid::new_v4().simple());
        let db = provide_wallet_db(schema.clone()).await;
        let keyset_id: Id = "009a1f293253e41e".parse().unwrap();

        assert_eq!(
            db.advance_keyset_counter(&keyset_id, u32::MAX)
                .await
                .unwrap(),
            u32::MAX
        );
        assert!(
            db.increment_keyset_counter(&keyset_id, 1).await.is_err(),
            "overflowing increment must be rejected by the database CHECK constraint"
        );
        assert_eq!(
            db.increment_keyset_counter(&keyset_id, 0).await.unwrap(),
            u32::MAX,
            "rejected overflow must leave the counter readable and unchanged"
        );

        let client = raw_client().await;
        let neg_err = client
            .batch_execute(&format!(
                "SET search_path TO {schema};
                 INSERT INTO keyset_counter (keyset_id, counter)
                 VALUES ('00negative000000', -1);"
            ))
            .await
            .expect_err("negative counter must be rejected by CHECK constraint");
        assert!(
            neg_err
                .as_db_error()
                .is_some_and(|e| e.code().code() == "23514"),
            "expected check_violation (23514), got {neg_err}"
        );

        client
            .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await
            .expect("drop schema");
    }
}
