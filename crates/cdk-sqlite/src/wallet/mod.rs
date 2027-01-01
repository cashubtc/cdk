//! SQLite Wallet Database

use cdk_sql_common::SQLWalletDatabase;

use crate::SqliteBackend;

pub mod memory;

/// Wallet SQLite implementation
pub type WalletSqliteDatabase = SQLWalletDatabase<SqliteBackend>;

#[cfg(test)]
mod tests {
    use cdk_common::wallet_db_test;

    use super::memory;

    async fn provide_db(_test_name: String) -> super::WalletSqliteDatabase {
        memory::empty().await.unwrap()
    }

    wallet_db_test!(provide_db);

    wallet_db_test!(
        mod wallet_mint_id_tests,
        provide_db,
        update_mint_url_renames_all_tables,
        update_mint_url_merges_colliding_mint,
        update_mint_url_unknown_mint_is_noop,
        remove_mint_keeps_proofs,
        update_mint_url_merge_carries_every_table,
        update_mint_url_merge_keeps_registration,
        update_mint_url_merge_folds_mint_info,
        unregistered_mint_rows_stay_readable,
        remove_mint_clears_metadata,
    );
    use std::str::FromStr;

    use cdk_common::database::WalletDatabase;
    use cdk_common::mint_url::MintUrl;
    use cdk_common::nut00::KnownMethod;
    use cdk_common::nuts::{ProofDleq, State};
    use cdk_common::secret::Secret;

    use crate::test_utils::TestTempDir;
    use crate::{SqliteConfig, WalletSqliteDatabase};

    /// Upgrade a populated database built from every earlier migration through
    /// the real migration runner, then verify the stored history is unchanged.
    #[tokio::test]
    async fn transaction_ys_migration_upgrades_current_schema() {
        use std::collections::HashMap;

        use cdk_common::nuts::PaymentMethod;
        use cdk_common::wallet::{Transaction, TransactionDirection, TransactionStatus};
        use cdk_common::{Amount, CurrencyUnit, SecretKey};

        const NEW_MIGRATION: &str = "20260924000000_normalize_transaction_ys.sql";

        let dir = TestTempDir::new("cdk-transaction-upgrade");
        let path = dir.path().join("wallet.sqlite");
        let conn = sqlite_thin::Connection::open(&path).expect("open sqlite");

        // Build the pre-upgrade schema the way the runner would have: apply each
        // earlier migration in order and record it under the runner's name.
        let migrations_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../cdk-sql-common/src/wallet/migrations/sqlite");
        let mut names = std::fs::read_dir(&migrations_dir)
            .expect("migrations dir")
            .map(|entry| {
                entry
                    .expect("migration entry")
                    .file_name()
                    .into_string()
                    .expect("utf-8 name")
            })
            .filter(|name| name.as_str() < NEW_MIGRATION)
            .collect::<Vec<_>>();
        names.sort();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS migrations (
                name TEXT PRIMARY KEY,
                applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .expect("migrations table");
        for name in &names {
            let sql = std::fs::read_to_string(migrations_dir.join(name)).expect("migration sql");
            conn.execute_batch(&sql).expect("apply earlier migration");
            conn.execute("INSERT INTO migrations (name) VALUES (?1)", [name])
                .expect("record migration");
        }

        let a = SecretKey::generate().public_key();
        let b = SecretKey::generate().public_key();
        let base = Transaction {
            mint_url: "https://mint.example".parse().expect("mint url"),
            direction: TransactionDirection::Incoming,
            amount: Amount::from(21),
            fee: Amount::from(1),
            unit: CurrencyUnit::Sat,
            ys: Vec::new(),
            timestamp: 123,
            memo: None,
            metadata: HashMap::new(),
            quote_id: None,
            payment_request: None,
            payment_proof: None,
            payment_method: None,
            saga_id: None,
            status: TransactionStatus::Completed,
        };
        let expected = vec![
            // Legacy record keyed by its proof identifiers.
            Transaction {
                ys: vec![a, b],
                memo: Some("legacy".to_owned()),
                metadata: HashMap::from([("key".to_owned(), "value".to_owned())]),
                quote_id: Some("quote".to_owned()),
                payment_request: Some("lnbc1".to_owned()),
                payment_method: Some(PaymentMethod::Known(KnownMethod::Bolt11)),
                ..base.clone()
            },
            // Saga record with repeated points, whose order must survive.
            Transaction {
                direction: TransactionDirection::Outgoing,
                ys: vec![b, a, b],
                payment_proof: Some("preimage".to_owned()),
                saga_id: Some(uuid::Uuid::new_v4()),
                status: TransactionStatus::Pending,
                ..base.clone()
            },
            // Saga record without points.
            Transaction {
                saga_id: Some(uuid::Uuid::new_v4()),
                status: TransactionStatus::Failed,
                ..base
            },
        ];
        for transaction in &expected {
            let ys = transaction
                .ys
                .iter()
                .flat_map(|y| y.to_bytes())
                .collect::<Vec<_>>();
            conn.execute(
                "INSERT INTO transactions
                 (id, mint_url, direction, unit, amount, fee, ys, timestamp, memo, metadata,
                  quote_id, payment_request, payment_proof, payment_method, saga_id, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                sqlite_thin::params![
                    transaction.id().as_slice().to_vec(),
                    transaction.mint_url.to_string(),
                    transaction.direction.to_string(),
                    transaction.unit.to_string(),
                    u64::from(transaction.amount),
                    u64::from(transaction.fee),
                    ys,
                    transaction.timestamp,
                    transaction.memo,
                    serde_json::to_string(&transaction.metadata).expect("metadata"),
                    transaction.quote_id,
                    transaction.payment_request,
                    transaction.payment_proof,
                    transaction.payment_method.as_ref().map(|pm| pm.to_string()),
                    transaction.saga_id.map(|id| id.to_string()),
                    transaction.status.to_string(),
                ],
            )
            .expect("insert legacy transaction");
        }
        drop(conn);

        // Opening the database runs the pending migration through the runner.
        let db = WalletSqliteDatabase::new(SqliteConfig::file(&path).expect("valid path"))
            .await
            .expect("open wallet");
        for transaction in &expected {
            let stored = db
                .get_transaction(transaction.id())
                .await
                .expect("get transaction")
                .expect("transaction exists");
            assert_eq!(&stored, transaction);
        }
        let listed = db
            .list_transactions(None, None, None)
            .await
            .expect("list transactions");
        assert_eq!(listed.len(), expected.len());
        for transaction in &expected {
            assert!(listed.contains(transaction));
        }
        drop(db);

        let conn = sqlite_thin::Connection::open(&path).expect("reopen sqlite");
        let recorded: i64 = conn
            .query_row(
                "SELECT count(*) FROM migrations WHERE name = ?1",
                [NEW_MIGRATION],
                |row| row.get(0),
            )
            .expect("migration record");
        assert_eq!(recorded, 1);
        assert!(conn.prepare("SELECT ys FROM transactions").is_err());
        drop(conn);
    }

    #[tokio::test]
    async fn transaction_points_and_metadata_roll_back_together() {
        use cdk_common::wallet::{Transaction, TransactionDirection, TransactionStatus};
        use cdk_common::{Amount, CurrencyUnit, SecretKey};

        let dir = TestTempDir::new("cdk-transaction-rollback");
        let path = dir.path().join("wallet.sqlite");
        let db = WalletSqliteDatabase::new(SqliteConfig::file(&path).expect("valid path"))
            .await
            .unwrap();
        let conn = sqlite_thin::Connection::open(&path).unwrap();
        let original = Transaction {
            mint_url: "https://mint.example".parse().unwrap(),
            direction: TransactionDirection::Incoming,
            amount: Amount::from(1),
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![SecretKey::generate().public_key()],
            timestamp: 123,
            memo: Some("original".to_owned()),
            metadata: Default::default(),
            quote_id: None,
            payment_request: None,
            payment_proof: None,
            payment_method: None,
            saga_id: Some(uuid::Uuid::new_v4()),
            status: TransactionStatus::Pending,
        };
        db.add_transaction(original.clone()).await.unwrap();
        let mut invalid = original.clone();
        invalid.memo = Some("must roll back".to_owned());
        // Fail in the second insert batch after metadata and the first batch were written.
        conn.execute_batch(
            "CREATE TRIGGER reject_second_batch BEFORE INSERT ON transaction_ys
             WHEN NEW.position = 300 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
        invalid.ys = vec![SecretKey::generate().public_key(); 301];
        assert!(db.add_transaction(invalid).await.is_err());
        let stored = db.get_transaction(original.id()).await.unwrap().unwrap();
        assert_eq!(stored.ys, original.ys);
        assert_eq!(stored.memo, original.memo);
        drop(conn);
        drop(db);
    }

    #[tokio::test]
    async fn transaction_listing_skips_malformed_transactions() {
        use cdk_common::wallet::{Transaction, TransactionDirection, TransactionStatus};
        use cdk_common::{Amount, CurrencyUnit, SecretKey};

        let dir = TestTempDir::new("cdk-transaction-corruption");
        let path = dir.path().join("wallet.sqlite");
        let db = WalletSqliteDatabase::new(SqliteConfig::file(&path).expect("valid path"))
            .await
            .unwrap();
        let conn = sqlite_thin::Connection::open(&path).unwrap();
        let valid = Transaction {
            mint_url: "https://mint.example".parse().unwrap(),
            direction: TransactionDirection::Incoming,
            amount: Amount::from(1),
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![SecretKey::generate().public_key()],
            timestamp: 123,
            memo: Some("original".to_owned()),
            metadata: Default::default(),
            quote_id: None,
            payment_request: None,
            payment_proof: None,
            payment_method: None,
            saga_id: Some(uuid::Uuid::new_v4()),
            status: TransactionStatus::Pending,
        };
        db.add_transaction(valid.clone()).await.unwrap();
        let mut bad_metadata = valid.clone();
        bad_metadata.saga_id = Some(uuid::Uuid::new_v4());
        db.add_transaction(bad_metadata.clone()).await.unwrap();
        let mut bad_point = valid.clone();
        bad_point.saga_id = Some(uuid::Uuid::new_v4());
        bad_point.ys = vec![SecretKey::generate().public_key(); 3];
        db.add_transaction(bad_point.clone()).await.unwrap();
        // Simulate corruption that normal writes reject.
        conn.execute_batch("PRAGMA ignore_check_constraints = ON;")
            .unwrap();
        conn.execute(
            "UPDATE transactions SET direction = 'invalid' WHERE id = ?1",
            [bad_metadata.id().as_slice()],
        )
        .unwrap();
        // A bad middle point must discard both earlier and later joined rows.
        conn.execute(
            "UPDATE transaction_ys SET y = ?1 WHERE transaction_id = ?2 AND position = 1",
            sqlite_thin::params![vec![0u8; 33], bad_point.id().as_slice()],
        )
        .unwrap();
        assert_eq!(
            db.list_transactions(None, None, None).await.unwrap(),
            vec![valid]
        );
        assert!(db.get_transaction(bad_metadata.id()).await.is_err());
        assert!(db.get_transaction(bad_point.id()).await.is_err());
        drop(conn);
        drop(db);
    }

    #[test]
    fn transaction_ys_migration_preserves_legacy_points() {
        let conn = sqlite_thin::Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../../cdk-sql-common/src/wallet/migrations/sqlite/20250401120000_add_transactions_table.sql")).unwrap();
        let first = cdk_common::SecretKey::generate().public_key().to_bytes();
        let second = cdk_common::SecretKey::generate().public_key().to_bytes();
        let points = [first, second, first];
        for (id, ys) in [(vec![1u8], points.concat()), (vec![2u8], Vec::new())] {
            conn.execute("INSERT INTO transactions (id, mint_url, direction, amount, fee, unit, ys, timestamp, memo) VALUES (?1, 'https://mint.example', 'Incoming', 1, 0, 'sat', ?2, 123, 'retained')", sqlite_thin::params![id, ys]).unwrap();
        }
        conn.execute_batch(include_str!("../../../cdk-sql-common/src/wallet/migrations/sqlite/20260924000000_normalize_transaction_ys.sql")).unwrap();
        let mut stmt = conn
            .prepare("SELECT y FROM transaction_ys WHERE transaction_id = ?1 ORDER BY position")
            .unwrap();
        let stored = stmt
            .query_map([vec![1u8]], |row| row.get::<_, Vec<u8>>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(stored, points);
        let empty_count: i64 = conn
            .query_row(
                "SELECT count(*) FROM transaction_ys WHERE transaction_id = ?1",
                [vec![2u8]],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(empty_count, 0);
        let retained: i64 = conn
            .query_row(
                "SELECT count(*) FROM transactions WHERE memo = 'retained' AND timestamp = 123",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, 2);
        assert!(conn.prepare("SELECT ys FROM transactions").is_err());
    }

    #[test]
    fn transaction_ys_migration_rejects_truncated_points_atomically() {
        let mut conn = sqlite_thin::Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../../cdk-sql-common/src/wallet/migrations/sqlite/20250401120000_add_transactions_table.sql")).unwrap();
        conn.execute("INSERT INTO transactions (id, mint_url, direction, amount, fee, unit, ys, timestamp) VALUES (?1, 'https://mint.example', 'Incoming', 1, 0, 'sat', ?2, 123)", sqlite_thin::params![vec![1u8], vec![2u8; 34]]).unwrap();
        let tx = conn.transaction().unwrap();
        assert!(tx.execute_batch(include_str!("../../../cdk-sql-common/src/wallet/migrations/sqlite/20260924000000_normalize_transaction_ys.sql")).is_err());
        tx.rollback().unwrap();
        let bytes: Vec<u8> = conn
            .query_row("SELECT ys FROM transactions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(bytes, vec![2u8; 34]);
        assert!(conn.prepare("SELECT * FROM transaction_ys").is_err());
    }

    #[tokio::test]
    #[cfg(feature = "sqlcipher")]
    async fn test_sqlcipher() {
        use cdk_common::mint_url::MintUrl;
        use cdk_common::MintInfo;

        use super::*;
        let dir = TestTempDir::new("cdk-test-sqlcipher");
        let path = dir.path().join("wallet.sqlite");
        let config = SqliteConfig::file(&path)
            .expect("valid path")
            .with_password("password".parse().expect("non-empty key"));
        let db = WalletSqliteDatabase::new(config).await.unwrap();

        let mint_info = MintInfo::new().description("test");
        let mint_url = MintUrl::from_str("https://mint.xyz").unwrap();

        db.add_mint(mint_url.clone(), Some(mint_info.clone()))
            .await
            .unwrap();

        let res = db.get_mint(mint_url).await.unwrap();
        assert_eq!(mint_info, res.clone().unwrap());
        assert_eq!("test", &res.unwrap().description.unwrap());

        drop(db);
        let header = std::fs::read(&path).unwrap();
        assert!(header.len() >= 16, "database file has no header");
        assert_ne!(
            &header[..16],
            b"SQLite format 3\0",
            "database file is not encrypted"
        );
    }

    #[tokio::test]
    async fn test_proof_with_dleq() {
        use cdk_common::mint_url::MintUrl;
        use cdk_common::nuts::{CurrencyUnit, Id, Proof, PublicKey, SecretKey};
        use cdk_common::wallet::ProofInfo;
        use cdk_common::Amount;

        // Create a temporary database
        let dir = TestTempDir::new("cdk-test-dleq");
        let path = dir.path().join("wallet.sqlite");

        let config = SqliteConfig::file(path).expect("valid path");
        #[cfg(feature = "sqlcipher")]
        let config = config.with_password("password".parse().expect("non-empty key"));
        let db = WalletSqliteDatabase::new(config).await.unwrap();

        // Create a proof with DLEQ
        let keyset_id = Id::from_str("00deadbeef123456").unwrap();
        let mint_url = MintUrl::from_str("https://example.com").unwrap();
        let secret = Secret::new("test_secret_for_dleq");

        // Create DLEQ components
        let e = SecretKey::generate();
        let s = SecretKey::generate();
        let r = SecretKey::generate();

        let dleq = ProofDleq::new(e.clone(), s.clone(), r.clone());

        let mut proof = Proof::new(
            Amount::from(64),
            keyset_id,
            secret,
            PublicKey::from_hex(
                "02deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            )
            .unwrap(),
        );

        // Add DLEQ to the proof
        proof.dleq = Some(dleq);

        // Create ProofInfo
        let proof_info =
            ProofInfo::new(proof, mint_url.clone(), State::Unspent, CurrencyUnit::Sat).unwrap();

        // Store the proof in the database
        db.update_proofs(vec![proof_info.clone()], vec![])
            .await
            .unwrap();

        // Retrieve the proof from the database
        let retrieved_proofs = db
            .get_proofs(
                Some(mint_url),
                Some(CurrencyUnit::Sat),
                Some(vec![State::Unspent]),
                None,
            )
            .await
            .unwrap();

        // Verify we got back exactly one proof
        assert_eq!(retrieved_proofs.len(), 1);

        // Verify the DLEQ data was preserved
        let retrieved_proof = &retrieved_proofs[0];
        assert!(retrieved_proof.proof.dleq.is_some());

        let retrieved_dleq = retrieved_proof.proof.dleq.as_ref().unwrap();

        // Verify DLEQ components match what we stored
        assert_eq!(retrieved_dleq.e.to_secret_hex(), e.to_secret_hex());
        assert_eq!(retrieved_dleq.s.to_secret_hex(), s.to_secret_hex());
        assert_eq!(retrieved_dleq.r.to_secret_hex(), r.to_secret_hex());
    }

    #[tokio::test]
    async fn test_mint_quote_payment_method_read_and_write() {
        use cdk_common::mint_url::MintUrl;
        use cdk_common::nuts::{CurrencyUnit, MintQuoteState, PaymentMethod, SecretKey};
        use cdk_common::wallet::MintQuote;
        use cdk_common::Amount;

        // Create a temporary database
        let dir = TestTempDir::new("cdk-test-migration");
        let path = dir.path().join("wallet.sqlite");

        let config = SqliteConfig::file(path).expect("valid path");
        #[cfg(feature = "sqlcipher")]
        let config = config.with_password("password".parse().expect("non-empty key"));
        let db = WalletSqliteDatabase::new(config).await.unwrap();

        // Test PaymentMethod variants
        let mint_url = MintUrl::from_str("https://example.com").unwrap();
        let quote_signing_key = SecretKey::generate();
        let payment_methods = [
            PaymentMethod::Known(KnownMethod::Bolt11),
            PaymentMethod::Known(KnownMethod::Bolt11),
            PaymentMethod::Custom("custom".to_string()),
        ];

        for (i, payment_method) in payment_methods.iter().enumerate() {
            let quote = MintQuote {
                id: format!("test_quote_{}", i),
                mint_url: mint_url.clone(),
                amount: Some(Amount::from(100)),
                unit: CurrencyUnit::Sat,
                request: "test_request".to_string(),
                state: MintQuoteState::Unpaid,
                expiry: 1000000000,
                secret_key: Some(quote_signing_key.clone()),
                payment_method: payment_method.clone(),
                amount_issued: Amount::from(0),
                amount_paid: Amount::from(0),
                updated_at: 0,
                estimated_blocks: None,
                used_by_operation: None,
                version: 0,
            };

            // Store the quote
            db.add_mint_quote(quote.clone()).await.unwrap();

            // Retrieve and verify
            let retrieved = db.get_mint_quote(&quote.id).await.unwrap().unwrap();
            assert_eq!(retrieved.payment_method, *payment_method);
            assert_eq!(retrieved.secret_key, Some(quote_signing_key.clone()));
            assert_eq!(retrieved.amount_issued, Amount::from(0));
            assert_eq!(retrieved.amount_paid, Amount::from(0));
        }
    }

    #[tokio::test]
    async fn test_get_proofs_by_ys_empty_errors() {
        use cdk_common::database::Error;

        let dir = TestTempDir::new("cdk-test-proofs-by-ys-empty");
        let path = dir.path().join("wallet.sqlite");

        let config = SqliteConfig::file(path).expect("valid path");
        #[cfg(feature = "sqlcipher")]
        let config = config.with_password("password".parse().expect("non-empty key"));
        let db = WalletSqliteDatabase::new(config).await.unwrap();

        let result = db.get_proofs_by_ys(vec![]).await;
        assert!(matches!(result, Err(Error::EmptyInClause(_))));
    }

    #[tokio::test]
    async fn test_get_proofs_by_ys() {
        use cdk_common::mint_url::MintUrl;
        use cdk_common::nuts::{CurrencyUnit, Id, Proof, SecretKey};
        use cdk_common::wallet::ProofInfo;
        use cdk_common::Amount;

        let dir = TestTempDir::new("cdk-test-proofs-by-ys");
        let path = dir.path().join("wallet.sqlite");

        let config = SqliteConfig::file(path).expect("valid path");
        #[cfg(feature = "sqlcipher")]
        let config = config.with_password("password".parse().expect("non-empty key"));
        let db = WalletSqliteDatabase::new(config).await.unwrap();

        let keyset_id = Id::from_str("00deadbeef123456").unwrap();
        let mint_url = MintUrl::from_str("https://example.com").unwrap();

        let mut proof_infos = vec![];
        let mut expected_ys = vec![];

        for _i in 0..5 {
            let secret = Secret::generate();
            let secret_key = SecretKey::generate();
            let c = secret_key.public_key();
            let proof = Proof::new(Amount::from(64), keyset_id, secret, c);
            let proof_info =
                ProofInfo::new(proof, mint_url.clone(), State::Unspent, CurrencyUnit::Sat).unwrap();

            expected_ys.push(proof_info.y);
            proof_infos.push(proof_info);
        }

        db.update_proofs(proof_infos.clone(), vec![]).await.unwrap();

        // Retrieve all proofs by their Y values
        let retrieved_proofs = db.get_proofs_by_ys(expected_ys.clone()).await.unwrap();
        assert_eq!(retrieved_proofs.len(), 5);
        for retrieved_proof in &retrieved_proofs {
            assert!(expected_ys.contains(&retrieved_proof.y));
        }

        // Retrieve subset of proofs (first 3)
        let subset_ys = expected_ys[0..3].to_vec();
        let subset_proofs = db.get_proofs_by_ys(subset_ys.clone()).await.unwrap();
        assert_eq!(subset_proofs.len(), 3);
        for retrieved_proof in &subset_proofs {
            assert!(subset_ys.contains(&retrieved_proof.y));
        }

        // Retrieve with non-existent Y values returns only existing ones
        let non_existent_secret_key = SecretKey::generate();
        let non_existent_y = non_existent_secret_key.public_key();
        let mixed_ys = vec![expected_ys[0], non_existent_y, expected_ys[1]];
        let mixed_proofs = db.get_proofs_by_ys(mixed_ys).await.unwrap();
        assert_eq!(mixed_proofs.len(), 2);

        // Verify retrieved proof data matches original
        let single_y = vec![expected_ys[2]];
        let single_proof = db.get_proofs_by_ys(single_y).await.unwrap();
        assert_eq!(single_proof.len(), 1);
        assert_eq!(single_proof[0].y, proof_infos[2].y);
        assert_eq!(single_proof[0].proof.amount, proof_infos[2].proof.amount);
        assert_eq!(single_proof[0].mint_url, proof_infos[2].mint_url);
        assert_eq!(single_proof[0].state, proof_infos[2].state);
    }

    #[tokio::test]
    async fn test_get_unissued_mint_quotes() {
        use cdk_common::mint_url::MintUrl;
        use cdk_common::nuts::{CurrencyUnit, MintQuoteState, PaymentMethod};
        use cdk_common::wallet::MintQuote;
        use cdk_common::Amount;

        // Create a temporary database
        let dir = TestTempDir::new("cdk-test-unpaid-quotes");
        let path = dir.path().join("wallet.sqlite");

        let config = SqliteConfig::file(path).expect("valid path");
        #[cfg(feature = "sqlcipher")]
        let config = config.with_password("password".parse().expect("non-empty key"));
        let db = WalletSqliteDatabase::new(config).await.unwrap();

        let mint_url = MintUrl::from_str("https://example.com").unwrap();

        // Quote 1: Fully paid and issued (should NOT be returned)
        let quote1 = MintQuote {
            id: "quote_fully_paid".to_string(),
            mint_url: mint_url.clone(),
            amount: Some(Amount::from(100)),
            unit: CurrencyUnit::Sat,
            request: "test_request_1".to_string(),
            state: MintQuoteState::Paid,
            expiry: 1000000000,
            secret_key: None,
            payment_method: PaymentMethod::Known(KnownMethod::Bolt11),
            amount_issued: Amount::from(100),
            amount_paid: Amount::from(100),
            updated_at: 0,
            estimated_blocks: None,
            used_by_operation: None,
            version: 0,
        };

        // Quote 2: Paid but not yet issued (should be returned - has pending balance)
        let quote2 = MintQuote {
            id: "quote_pending_balance".to_string(),
            mint_url: mint_url.clone(),
            amount: Some(Amount::from(100)),
            unit: CurrencyUnit::Sat,
            request: "test_request_2".to_string(),
            state: MintQuoteState::Paid,
            expiry: 1000000000,
            secret_key: None,
            payment_method: PaymentMethod::Known(KnownMethod::Bolt11),
            amount_issued: Amount::from(0),
            amount_paid: Amount::from(100),
            updated_at: 0,
            estimated_blocks: None,
            used_by_operation: None,
            version: 0,
        };

        // Quote 3: Bolt12 quote with no balance (should be returned - bolt12 is reusable)
        let quote3 = MintQuote {
            id: "quote_bolt12".to_string(),
            mint_url: mint_url.clone(),
            amount: Some(Amount::from(100)),
            unit: CurrencyUnit::Sat,
            request: "test_request_3".to_string(),
            state: MintQuoteState::Unpaid,
            expiry: 1000000000,
            secret_key: None,
            payment_method: PaymentMethod::Known(KnownMethod::Bolt12),
            amount_issued: Amount::from(0),
            amount_paid: Amount::from(0),
            updated_at: 0,
            estimated_blocks: None,
            used_by_operation: None,
            version: 0,
        };

        // Quote 4: Unpaid bolt11 quote (should be returned - wallet needs to check with mint)
        let quote4 = MintQuote {
            id: "quote_unpaid".to_string(),
            mint_url: mint_url.clone(),
            amount: Some(Amount::from(100)),
            unit: CurrencyUnit::Sat,
            request: "test_request_4".to_string(),
            state: MintQuoteState::Unpaid,
            expiry: 1000000000,
            secret_key: None,
            payment_method: PaymentMethod::Known(KnownMethod::Bolt11),
            amount_issued: Amount::from(0),
            amount_paid: Amount::from(0),
            updated_at: 0,
            estimated_blocks: None,
            used_by_operation: None,
            version: 0,
        };

        // Add all quotes to the database
        db.add_mint_quote(quote1).await.unwrap();
        db.add_mint_quote(quote2.clone()).await.unwrap();
        db.add_mint_quote(quote3.clone()).await.unwrap();
        db.add_mint_quote(quote4.clone()).await.unwrap();

        // Get unissued mint quotes
        let unissued_quotes = db.get_unissued_mint_quotes().await.unwrap();

        // Should return 3 quotes: quote2, quote3, and quote4
        // - quote2: bolt11 with amount_issued = 0 (needs minting)
        // - quote3: bolt12 (always returned, reusable)
        // - quote4: bolt11 with amount_issued = 0 (check with mint if paid)
        assert_eq!(unissued_quotes.len(), 3);

        // Verify the returned quotes are the expected ones
        let quote_ids: Vec<&str> = unissued_quotes.iter().map(|q| q.id.as_str()).collect();
        assert!(quote_ids.contains(&"quote_pending_balance"));
        assert!(quote_ids.contains(&"quote_bolt12"));
        assert!(quote_ids.contains(&"quote_unpaid"));

        // Verify that fully paid and issued quote is not returned
        assert!(!quote_ids.contains(&"quote_fully_paid"));
    }

    #[tokio::test]
    async fn get_proofs_empty_spending_conditions_includes_unparsable_column() {
        use cdk_common::mint_url::MintUrl;
        use cdk_common::nuts::{CurrencyUnit, Id, Proof, SecretKey, SpendingConditions};
        use cdk_common::wallet::ProofInfo;
        use cdk_common::Amount;

        let dir = TestTempDir::new("cdk-unparsable-spending-condition");
        let path = dir.path().join("wallet.sqlite");
        let db = WalletSqliteDatabase::new(SqliteConfig::file(&path).expect("valid path"))
            .await
            .expect("open db");
        let conn = sqlite_thin::Connection::open(&path).expect("open raw sqlite");

        let mint_url = MintUrl::from_str("https://mint.example").expect("mint url");
        let keyset_id = Id::from_str("00deadbeef123456").expect("keyset id");
        let proof = Proof::new(
            Amount::from(64),
            keyset_id,
            Secret::generate(),
            SecretKey::generate().public_key(),
        );
        let proof_info = ProofInfo::new(proof, mint_url.clone(), State::Unspent, CurrencyUnit::Sat)
            .expect("proof info");

        db.update_proofs(vec![proof_info.clone()], vec![])
            .await
            .expect("insert proof");

        // Corrupt spending_condition to non-NULL unparsable JSON so row decoding yields `None`.
        conn.execute(
            "UPDATE proof SET spending_condition = 'not-valid-json' WHERE y = ?1",
            [proof_info.y.to_bytes().to_vec()],
        )
        .expect("corrupt spending_condition");

        // Empty `Some(vec![])` filter matches rows that decode to `spending_condition: None`.
        let matched = db
            .get_proofs(
                Some(mint_url.clone()),
                Some(CurrencyUnit::Sat),
                Some(vec![State::Unspent]),
                Some(vec![]),
            )
            .await
            .expect("query empty spending conditions");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].y, proof_info.y);
        assert!(matched[0].spending_condition.is_none());

        // Non-empty spending conditions filter excludes the unparsable row.
        let cond = SpendingConditions::new_p2pk(SecretKey::generate().public_key(), None);
        let unmatched = db
            .get_proofs(
                Some(mint_url),
                Some(CurrencyUnit::Sat),
                Some(vec![State::Unspent]),
                Some(vec![cond]),
            )
            .await
            .expect("query specific spending condition");
        assert!(unmatched.is_empty());

        drop(conn);
        drop(db);
    }

    /// The mint_id migration is the first to need a populated legacy database:
    /// rows whose mint_url had no `mint` row must survive it.
    #[tokio::test]
    async fn wallet_mint_id_migration_backfills_referenced_mints() {
        use cdk_common::nuts::MintQuoteState;
        use cdk_common::wallet::{
            OperationData, SwapOperationData, SwapSagaState, WalletSaga, WalletSagaState,
        };
        use cdk_common::{Amount, CurrencyUnit};

        const MINT_ID_MIGRATION: &str = "20261107000000_wallet_mint_id.sql";

        let dir = TestTempDir::new("cdk-wallet-mint-id");
        let path = dir.path().join("wallet.sqlite");

        let known = MintUrl::from_str("https://known.test").unwrap();
        let orphan = MintUrl::from_str("https://orphan.test").unwrap();
        let mint_quote_mint = MintUrl::from_str("https://mint-quote.test").unwrap();
        let melt_quote_mint = MintUrl::from_str("https://melt-quote.test").unwrap();
        let saga_mint = MintUrl::from_str("https://saga.test").unwrap();

        let saga = WalletSaga::new(
            uuid::Uuid::new_v4(),
            WalletSagaState::Swap(SwapSagaState::ProofsReserved),
            Amount::from(1000),
            saga_mint.clone(),
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(1000),
                output_amount: Amount::from(990),
                counter_start: Some(0),
                counter_end: Some(10),
                blinded_messages: None,
            }),
        );

        {
            let conn = sqlite_thin::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS migrations (
                     name TEXT PRIMARY KEY,
                     applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
                 );",
            )
            .unwrap();

            for (prefix, name, sql) in cdk_sql_common::wallet::migrations::MIGRATIONS {
                if *prefix != "sqlite" || *name == MINT_ID_MIGRATION {
                    continue;
                }
                conn.execute_batch(sql).unwrap();
                conn.execute("INSERT INTO migrations (name) VALUES (?1)", [name])
                    .unwrap();
            }

            conn.execute_batch(
                "INSERT INTO mint (mint_url, name) VALUES ('https://known.test', 'Known');
                 INSERT INTO proof (y, mint_url, state, unit, amount, keyset_id, secret, c)
                 VALUES (
                     x'0203eaee4db749b0fc7c49870d082024b2c31d889f9bc3b32473d4f1dfa3625788',
                     'https://known.test', 'UNSPENT', 'sat', 10, '00916bbf7ef91a36', 'secret-1',
                     x'0204bbffa045f28ec836117a29ea0a00d77f1d692e38cf94f72a5145bfda6d8f41'
                 );
                 INSERT INTO proof (y, mint_url, state, unit, amount, keyset_id, secret, c)
                 VALUES (
                     x'02095e3e443d98ca3dfabcebc2f9154f3656b889783f7edb8290cfb01f497e63cf',
                     'https://orphan.test', 'UNSPENT', 'sat', 7, '00916bbf7ef91a36', 'secret-2',
                     x'02174667f98114abeb741f4964bdc88a3b86efde0afa38f791094c1e07e5df3beb'
                 );
                 INSERT INTO transactions (id, mint_url, direction, amount, fee, unit, timestamp)
                 VALUES (x'05', 'https://orphan.test', 'Incoming', 5, 0, 'sat', 1);
                 INSERT INTO transaction_ys (transaction_id, position, y)
                 VALUES (
                     x'05', 0,
                     x'02194603ffa36356f4a56b7df9371fc3192472351453ec7398b8da8117e7c3e104'
                 );
                 INSERT INTO melt_quote (id, unit, amount, request, fee_reserve, expiry)
                 VALUES ('lq_no_mint', 'sat', 1, 'r', 0, 0);
                 INSERT INTO melt_quote (
                     id, mint_url, unit, amount, request, fee_reserve, expiry
                 )
                 VALUES ('lq_orphan', 'https://melt-quote.test', 'sat', 2, 'r', 0, 0);
                 INSERT INTO mint_quote (
                     id, mint_url, unit, amount, request, state, expiry, amount_paid,
                     amount_issued, updated_at
                 )
                 VALUES (
                     'mq_known', 'https://known.test', 'sat', 100, 'r', 'PAID', 9, 100, 0, 7
                 );
                 INSERT INTO mint_quote (
                     id, mint_url, unit, amount, request, state, expiry, amount_paid,
                     amount_issued, updated_at
                 )
                 VALUES (
                     'mq_orphan', 'https://mint-quote.test', 'sat', 50, 'r', 'UNPAID', 9, 0, 0, 0
                 );",
            )
            .unwrap();

            conn.execute(
                "INSERT INTO wallet_sagas (
                     id, kind, state, amount, mint_url, unit, quote_id, created_at,
                     updated_at, data, version
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                sqlite_thin::params![
                    saga.id.to_string(),
                    saga.kind.to_string(),
                    serde_json::to_string(&saga.state).unwrap(),
                    i64::try_from(u64::from(saga.amount)).unwrap(),
                    saga.mint_url.to_string(),
                    saga.unit.to_string(),
                    saga.quote_id.clone(),
                    i64::try_from(saga.created_at).unwrap(),
                    i64::try_from(saga.updated_at).unwrap(),
                    serde_json::to_string(&saga.data).unwrap(),
                    saga.version,
                ],
            )
            .unwrap();
        }

        let db = WalletSqliteDatabase::new(SqliteConfig::file(&path).expect("valid path"))
            .await
            .unwrap();

        assert_eq!(
            db.get_proofs(None, None, None, None).await.unwrap().len(),
            2
        );
        assert_eq!(
            db.get_proofs(Some(orphan.clone()), None, None, None)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.list_transactions(Some(orphan.clone()), None, None)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.get_balance(Some(orphan.clone()), None, None, None)
                .await
                .unwrap(),
            7
        );

        let mints = db.get_mints().await.unwrap();
        assert!(mints.contains_key(&known));
        assert!(!mints.contains_key(&orphan));
        assert!(db.get_mint(orphan.clone()).await.unwrap().is_none());

        assert_eq!(
            db.get_melt_quote("lq_no_mint")
                .await
                .unwrap()
                .unwrap()
                .mint_url,
            None
        );
        assert_eq!(
            db.get_melt_quote("lq_orphan")
                .await
                .unwrap()
                .unwrap()
                .mint_url,
            Some(melt_quote_mint)
        );

        let mint_quote = db.get_mint_quote("mq_known").await.unwrap().unwrap();
        assert_eq!(mint_quote.mint_url, known);
        assert_eq!(mint_quote.state, MintQuoteState::Paid);
        assert_eq!(mint_quote.amount, Some(Amount::from(100)));
        assert_eq!(mint_quote.amount_paid, Amount::from(100));
        assert_eq!(mint_quote.updated_at, 7);
        assert_eq!(
            db.get_mint_quote("mq_orphan")
                .await
                .unwrap()
                .unwrap()
                .mint_url,
            mint_quote_mint
        );

        assert_eq!(db.get_saga(&saga.id).await.unwrap(), Some(saga.clone()));

        drop(db);

        let migration_rows = || {
            sqlite_thin::Connection::open(&path)
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM migrations WHERE name = ?1",
                    [MINT_ID_MIGRATION],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
        };
        assert_eq!(migration_rows(), 1);

        let db = WalletSqliteDatabase::new(SqliteConfig::file(&path).expect("valid path"))
            .await
            .unwrap();
        assert_eq!(migration_rows(), 1);
        assert_eq!(
            db.get_proofs(None, None, None, None).await.unwrap().len(),
            2
        );
        assert_eq!(db.get_saga(&saga.id).await.unwrap(), Some(saga));
        assert!(db.get_mint_quote("mq_orphan").await.unwrap().is_some());
        assert!(db.get_melt_quote("lq_no_mint").await.unwrap().is_some());
        assert_eq!(
            db.list_transactions(Some(orphan), None, None)
                .await
                .unwrap()
                .len(),
            1
        );
    }
}
