//! SQLite storage backend for cdk

mod backend;
mod common;
mod connection;
mod manager;
mod query;
mod sqlcipher_key;

pub use self::backend::SqliteBackend;
pub use self::common::{SqliteConfig, SqliteConfigError, SqliteConnectionManager};
pub use self::connection::{SqliteConnection, SqliteTransaction};
pub use self::sqlcipher_key::{SqlcipherKey, SqlcipherKeyError};

#[cfg(feature = "mint")]
pub mod mint;
#[cfg(feature = "wallet")]
pub mod wallet;

#[cfg(feature = "mint")]
pub use mint::MintSqliteDatabase;
#[cfg(feature = "wallet")]
pub use wallet::WalletSqliteDatabase;

#[cfg(test)]
pub(crate) mod test_utils {
    use std::path::{Path, PathBuf};

    pub(crate) struct TestTempDir(PathBuf);

    impl TestTempDir {
        pub(crate) fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
