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

        let backend = SqliteBackend::new(config).expect("backend");
        let db = backend.acquire().await;
        assert!(db.is_ok());
        drop(db);
        backend.close().await.expect("close backend");
    }

    #[tokio::test]
    async fn exhausted_in_memory_pool_times_out() {
        let config = SqliteConfig::memory();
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
            let backend = SqliteBackend::new(SqliteConfig::memory()).expect("backend");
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

            let backend = SqliteBackend::new(config).expect("backend");

            let conn = backend.acquire().await.expect("valid connection");

            query(include_str!("../../tests/legacy-sqlx.sql"))
                .expect("query")
                .batch(&conn)
                .await
                .expect("create former db failed");
        }

        let config = SqliteConfig::file(&file).expect("valid path");
        #[cfg(feature = "sqlcipher")]
        let config = config.with_password("test".parse().expect("non-empty key"));
        let conn = MintSqliteDatabase::new(config).await;

        assert!(conn.is_ok(), "Failed with {:?}", conn.unwrap_err());
    }

    #[tokio::test]
    async fn auth_legacy_mixed_case_protected_endpoints_are_updated_and_removed() {
        use std::collections::HashMap;

        use cdk_common::nut21::{Method, ProtectedEndpoint, RoutePath};
        use cdk_common::AuthRequired;
        use cdk_sql_common::stmt::Column;

        let temp_dir = TestTempDir::new("cdk-legacy-mixed-case-auth");
        let path = temp_dir.path().join("auth.sqlite");

        let config = SqliteConfig::file(&path).expect("valid path");
        #[cfg(feature = "sqlcipher")]
        let config = config.with_password("test".parse().expect("non-empty key"));

        let db = MintSqliteAuthDatabase::new(config.clone())
            .await
            .expect("auth database");
        let raw_backend = SqliteBackend::new(config).expect("raw backend");
        let conn = raw_backend.acquire().await.expect("raw connection");

        // Seed legacy mixed-case serialized JSON rows directly as stored by earlier versions.
        let legacy_rows = [
            (
                r#"{"method":"POST","path":"/v1/mint/quote/BOLT11"}"#,
                r#""Clear""#,
            ),
            (
                r#"{"method":"POST","path":"/v1/mint/PayPal"}"#,
                r#""Clear""#,
            ),
            (r#"{"method":"POST","path":"/v1/mint/BOLT*"}"#, r#""Clear""#),
        ];
        for (endpoint_json, auth_json) in legacy_rows {
            query(r#"INSERT INTO protected_endpoints (endpoint, auth) VALUES (:endpoint, :auth)"#)
                .expect("insert query")
                .bind("endpoint", endpoint_json)
                .bind("auth", auth_json)
                .execute(&conn)
                .await
                .expect("seed legacy row");
        }

        // Lookups find legacy mixed-case rows even before any write runs.
        assert_eq!(
            db.get_auth_for_endpoint(ProtectedEndpoint::new(
                Method::Post,
                RoutePath::MintQuote("bolt11".to_string()),
            ))
            .await
            .expect("lookup mint quote"),
            Some(AuthRequired::Clear)
        );
        assert_eq!(
            db.get_auth_for_endpoint(ProtectedEndpoint::new(
                Method::Post,
                RoutePath::Wildcard("/v1/mint/bolt".to_string()),
            ))
            .await
            .expect("lookup wildcard"),
            Some(AuthRequired::Clear)
        );

        // Updating directly via add_protected_endpoints without removing first replaces the legacy rows.
        {
            let mut tx = db.begin_transaction().await.expect("tx");
            tx.add_protected_endpoints(HashMap::from([
                (
                    ProtectedEndpoint::new(
                        Method::Post,
                        RoutePath::MintQuote("bolt11".to_string()),
                    ),
                    AuthRequired::Blind,
                ),
                (
                    ProtectedEndpoint::new(
                        Method::Post,
                        RoutePath::Wildcard("/v1/mint/bolt".to_string()),
                    ),
                    AuthRequired::Blind,
                ),
            ]))
            .await
            .expect("update endpoints");
            tx.commit().await.expect("commit");
        }

        // Removing a legacy mixed-case row by its normalized endpoint deletes the stale row.
        {
            let mut tx = db.begin_transaction().await.expect("tx");
            tx.remove_protected_endpoints(vec![ProtectedEndpoint::new(
                Method::Post,
                RoutePath::Mint("paypal".to_string()),
            )])
            .await
            .expect("remove legacy endpoint");
            tx.commit().await.expect("commit");
        }

        let raw_rows: HashMap<String, String> =
            query(r#"SELECT endpoint, auth FROM protected_endpoints"#)
                .expect("select query")
                .fetch_all(&conn)
                .await
                .expect("fetch raw rows")
                .into_iter()
                .map(|row| match (&row[0], &row[1]) {
                    (Column::Text(endpoint), Column::Text(auth)) => {
                        (endpoint.clone(), auth.clone())
                    }
                    other => panic!("unexpected row types: {other:?}"),
                })
                .collect();

        assert_eq!(
            raw_rows,
            HashMap::from([
                (
                    r#"{"method":"POST","path":"/v1/mint/quote/bolt11"}"#.to_string(),
                    r#""Blind""#.to_string(),
                ),
                (
                    r#"{"method":"POST","path":"/v1/mint/bolt*"}"#.to_string(),
                    r#""Blind""#.to_string(),
                ),
            ])
        );
    }
}
