//! SQLite Mint

use cdk_sql_common::mint::SQLMintAuthDatabase;
use cdk_sql_common::SQLMintDatabase;

use crate::SqliteBackend;

pub mod memory;

/// Mint SQLite implementation
pub type MintSqliteDatabase = SQLMintDatabase<SqliteBackend>;

/// Mint Auth database
pub type MintSqliteAuthDatabase = SQLMintAuthDatabase<SqliteBackend>;

#[cfg(test)]
mod test {
    use std::fs::remove_file;
    use std::str::FromStr;
    use std::sync::Arc;
    use std::time::Duration;

    use cdk_common::database::{self, MintAuthDatabase};
    use cdk_common::secret::Secret;
    use cdk_common::{mint_db_test, AuthProof, Id, SecretKey, State};
    use cdk_sql_common::database::SqlBackend;
    use cdk_sql_common::stmt::query;

    use super::*;
    use crate::common::Config;
    use crate::test_utils::TestTempDir;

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
        let config: Config = file.0.as_str().into();

        let backend = SqliteBackend::new(config).expect("backend");
        let db = backend.acquire().await;
        assert!(db.is_ok());
        drop(db);
        backend.close().await.expect("close backend");
    }

    #[tokio::test]
    async fn exhausted_in_memory_pool_times_out() {
        let config: Config = ":memory:".into();
        let backend = SqliteBackend::new(config).expect("backend");

        let _conn = backend.acquire().await.expect("valid connection");
        let result = backend
            .inner
            .pool()
            .timeout_get(&deadpool::managed::Timeouts {
                wait: Some(Duration::from_millis(10)),
                ..Default::default()
            })
            .await;

        assert!(matches!(
            result,
            Err(deadpool::managed::PoolError::Timeout(_))
        ));
    }

    #[tokio::test]
    async fn cloned_config_creates_independent_in_memory_databases() {
        let config: Config = ":memory:".into();
        let _first = MintSqliteDatabase::new(config.clone())
            .await
            .expect("first database");
        let _second = MintSqliteDatabase::new(config)
            .await
            .expect("independent second database");
    }

    #[test]
    fn discarded_in_memory_connection_is_not_replaced() {
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
        };

        // Dropping the runtime drops the unpolled rollback task, which discards
        // the connection and with it the in-memory database.
        let first = runtime();
        let backend = first.block_on(async {
            let backend = SqliteBackend::new(Config::from(":memory:")).expect("backend");
            let tx = backend.begin_transaction().await.expect("transaction");
            drop(tx);
            backend
        });
        drop(first);

        runtime().block_on(async {
            assert!(backend.acquire().await.is_err());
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

        #[cfg(not(feature = "sqlcipher"))]
        let db = Arc::new(
            MintSqliteAuthDatabase::new(&path)
                .await
                .expect("auth database"),
        );
        #[cfg(feature = "sqlcipher")]
        let db = Arc::new(
            MintSqliteAuthDatabase::new((path, "test".parse().expect("non-empty key")))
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
            #[cfg(not(feature = "sqlcipher"))]
            let config: Config = file.clone().into();
            #[cfg(feature = "sqlcipher")]
            let config: Config = (file.clone(), "test".parse().expect("non-empty key")).into();

            let backend = SqliteBackend::new(config).expect("backend");

            let conn = backend.acquire().await.expect("valid connection");

            query(include_str!("../../tests/legacy-sqlx.sql"))
                .expect("query")
                .batch(&conn)
                .await
                .expect("create former db failed");
        }

        #[cfg(not(feature = "sqlcipher"))]
        let conn = MintSqliteDatabase::new(&file).await;

        #[cfg(feature = "sqlcipher")]
        let conn = MintSqliteDatabase::new((file, "test".parse().expect("non-empty key"))).await;

        assert!(conn.is_ok(), "Failed with {:?}", conn.unwrap_err());
    }
}
