//! Durable SQLite KV store configuration for the standalone payment processor.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context};
use cdk_common::database::DynKVStore;
use cdk_sqlite::MintSqliteDatabase;

/// Environment variable configuring the durable SQLite path for processor KV state.
pub const ENV_DB_PATH: &str = "CDK_PAYMENT_PROCESSOR_DB_PATH";

/// Default durable SQLite path used for the CLN backend when [`ENV_DB_PATH`] is unset.
pub const DEFAULT_CLN_DB_PATH: &str = "payment-processor-cln.sqlite";

/// Default durable SQLite path used for the LND backend when [`ENV_DB_PATH`] is unset.
pub const DEFAULT_LND_DB_PATH: &str = "payment-processor-lnd.sqlite";

fn validate_durable_sqlite_path(raw: &str) -> anyhow::Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!(
            "{ENV_DB_PATH} must point to a durable SQLite file path, not an empty path, in-memory database, or SQLite URI"
        );
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.contains(":memory:") || lower.starts_with("file:") {
        bail!(
            "{ENV_DB_PATH} must point to a durable SQLite file path, not an empty path, in-memory database, or SQLite URI"
        );
    }

    Ok(trimmed)
}

/// Resolve and validate the durable SQLite path from the optional
/// [`ENV_DB_PATH`] environment variable value.
///
/// An unset variable selects `default_path`. An explicitly set empty,
/// whitespace-only, in-memory (`:memory:`), or `file:` SQLite URI path is
/// rejected.
pub fn resolve_db_path(env_value: Option<&str>, default_path: &str) -> anyhow::Result<PathBuf> {
    let raw = env_value.unwrap_or(default_path);
    let trimmed = validate_durable_sqlite_path(raw)?;
    Ok(PathBuf::from(trimmed))
}

/// Resolve and validate the durable SQLite path from an optional raw OS
/// environment value (such as [`std::env::var_os`]).
///
/// An unset variable selects `default_path`. Non-UTF-8 values and explicit
/// empty, whitespace-only, in-memory, or `file:` SQLite URI paths are rejected.
pub fn resolve_db_path_os(
    env_value: Option<&OsStr>,
    default_path: &str,
) -> anyhow::Result<PathBuf> {
    let env_str = match env_value {
        Some(raw) => match raw.to_str() {
            Some(valid) => Some(valid),
            None => bail!("{ENV_DB_PATH} must be valid UTF-8"),
        },
        None => None,
    };
    resolve_db_path(env_str, default_path)
}

/// Open a durable file-backed SQLite database for payment-processor KV state,
/// rejecting non-UTF-8, empty, in-memory, and `file:` SQLite URI paths.
pub async fn open_durable_sqlite_store(db_path: &Path) -> anyhow::Result<DynKVStore> {
    let path_str = match db_path.to_str() {
        Some(path_str) => path_str,
        None => bail!("{ENV_DB_PATH} must be valid UTF-8"),
    };
    let normalized = PathBuf::from(validate_durable_sqlite_path(path_str)?);

    if let Some(parent) = normalized.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "Failed to create parent directory '{}' for durable SQLite store (configure via {ENV_DB_PATH})",
                    parent.display()
                )
            })?;
        }
    }

    let db = MintSqliteDatabase::new(normalized.clone())
        .await
        .with_context(|| {
            format!(
                "Failed to open durable SQLite store at '{}' (configure via {ENV_DB_PATH})",
                normalized.display()
            )
        })?;

    Ok(Arc::new(db))
}

#[cfg(test)]
mod tests {
    use std::env;

    use super::*;

    #[test]
    fn resolve_db_path_uses_default_only_when_unset() {
        assert_eq!(
            resolve_db_path(None, DEFAULT_LND_DB_PATH).unwrap(),
            PathBuf::from(DEFAULT_LND_DB_PATH)
        );
        assert_eq!(
            resolve_db_path(None, DEFAULT_CLN_DB_PATH).unwrap(),
            PathBuf::from(DEFAULT_CLN_DB_PATH)
        );
        assert_eq!(
            resolve_db_path(Some(" /var/lib/cdk/lnd.sqlite "), DEFAULT_LND_DB_PATH).unwrap(),
            PathBuf::from("/var/lib/cdk/lnd.sqlite")
        );

        for invalid in [
            "",
            "   ",
            "\t\n",
            ":memory:",
            " :MEMORY: ",
            "file::memory:?cache=shared",
            "file:%3amemory%3a",
            "file:processor?mode=memory&cache=shared",
            "file:processor?mode=%6demory",
            "file:processor?vfs=memdb",
            "FILE:processor?cache=shared&MODE=MEMORY",
            "file:/var/lib/cdk/lnd.sqlite",
            "file:?cache=shared",
        ] {
            let err = resolve_db_path(Some(invalid), DEFAULT_LND_DB_PATH)
                .expect_err("explicit empty, ephemeral, or URI SQLite path must be rejected");
            assert!(
                err.to_string().contains(ENV_DB_PATH),
                "error for {invalid:?} should mention {ENV_DB_PATH}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn durable_sqlite_store_rejects_ephemeral_and_uri_paths() {
        for invalid in [
            "",
            "   ",
            ":memory:",
            "file::memory:?cache=shared",
            "file:%3amemory%3a",
            "file:processor?mode=memory&cache=shared",
            "file:processor?mode=%6demory",
            "file:processor?vfs=memdb",
            "FILE:processor?cache=shared&MODE=MEMORY#frag",
            "file:/tmp/cdk-processor.sqlite",
            " file:processor.sqlite",
        ] {
            let err = open_durable_sqlite_store(Path::new(invalid))
                .await
                .err()
                .expect("ephemeral or URI SQLite path must be rejected");
            assert!(err.to_string().contains(ENV_DB_PATH));
        }
    }

    #[tokio::test]
    async fn durable_sqlite_store_persists_kv_state_across_reopen() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = env::temp_dir().join(format!(
            "cdk-payment-processor-kv-{}-{}.sqlite",
            std::process::id(),
            unique
        ));

        {
            let store = open_durable_sqlite_store(&db_path).await.unwrap();
            let mut tx = store.begin_transaction().await.unwrap();
            tx.kv_write("ns", "sub", "last_settle_index", b"42")
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }

        {
            let reopened = open_durable_sqlite_store(&db_path).await.unwrap();
            let value = reopened
                .kv_read("ns", "sub", "last_settle_index")
                .await
                .unwrap();
            assert_eq!(value.as_deref(), Some(b"42".as_slice()));
        }

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("sqlite-shm"));
    }

    #[tokio::test]
    async fn durable_sqlite_store_open_error_mentions_env_var_and_path() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base_dir = env::temp_dir().join(format!(
            "cdk-payment-processor-kv-err-{}-{}",
            std::process::id(),
            unique
        ));
        std::fs::create_dir_all(&base_dir).unwrap();

        // Opening an existing directory as a SQLite file triggers MintSqliteDatabase::new failure.
        let dir_err = open_durable_sqlite_store(&base_dir)
            .await
            .err()
            .expect("opening a directory as a SQLite file must fail");
        let dir_err_msg = dir_err.to_string();
        assert!(
            dir_err_msg.contains(ENV_DB_PATH),
            "error should mention {ENV_DB_PATH}: {dir_err_msg}"
        );
        assert!(
            dir_err_msg.contains(&base_dir.display().to_string()),
            "error should mention path: {dir_err_msg}"
        );

        // Using a regular file as the parent directory triggers create_dir_all failure.
        let blocker_file = base_dir.join("not-a-dir");
        std::fs::write(&blocker_file, b"x").unwrap();
        let blocked_db_path = blocker_file.join("processor.sqlite");
        let parent_err = open_durable_sqlite_store(&blocked_db_path)
            .await
            .err()
            .expect("non-directory parent must fail");
        let parent_err_msg = parent_err.to_string();
        assert!(
            parent_err_msg.contains(ENV_DB_PATH),
            "error should mention {ENV_DB_PATH}: {parent_err_msg}"
        );
        assert!(
            parent_err_msg.contains(&blocker_file.display().to_string()),
            "error should mention parent path: {parent_err_msg}"
        );

        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_db_path_os_rejects_non_utf8_values() {
        use std::os::unix::ffi::OsStrExt;

        assert_eq!(
            resolve_db_path_os(None, DEFAULT_LND_DB_PATH).unwrap(),
            PathBuf::from(DEFAULT_LND_DB_PATH)
        );
        assert_eq!(
            resolve_db_path_os(None, DEFAULT_CLN_DB_PATH).unwrap(),
            PathBuf::from(DEFAULT_CLN_DB_PATH)
        );
        assert_eq!(
            resolve_db_path_os(
                Some(OsStr::new("/var/lib/cdk/lnd.sqlite")),
                DEFAULT_LND_DB_PATH,
            )
            .unwrap(),
            PathBuf::from("/var/lib/cdk/lnd.sqlite")
        );

        let non_utf8 = OsStr::from_bytes(b"/var/lib/cdk/\xff.sqlite");
        let err = resolve_db_path_os(Some(non_utf8), DEFAULT_LND_DB_PATH)
            .expect_err("non-UTF-8 env var must be rejected instead of falling back");
        assert!(
            err.to_string().contains(ENV_DB_PATH),
            "error should mention {ENV_DB_PATH}: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn durable_sqlite_store_rejects_non_utf8_paths() {
        use std::os::unix::ffi::OsStrExt;

        let non_utf8 = Path::new(OsStr::from_bytes(b"/tmp/cdk-\xff.sqlite"));
        let err = open_durable_sqlite_store(non_utf8)
            .await
            .err()
            .expect("non-UTF-8 SQLite path must be rejected");
        assert!(
            err.to_string().contains(ENV_DB_PATH),
            "error should mention {ENV_DB_PATH}: {err}"
        );
    }
}
