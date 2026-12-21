use std::sync::Arc;

use cdk_common::database::{Error as CdkDatabaseError, WalletDatabase as CdkWalletDatabase};
use cdk_sqlite::wallet::WalletSqliteDatabase as CdkWalletSqliteDatabase;

use crate::{
    CurrencyUnit, FfiError, FfiWalletDatabaseWrapper, Id, KeySet, KeySetInfo, Keys, MeltQuote,
    MintInfo, MintQuote, MintUrl, P2PKSigningKey, ProofInfo, ProofState, PublicKey,
    SpendingConditions, Transaction, TransactionDirection, TransactionId, WalletDatabase,
};

/// FFI-compatible SQLite wallet database.
///
/// Wallet methods can write to this database from FFI calls that mint, receive,
/// recover, subscribe, or check quote/proof state. Mobile host apps own
/// lifecycle handling for the database file: choose a durable app-owned path,
/// avoid interrupting writes during background transitions, and use platform
/// facilities such as iOS `beginBackgroundTask` when an operation must finish
/// after backgrounding.
#[derive(uniffi::Object)]
pub struct WalletSqliteDatabase {
    inner: Arc<FfiWalletDatabaseWrapper<CdkWalletSqliteDatabase, CdkDatabaseError>>,
    // Keep the runtime alive so async pool operations work in FFI contexts.
    _runtime: crate::runtime::RuntimeGuard,
}

impl WalletSqliteDatabase {
    fn from_native(
        db: CdkWalletSqliteDatabase,
        runtime: crate::runtime::RuntimeGuard,
    ) -> Arc<Self> {
        let wrapped = Arc::new(Self {
            inner: FfiWalletDatabaseWrapper::new(db),
            _runtime: runtime,
        });
        crate::database::register_native_wallet_db(&wrapped, wrapped.inner.inner_arc());
        wrapped
    }
}

#[uniffi::export]
impl WalletSqliteDatabase {
    /// Create a new SQLite wallet database at `file_path`.
    ///
    /// Wallet operations may later write to this database. Mobile hosts are
    /// responsible for choosing a durable file location and coordinating app
    /// lifecycle transitions around write-capable wallet calls.
    #[uniffi::constructor]
    pub fn new(file_path: String) -> Result<Arc<Self>, FfiError> {
        let rt = crate::runtime::RuntimeGuard::new().map_err(FfiError::internal)?;
        let db = rt
            .block_on(async move { CdkWalletSqliteDatabase::new(file_path.as_str()).await })
            .map_err(FfiError::internal)?;
        Ok(Self::from_native(db, rt))
    }

    /// Create an in-memory database
    #[uniffi::constructor]
    pub fn new_in_memory() -> Result<Arc<Self>, FfiError> {
        let rt = crate::runtime::RuntimeGuard::new().map_err(FfiError::internal)?;
        let db = rt
            .block_on(async move { cdk_sqlite::wallet::memory::empty().await })
            .map_err(FfiError::internal)?;
        Ok(Self::from_native(db, rt))
    }
}

impl Drop for WalletSqliteDatabase {
    fn drop(&mut self) {
        crate::database::unregister_native_wallet_db(self);
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletSqliteDatabase {
    /// Close this database and all wallets sharing it after stopping their operations.
    ///
    /// Waits for pending database operations and cleanup. Await this before copying
    /// the database file; dropping a handle alone does not wait for closure.
    pub async fn close_database(&self) -> Result<(), FfiError> {
        self.inner.inner().close().await.map_err(FfiError::database)
    }
}

// Use macro to implement WalletDatabase trait - delegates all methods to inner
crate::impl_ffi_wallet_database!(WalletSqliteDatabase);

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn close_database_is_idempotent_and_persists_before_backup() {
        let dir = std::env::temp_dir().join(format!("cdk-ffi-sqlite-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir should be created");
        let path = dir.join("wallet.sqlite");
        let backup = dir.join("backup.sqlite");

        let db = WalletSqliteDatabase::new(path.to_string_lossy().into_owned())
            .expect("sqlite db should open");
        db.kv_write(
            "backup".to_string(),
            "test".to_string(),
            "key".to_string(),
            b"committed".to_vec(),
        )
        .await
        .expect("kv write should succeed");

        let (first, second) = tokio::join!(db.close_database(), db.close_database());
        first.expect("first close should succeed");
        second.expect("second close should succeed");

        let err = db
            .kv_read("backup".to_string(), "test".to_string(), "key".to_string())
            .await
            .expect_err("closed database must reject queries");
        assert!(
            err.to_string().to_lowercase().contains("closed"),
            "unexpected error after close: {err}"
        );

        std::fs::copy(&path, &backup).expect("backup copy should succeed");
        let reopened = WalletSqliteDatabase::new(backup.to_string_lossy().into_owned())
            .expect("backup db should open");
        let value = reopened
            .kv_read("backup".to_string(), "test".to_string(), "key".to_string())
            .await
            .expect("kv read on backup should succeed");
        assert_eq!(value, Some(b"committed".to_vec()));
        reopened
            .close_database()
            .await
            .expect("reopened db should close");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
