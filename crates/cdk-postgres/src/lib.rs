//! CDK Postgres

use std::fmt;

use cdk_common::database::Error;
use cdk_sql_common::mint::SQLMintAuthDatabase;
use cdk_sql_common::{SQLMintDatabase, SQLWalletDatabase};
use tokio_postgres::NoTls;

mod backend;
mod config;
mod connection;
mod db;
mod tls;
mod value;

pub use self::backend::PostgresBackend;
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

    /// Reverts a widening migration and stores rows, so that reopening the database upgrades them.
    async fn store_int4_rows(
        client: &Client,
        schema: &str,
        name: &str,
        migration: &str,
        rows: &str,
    ) -> Vec<String> {
        client
            .batch_execute(&format!(
                r#"SET search_path TO "{schema}"; {} DELETE FROM migrations WHERE name = '{name}'; {rows}"#,
                migration.replace("BIGINT", "INTEGER")
            ))
            .await
            .expect("store rows in int4 columns");
        altered_rows(client, schema, migration).await
    }

    async fn altered_rows(client: &Client, schema: &str, migration: &str) -> Vec<String> {
        let mut altered = Vec::new();
        for table in migration
            .lines()
            .filter_map(|line| line.strip_prefix("ALTER TABLE "))
        {
            let rows = client
                .query(
                    &format!(r#"SELECT t::text FROM "{schema}"."{table}" t ORDER BY 1"#),
                    &[],
                )
                .await
                .expect("read rows");
            assert!(!rows.is_empty(), "{table} has no rows to upgrade");
            altered.extend(
                rows.iter()
                    .map(|row| format!("{table} {}", row.get::<_, &str>(0))),
            );
        }
        altered
    }

    async fn int4_columns(client: &Client, schema: &str) -> Vec<String> {
        let mut columns: Vec<String> = client
            .query(
                "SELECT table_name || '.' || column_name FROM information_schema.columns
                 WHERE table_schema = $1 AND data_type = 'integer'",
                &[&schema],
            )
            .await
            .expect("list int4 columns")
            .iter()
            .map(|row| row.get(0))
            .collect();
        columns.sort();
        columns
    }

    #[tokio::test]
    async fn widening_mint_columns_keeps_stored_rows() {
        const NAME: &str = "20261212000000_widen_mint_integer_columns.sql";
        const MIGRATION: &str = include_str!("../../cdk-sql-common/src/mint/migrations/postgres/20261212000000_widen_mint_integer_columns.sql");
        const ROWS: &str = "
            INSERT INTO keyset (id, unit, active, valid_from, valid_to, derivation_path, input_fee_ppk)
                VALUES ('k', 'sat', TRUE, 1, 2147483647, 'm', 2);
            INSERT INTO mint_quote (id, unit, request, amount, amount_paid, amount_issued, expiry, created_time)
                VALUES ('q', 'sat', 'r', 1, 2, 3, 4, 2147483647);
            INSERT INTO mint_quote_payments (quote_id, payment_id, amount, timestamp)
                VALUES ('q', 'p', 1, 2147483647);
            INSERT INTO mint_quote_issued (quote_id, amount, timestamp)
                VALUES ('q', 1, 2147483647);
            INSERT INTO melt_quote (id, unit, request, amount, fee_reserve, expiry, created_time, paid_time, estimated_blocks, selected_fee_index)
                VALUES ('m', 'sat', 'r', 1, 2, 3, 4, 5, 6, 2147483647);
            INSERT INTO melt_request (quote_id, inputs_amount, inputs_fee)
                VALUES ('m', 1, 2147483647);
            INSERT INTO proof (y, amount, keyset_id, secret, c, state, quote_id, created_time)
                VALUES ('y', 1, 'k', 's', 'c', 'SPENT', 'm', 2147483647);
            INSERT INTO blind_signature (blinded_message, amount, keyset_id, c, quote_id, created_time, signed_time)
                VALUES ('b', 1, 'k', 'c', 'm', 2, 2147483647);";

        let schema = format!("test_widen_mint_{}", uuid::Uuid::new_v4().simple());
        provide_mint_db(schema.clone()).await;
        let client = raw_client().await;
        let stored = store_int4_rows(&client, &schema, NAME, MIGRATION, ROWS).await;

        provide_mint_db(schema.clone()).await;

        assert_eq!(altered_rows(&client, &schema, MIGRATION).await, stored);
        assert_eq!(
            int4_columns(&client, &schema).await,
            [
                "blind_signature.order_index",
                "keyset.derivation_path_index",
                "keyset_epoch.id",
                "mint_quote_issued.id",
                "mint_quote_payments.id",
            ]
        );
    }

    #[tokio::test]
    async fn widening_auth_columns_keeps_stored_rows() {
        const NAME: &str = "20261212000000_widen_auth_integer_columns.sql";
        const MIGRATION: &str = include_str!("../../cdk-sql-common/src/mint/auth/migrations/postgres/20261212000000_widen_auth_integer_columns.sql");
        const ROWS: &str = "
            INSERT INTO keyset (id, unit, active, valid_from, valid_to, derivation_path, derivation_path_index)
                VALUES ('k', 'auth', TRUE, 1, 2147483647, 'm', 0);
            INSERT INTO blind_signature (blinded_message, amount, keyset_id, c)
                VALUES ('b', 2147483647, 'k', 'c');";

        let schema = format!("test_widen_auth_{}", uuid::Uuid::new_v4().simple());
        let db_url = format!("{} schema={schema}", test_db_url());
        MintPgAuthDatabase::new(db_url.as_str())
            .await
            .expect("database");
        let client = raw_client().await;
        let stored = store_int4_rows(&client, &schema, NAME, MIGRATION, ROWS).await;

        MintPgAuthDatabase::new(db_url.as_str())
            .await
            .expect("upgraded database");

        assert_eq!(altered_rows(&client, &schema, MIGRATION).await, stored);
        assert_eq!(
            int4_columns(&client, &schema).await,
            ["keyset.derivation_path_index"]
        );
    }

    #[tokio::test]
    async fn widening_wallet_columns_keeps_stored_rows() {
        const NAME: &str = "20261212000000_widen_wallet_integer_columns.sql";
        const MIGRATION: &str = include_str!("../../cdk-sql-common/src/wallet/migrations/postgres/20261212000000_widen_wallet_integer_columns.sql");
        const ROWS: &str = "
            INSERT INTO mint (mint_url, mint_time)
                VALUES ('u', 2147483647);
            INSERT INTO keyset (id, mint_url, unit, active, input_fee_ppk, final_expiry)
                VALUES ('k', 'u', 'sat', TRUE, 1, 2147483647);
            INSERT INTO mint_quote (id, mint_url, unit, request, state, amount, amount_paid, amount_issued, expiry, estimated_blocks)
                VALUES ('q', 'u', 'sat', 'r', 'PAID', 1, 2, 3, 4, 2147483647);
            INSERT INTO melt_quote (id, unit, request, amount, fee_reserve, expiry, estimated_blocks, fee_index)
                VALUES ('m', 'sat', 'r', 1, 2, 3, 4, 2147483647);
            INSERT INTO proof (y, mint_url, state, unit, amount, keyset_id, secret, c)
                VALUES ('y', 'u', 'UNSPENT', 'sat', 2147483647, 'k', 's', 'c');
            INSERT INTO transactions (id, mint_url, direction, unit, amount, fee, timestamp)
                VALUES ('t', 'u', 'Incoming', 'sat', 1, 2, 2147483647);";

        let schema = format!("test_widen_wallet_{}", uuid::Uuid::new_v4().simple());
        provide_wallet_db(schema.clone()).await;
        let client = raw_client().await;
        let stored = store_int4_rows(&client, &schema, NAME, MIGRATION, ROWS).await;

        provide_wallet_db(schema.clone()).await;

        assert_eq!(altered_rows(&client, &schema, MIGRATION).await, stored);
        assert_eq!(
            int4_columns(&client, &schema).await,
            [
                "key.keyset_u32",
                "keyset.keyset_u32",
                "keyset_counter.counter",
                "melt_quote.version",
                "mint_quote.version",
                "p2pk_signing_key.derivation_index",
                "proof.derivation_index",
                "transaction_ys.position",
                "wallet_sagas.version",
            ]
        );
    }

    #[tokio::test]
    async fn wallet_quote_fee_choices_above_i32_max() {
        let test_id = format!(
            "test_wallet_quote_fee_choices_{}",
            uuid::Uuid::new_v4().simple()
        );
        cdk_common::database::wallet::test::quote_fee_choices_above_i32_max(
            provide_wallet_db(test_id).await,
        )
        .await;
    }
}
