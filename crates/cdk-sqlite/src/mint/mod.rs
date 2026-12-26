//! SQLite Mint

use cdk_sql_common::mint::SQLMintAuthDatabase;
use cdk_sql_common::pool::PoolBackend;
use cdk_sql_common::SQLMintDatabase;

use crate::common::SqliteConnectionManager;

pub mod memory;

/// Mint SQLite implementation
pub type MintSqliteDatabase = SQLMintDatabase<PoolBackend<SqliteConnectionManager>>;

/// Mint Auth database
pub type MintSqliteAuthDatabase = SQLMintAuthDatabase<PoolBackend<SqliteConnectionManager>>;

#[cfg(test)]
mod test {
    mod accounting;

    use std::fs::remove_file;
    use std::str::FromStr;
    use std::sync::Arc;
    use std::time::Duration;

    use cdk_common::database::{self, MintAuthDatabase};
    use cdk_common::secret::Secret;
    use cdk_common::{mint_db_test, AuthProof, Id, SecretKey, State};
    use cdk_sql_common::database::ConnectionWithTransaction;
    use cdk_sql_common::pool::Pool;
    use cdk_sql_common::stmt::query;

    use super::*;
    use crate::test_utils::TestTempDir;
    use crate::SqliteConfig;

    async fn provide_db(_test_name: String) -> MintSqliteDatabase {
        memory::empty().await.unwrap()
    }

    mint_db_test!(provide_db);

    #[tokio::test]
    async fn bug_opening_relative_path() {
        struct RelativeFileGuard(String);

        impl Drop for RelativeFileGuard {
            fn drop(&mut self) {
                for suffix in ["", "-wal", "-shm"] {
                    let _ = remove_file(format!("{}{suffix}", self.0));
                }
            }
        }

        let file = RelativeFileGuard(format!("cdk-sqlite-relative-{}.db", uuid::Uuid::new_v4()));
        let config = SqliteConfig::file(&file.0).expect("valid path");

        let pool = Pool::<SqliteConnectionManager>::new(config);
        let db = pool.get().await;
        assert!(db.is_ok());
        drop(db);
        drop(pool);
    }

    #[tokio::test]
    async fn exhausted_in_memory_pool_times_out() {
        let config = SqliteConfig::memory();
        let pool = Pool::<SqliteConnectionManager>::new(config);

        let _conn = pool.get().await.expect("valid connection");
        let result = pool.get_timeout(Duration::from_millis(10)).await;

        assert!(matches!(result, Err(cdk_sql_common::pool::Error::Timeout)));
    }

    #[tokio::test]
    async fn cloned_config_creates_independent_in_memory_databases() {
        let config = SqliteConfig::memory();
        let _first = MintSqliteDatabase::new(config.clone())
            .await
            .expect("first database");
        let _second = MintSqliteDatabase::new(config)
            .await
            .expect("independent second database");
    }

    #[test]
    fn discarded_in_memory_connection_is_not_replaced() {
        let config = SqliteConfig::memory();
        let pool = Pool::<SqliteConnectionManager>::new(config);
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
        };

        // Dropping the runtime drops the unpolled rollback task, which discards
        // the connection and with it the in-memory database.
        let first = runtime();
        first.block_on(async {
            let conn = pool.get().await.expect("valid connection");
            let tx = ConnectionWithTransaction::new(conn)
                .await
                .expect("transaction");
            drop(tx);
        });
        drop(first);

        runtime().block_on(async {
            assert!(matches!(
                pool.get().await,
                Err(cdk_sql_common::pool::Error::Resource(_))
            ));
        });
    }

    async fn spend_auth_proof(
        db: Arc<MintSqliteAuthDatabase>,
        proof: AuthProof,
    ) -> Result<(), database::Error> {
        let mut tx = db.as_ref().begin_transaction().await?;
        tx.add_proof(proof).await?;
        tx.commit().await
    }

    #[tokio::test]
    async fn concurrent_blind_auth_proof_spend_allows_one_request() {
        let temp_dir = TestTempDir::new("cdk-blind-auth-replay");
        let path = temp_dir.path().join("auth.sqlite");

        let config = SqliteConfig::file(&path).expect("valid path");
        #[cfg(feature = "sqlcipher")]
        let config = config.with_password("test".parse().expect("non-empty key"));
        let db = Arc::new(
            MintSqliteAuthDatabase::new(config)
                .await
                .expect("auth database"),
        );

        let proof = AuthProof {
            keyset_id: Id::from_str("00916bbf7ef91a36").expect("valid keyset id"),
            secret: Secret::generate(),
            c: SecretKey::generate().public_key(),
            dleq: None,
        };
        let y = proof.y().expect("proof y");

        let (first, second) = tokio::join!(
            spend_auth_proof(db.clone(), proof.clone()),
            spend_auth_proof(db.clone(), proof)
        );

        assert!(matches!(
            (&first, &second),
            (Ok(()), Err(database::Error::Duplicate)) | (Err(database::Error::Duplicate), Ok(()))
        ));
        assert_eq!(
            db.get_proofs_states(&[y]).await.expect("proof state"),
            vec![Some(State::Spent)]
        );

        drop(db);
    }

    #[tokio::test]
    async fn open_legacy_and_migrate() {
        let temp_dir = TestTempDir::new("cdk-legacy-migrate");
        let file = temp_dir.path().join("db.sqlite");

        {
            let config = SqliteConfig::file(&file).expect("valid path");
            #[cfg(feature = "sqlcipher")]
            let config = config.with_password("test".parse().expect("non-empty key"));

            let pool = Pool::<SqliteConnectionManager>::new(config);

            let conn = pool.get().await.expect("valid connection");

            query(include_str!("../../tests/legacy-sqlx.sql"))
                .expect("query")
                .batch(&*conn)
                .await
                .expect("create former db failed");
        }

        let config = SqliteConfig::file(&file).expect("valid path");
        #[cfg(feature = "sqlcipher")]
        let config = config.with_password("test".parse().expect("non-empty key"));
        let conn = MintSqliteDatabase::new(config).await;

        assert!(conn.is_ok(), "Failed with {:?}", conn.unwrap_err());
    }
}
