//! FFI Database bindings

use core::fmt;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use cdk_common::bitcoin::bip32::DerivationPath;
use cdk_common::database::WalletDatabase as CdkWalletDatabase;
use cdk_common::wallet::WalletSaga;
use uniffi::deps::async_compat::CompatExt;

use crate::error::FfiError;
#[cfg(feature = "postgres")]
use crate::postgres::WalletPostgresDatabase;
use crate::sqlite::WalletSqliteDatabase;
use crate::types::*;

// Keep foreign callback and conversion failures in the existing database error
// category, preserving their display text at the Rust database boundary.
fn into_database_error<E>(error: E) -> cdk::cdk_database::Error
where
    E: std::fmt::Display,
{
    cdk::cdk_database::Error::Database(error.to_string().into())
}

/// FFI-compatible wallet database trait with all read and write operations
/// This trait mirrors the CDK WalletDatabase trait structure
#[uniffi::export(with_foreign)]
#[async_trait::async_trait]
pub trait WalletDatabase: Send + Sync {
    // ========== Read methods ==========

    /// Get mint from storage
    async fn get_mint(&self, mint_url: MintUrl) -> Result<Option<MintInfo>, FfiError>;

    /// Get all mints from storage
    async fn get_mints(&self) -> Result<HashMap<MintUrl, Option<MintInfo>>, FfiError>;

    /// Get mint keysets for mint url
    async fn get_mint_keysets(
        &self,
        mint_url: MintUrl,
    ) -> Result<Option<Vec<KeySetInfo>>, FfiError>;

    /// Get mint keyset by id
    async fn get_keyset_by_id(&self, keyset_id: Id) -> Result<Option<KeySetInfo>, FfiError>;

    /// Get mint quote from storage
    async fn get_mint_quote(&self, quote_id: String) -> Result<Option<MintQuote>, FfiError>;

    /// Get mint quotes from storage
    async fn get_mint_quotes(&self) -> Result<Vec<MintQuote>, FfiError>;

    /// Get unissued mint quotes from storage
    /// Returns bolt11 quotes where nothing has been issued yet (amount_issued = 0) and all bolt12 quotes.
    async fn get_unissued_mint_quotes(&self) -> Result<Vec<MintQuote>, FfiError>;

    /// Get melt quote from storage
    async fn get_melt_quote(&self, quote_id: String) -> Result<Option<MeltQuote>, FfiError>;

    /// Get melt quotes from storage
    async fn get_melt_quotes(&self) -> Result<Vec<MeltQuote>, FfiError>;

    /// Get Keys from storage
    async fn get_keys(&self, id: Id) -> Result<Option<Keys>, FfiError>;

    /// Get proofs from storage
    async fn get_proofs(
        &self,
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        state: Option<Vec<ProofState>>,
        spending_conditions: Option<Vec<SpendingConditions>>,
    ) -> Result<Vec<ProofInfo>, FfiError>;

    /// Get proofs by Y values
    async fn get_proofs_by_ys(&self, ys: Vec<PublicKey>) -> Result<Vec<ProofInfo>, FfiError>;

    /// Get balance, optionally filtered by keyset IDs
    ///
    /// The wallet relies on this filter to keep proofs from expired keysets
    /// out of the spendable balance, so implementations must apply it:
    ///
    /// - `Include` counts only proofs on the listed keysets. An empty list
    ///   matches nothing and returns zero.
    /// - `Exclude` counts every proof except those on the listed keysets. An
    ///   empty list excludes nothing and behaves like no filter.
    /// - Duplicate IDs in either list must not change the result.
    async fn get_balance(
        &self,
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        state: Option<Vec<ProofState>>,
        keyset_filter: Option<BalanceKeysetFilter>,
    ) -> Result<u64, FfiError>;

    /// Get transaction from storage
    async fn get_transaction(
        &self,
        transaction_id: TransactionId,
    ) -> Result<Option<Transaction>, FfiError>;

    /// List transactions from storage
    async fn list_transactions(
        &self,
        mint_url: Option<MintUrl>,
        direction: Option<TransactionDirection>,
        unit: Option<CurrencyUnit>,
    ) -> Result<Vec<Transaction>, FfiError>;

    /// Read a value from the KV store
    async fn kv_read(
        &self,
        primary_namespace: String,
        secondary_namespace: String,
        key: String,
    ) -> Result<Option<Vec<u8>>, FfiError>;

    /// List keys in a namespace
    async fn kv_list(
        &self,
        primary_namespace: String,
        secondary_namespace: String,
    ) -> Result<Vec<String>, FfiError>;

    /// Add P2PK signing key to storage
    async fn add_p2pk_key(
        &self,
        pubkey: PublicKey,
        derivation_path: String,
        derivation_index: u32,
    ) -> Result<(), FfiError>;

    /// Get P2PK signing key from storage
    async fn get_p2pk_key(&self, pubkey: PublicKey) -> Result<Option<P2PKSigningKey>, FfiError>;

    /// List all P2PK signing keys from storage
    async fn list_p2pk_keys(&self) -> Result<Vec<P2PKSigningKey>, FfiError>;

    /// Get the latest P2PK signing key (most recently created)
    async fn latest_p2pk(&self) -> Result<Option<P2PKSigningKey>, FfiError>;

    /// Write a value to the KV store
    async fn kv_write(
        &self,
        primary_namespace: String,
        secondary_namespace: String,
        key: String,
        value: Vec<u8>,
    ) -> Result<(), FfiError>;

    /// Remove a value from the KV store
    async fn kv_remove(
        &self,
        primary_namespace: String,
        secondary_namespace: String,
        key: String,
    ) -> Result<(), FfiError>;

    // ========== Write methods ==========

    /// Update the proofs in storage by adding new proofs or removing proofs by their Y value
    async fn update_proofs(
        &self,
        added: Vec<ProofInfo>,
        removed_ys: Vec<PublicKey>,
    ) -> Result<(), FfiError>;

    /// Update proofs state in storage
    async fn update_proofs_state(
        &self,
        ys: Vec<PublicKey>,
        state: ProofState,
    ) -> Result<(), FfiError>;

    /// Add transaction to storage
    async fn add_transaction(&self, transaction: Transaction) -> Result<(), FfiError>;

    /// Remove transaction from storage
    async fn remove_transaction(&self, transaction_id: TransactionId) -> Result<(), FfiError>;

    /// Update mint url
    async fn update_mint_url(
        &self,
        old_mint_url: MintUrl,
        new_mint_url: MintUrl,
    ) -> Result<(), FfiError>;

    /// Atomically increment Keyset counter and return new value
    async fn increment_keyset_counter(&self, keyset_id: Id, count: u32) -> Result<u32, FfiError>;

    /// Atomically increment a namespaced derivation counter and return its new value.
    async fn increment_derivation_counter(
        &self,
        namespace: String,
        count: u32,
    ) -> Result<u32, FfiError>;

    /// Atomically reserve and return an unused derivation index at least `minimum_index`.
    ///
    /// In one atomic operation, advance the namespaced counter to
    /// `max(counter, minimum_index) + 1` and return `max(counter, minimum_index)`.
    /// If that next value cannot be represented as a `u32`, return an error
    /// without modifying the counter. A read followed by a separate increment
    /// does not satisfy this contract, because concurrent callers can observe
    /// the same counter.
    async fn reserve_derivation_index(
        &self,
        namespace: String,
        minimum_index: u32,
    ) -> Result<u32, FfiError>;

    /// Add Mint to storage
    async fn add_mint(
        &self,
        mint_url: MintUrl,
        mint_info: Option<MintInfo>,
    ) -> Result<(), FfiError>;

    /// Remove Mint from storage
    async fn remove_mint(&self, mint_url: MintUrl) -> Result<(), FfiError>;

    /// Add mint keyset to storage
    async fn add_mint_keysets(
        &self,
        mint_url: MintUrl,
        keysets: Vec<KeySetInfo>,
    ) -> Result<(), FfiError>;

    /// Add mint quote to storage
    async fn add_mint_quote(&self, quote: MintQuote) -> Result<(), FfiError>;

    /// Remove mint quote from storage
    async fn remove_mint_quote(&self, quote_id: String) -> Result<(), FfiError>;

    /// Add melt quote to storage
    async fn add_melt_quote(&self, quote: MeltQuote) -> Result<(), FfiError>;

    /// Remove melt quote from storage
    async fn remove_melt_quote(&self, quote_id: String) -> Result<(), FfiError>;

    /// Add Keys to storage
    async fn add_keys(&self, keyset: KeySet) -> Result<(), FfiError>;

    /// Remove Keys from storage
    async fn remove_keys(&self, id: Id) -> Result<(), FfiError>;

    // ========== Saga management methods ==========
    // WalletSaga is serialized as JSON for FFI compatibility

    /// Add a wallet saga to storage (JSON serialized)
    async fn add_saga(&self, saga_json: String) -> Result<(), FfiError>;

    /// Get a wallet saga by ID (returns JSON serialized)
    async fn get_saga(&self, id: String) -> Result<Option<String>, FfiError>;

    /// Update a wallet saga (JSON serialized) with optimistic locking.
    ///
    /// Returns `true` if the update succeeded (version matched),
    /// `false` if another instance modified the saga first.
    async fn update_saga(&self, saga_json: String) -> Result<bool, FfiError>;

    /// Delete a wallet saga
    async fn delete_saga(&self, id: String) -> Result<(), FfiError>;

    /// Get all incomplete sagas (returns JSON serialized sagas)
    async fn get_incomplete_sagas(&self) -> Result<Vec<String>, FfiError>;

    // ========== Proof reservation methods ==========

    /// Reserve proofs for an operation
    async fn reserve_proofs(
        &self,
        ys: Vec<PublicKey>,
        operation_id: String,
    ) -> Result<(), FfiError>;

    /// Release live proofs reserved by an operation.
    ///
    /// Implementations must only change Reserved or Pending proofs owned by
    /// `operation_id`; Spent proofs and proofs owned by another operation must
    /// be preserved.
    async fn release_proofs(&self, operation_id: String) -> Result<(), FfiError>;

    /// Get proofs reserved by an operation
    async fn get_reserved_proofs(&self, operation_id: String) -> Result<Vec<ProofInfo>, FfiError>;

    // ========== Quote reservation methods ==========

    /// Reserve a melt quote for an operation
    async fn reserve_melt_quote(
        &self,
        quote_id: String,
        operation_id: String,
    ) -> Result<(), FfiError>;

    /// Release a melt quote reserved by an operation
    async fn release_melt_quote(&self, operation_id: String) -> Result<(), FfiError>;

    /// Reserve a mint quote for an operation
    async fn reserve_mint_quote(
        &self,
        quote_id: String,
        operation_id: String,
    ) -> Result<(), FfiError>;

    /// Release a mint quote reserved by an operation
    async fn release_mint_quote(&self, operation_id: String) -> Result<(), FfiError>;
}

/// Shared lock serializing proof read-check-write operations across all custom
/// FFI `WalletDatabaseBridge` instances in the process, including separate
/// bridges constructed independently over the same underlying foreign store.
fn custom_store_proof_write_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Internal bridge trait to convert from the FFI trait to the CDK database trait
/// This allows us to bridge between the UniFFI trait and the CDK's internal database trait
struct WalletDatabaseBridge {
    ffi_db: Arc<dyn WalletDatabase>,
}

impl WalletDatabaseBridge {
    fn new(ffi_db: Arc<dyn WalletDatabase>) -> Self {
        Self { ffi_db }
    }
}

impl fmt::Debug for WalletDatabaseBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WalletDatabaseBridge")
    }
}

#[async_trait::async_trait]
impl CdkWalletDatabase<cdk::cdk_database::Error> for WalletDatabaseBridge {
    async fn kv_read(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> Result<Option<Vec<u8>>, cdk::cdk_database::Error> {
        self.ffi_db
            .kv_read(
                primary_namespace.to_string(),
                secondary_namespace.to_string(),
                key.to_string(),
            )
            .await
            .map_err(into_database_error)
    }

    async fn kv_list(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
    ) -> Result<Vec<String>, cdk::cdk_database::Error> {
        self.ffi_db
            .kv_list(
                primary_namespace.to_string(),
                secondary_namespace.to_string(),
            )
            .await
            .map_err(into_database_error)
    }

    // Mint Management
    async fn get_mint(
        &self,
        mint_url: cdk::mint_url::MintUrl,
    ) -> Result<Option<cdk::nuts::MintInfo>, cdk::cdk_database::Error> {
        let ffi_mint_url = mint_url.into();
        let result = self
            .ffi_db
            .get_mint(ffi_mint_url)
            .await
            .map_err(into_database_error)?;
        result
            .map(TryInto::try_into)
            .transpose()
            .map_err(into_database_error)
    }

    async fn get_mints(
        &self,
    ) -> Result<
        HashMap<cdk::mint_url::MintUrl, Option<cdk::nuts::MintInfo>>,
        cdk::cdk_database::Error,
    > {
        let result = self.ffi_db.get_mints().await.map_err(into_database_error)?;

        let mut cdk_result = HashMap::new();
        for (ffi_mint_url, mint_info_opt) in result {
            let cdk_url = ffi_mint_url.try_into().map_err(into_database_error)?;
            let cdk_mint_info = mint_info_opt
                .map(TryInto::try_into)
                .transpose()
                .map_err(into_database_error)?;
            cdk_result.insert(cdk_url, cdk_mint_info);
        }
        Ok(cdk_result)
    }

    // Keyset Management
    async fn get_mint_keysets(
        &self,
        mint_url: cdk::mint_url::MintUrl,
    ) -> Result<Option<Vec<cdk::nuts::KeySetInfo>>, cdk::cdk_database::Error> {
        let ffi_mint_url = mint_url.into();
        let result = self
            .ffi_db
            .get_mint_keysets(ffi_mint_url)
            .await
            .map_err(into_database_error)?;
        let cdk_keysets = result
            .map(|keysets| {
                keysets
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()
            .map_err(into_database_error)?;

        Ok(cdk_keysets)
    }

    async fn get_keyset_by_id(
        &self,
        keyset_id: &cdk::nuts::Id,
    ) -> Result<Option<cdk::nuts::KeySetInfo>, cdk::cdk_database::Error> {
        let ffi_id = (*keyset_id).into();
        let result = self
            .ffi_db
            .get_keyset_by_id(ffi_id)
            .await
            .map_err(into_database_error)?;
        let cdk_keyset = result
            .map(TryInto::try_into)
            .transpose()
            .map_err(into_database_error)?;

        Ok(cdk_keyset)
    }

    // Mint Quote Management
    async fn get_mint_quote(
        &self,
        quote_id: &str,
    ) -> Result<Option<cdk::wallet::MintQuote>, cdk::cdk_database::Error> {
        let result = self
            .ffi_db
            .get_mint_quote(quote_id.to_string())
            .await
            .map_err(into_database_error)?;
        result
            .map(TryInto::try_into)
            .transpose()
            .map_err(into_database_error)
    }

    async fn get_mint_quotes(
        &self,
    ) -> Result<Vec<cdk::wallet::MintQuote>, cdk::cdk_database::Error> {
        let result = self
            .ffi_db
            .get_mint_quotes()
            .await
            .map_err(into_database_error)?;
        result
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<_, FfiError>>()
            .map_err(into_database_error)
    }

    async fn get_unissued_mint_quotes(
        &self,
    ) -> Result<Vec<cdk::wallet::MintQuote>, cdk::cdk_database::Error> {
        let result = self
            .ffi_db
            .get_unissued_mint_quotes()
            .await
            .map_err(into_database_error)?;
        result
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<_, FfiError>>()
            .map_err(into_database_error)
    }

    // Melt Quote Management
    async fn get_melt_quote(
        &self,
        quote_id: &str,
    ) -> Result<Option<cdk::wallet::MeltQuote>, cdk::cdk_database::Error> {
        let result = self
            .ffi_db
            .get_melt_quote(quote_id.to_string())
            .await
            .map_err(into_database_error)?;
        result
            .map(TryInto::try_into)
            .transpose()
            .map_err(into_database_error)
    }

    async fn get_melt_quotes(
        &self,
    ) -> Result<Vec<cdk::wallet::MeltQuote>, cdk::cdk_database::Error> {
        let result = self
            .ffi_db
            .get_melt_quotes()
            .await
            .map_err(into_database_error)?;
        result
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<_, FfiError>>()
            .map_err(into_database_error)
    }

    // Keys Management
    async fn get_keys(
        &self,
        id: &cdk::nuts::Id,
    ) -> Result<Option<cdk::nuts::Keys>, cdk::cdk_database::Error> {
        let ffi_id: Id = (*id).into();
        let result = self
            .ffi_db
            .get_keys(ffi_id)
            .await
            .map_err(into_database_error)?;

        // Convert FFI Keys back to CDK Keys using TryFrom
        result
            .map(TryInto::try_into)
            .transpose()
            .map_err(into_database_error)
    }

    // Proof Management
    async fn get_proofs(
        &self,
        mint_url: Option<cdk::mint_url::MintUrl>,
        unit: Option<cdk::nuts::CurrencyUnit>,
        state: Option<Vec<cdk::nuts::State>>,
        spending_conditions: Option<Vec<cdk::nuts::SpendingConditions>>,
    ) -> Result<Vec<cdk::types::ProofInfo>, cdk::cdk_database::Error> {
        let ffi_mint_url = mint_url.map(Into::into);
        let ffi_unit = unit.map(Into::into);
        let ffi_state = state.map(|s| s.into_iter().map(Into::into).collect());
        let ffi_spending_conditions =
            spending_conditions.map(|sc| sc.into_iter().map(Into::into).collect());

        let result = self
            .ffi_db
            .get_proofs(ffi_mint_url, ffi_unit, ffi_state, ffi_spending_conditions)
            .await
            .map_err(into_database_error)?;

        result
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<_, FfiError>>()
            .map_err(into_database_error)
    }

    async fn get_proofs_by_ys(
        &self,
        ys: Vec<cdk::nuts::PublicKey>,
    ) -> Result<Vec<cdk::types::ProofInfo>, cdk::cdk_database::Error> {
        let ffi_ys: Vec<PublicKey> = ys.into_iter().map(Into::into).collect();

        let result = self
            .ffi_db
            .get_proofs_by_ys(ffi_ys)
            .await
            .map_err(into_database_error)?;

        result
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<_, FfiError>>()
            .map_err(into_database_error)
    }

    async fn get_balance(
        &self,
        mint_url: Option<cdk::mint_url::MintUrl>,
        unit: Option<cdk::nuts::CurrencyUnit>,
        state: Option<Vec<cdk::nuts::State>>,
        keyset_filter: Option<cdk::cdk_database::BalanceKeysetFilter>,
    ) -> Result<u64, cdk::cdk_database::Error> {
        let ffi_mint_url = mint_url.map(Into::into);
        let ffi_unit = unit.map(Into::into);
        let ffi_state = state.map(|s| s.into_iter().map(Into::into).collect());
        let ffi_keyset_filter = keyset_filter.map(Into::into);

        self.ffi_db
            .get_balance(ffi_mint_url, ffi_unit, ffi_state, ffi_keyset_filter)
            .await
            .map_err(into_database_error)
    }

    // Transaction Management
    async fn get_transaction(
        &self,
        transaction_id: cdk::wallet::types::TransactionId,
    ) -> Result<Option<cdk::wallet::types::Transaction>, cdk::cdk_database::Error> {
        let ffi_id = transaction_id.into();
        let result = self
            .ffi_db
            .get_transaction(ffi_id)
            .await
            .map_err(into_database_error)?;

        result
            .map(TryInto::try_into)
            .transpose()
            .map_err(into_database_error)
    }

    async fn list_transactions(
        &self,
        mint_url: Option<cdk::mint_url::MintUrl>,
        direction: Option<cdk::wallet::types::TransactionDirection>,
        unit: Option<cdk::nuts::CurrencyUnit>,
    ) -> Result<Vec<cdk::wallet::types::Transaction>, cdk::cdk_database::Error> {
        let ffi_mint_url = mint_url.map(Into::into);
        let ffi_direction = direction.map(Into::into);
        let ffi_unit = unit.map(Into::into);

        let result = self
            .ffi_db
            .list_transactions(ffi_mint_url, ffi_direction, ffi_unit)
            .await
            .map_err(into_database_error)?;

        result
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<Vec<_>, FfiError>>()
            .map_err(into_database_error)
    }

    // P2PK methods

    async fn add_p2pk_key(
        &self,
        pubkey: &cdk::nuts::PublicKey,
        derivation_path: DerivationPath,
        derivation_index: u32,
    ) -> Result<(), cdk::cdk_database::Error> {
        let ffi_pubkey: PublicKey = (*pubkey).into();
        let ffi_derivation_path = derivation_path.to_string();
        self.ffi_db
            .add_p2pk_key(ffi_pubkey, ffi_derivation_path, derivation_index)
            .await
            .map_err(into_database_error)
    }

    async fn list_p2pk_keys(
        &self,
    ) -> Result<Vec<cdk_common::wallet::P2PKSigningKey>, cdk::cdk_database::Error> {
        let result = self
            .ffi_db
            .list_p2pk_keys()
            .await
            .map_err(into_database_error)?;
        result
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<_, FfiError>>()
            .map_err(into_database_error)
    }

    async fn latest_p2pk(
        &self,
    ) -> Result<Option<cdk_common::wallet::P2PKSigningKey>, cdk::cdk_database::Error> {
        let result = self
            .ffi_db
            .latest_p2pk()
            .await
            .map_err(into_database_error)?;
        result
            .map(TryInto::try_into)
            .transpose()
            .map_err(into_database_error)
    }

    async fn get_p2pk_key(
        &self,
        pubkey: &cdk::nuts::PublicKey,
    ) -> Result<Option<cdk_common::wallet::P2PKSigningKey>, cdk::cdk_database::Error> {
        let ffi_pubkey: PublicKey = (*pubkey).into();
        let result = self
            .ffi_db
            .get_p2pk_key(ffi_pubkey)
            .await
            .map_err(into_database_error)?;
        result
            .map(TryInto::try_into)
            .transpose()
            .map_err(into_database_error)
    }

    // Write methods (non-transactional)

    async fn update_proofs(
        &self,
        added: Vec<cdk::types::ProofInfo>,
        removed_ys: Vec<cdk::nuts::PublicKey>,
    ) -> Result<(), cdk::cdk_database::Error> {
        let _guard = custom_store_proof_write_lock().lock().await;
        let ffi_added: Vec<ProofInfo> = added.into_iter().map(Into::into).collect();
        let ffi_removed_ys: Vec<PublicKey> = removed_ys.into_iter().map(Into::into).collect();
        self.ffi_db
            .update_proofs(ffi_added, ffi_removed_ys)
            .await
            .map_err(into_database_error)
    }

    async fn insert_proofs_if_absent(
        &self,
        proofs: Vec<cdk::types::ProofInfo>,
    ) -> Result<(), cdk::cdk_database::Error> {
        if proofs.is_empty() {
            return Ok(());
        }
        let _guard = custom_store_proof_write_lock().lock().await;
        let ffi_ys: Vec<PublicKey> = proofs.iter().map(|proof| proof.y.into()).collect();
        let existing_ys: std::collections::HashSet<cdk::nuts::PublicKey> = self
            .ffi_db
            .get_proofs_by_ys(ffi_ys)
            .await
            .map_err(into_database_error)?
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<Vec<cdk::types::ProofInfo>, FfiError>>()
            .map_err(into_database_error)?
            .into_iter()
            .map(|proof| proof.y)
            .collect();
        let mut seen = std::collections::HashSet::with_capacity(proofs.len());
        let new_proofs: Vec<ProofInfo> = proofs
            .into_iter()
            .filter(|proof| !existing_ys.contains(&proof.y) && seen.insert(proof.y))
            .map(Into::into)
            .collect();
        if !new_proofs.is_empty() {
            self.ffi_db
                .update_proofs(new_proofs, vec![])
                .await
                .map_err(into_database_error)?;
        }
        Ok(())
    }

    async fn update_proofs_state(
        &self,
        ys: Vec<cdk::nuts::PublicKey>,
        state: cdk::nuts::State,
    ) -> Result<(), cdk::cdk_database::Error> {
        let _guard = custom_store_proof_write_lock().lock().await;
        let ffi_ys: Vec<PublicKey> = ys.into_iter().map(Into::into).collect();
        let ffi_state = state.into();
        self.ffi_db
            .update_proofs_state(ffi_ys, ffi_state)
            .await
            .map_err(into_database_error)
    }

    async fn add_transaction(
        &self,
        transaction: cdk::wallet::types::Transaction,
    ) -> Result<(), cdk::cdk_database::Error> {
        let ffi_transaction = transaction.into();
        self.ffi_db
            .add_transaction(ffi_transaction)
            .await
            .map_err(into_database_error)
    }

    async fn update_mint_url(
        &self,
        old_mint_url: cdk::mint_url::MintUrl,
        new_mint_url: cdk::mint_url::MintUrl,
    ) -> Result<(), cdk::cdk_database::Error> {
        let ffi_old = old_mint_url.into();
        let ffi_new = new_mint_url.into();
        self.ffi_db
            .update_mint_url(ffi_old, ffi_new)
            .await
            .map_err(into_database_error)
    }

    async fn increment_keyset_counter(
        &self,
        keyset_id: &cdk::nuts::Id,
        count: u32,
    ) -> Result<u32, cdk::cdk_database::Error> {
        let ffi_id = (*keyset_id).into();
        self.ffi_db
            .increment_keyset_counter(ffi_id, count)
            .await
            .map_err(into_database_error)
    }

    async fn increment_derivation_counter(
        &self,
        namespace: &str,
        count: u32,
    ) -> Result<u32, cdk::cdk_database::Error> {
        self.ffi_db
            .increment_derivation_counter(namespace.to_owned(), count)
            .await
            .map_err(into_database_error)
    }

    async fn reserve_derivation_index(
        &self,
        namespace: &str,
        minimum_index: u32,
    ) -> Result<u32, cdk::cdk_database::Error> {
        self.ffi_db
            .reserve_derivation_index(namespace.to_owned(), minimum_index)
            .await
            .map_err(into_database_error)
    }

    async fn add_mint(
        &self,
        mint_url: cdk::mint_url::MintUrl,
        mint_info: Option<cdk::nuts::MintInfo>,
    ) -> Result<(), cdk::cdk_database::Error> {
        let ffi_mint_url = mint_url.into();
        let ffi_mint_info = mint_info.map(Into::into);
        self.ffi_db
            .add_mint(ffi_mint_url, ffi_mint_info)
            .await
            .map_err(into_database_error)
    }

    async fn remove_mint(
        &self,
        mint_url: cdk::mint_url::MintUrl,
    ) -> Result<(), cdk::cdk_database::Error> {
        let ffi_mint_url = mint_url.into();
        self.ffi_db
            .remove_mint(ffi_mint_url)
            .await
            .map_err(into_database_error)
    }

    async fn add_mint_keysets(
        &self,
        mint_url: cdk::mint_url::MintUrl,
        keysets: Vec<cdk::nuts::KeySetInfo>,
    ) -> Result<(), cdk::cdk_database::Error> {
        let ffi_mint_url = mint_url.into();
        let ffi_keysets: Vec<KeySetInfo> = keysets.into_iter().map(Into::into).collect();
        self.ffi_db
            .add_mint_keysets(ffi_mint_url, ffi_keysets)
            .await
            .map_err(into_database_error)
    }

    async fn add_mint_quote(
        &self,
        quote: cdk::wallet::MintQuote,
    ) -> Result<(), cdk::cdk_database::Error> {
        let ffi_quote = quote.into();
        self.ffi_db
            .add_mint_quote(ffi_quote)
            .await
            .map_err(into_database_error)
    }

    async fn remove_mint_quote(&self, quote_id: &str) -> Result<(), cdk::cdk_database::Error> {
        self.ffi_db
            .remove_mint_quote(quote_id.to_string())
            .await
            .map_err(into_database_error)
    }

    async fn add_melt_quote(
        &self,
        quote: cdk::wallet::MeltQuote,
    ) -> Result<(), cdk::cdk_database::Error> {
        let ffi_quote = quote.into();
        self.ffi_db
            .add_melt_quote(ffi_quote)
            .await
            .map_err(into_database_error)
    }

    async fn remove_melt_quote(&self, quote_id: &str) -> Result<(), cdk::cdk_database::Error> {
        self.ffi_db
            .remove_melt_quote(quote_id.to_string())
            .await
            .map_err(into_database_error)
    }

    async fn add_keys(&self, keyset: cdk::nuts::KeySet) -> Result<(), cdk::cdk_database::Error> {
        let ffi_keyset: KeySet = keyset.into();
        self.ffi_db
            .add_keys(ffi_keyset)
            .await
            .map_err(into_database_error)
    }

    async fn remove_keys(&self, id: &cdk::nuts::Id) -> Result<(), cdk::cdk_database::Error> {
        let ffi_id = (*id).into();
        self.ffi_db
            .remove_keys(ffi_id)
            .await
            .map_err(into_database_error)
    }

    async fn remove_transaction(
        &self,
        transaction_id: cdk::wallet::types::TransactionId,
    ) -> Result<(), cdk::cdk_database::Error> {
        let ffi_id = transaction_id.into();
        self.ffi_db
            .remove_transaction(ffi_id)
            .await
            .map_err(into_database_error)
    }

    async fn add_saga(&self, saga: WalletSaga) -> Result<(), cdk::cdk_database::Error> {
        let json = serde_json::to_string(&saga).map_err(into_database_error)?;
        self.ffi_db
            .add_saga(json)
            .await
            .map_err(into_database_error)
    }

    async fn get_saga(
        &self,
        id: &uuid::Uuid,
    ) -> Result<Option<WalletSaga>, cdk::cdk_database::Error> {
        let json_opt = self
            .ffi_db
            .get_saga(id.to_string())
            .await
            .map_err(into_database_error)?;

        match json_opt {
            Some(json) => {
                let saga: WalletSaga = serde_json::from_str(&json).map_err(into_database_error)?;
                Ok(Some(saga))
            }
            None => Ok(None),
        }
    }

    async fn update_saga(&self, saga: WalletSaga) -> Result<bool, cdk::cdk_database::Error> {
        let json = serde_json::to_string(&saga).map_err(into_database_error)?;
        self.ffi_db
            .update_saga(json)
            .await
            .map_err(into_database_error)
    }

    async fn delete_saga(&self, id: &uuid::Uuid) -> Result<(), cdk::cdk_database::Error> {
        self.ffi_db
            .delete_saga(id.to_string())
            .await
            .map_err(into_database_error)
    }

    async fn get_incomplete_sagas(&self) -> Result<Vec<WalletSaga>, cdk::cdk_database::Error> {
        let json_vec = self
            .ffi_db
            .get_incomplete_sagas()
            .await
            .map_err(into_database_error)?;

        json_vec
            .into_iter()
            .map(|json| serde_json::from_str(&json).map_err(into_database_error))
            .collect()
    }

    async fn reserve_proofs(
        &self,
        ys: Vec<cdk::nuts::PublicKey>,
        operation_id: &uuid::Uuid,
    ) -> Result<(), cdk::cdk_database::Error> {
        let _guard = custom_store_proof_write_lock().lock().await;
        let ffi_ys: Vec<PublicKey> = ys.into_iter().map(Into::into).collect();
        self.ffi_db
            .reserve_proofs(ffi_ys, operation_id.to_string())
            .await
            .map_err(into_database_error)
    }

    async fn release_proofs(
        &self,
        operation_id: &uuid::Uuid,
    ) -> Result<(), cdk::cdk_database::Error> {
        let _guard = custom_store_proof_write_lock().lock().await;
        self.ffi_db
            .release_proofs(operation_id.to_string())
            .await
            .map_err(into_database_error)
    }

    async fn get_reserved_proofs(
        &self,
        operation_id: &uuid::Uuid,
    ) -> Result<Vec<cdk::types::ProofInfo>, cdk::cdk_database::Error> {
        let result = self
            .ffi_db
            .get_reserved_proofs(operation_id.to_string())
            .await
            .map_err(into_database_error)?;

        result
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<_, FfiError>>()
            .map_err(into_database_error)
    }

    async fn reserve_melt_quote(
        &self,
        quote_id: &str,
        operation_id: &uuid::Uuid,
    ) -> Result<(), cdk::cdk_database::Error> {
        self.ffi_db
            .reserve_melt_quote(quote_id.to_string(), operation_id.to_string())
            .await
            .map_err(into_database_error)
    }

    async fn release_melt_quote(
        &self,
        operation_id: &uuid::Uuid,
    ) -> Result<(), cdk::cdk_database::Error> {
        self.ffi_db
            .release_melt_quote(operation_id.to_string())
            .await
            .map_err(into_database_error)
    }

    async fn reserve_mint_quote(
        &self,
        quote_id: &str,
        operation_id: &uuid::Uuid,
    ) -> Result<(), cdk::cdk_database::Error> {
        self.ffi_db
            .reserve_mint_quote(quote_id.to_string(), operation_id.to_string())
            .await
            .map_err(into_database_error)
    }

    async fn release_mint_quote(
        &self,
        operation_id: &uuid::Uuid,
    ) -> Result<(), cdk::cdk_database::Error> {
        self.ffi_db
            .release_mint_quote(operation_id.to_string())
            .await
            .map_err(into_database_error)
    }

    async fn kv_write(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        value: &[u8],
    ) -> Result<(), cdk::cdk_database::Error> {
        self.ffi_db
            .kv_write(
                primary_namespace.to_string(),
                secondary_namespace.to_string(),
                key.to_string(),
                value.to_vec(),
            )
            .await
            .map_err(into_database_error)
    }

    async fn kv_remove(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> Result<(), cdk::cdk_database::Error> {
        self.ffi_db
            .kv_remove(
                primary_namespace.to_string(),
                secondary_namespace.to_string(),
                key.to_string(),
            )
            .await
            .map_err(into_database_error)
    }
}

/// Generic FFI wrapper for any database implementing CDK's wallet database traits.
///
/// This wrapper converts between CDK types and FFI types, allowing any database
/// backend (SQLite, Postgres, Supabase, etc.) to be exposed through the FFI layer.
pub(crate) struct FfiWalletDatabaseWrapper<T, E>
where
    T: CdkWalletDatabase<E> + Send + Sync + 'static,
    E: std::error::Error
        + Send
        + Sync
        + Into<cdk_common::database::Error>
        + From<cdk_common::database::Error>
        + 'static,
{
    inner: Arc<T>,
    _phantom: std::marker::PhantomData<E>,
}

impl<T, E> std::fmt::Debug for FfiWalletDatabaseWrapper<T, E>
where
    T: CdkWalletDatabase<E> + std::fmt::Debug + Send + Sync + 'static,
    E: std::error::Error
        + Send
        + Sync
        + Into<cdk_common::database::Error>
        + From<cdk_common::database::Error>
        + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfiWalletDatabaseWrapper")
            .field("inner", &self.inner)
            .finish()
    }
}

impl<T, E> FfiWalletDatabaseWrapper<T, E>
where
    T: CdkWalletDatabase<E> + Send + Sync + 'static,
    E: std::error::Error
        + Send
        + Sync
        + Into<cdk_common::database::Error>
        + From<cdk_common::database::Error>
        + 'static,
{
    /// Creates a new instance wrapping the given database
    pub fn new(inner: T) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(inner),
            _phantom: std::marker::PhantomData,
        })
    }

    /// Returns a reference to the inner database
    ///
    /// This is useful for accessing database-specific methods that are not part
    /// of the standard WalletDatabase trait (e.g., Supabase JWT token management).
    pub fn inner(&self) -> &T {
        &self.inner
    }

    /// Returns a cloned handle to the inner native database.
    pub fn inner_arc(&self) -> Arc<T> {
        Arc::clone(&self.inner)
    }
}

// UniFFI does not apply async_runtime to trait-object calls. Adapt each native
// database future so it is polled and dropped in a Tokio context, including
// when a foreign executor cancels an operation.
// Implement WalletDatabase trait - all read and write methods
#[async_trait::async_trait]
impl<T, E> WalletDatabase for FfiWalletDatabaseWrapper<T, E>
where
    T: CdkWalletDatabase<E> + Send + Sync + 'static,
    E: std::error::Error
        + Send
        + Sync
        + Into<cdk_common::database::Error>
        + From<cdk_common::database::Error>
        + 'static,
{
    // ========== Read methods ==========

    async fn get_proofs_by_ys(&self, ys: Vec<PublicKey>) -> Result<Vec<ProofInfo>, FfiError> {
        let cdk_ys: Vec<cdk::nuts::PublicKey> = ys
            .into_iter()
            .map(|y| y.try_into())
            .collect::<Result<Vec<_>, FfiError>>()?;

        let result = self
            .inner
            .get_proofs_by_ys(cdk_ys)
            .compat()
            .await
            .map_err(FfiError::internal)?;

        Ok(result.into_iter().map(Into::into).collect())
    }

    async fn get_mint(&self, mint_url: MintUrl) -> Result<Option<MintInfo>, FfiError> {
        let cdk_mint_url = mint_url.try_into()?;
        let result = self
            .inner
            .get_mint(cdk_mint_url)
            .compat()
            .await
            .map_err(FfiError::internal)?;
        Ok(result.map(Into::into))
    }

    async fn get_mints(&self) -> Result<HashMap<MintUrl, Option<MintInfo>>, FfiError> {
        let result = self
            .inner
            .get_mints()
            .compat()
            .await
            .map_err(FfiError::internal)?;
        Ok(result
            .into_iter()
            .map(|(k, v)| (k.into(), v.map(Into::into)))
            .collect())
    }

    async fn get_mint_keysets(
        &self,
        mint_url: MintUrl,
    ) -> Result<Option<Vec<KeySetInfo>>, FfiError> {
        let cdk_mint_url = mint_url.try_into()?;
        let result = self
            .inner
            .get_mint_keysets(cdk_mint_url)
            .compat()
            .await
            .map_err(FfiError::internal)?;
        Ok(result.map(|keysets| keysets.into_iter().map(Into::into).collect()))
    }

    async fn get_keyset_by_id(&self, keyset_id: Id) -> Result<Option<KeySetInfo>, FfiError> {
        let cdk_id = keyset_id.try_into()?;
        let result = self
            .inner
            .get_keyset_by_id(&cdk_id)
            .compat()
            .await
            .map_err(FfiError::internal)?;
        Ok(result.map(Into::into))
    }

    async fn get_mint_quote(&self, quote_id: String) -> Result<Option<MintQuote>, FfiError> {
        let result = self
            .inner
            .get_mint_quote(&quote_id)
            .compat()
            .await
            .map_err(FfiError::internal)?;
        Ok(result.map(|q| q.into()))
    }

    async fn get_mint_quotes(&self) -> Result<Vec<MintQuote>, FfiError> {
        let result = self
            .inner
            .get_mint_quotes()
            .compat()
            .await
            .map_err(FfiError::internal)?;
        Ok(result.into_iter().map(|q| q.into()).collect())
    }

    async fn get_unissued_mint_quotes(&self) -> Result<Vec<MintQuote>, FfiError> {
        let result = self
            .inner
            .get_unissued_mint_quotes()
            .compat()
            .await
            .map_err(FfiError::internal)?;
        Ok(result.into_iter().map(|q| q.into()).collect())
    }

    async fn get_melt_quote(&self, quote_id: String) -> Result<Option<MeltQuote>, FfiError> {
        let result = self
            .inner
            .get_melt_quote(&quote_id)
            .compat()
            .await
            .map_err(FfiError::internal)?;
        Ok(result.map(|q| q.into()))
    }

    async fn get_melt_quotes(&self) -> Result<Vec<MeltQuote>, FfiError> {
        let result = self
            .inner
            .get_melt_quotes()
            .compat()
            .await
            .map_err(FfiError::internal)?;
        Ok(result.into_iter().map(|q| q.into()).collect())
    }

    async fn get_keys(&self, id: Id) -> Result<Option<Keys>, FfiError> {
        let cdk_id = id.try_into()?;
        let result = self
            .inner
            .get_keys(&cdk_id)
            .compat()
            .await
            .map_err(FfiError::internal)?;
        Ok(result.map(Into::into))
    }

    async fn get_proofs(
        &self,
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        state: Option<Vec<ProofState>>,
        spending_conditions: Option<Vec<SpendingConditions>>,
    ) -> Result<Vec<ProofInfo>, FfiError> {
        let cdk_mint_url = mint_url.map(|u| u.try_into()).transpose()?;
        let cdk_unit = unit.map(Into::into);
        let cdk_state = state.map(|s| s.into_iter().map(Into::into).collect());
        let cdk_spending_conditions: Option<Vec<cdk::nuts::SpendingConditions>> =
            spending_conditions
                .map(|sc| {
                    sc.into_iter()
                        .map(|c| c.try_into())
                        .collect::<Result<Vec<_>, FfiError>>()
                })
                .transpose()?;

        let result = self
            .inner
            .get_proofs(cdk_mint_url, cdk_unit, cdk_state, cdk_spending_conditions)
            .compat()
            .await
            .map_err(FfiError::internal)?;

        Ok(result.into_iter().map(Into::into).collect())
    }

    async fn get_balance(
        &self,
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        state: Option<Vec<ProofState>>,
        keyset_filter: Option<BalanceKeysetFilter>,
    ) -> Result<u64, FfiError> {
        let cdk_mint_url = mint_url.map(|u| u.try_into()).transpose()?;
        let cdk_unit = unit.map(Into::into);
        let cdk_state = state.map(|s| s.into_iter().map(Into::into).collect());
        let cdk_keyset_filter = keyset_filter.map(TryInto::try_into).transpose()?;

        self.inner
            .get_balance(cdk_mint_url, cdk_unit, cdk_state, cdk_keyset_filter)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn get_transaction(
        &self,
        transaction_id: TransactionId,
    ) -> Result<Option<Transaction>, FfiError> {
        let cdk_id = transaction_id.try_into()?;
        let result = self
            .inner
            .get_transaction(cdk_id)
            .compat()
            .await
            .map_err(FfiError::internal)?;
        Ok(result.map(Into::into))
    }

    async fn list_transactions(
        &self,
        mint_url: Option<MintUrl>,
        direction: Option<TransactionDirection>,
        unit: Option<CurrencyUnit>,
    ) -> Result<Vec<Transaction>, FfiError> {
        let cdk_mint_url = mint_url.map(|u| u.try_into()).transpose()?;
        let cdk_direction = direction.map(Into::into);
        let cdk_unit = unit.map(Into::into);

        let result = self
            .inner
            .list_transactions(cdk_mint_url, cdk_direction, cdk_unit)
            .compat()
            .await
            .map_err(FfiError::internal)?;

        Ok(result.into_iter().map(Into::into).collect())
    }

    async fn kv_read(
        &self,
        primary_namespace: String,
        secondary_namespace: String,
        key: String,
    ) -> Result<Option<Vec<u8>>, FfiError> {
        self.inner
            .kv_read(&primary_namespace, &secondary_namespace, &key)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn kv_list(
        &self,
        primary_namespace: String,
        secondary_namespace: String,
    ) -> Result<Vec<String>, FfiError> {
        self.inner
            .kv_list(&primary_namespace, &secondary_namespace)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn add_p2pk_key(
        &self,
        pubkey: PublicKey,
        derivation_path: String,
        derivation_index: u32,
    ) -> Result<(), FfiError> {
        use std::str::FromStr;

        use cdk_common::bitcoin::bip32::DerivationPath;

        let cdk_pubkey: cdk::nuts::PublicKey = pubkey.try_into()?;
        let cdk_derivation_path =
            DerivationPath::from_str(&derivation_path).map_err(FfiError::internal)?;

        self.inner
            .add_p2pk_key(&cdk_pubkey, cdk_derivation_path, derivation_index)
            .compat()
            .await
            .map_err(FfiError::database)
    }

    async fn get_p2pk_key(&self, pubkey: PublicKey) -> Result<Option<P2PKSigningKey>, FfiError> {
        let cdk_pubkey: cdk::nuts::PublicKey = pubkey.try_into()?;
        let result = self
            .inner
            .get_p2pk_key(&cdk_pubkey)
            .compat()
            .await
            .map_err(FfiError::database)?;
        Ok(result.map(Into::into))
    }

    async fn list_p2pk_keys(&self) -> Result<Vec<P2PKSigningKey>, FfiError> {
        let result = self
            .inner
            .list_p2pk_keys()
            .compat()
            .await
            .map_err(FfiError::database)?;
        Ok(result.into_iter().map(Into::into).collect())
    }

    async fn latest_p2pk(&self) -> Result<Option<P2PKSigningKey>, FfiError> {
        let result = self
            .inner
            .latest_p2pk()
            .compat()
            .await
            .map_err(FfiError::database)?;
        Ok(result.map(Into::into))
    }

    async fn kv_write(
        &self,
        primary_namespace: String,
        secondary_namespace: String,
        key: String,
        value: Vec<u8>,
    ) -> Result<(), FfiError> {
        self.inner
            .kv_write(&primary_namespace, &secondary_namespace, &key, &value)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn kv_remove(
        &self,
        primary_namespace: String,
        secondary_namespace: String,
        key: String,
    ) -> Result<(), FfiError> {
        self.inner
            .kv_remove(&primary_namespace, &secondary_namespace, &key)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    // ========== Write methods ==========

    async fn update_proofs(
        &self,
        added: Vec<ProofInfo>,
        removed_ys: Vec<PublicKey>,
    ) -> Result<(), FfiError> {
        let cdk_added: Result<Vec<cdk::types::ProofInfo>, FfiError> =
            added.into_iter().map(TryInto::try_into).collect();
        let cdk_added = cdk_added?;

        let cdk_removed_ys: Result<Vec<cdk::nuts::PublicKey>, FfiError> =
            removed_ys.into_iter().map(|pk| pk.try_into()).collect();
        let cdk_removed_ys = cdk_removed_ys?;

        self.inner
            .update_proofs(cdk_added, cdk_removed_ys)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn update_proofs_state(
        &self,
        ys: Vec<PublicKey>,
        state: ProofState,
    ) -> Result<(), FfiError> {
        let cdk_ys: Result<Vec<cdk::nuts::PublicKey>, FfiError> =
            ys.into_iter().map(|pk| pk.try_into()).collect();
        let cdk_ys = cdk_ys?;
        let cdk_state = state.into();

        self.inner
            .update_proofs_state(cdk_ys, cdk_state)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn add_transaction(&self, transaction: Transaction) -> Result<(), FfiError> {
        let cdk_transaction: cdk::wallet::types::Transaction = transaction.try_into()?;
        self.inner
            .add_transaction(cdk_transaction)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn remove_transaction(&self, transaction_id: TransactionId) -> Result<(), FfiError> {
        let cdk_id = transaction_id.try_into()?;
        self.inner
            .remove_transaction(cdk_id)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn update_mint_url(
        &self,
        old_mint_url: MintUrl,
        new_mint_url: MintUrl,
    ) -> Result<(), FfiError> {
        let cdk_old = old_mint_url.try_into()?;
        let cdk_new = new_mint_url.try_into()?;
        self.inner
            .update_mint_url(cdk_old, cdk_new)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn increment_keyset_counter(&self, keyset_id: Id, count: u32) -> Result<u32, FfiError> {
        let cdk_id = keyset_id.try_into()?;
        self.inner
            .increment_keyset_counter(&cdk_id, count)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn increment_derivation_counter(
        &self,
        namespace: String,
        count: u32,
    ) -> Result<u32, FfiError> {
        self.inner
            .increment_derivation_counter(&namespace, count)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn reserve_derivation_index(
        &self,
        namespace: String,
        minimum_index: u32,
    ) -> Result<u32, FfiError> {
        self.inner
            .reserve_derivation_index(&namespace, minimum_index)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn add_mint(
        &self,
        mint_url: MintUrl,
        mint_info: Option<MintInfo>,
    ) -> Result<(), FfiError> {
        let cdk_mint_url = mint_url.try_into()?;
        let cdk_mint_info = mint_info.map(TryInto::try_into).transpose()?;
        self.inner
            .add_mint(cdk_mint_url, cdk_mint_info)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn remove_mint(&self, mint_url: MintUrl) -> Result<(), FfiError> {
        let cdk_mint_url = mint_url.try_into()?;
        self.inner
            .remove_mint(cdk_mint_url)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn add_mint_keysets(
        &self,
        mint_url: MintUrl,
        keysets: Vec<KeySetInfo>,
    ) -> Result<(), FfiError> {
        let cdk_mint_url = mint_url.try_into()?;
        let cdk_keysets: Vec<cdk::nuts::KeySetInfo> = keysets
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<_, _>>()?;
        self.inner
            .add_mint_keysets(cdk_mint_url, cdk_keysets)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn add_mint_quote(&self, quote: MintQuote) -> Result<(), FfiError> {
        let cdk_quote = quote.try_into()?;
        self.inner
            .add_mint_quote(cdk_quote)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn remove_mint_quote(&self, quote_id: String) -> Result<(), FfiError> {
        self.inner
            .remove_mint_quote(&quote_id)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn add_melt_quote(&self, quote: MeltQuote) -> Result<(), FfiError> {
        let cdk_quote = quote.try_into()?;
        self.inner
            .add_melt_quote(cdk_quote)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn remove_melt_quote(&self, quote_id: String) -> Result<(), FfiError> {
        self.inner
            .remove_melt_quote(&quote_id)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn add_keys(&self, keyset: KeySet) -> Result<(), FfiError> {
        let cdk_keyset: cdk::nuts::KeySet = keyset.try_into()?;
        self.inner
            .add_keys(cdk_keyset)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn remove_keys(&self, id: Id) -> Result<(), FfiError> {
        let cdk_id = id.try_into()?;
        self.inner
            .remove_keys(&cdk_id)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    // ========== Saga management methods ==========

    async fn add_saga(&self, saga_json: String) -> Result<(), FfiError> {
        let saga: WalletSaga = serde_json::from_str(&saga_json).map_err(FfiError::internal)?;
        self.inner
            .add_saga(saga)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn get_saga(&self, id: String) -> Result<Option<String>, FfiError> {
        let id = uuid::Uuid::parse_str(&id).map_err(FfiError::internal)?;
        let result = self
            .inner
            .get_saga(&id)
            .compat()
            .await
            .map_err(FfiError::internal)?;

        match result {
            Some(saga) => {
                let json = serde_json::to_string(&saga).map_err(FfiError::internal)?;
                Ok(Some(json))
            }
            None => Ok(None),
        }
    }

    async fn update_saga(&self, saga_json: String) -> Result<bool, FfiError> {
        let saga: WalletSaga = serde_json::from_str(&saga_json).map_err(FfiError::internal)?;
        self.inner
            .update_saga(saga)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn delete_saga(&self, id: String) -> Result<(), FfiError> {
        let id = uuid::Uuid::parse_str(&id).map_err(FfiError::internal)?;
        self.inner
            .delete_saga(&id)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn get_incomplete_sagas(&self) -> Result<Vec<String>, FfiError> {
        let result = self
            .inner
            .get_incomplete_sagas()
            .compat()
            .await
            .map_err(FfiError::internal)?;

        result
            .into_iter()
            .map(|saga| serde_json::to_string(&saga).map_err(FfiError::internal))
            .collect()
    }

    // ========== Proof reservation methods ==========

    async fn reserve_proofs(
        &self,
        ys: Vec<PublicKey>,
        operation_id: String,
    ) -> Result<(), FfiError> {
        let operation_id = uuid::Uuid::parse_str(&operation_id).map_err(FfiError::internal)?;
        let cdk_ys: Result<Vec<cdk::nuts::PublicKey>, FfiError> =
            ys.into_iter().map(|pk| pk.try_into()).collect();
        let cdk_ys = cdk_ys?;
        self.inner
            .reserve_proofs(cdk_ys, &operation_id)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn release_proofs(&self, operation_id: String) -> Result<(), FfiError> {
        let operation_id = uuid::Uuid::parse_str(&operation_id).map_err(FfiError::internal)?;
        self.inner
            .release_proofs(&operation_id)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn get_reserved_proofs(&self, operation_id: String) -> Result<Vec<ProofInfo>, FfiError> {
        let operation_id = uuid::Uuid::parse_str(&operation_id).map_err(FfiError::internal)?;
        let result = self
            .inner
            .get_reserved_proofs(&operation_id)
            .compat()
            .await
            .map_err(FfiError::internal)?;

        Ok(result.into_iter().map(Into::into).collect())
    }

    // ========== Quote reservation methods ==========

    async fn reserve_melt_quote(
        &self,
        quote_id: String,
        operation_id: String,
    ) -> Result<(), FfiError> {
        let operation_id = uuid::Uuid::parse_str(&operation_id).map_err(FfiError::internal)?;
        self.inner
            .reserve_melt_quote(&quote_id, &operation_id)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn release_melt_quote(&self, operation_id: String) -> Result<(), FfiError> {
        let operation_id = uuid::Uuid::parse_str(&operation_id).map_err(FfiError::internal)?;
        self.inner
            .release_melt_quote(&operation_id)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn reserve_mint_quote(
        &self,
        quote_id: String,
        operation_id: String,
    ) -> Result<(), FfiError> {
        let operation_id = uuid::Uuid::parse_str(&operation_id).map_err(FfiError::internal)?;
        self.inner
            .reserve_mint_quote(&quote_id, &operation_id)
            .compat()
            .await
            .map_err(FfiError::internal)
    }

    async fn release_mint_quote(&self, operation_id: String) -> Result<(), FfiError> {
        let operation_id = uuid::Uuid::parse_str(&operation_id).map_err(FfiError::internal)?;
        self.inner
            .release_mint_quote(&operation_id)
            .compat()
            .await
            .map_err(FfiError::internal)
    }
}

/// Macro to implement WalletDatabase for wrapper types that delegate to an inner FfiWalletDatabaseWrapper.
/// This eliminates duplication between SQLite, Postgres, Supabase, and other FFI implementations.
///
/// Requirements: The following types must be in scope where this macro is invoked:
/// - WalletDatabase, FfiError, PublicKey, ProofInfo, MintUrl, MintInfo, KeySetInfo, Id,
///   MintQuote, MeltQuote, Keys, CurrencyUnit, ProofState, SpendingConditions, Transaction,
///   TransactionId, TransactionDirection, KeySet
/// - std::collections::HashMap
#[macro_export]
macro_rules! impl_ffi_wallet_database {
    ($wrapper_type:ty) => {
        #[uniffi::export(async_runtime = "tokio")]
        #[async_trait::async_trait]
        impl WalletDatabase for $wrapper_type {
            // ========== Read methods ==========

            async fn get_proofs_by_ys(
                &self,
                ys: Vec<PublicKey>,
            ) -> Result<Vec<ProofInfo>, FfiError> {
                self.inner.get_proofs_by_ys(ys).await
            }

            async fn get_mint(&self, mint_url: MintUrl) -> Result<Option<MintInfo>, FfiError> {
                self.inner.get_mint(mint_url).await
            }

            async fn get_mints(
                &self,
            ) -> Result<std::collections::HashMap<MintUrl, Option<MintInfo>>, FfiError> {
                self.inner.get_mints().await
            }

            async fn get_mint_keysets(
                &self,
                mint_url: MintUrl,
            ) -> Result<Option<Vec<KeySetInfo>>, FfiError> {
                self.inner.get_mint_keysets(mint_url).await
            }

            async fn get_keyset_by_id(
                &self,
                keyset_id: Id,
            ) -> Result<Option<KeySetInfo>, FfiError> {
                self.inner.get_keyset_by_id(keyset_id).await
            }

            async fn get_mint_quote(
                &self,
                quote_id: String,
            ) -> Result<Option<MintQuote>, FfiError> {
                self.inner.get_mint_quote(quote_id).await
            }

            async fn get_mint_quotes(&self) -> Result<Vec<MintQuote>, FfiError> {
                self.inner.get_mint_quotes().await
            }

            async fn get_unissued_mint_quotes(&self) -> Result<Vec<MintQuote>, FfiError> {
                self.inner.get_unissued_mint_quotes().await
            }

            async fn get_melt_quote(
                &self,
                quote_id: String,
            ) -> Result<Option<MeltQuote>, FfiError> {
                self.inner.get_melt_quote(quote_id).await
            }

            async fn get_melt_quotes(&self) -> Result<Vec<MeltQuote>, FfiError> {
                self.inner.get_melt_quotes().await
            }

            async fn get_keys(&self, id: Id) -> Result<Option<Keys>, FfiError> {
                self.inner.get_keys(id).await
            }

            async fn get_proofs(
                &self,
                mint_url: Option<MintUrl>,
                unit: Option<CurrencyUnit>,
                state: Option<Vec<ProofState>>,
                spending_conditions: Option<Vec<SpendingConditions>>,
            ) -> Result<Vec<ProofInfo>, FfiError> {
                self.inner
                    .get_proofs(mint_url, unit, state, spending_conditions)
                    .await
            }

            async fn get_balance(
                &self,
                mint_url: Option<MintUrl>,
                unit: Option<CurrencyUnit>,
                state: Option<Vec<ProofState>>,
                keyset_filter: Option<$crate::BalanceKeysetFilter>,
            ) -> Result<u64, FfiError> {
                self.inner
                    .get_balance(mint_url, unit, state, keyset_filter)
                    .await
            }

            async fn get_transaction(
                &self,
                transaction_id: TransactionId,
            ) -> Result<Option<Transaction>, FfiError> {
                self.inner.get_transaction(transaction_id).await
            }

            async fn list_transactions(
                &self,
                mint_url: Option<MintUrl>,
                direction: Option<TransactionDirection>,
                unit: Option<CurrencyUnit>,
            ) -> Result<Vec<Transaction>, FfiError> {
                self.inner
                    .list_transactions(mint_url, direction, unit)
                    .await
            }

            async fn kv_read(
                &self,
                primary_namespace: String,
                secondary_namespace: String,
                key: String,
            ) -> Result<Option<Vec<u8>>, FfiError> {
                self.inner
                    .kv_read(primary_namespace, secondary_namespace, key)
                    .await
            }

            async fn kv_list(
                &self,
                primary_namespace: String,
                secondary_namespace: String,
            ) -> Result<Vec<String>, FfiError> {
                self.inner
                    .kv_list(primary_namespace, secondary_namespace)
                    .await
            }

            async fn kv_write(
                &self,
                primary_namespace: String,
                secondary_namespace: String,
                key: String,
                value: Vec<u8>,
            ) -> Result<(), FfiError> {
                self.inner
                    .kv_write(primary_namespace, secondary_namespace, key, value)
                    .await
            }

            async fn kv_remove(
                &self,
                primary_namespace: String,
                secondary_namespace: String,
                key: String,
            ) -> Result<(), FfiError> {
                self.inner
                    .kv_remove(primary_namespace, secondary_namespace, key)
                    .await
            }

            // ========== Write methods ==========

            async fn update_proofs(
                &self,
                added: Vec<ProofInfo>,
                removed_ys: Vec<PublicKey>,
            ) -> Result<(), FfiError> {
                self.inner.update_proofs(added, removed_ys).await
            }

            async fn update_proofs_state(
                &self,
                ys: Vec<PublicKey>,
                state: ProofState,
            ) -> Result<(), FfiError> {
                self.inner.update_proofs_state(ys, state).await
            }

            async fn add_transaction(&self, transaction: Transaction) -> Result<(), FfiError> {
                self.inner.add_transaction(transaction).await
            }

            async fn remove_transaction(
                &self,
                transaction_id: TransactionId,
            ) -> Result<(), FfiError> {
                self.inner.remove_transaction(transaction_id).await
            }

            async fn update_mint_url(
                &self,
                old_mint_url: MintUrl,
                new_mint_url: MintUrl,
            ) -> Result<(), FfiError> {
                self.inner.update_mint_url(old_mint_url, new_mint_url).await
            }

            async fn increment_keyset_counter(
                &self,
                keyset_id: Id,
                count: u32,
            ) -> Result<u32, FfiError> {
                self.inner.increment_keyset_counter(keyset_id, count).await
            }

            async fn increment_derivation_counter(
                &self,
                namespace: String,
                count: u32,
            ) -> Result<u32, FfiError> {
                self.inner
                    .increment_derivation_counter(namespace, count)
                    .await
            }

            async fn reserve_derivation_index(
                &self,
                namespace: String,
                minimum_index: u32,
            ) -> Result<u32, FfiError> {
                self.inner
                    .reserve_derivation_index(namespace, minimum_index)
                    .await
            }

            async fn add_mint(
                &self,
                mint_url: MintUrl,
                mint_info: Option<MintInfo>,
            ) -> Result<(), FfiError> {
                self.inner.add_mint(mint_url, mint_info).await
            }

            async fn remove_mint(&self, mint_url: MintUrl) -> Result<(), FfiError> {
                self.inner.remove_mint(mint_url).await
            }

            async fn add_mint_keysets(
                &self,
                mint_url: MintUrl,
                keysets: Vec<KeySetInfo>,
            ) -> Result<(), FfiError> {
                self.inner.add_mint_keysets(mint_url, keysets).await
            }

            async fn add_mint_quote(&self, quote: MintQuote) -> Result<(), FfiError> {
                self.inner.add_mint_quote(quote).await
            }

            async fn remove_mint_quote(&self, quote_id: String) -> Result<(), FfiError> {
                self.inner.remove_mint_quote(quote_id).await
            }

            async fn add_melt_quote(&self, quote: MeltQuote) -> Result<(), FfiError> {
                self.inner.add_melt_quote(quote).await
            }

            async fn remove_melt_quote(&self, quote_id: String) -> Result<(), FfiError> {
                self.inner.remove_melt_quote(quote_id).await
            }

            async fn add_keys(&self, keyset: KeySet) -> Result<(), FfiError> {
                self.inner.add_keys(keyset).await
            }

            async fn remove_keys(&self, id: Id) -> Result<(), FfiError> {
                self.inner.remove_keys(id).await
            }

            // P2PK methods

            async fn add_p2pk_key(
                &self,
                pubkey: PublicKey,
                derivation_path: String,
                derivation_index: u32,
            ) -> Result<(), FfiError> {
                self.inner
                    .add_p2pk_key(pubkey, derivation_path, derivation_index)
                    .await
            }

            async fn get_p2pk_key(
                &self,
                pubkey: PublicKey,
            ) -> Result<Option<P2PKSigningKey>, FfiError> {
                self.inner.get_p2pk_key(pubkey).await
            }

            async fn list_p2pk_keys(&self) -> Result<Vec<P2PKSigningKey>, FfiError> {
                self.inner.list_p2pk_keys().await
            }

            async fn latest_p2pk(&self) -> Result<Option<P2PKSigningKey>, FfiError> {
                self.inner.latest_p2pk().await
            }

            // ========== Saga management methods ==========

            async fn add_saga(&self, saga_json: String) -> Result<(), FfiError> {
                self.inner.add_saga(saga_json).await
            }

            async fn get_saga(&self, id: String) -> Result<Option<String>, FfiError> {
                self.inner.get_saga(id).await
            }

            async fn update_saga(&self, saga_json: String) -> Result<bool, FfiError> {
                self.inner.update_saga(saga_json).await
            }

            async fn delete_saga(&self, id: String) -> Result<(), FfiError> {
                self.inner.delete_saga(id).await
            }

            async fn get_incomplete_sagas(&self) -> Result<Vec<String>, FfiError> {
                self.inner.get_incomplete_sagas().await
            }

            // ========== Proof reservation methods ==========

            async fn reserve_proofs(
                &self,
                ys: Vec<PublicKey>,
                operation_id: String,
            ) -> Result<(), FfiError> {
                self.inner.reserve_proofs(ys, operation_id).await
            }

            async fn release_proofs(&self, operation_id: String) -> Result<(), FfiError> {
                self.inner.release_proofs(operation_id).await
            }

            async fn get_reserved_proofs(
                &self,
                operation_id: String,
            ) -> Result<Vec<ProofInfo>, FfiError> {
                self.inner.get_reserved_proofs(operation_id).await
            }

            // ========== Quote reservation methods ==========

            async fn reserve_melt_quote(
                &self,
                quote_id: String,
                operation_id: String,
            ) -> Result<(), FfiError> {
                self.inner.reserve_melt_quote(quote_id, operation_id).await
            }

            async fn release_melt_quote(&self, operation_id: String) -> Result<(), FfiError> {
                self.inner.release_melt_quote(operation_id).await
            }

            async fn reserve_mint_quote(
                &self,
                quote_id: String,
                operation_id: String,
            ) -> Result<(), FfiError> {
                self.inner.reserve_mint_quote(quote_id, operation_id).await
            }

            async fn release_mint_quote(&self, operation_id: String) -> Result<(), FfiError> {
                self.inner.release_mint_quote(operation_id).await
            }
        }
    };
}

/// FFI-safe database type enum
#[derive(uniffi::Enum, Clone)]
pub enum WalletDbBackend {
    Sqlite {
        path: String,
    },
    #[cfg(feature = "postgres")]
    Postgres {
        url: String,
    },
}

/// Unified wallet storage: either a built-in Rust backend or a custom
/// foreign-language implementation of the `WalletDatabase` callback interface.
///
/// Wallet methods can write to this store from FFI calls that mint, receive,
/// recover, subscribe, or check quote/proof state. Mobile host apps own platform
/// lifecycle handling for the chosen backend: use a durable app-owned location,
/// pause or cancel wallet work when backgrounding unless background storage
/// activity is intended, and use platform facilities such as iOS
/// `beginBackgroundTask` when writes must finish after a lifecycle transition.
///
/// This is an enum rather than accepting `WalletDatabase` directly because UniFFI
/// does not support trait objects as constructor parameters — only callback interfaces
/// wrapped in `Arc<dyn Trait>` inside an enum variant work across the FFI boundary.
#[derive(uniffi::Enum)]
pub enum WalletStore {
    Sqlite {
        path: String,
    },
    #[cfg(feature = "postgres")]
    Postgres {
        url: String,
    },
    Custom {
        db: Arc<dyn WalletDatabase>,
    },
}

/// Create a SQLite-backed wallet store.
///
/// Wallet operations may later write to this SQLite database. Mobile hosts are
/// responsible for choosing a durable file path and coordinating background
/// lifecycle transitions around wallet calls.
#[uniffi::export]
pub fn sqlite_wallet_store(path: String) -> WalletStore {
    WalletStore::Sqlite { path }
}

/// Create a PostgreSQL-backed wallet store.
///
/// Wallet operations may later write through this backend. Mobile hosts are
/// responsible for coordinating background lifecycle transitions around wallet
/// calls and any network/storage activity they trigger.
#[cfg(feature = "postgres")]
#[uniffi::export]
pub fn postgres_wallet_store(url: String) -> WalletStore {
    WalletStore::Postgres { url }
}

/// Create a wallet store backed by a custom foreign-language database implementation.
///
/// Wallet operations may later call write methods on the supplied database.
/// Mobile hosts are responsible for making those callbacks lifecycle-safe and
/// durable across app foreground/background transitions.
#[uniffi::export]
pub fn custom_wallet_store(db: Arc<dyn WalletDatabase>) -> WalletStore {
    WalletStore::Custom { db }
}

/// Resolve a `WalletStore` into an `Arc<dyn WalletDatabase>`.
pub fn resolve_wallet_store(store: WalletStore) -> Result<Arc<dyn WalletDatabase>, FfiError> {
    match store {
        WalletStore::Sqlite { path } => {
            let sqlite = WalletSqliteDatabase::new(path)?;
            Ok(sqlite as Arc<dyn WalletDatabase>)
        }
        #[cfg(feature = "postgres")]
        WalletStore::Postgres { url } => {
            let pg = WalletPostgresDatabase::new(url)?;
            Ok(pg as Arc<dyn WalletDatabase>)
        }
        WalletStore::Custom { db } => Ok(db),
    }
}

/// Factory helpers returning a CDK wallet database behind the FFI trait
#[uniffi::export]
pub fn create_wallet_db(backend: WalletDbBackend) -> Result<Arc<dyn WalletDatabase>, FfiError> {
    match backend {
        WalletDbBackend::Sqlite { path } => {
            let sqlite = WalletSqliteDatabase::new(path)?;
            Ok(sqlite as Arc<dyn WalletDatabase>)
        }
        #[cfg(feature = "postgres")]
        WalletDbBackend::Postgres { url } => {
            let pg = WalletPostgresDatabase::new(url)?;
            Ok(pg as Arc<dyn WalletDatabase>)
        }
    }
}

pub(crate) type DynCdkWalletDatabase =
    Arc<dyn CdkWalletDatabase<cdk::cdk_database::Error> + Send + Sync>;

type WeakCdkWalletDatabase = Weak<dyn CdkWalletDatabase<cdk::cdk_database::Error> + Send + Sync>;

fn native_wallet_db_registry() -> &'static Mutex<HashMap<usize, WeakCdkWalletDatabase>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, WeakCdkWalletDatabase>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn register_native_wallet_db<T>(handle: &Arc<T>, native: DynCdkWalletDatabase) {
    let key = Arc::as_ptr(handle) as *const () as usize;
    let mut registry = native_wallet_db_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    registry.insert(key, Arc::downgrade(&native));
}

pub(crate) fn unregister_native_wallet_db<T>(handle: &T) {
    let key = std::ptr::from_ref(handle) as *const () as usize;
    let mut registry = native_wallet_db_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    registry.remove(&key);
}

fn lookup_native_wallet_db(ffi_db: &Arc<dyn WalletDatabase>) -> Option<DynCdkWalletDatabase> {
    let key = Arc::as_ptr(ffi_db) as *const () as usize;
    let registry = native_wallet_db_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    registry.get(&key).and_then(Weak::upgrade)
}

/// Helper function to create a CDK database from the FFI trait
///
/// Built-in Rust FFI databases (`WalletSqliteDatabase`, `WalletPostgresDatabase`,
/// `WalletSupabaseDatabase`) are dispatched directly to their underlying native
/// [`CdkWalletDatabase`] so atomic operations such as `insert_proofs_if_absent`
/// execute natively (including across processes/devices) without going through
/// the foreign callback bridge.
pub fn create_cdk_database_from_ffi(
    ffi_db: Arc<dyn WalletDatabase>,
) -> Arc<dyn CdkWalletDatabase<cdk::cdk_database::Error> + Send + Sync> {
    if let Some(native) = lookup_native_wallet_db(&ffi_db) {
        return Arc::new(KeepAliveWalletDatabase {
            inner: native,
            _owner: ffi_db,
        });
    }
    Arc::new(WalletDatabaseBridge::new(ffi_db))
}

/// Wrapper that keeps an FFI database handle (and any runtime guard it owns)
/// alive for as long as any `Wallet` or `WalletRepository` holds the underlying
/// native database handle.
struct KeepAliveWalletDatabase {
    inner: DynCdkWalletDatabase,
    _owner: Arc<dyn WalletDatabase>,
}

impl fmt::Debug for KeepAliveWalletDatabase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

macro_rules! impl_keep_alive_wallet_database {
    ($(
        async fn $name:ident(&self $(, $arg:ident : $ty:ty)* $(,)?) -> Result<$ret:ty, cdk::cdk_database::Error>;
    )*) => {
        #[async_trait::async_trait]
        impl CdkWalletDatabase<cdk::cdk_database::Error> for KeepAliveWalletDatabase {
            $(
                async fn $name(&self $(, $arg : $ty)*) -> Result<$ret, cdk::cdk_database::Error> {
                    self.inner.$name($($arg),*).await
                }
            )*
        }
    };
}

impl_keep_alive_wallet_database! {
    async fn close(&self) -> Result<(), cdk::cdk_database::Error>;
    async fn get_mint(&self, mint_url: cdk::mint_url::MintUrl) -> Result<Option<cdk::nuts::MintInfo>, cdk::cdk_database::Error>;
    async fn get_mints(&self) -> Result<HashMap<cdk::mint_url::MintUrl, Option<cdk::nuts::MintInfo>>, cdk::cdk_database::Error>;
    async fn get_mint_keysets(&self, mint_url: cdk::mint_url::MintUrl) -> Result<Option<Vec<cdk::nuts::KeySetInfo>>, cdk::cdk_database::Error>;
    async fn get_keyset_by_id(&self, keyset_id: &cdk::nuts::Id) -> Result<Option<cdk::nuts::KeySetInfo>, cdk::cdk_database::Error>;
    async fn get_mint_quote(&self, quote_id: &str) -> Result<Option<cdk::wallet::MintQuote>, cdk::cdk_database::Error>;
    async fn get_mint_quotes(&self) -> Result<Vec<cdk::wallet::MintQuote>, cdk::cdk_database::Error>;
    async fn get_unissued_mint_quotes(&self) -> Result<Vec<cdk::wallet::MintQuote>, cdk::cdk_database::Error>;
    async fn get_melt_quote(&self, quote_id: &str) -> Result<Option<cdk::wallet::MeltQuote>, cdk::cdk_database::Error>;
    async fn get_melt_quotes(&self) -> Result<Vec<cdk::wallet::MeltQuote>, cdk::cdk_database::Error>;
    async fn get_keys(&self, id: &cdk::nuts::Id) -> Result<Option<cdk::nuts::Keys>, cdk::cdk_database::Error>;
    async fn get_proofs(
        &self,
        mint_url: Option<cdk::mint_url::MintUrl>,
        unit: Option<cdk::nuts::CurrencyUnit>,
        state: Option<Vec<cdk::nuts::State>>,
        spending_conditions: Option<Vec<cdk::nuts::SpendingConditions>>,
    ) -> Result<Vec<cdk::types::ProofInfo>, cdk::cdk_database::Error>;
    async fn get_proofs_by_ys(&self, ys: Vec<cdk::nuts::PublicKey>) -> Result<Vec<cdk::types::ProofInfo>, cdk::cdk_database::Error>;
    async fn get_balance(
        &self,
        mint_url: Option<cdk::mint_url::MintUrl>,
        unit: Option<cdk::nuts::CurrencyUnit>,
        state: Option<Vec<cdk::nuts::State>>,
        keyset_filter: Option<cdk::cdk_database::BalanceKeysetFilter>,
    ) -> Result<u64, cdk::cdk_database::Error>;
    async fn get_transaction(&self, transaction_id: cdk::wallet::types::TransactionId) -> Result<Option<cdk::wallet::types::Transaction>, cdk::cdk_database::Error>;
    async fn list_transactions(
        &self,
        mint_url: Option<cdk::mint_url::MintUrl>,
        direction: Option<cdk::wallet::types::TransactionDirection>,
        unit: Option<cdk::nuts::CurrencyUnit>,
    ) -> Result<Vec<cdk::wallet::types::Transaction>, cdk::cdk_database::Error>;
    async fn update_proofs(&self, added: Vec<cdk::types::ProofInfo>, removed_ys: Vec<cdk::nuts::PublicKey>) -> Result<(), cdk::cdk_database::Error>;
    async fn insert_proofs_if_absent(&self, proofs: Vec<cdk::types::ProofInfo>) -> Result<(), cdk::cdk_database::Error>;
    async fn update_proofs_state(&self, ys: Vec<cdk::nuts::PublicKey>, state: cdk::nuts::State) -> Result<(), cdk::cdk_database::Error>;
    async fn add_transaction(&self, transaction: cdk::wallet::types::Transaction) -> Result<(), cdk::cdk_database::Error>;
    async fn update_mint_url(&self, old_mint_url: cdk::mint_url::MintUrl, new_mint_url: cdk::mint_url::MintUrl) -> Result<(), cdk::cdk_database::Error>;
    async fn increment_keyset_counter(&self, keyset_id: &cdk::nuts::Id, count: u32) -> Result<u32, cdk::cdk_database::Error>;
    async fn increment_derivation_counter(&self, namespace: &str, count: u32) -> Result<u32, cdk::cdk_database::Error>;
    async fn reserve_derivation_index(&self, namespace: &str, minimum_index: u32) -> Result<u32, cdk::cdk_database::Error>;
    async fn add_mint(&self, mint_url: cdk::mint_url::MintUrl, mint_info: Option<cdk::nuts::MintInfo>) -> Result<(), cdk::cdk_database::Error>;
    async fn remove_mint(&self, mint_url: cdk::mint_url::MintUrl) -> Result<(), cdk::cdk_database::Error>;
    async fn add_mint_keysets(&self, mint_url: cdk::mint_url::MintUrl, keysets: Vec<cdk::nuts::KeySetInfo>) -> Result<(), cdk::cdk_database::Error>;
    async fn add_mint_quote(&self, quote: cdk::wallet::MintQuote) -> Result<(), cdk::cdk_database::Error>;
    async fn remove_mint_quote(&self, quote_id: &str) -> Result<(), cdk::cdk_database::Error>;
    async fn add_melt_quote(&self, quote: cdk::wallet::MeltQuote) -> Result<(), cdk::cdk_database::Error>;
    async fn remove_melt_quote(&self, quote_id: &str) -> Result<(), cdk::cdk_database::Error>;
    async fn add_keys(&self, keyset: cdk::nuts::KeySet) -> Result<(), cdk::cdk_database::Error>;
    async fn remove_keys(&self, id: &cdk::nuts::Id) -> Result<(), cdk::cdk_database::Error>;
    async fn remove_transaction(&self, transaction_id: cdk::wallet::types::TransactionId) -> Result<(), cdk::cdk_database::Error>;
    async fn add_saga(&self, saga: WalletSaga) -> Result<(), cdk::cdk_database::Error>;
    async fn get_saga(&self, id: &uuid::Uuid) -> Result<Option<WalletSaga>, cdk::cdk_database::Error>;
    async fn update_saga(&self, saga: WalletSaga) -> Result<bool, cdk::cdk_database::Error>;
    async fn delete_saga(&self, id: &uuid::Uuid) -> Result<(), cdk::cdk_database::Error>;
    async fn get_incomplete_sagas(&self) -> Result<Vec<WalletSaga>, cdk::cdk_database::Error>;
    async fn reserve_proofs(&self, ys: Vec<cdk::nuts::PublicKey>, operation_id: &uuid::Uuid) -> Result<(), cdk::cdk_database::Error>;
    async fn release_proofs(&self, operation_id: &uuid::Uuid) -> Result<(), cdk::cdk_database::Error>;
    async fn get_reserved_proofs(&self, operation_id: &uuid::Uuid) -> Result<Vec<cdk::types::ProofInfo>, cdk::cdk_database::Error>;
    async fn reserve_melt_quote(&self, quote_id: &str, operation_id: &uuid::Uuid) -> Result<(), cdk::cdk_database::Error>;
    async fn release_melt_quote(&self, operation_id: &uuid::Uuid) -> Result<(), cdk::cdk_database::Error>;
    async fn reserve_mint_quote(&self, quote_id: &str, operation_id: &uuid::Uuid) -> Result<(), cdk::cdk_database::Error>;
    async fn release_mint_quote(&self, operation_id: &uuid::Uuid) -> Result<(), cdk::cdk_database::Error>;
    async fn kv_read(&self, primary_namespace: &str, secondary_namespace: &str, key: &str) -> Result<Option<Vec<u8>>, cdk::cdk_database::Error>;
    async fn kv_list(&self, primary_namespace: &str, secondary_namespace: &str) -> Result<Vec<String>, cdk::cdk_database::Error>;
    async fn kv_write(&self, primary_namespace: &str, secondary_namespace: &str, key: &str, value: &[u8]) -> Result<(), cdk::cdk_database::Error>;
    async fn kv_remove(&self, primary_namespace: &str, secondary_namespace: &str, key: &str) -> Result<(), cdk::cdk_database::Error>;
    async fn add_p2pk_key(&self, pubkey: &cdk::nuts::PublicKey, derivation_path: DerivationPath, derivation_index: u32) -> Result<(), cdk::cdk_database::Error>;
    async fn get_p2pk_key(&self, pubkey: &cdk::nuts::PublicKey) -> Result<Option<cdk_common::wallet::P2PKSigningKey>, cdk::cdk_database::Error>;
    async fn list_p2pk_keys(&self) -> Result<Vec<cdk_common::wallet::P2PKSigningKey>, cdk::cdk_database::Error>;
    async fn latest_p2pk(&self) -> Result<Option<cdk_common::wallet::P2PKSigningKey>, cdk::cdk_database::Error>;
}

#[cfg(test)]
mod tests {
    use cdk::nuts::{
        CurrencyUnit as CdkCurrencyUnit, KeySetInfo as CdkKeySetInfo, Proof as CdkProof,
        SecretKey as CdkSecretKey, State,
    };
    use cdk::types::ProofInfo as CdkProofInfo;

    use super::*;

    mod cancellation;

    struct WakeThread(std::thread::Thread);

    impl std::task::Wake for WakeThread {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn run<F>(future: F) -> F::Output
    where
        F: std::future::Future,
    {
        let waker = std::task::Waker::from(Arc::new(WakeThread(std::thread::current())));
        let mut context = std::task::Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            match future.as_mut().poll(&mut context) {
                std::task::Poll::Ready(value) => return value,
                std::task::Poll::Pending => {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    assert!(!remaining.is_zero(), "foreign database call timed out");
                    std::thread::park_timeout(remaining);
                }
            }
        }
    }

    #[test]
    fn database_trait_calls_without_tokio_context() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let native = runtime
            .block_on(cdk_sqlite::wallet::memory::empty())
            .unwrap();
        let foreign: Arc<dyn WalletDatabase> = FfiWalletDatabaseWrapper::new(native);
        drop(runtime);
        assert!(tokio::runtime::Handle::try_current().is_err());
        run(foreign.kv_write(
            "review".to_owned(),
            "".to_owned(),
            "key".to_owned(),
            vec![42],
        ))
        .unwrap();
        assert_eq!(
            run(foreign.kv_read("review".to_owned(), "".to_owned(), "key".to_owned())).unwrap(),
            Some(vec![42])
        );
        assert!(run(foreign.get_mints()).unwrap().is_empty());
    }

    fn proof_info() -> CdkProofInfo {
        let key = CdkSecretKey::generate();
        let proof = CdkProof {
            amount: 42.into(),
            keyset_id: "00916bbf7ef91a36".parse().unwrap(),
            secret: "ffi-conversion-proof".parse().unwrap(),
            c: key.public_key(),
            witness: Some(cdk::nuts::Witness::P2PKWitness(
                cdk::nuts::nut11::P2PKWitness {
                    signatures: vec!["signature".to_string()],
                },
            )),
            dleq: Some(cdk::nuts::nut12::ProofDleq::new(
                key.clone(),
                key.clone(),
                key.clone(),
            )),
            p2pk_e: Some(key.public_key()),
        };
        let mut info = CdkProofInfo::new(
            proof,
            "https://mint.example.com".parse().unwrap(),
            State::Reserved,
            cdk::nuts::CurrencyUnit::Sat,
        )
        .unwrap();
        info.spending_condition = Some(cdk::nuts::SpendingConditions::P2PKConditions {
            data: key.public_key(),
            conditions: None,
        });
        info.derivation_index = Some(17);
        info.used_by_operation = Some(uuid::Uuid::new_v4());
        info.created_by_operation = Some(uuid::Uuid::new_v4());
        info
    }

    #[tokio::test]
    async fn proof_conversion_paths_preserve_metadata() {
        let native = cdk_sqlite::wallet::memory::empty().await.unwrap();
        let foreign = FfiWalletDatabaseWrapper::new(native);
        let bridge = WalletDatabaseBridge::new(foreign.clone());
        let expected = proof_info();

        foreign
            .update_proofs(vec![expected.clone().into()], vec![])
            .await
            .unwrap();

        assert_eq!(
            bridge.get_proofs(None, None, None, None).await.unwrap(),
            vec![expected.clone()]
        );
        assert_eq!(
            bridge.get_proofs_by_ys(vec![expected.y]).await.unwrap(),
            vec![expected.clone()]
        );
        assert_eq!(
            bridge
                .get_reserved_proofs(&expected.used_by_operation.unwrap())
                .await
                .unwrap(),
            vec![expected.clone()]
        );

        let json = encode_proof_info(expected.clone().into()).unwrap();
        assert_eq!(json, serde_json::to_string(&expected).unwrap());
        let decoded: CdkProofInfo = decode_proof_info(json).unwrap().try_into().unwrap();
        assert_eq!(decoded, expected);
    }

    #[test]
    fn proof_conversion_preserves_absent_metadata() {
        let mut expected = proof_info();
        expected.spending_condition = None;
        expected.derivation_index = None;
        expected.used_by_operation = None;
        expected.created_by_operation = None;
        expected.proof.witness = None;
        expected.proof.dleq = None;
        expected.proof.p2pk_e = None;
        let ffi: ProofInfo = expected.clone().into();

        let converted: CdkProofInfo = ffi.clone().try_into().unwrap();
        assert_eq!(converted, expected);
        assert_eq!(
            encode_proof_info(ffi).unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
    }

    /// A keyset's expiry decides whether the wallet still spends from it, so a
    /// host database that stored one through these conversions handed back a
    /// keyset that never expires.
    #[tokio::test]
    async fn keyset_conversion_paths_preserve_the_final_expiry() {
        let native = cdk_sqlite::wallet::memory::empty().await.unwrap();
        let foreign = FfiWalletDatabaseWrapper::new(native);
        let bridge = WalletDatabaseBridge::new(foreign.clone());
        let mint_url = MintUrl::new("https://mint.example.com".to_string()).unwrap();
        let expected = CdkKeySetInfo {
            id: "00916bbf7ef91a36".parse().unwrap(),
            unit: CdkCurrencyUnit::Sat,
            active: true,
            input_fee_ppk: 100,
            final_expiry: Some(1_900_000_000),
        };

        foreign.add_mint(mint_url.clone(), None).await.unwrap();
        foreign
            .add_mint_keysets(mint_url.clone(), vec![expected.clone().into()])
            .await
            .unwrap();

        assert_eq!(
            bridge
                .get_mint_keysets(mint_url.try_into().unwrap())
                .await
                .unwrap(),
            Some(vec![expected.clone()])
        );
        assert_eq!(
            bridge.get_keyset_by_id(&expected.id).await.unwrap(),
            Some(expected)
        );
    }

    #[tokio::test]
    async fn invalid_proof_conversion_leaves_database_untouched() {
        let native = cdk_sqlite::wallet::memory::empty().await.unwrap();
        let foreign = FfiWalletDatabaseWrapper::new(native);
        let bridge = WalletDatabaseBridge::new(foreign.clone());
        let expected = proof_info();
        bridge
            .update_proofs(vec![expected.clone()], vec![])
            .await
            .unwrap();
        let mut new_proof = expected.clone();
        new_proof.proof.secret = "ffi-conversion-new-proof".parse().unwrap();
        new_proof.y = new_proof.proof.y().unwrap();
        let valid: ProofInfo = new_proof.into();

        // Both operation IDs must be validated, and nested conversion errors
        // must propagate before either adding proofs or removing existing ones.
        let mut invalid_used_by = valid.clone();
        invalid_used_by.used_by_operation = Some("invalid".to_string());
        let mut invalid_created_by = valid.clone();
        invalid_created_by.created_by_operation = Some("invalid".to_string());
        let mut invalid_key = valid.clone();
        invalid_key.y.hex = "invalid".to_string();
        let mut invalid_proof = valid.clone();
        invalid_proof.proof.keyset_id = "invalid".to_string();

        for invalid in [
            invalid_used_by,
            invalid_created_by,
            invalid_key,
            invalid_proof,
        ] {
            let conversion_error = CdkProofInfo::try_from(invalid.clone()).unwrap_err();
            assert!(matches!(conversion_error, FfiError::Internal { .. }));
            let encoding_error = encode_proof_info(invalid.clone()).unwrap_err();
            let write_error = foreign
                .update_proofs(vec![valid.clone(), invalid], vec![expected.y.into()])
                .await
                .unwrap_err();

            assert_eq!(encoding_error.to_string(), conversion_error.to_string());
            assert_eq!(write_error.to_string(), conversion_error.to_string());
            assert_eq!(
                bridge.get_proofs(None, None, None, None).await.unwrap(),
                vec![expected.clone()]
            );
        }
    }

    fn temp_sqlite_path(prefix: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("{prefix}-{}.sqlite", uuid::Uuid::new_v4()))
    }

    fn make_test_proof(amount: u64, secret: &str) -> CdkProofInfo {
        let mint_url: cdk::mint_url::MintUrl = "https://mint.example.com".parse().unwrap();
        let keyset_id = cdk::nuts::Id::from_bytes(&[0x00, 1, 2, 3, 4, 5, 6, 7]).unwrap();
        let proof = CdkProof::new(
            cdk::Amount::from(amount),
            keyset_id,
            cdk::secret::Secret::new(secret),
            CdkSecretKey::generate().public_key(),
        );
        CdkProofInfo::new(proof, mint_url, State::Unspent, CdkCurrencyUnit::Sat).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resolve_wallet_store_sqlite_uses_native_insert_proofs_if_absent() {
        let path = temp_sqlite_path("cdk-ffi-store-insert-if-absent");
        let ffi_db = resolve_wallet_store(WalletStore::Sqlite {
            path: path.to_string_lossy().to_string(),
        })
        .unwrap();
        let localstore = create_cdk_database_from_ffi(ffi_db);

        let mut reserved = make_test_proof(8, "ffi-reserved-secret");
        let op_id = uuid::Uuid::new_v4();
        reserved.state = State::Reserved;
        reserved.used_by_operation = Some(op_id);

        let mut spent = make_test_proof(16, "ffi-spent-secret");
        spent.state = State::Spent;

        let fresh = make_test_proof(32, "ffi-fresh-secret");

        localstore
            .update_proofs(vec![reserved.clone(), spent.clone()], vec![])
            .await
            .unwrap();

        let mut reserved_unspent = reserved.clone();
        reserved_unspent.state = State::Unspent;
        reserved_unspent.used_by_operation = None;
        let mut spent_unspent = spent.clone();
        spent_unspent.state = State::Unspent;

        localstore
            .insert_proofs_if_absent(vec![reserved_unspent, spent_unspent, fresh.clone()])
            .await
            .unwrap();

        let stored = localstore
            .get_proofs_by_ys(vec![reserved.y, spent.y, fresh.y])
            .await
            .unwrap();
        assert_eq!(stored.len(), 3);
        let stored_reserved = stored.iter().find(|p| p.y == reserved.y).unwrap();
        assert_eq!(stored_reserved.state, State::Reserved);
        assert_eq!(stored_reserved.used_by_operation, Some(op_id));
        let stored_spent = stored.iter().find(|p| p.y == spent.y).unwrap();
        assert_eq!(stored_spent.state, State::Spent);
        let stored_fresh = stored.iter().find(|p| p.y == fresh.y).unwrap();
        assert_eq!(stored_fresh.state, State::Unspent);

        drop(localstore);
        let _ = std::fs::remove_file(path);
    }

    struct PausingCustomWalletDb {
        inner: Arc<dyn WalletDatabase>,
        pause_after_absence_read: std::sync::atomic::AtomicBool,
        absence_read_done: Arc<tokio::sync::Notify>,
        resume_upsert: Arc<tokio::sync::Notify>,
        update_proofs_entered: Arc<std::sync::atomic::AtomicUsize>,
    }

    macro_rules! impl_pausing_custom_wallet_db {
        (
            overrides { $($overrides:tt)* }
            delegate {
                $(async fn $name:ident(&self $(, $arg:ident : $ty:ty)* $(,)?) -> Result<$ret:ty, FfiError>;)*
            }
        ) => {
            #[async_trait::async_trait]
            impl WalletDatabase for PausingCustomWalletDb {
                $($overrides)*
                $(
                    async fn $name(&self $(, $arg : $ty)*) -> Result<$ret, FfiError> {
                        self.inner.$name($($arg),*).await
                    }
                )*
            }
        };
    }

    impl_pausing_custom_wallet_db! {
        overrides {
            async fn get_proofs_by_ys(&self, ys: Vec<PublicKey>) -> Result<Vec<ProofInfo>, FfiError> {
                let result = self.inner.get_proofs_by_ys(ys).await?;
                if result.is_empty()
                    && self
                        .pause_after_absence_read
                        .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    self.absence_read_done.notify_one();
                    self.resume_upsert.notified().await;
                }
                Ok(result)
            }

            async fn update_proofs(
                &self,
                added: Vec<ProofInfo>,
                removed_ys: Vec<PublicKey>,
            ) -> Result<(), FfiError> {
                self.update_proofs_entered
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.inner.update_proofs(added, removed_ys).await
            }
        }
        delegate {
            async fn get_mint(&self, mint_url: MintUrl) -> Result<Option<MintInfo>, FfiError>;
            async fn get_mints(&self) -> Result<HashMap<MintUrl, Option<MintInfo>>, FfiError>;
            async fn get_mint_keysets(&self, mint_url: MintUrl) -> Result<Option<Vec<KeySetInfo>>, FfiError>;
            async fn get_keyset_by_id(&self, keyset_id: Id) -> Result<Option<KeySetInfo>, FfiError>;
            async fn get_mint_quote(&self, quote_id: String) -> Result<Option<MintQuote>, FfiError>;
            async fn get_mint_quotes(&self) -> Result<Vec<MintQuote>, FfiError>;
            async fn get_unissued_mint_quotes(&self) -> Result<Vec<MintQuote>, FfiError>;
            async fn get_melt_quote(&self, quote_id: String) -> Result<Option<MeltQuote>, FfiError>;
            async fn get_melt_quotes(&self) -> Result<Vec<MeltQuote>, FfiError>;
            async fn get_keys(&self, id: Id) -> Result<Option<Keys>, FfiError>;
            async fn get_proofs(
                &self,
                mint_url: Option<MintUrl>,
                unit: Option<CurrencyUnit>,
                state: Option<Vec<ProofState>>,
                spending_conditions: Option<Vec<SpendingConditions>>,
            ) -> Result<Vec<ProofInfo>, FfiError>;
            async fn get_balance(
                &self,
                mint_url: Option<MintUrl>,
                unit: Option<CurrencyUnit>,
                state: Option<Vec<ProofState>>,
                keyset_filter: Option<BalanceKeysetFilter>,
            ) -> Result<u64, FfiError>;
            async fn get_transaction(&self, transaction_id: TransactionId) -> Result<Option<Transaction>, FfiError>;
            async fn list_transactions(
                &self,
                mint_url: Option<MintUrl>,
                direction: Option<TransactionDirection>,
                unit: Option<CurrencyUnit>,
            ) -> Result<Vec<Transaction>, FfiError>;
            async fn kv_read(&self, primary_namespace: String, secondary_namespace: String, key: String) -> Result<Option<Vec<u8>>, FfiError>;
            async fn kv_list(&self, primary_namespace: String, secondary_namespace: String) -> Result<Vec<String>, FfiError>;
            async fn add_p2pk_key(&self, pubkey: PublicKey, derivation_path: String, derivation_index: u32) -> Result<(), FfiError>;
            async fn get_p2pk_key(&self, pubkey: PublicKey) -> Result<Option<P2PKSigningKey>, FfiError>;
            async fn list_p2pk_keys(&self) -> Result<Vec<P2PKSigningKey>, FfiError>;
            async fn latest_p2pk(&self) -> Result<Option<P2PKSigningKey>, FfiError>;
            async fn kv_write(&self, primary_namespace: String, secondary_namespace: String, key: String, value: Vec<u8>) -> Result<(), FfiError>;
            async fn kv_remove(&self, primary_namespace: String, secondary_namespace: String, key: String) -> Result<(), FfiError>;
            async fn update_proofs_state(&self, ys: Vec<PublicKey>, state: ProofState) -> Result<(), FfiError>;
            async fn add_transaction(&self, transaction: Transaction) -> Result<(), FfiError>;
            async fn remove_transaction(&self, transaction_id: TransactionId) -> Result<(), FfiError>;
            async fn update_mint_url(&self, old_mint_url: MintUrl, new_mint_url: MintUrl) -> Result<(), FfiError>;
            async fn increment_keyset_counter(&self, keyset_id: Id, count: u32) -> Result<u32, FfiError>;
            async fn increment_derivation_counter(&self, namespace: String, count: u32) -> Result<u32, FfiError>;
            async fn reserve_derivation_index(&self, namespace: String, minimum_index: u32) -> Result<u32, FfiError>;
            async fn add_mint(&self, mint_url: MintUrl, mint_info: Option<MintInfo>) -> Result<(), FfiError>;
            async fn remove_mint(&self, mint_url: MintUrl) -> Result<(), FfiError>;
            async fn add_mint_keysets(&self, mint_url: MintUrl, keysets: Vec<KeySetInfo>) -> Result<(), FfiError>;
            async fn add_mint_quote(&self, quote: MintQuote) -> Result<(), FfiError>;
            async fn remove_mint_quote(&self, quote_id: String) -> Result<(), FfiError>;
            async fn add_melt_quote(&self, quote: MeltQuote) -> Result<(), FfiError>;
            async fn remove_melt_quote(&self, quote_id: String) -> Result<(), FfiError>;
            async fn add_keys(&self, keyset: KeySet) -> Result<(), FfiError>;
            async fn remove_keys(&self, id: Id) -> Result<(), FfiError>;
            async fn add_saga(&self, saga_json: String) -> Result<(), FfiError>;
            async fn get_saga(&self, id: String) -> Result<Option<String>, FfiError>;
            async fn update_saga(&self, saga_json: String) -> Result<bool, FfiError>;
            async fn delete_saga(&self, id: String) -> Result<(), FfiError>;
            async fn get_incomplete_sagas(&self) -> Result<Vec<String>, FfiError>;
            async fn reserve_proofs(&self, ys: Vec<PublicKey>, operation_id: String) -> Result<(), FfiError>;
            async fn release_proofs(&self, operation_id: String) -> Result<(), FfiError>;
            async fn get_reserved_proofs(&self, operation_id: String) -> Result<Vec<ProofInfo>, FfiError>;
            async fn reserve_melt_quote(&self, quote_id: String, operation_id: String) -> Result<(), FfiError>;
            async fn release_melt_quote(&self, operation_id: String) -> Result<(), FfiError>;
            async fn reserve_mint_quote(&self, quote_id: String, operation_id: String) -> Result<(), FfiError>;
            async fn release_mint_quote(&self, operation_id: String) -> Result<(), FfiError>;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ffi_custom_store_preserves_concurrent_proof_reservation() {
        let backing_db = crate::sqlite::WalletSqliteDatabase::new_in_memory().unwrap();
        let absence_read_done = Arc::new(tokio::sync::Notify::new());
        let resume_upsert = Arc::new(tokio::sync::Notify::new());
        let update_proofs_entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let custom_store: Arc<dyn WalletDatabase> = Arc::new(PausingCustomWalletDb {
            inner: backing_db as Arc<dyn WalletDatabase>,
            pause_after_absence_read: std::sync::atomic::AtomicBool::new(true),
            absence_read_done: absence_read_done.clone(),
            resume_upsert: resume_upsert.clone(),
            update_proofs_entered: update_proofs_entered.clone(),
        });

        // Construct two independent wallets via the public constructor over the
        // same custom store so each gets its own bridge instance.
        let mnemonic = bip39::Mnemonic::generate(12).unwrap().to_string();
        let new_wallet = || {
            crate::wallet::Wallet::new(
                "https://mint.example.com".to_string(),
                CurrencyUnit::Sat,
                mnemonic.clone(),
                WalletStore::Custom {
                    db: custom_store.clone(),
                },
                crate::WalletConfig {
                    target_proof_count: None,
                    rate_limit: None,
                },
            )
            .unwrap()
        };
        let wallet1 = new_wallet();
        let wallet2 = new_wallet();
        let bridge1 = wallet1.inner().localstore.clone();
        let bridge2 = wallet2.inner().localstore.clone();

        let info = make_test_proof(8, "ffi-custom-concurrent-secret");
        let op_id = uuid::Uuid::new_v4();
        let y = info.y;

        // Bridge 2 begins `insert_proofs_if_absent` on an empty store and pauses
        // right after its `get_proofs_by_ys` absence read, before its upsert.
        let info_for_bridge2 = info.clone();
        let bridge2_task = tokio::spawn(async move {
            bridge2
                .insert_proofs_if_absent(vec![info_for_bridge2])
                .await
                .unwrap();
        });

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            absence_read_done.notified(),
        )
        .await
        .expect("bridge2 should reach absence read");

        // Bridge 1 concurrently attempts to insert and reserve the same proof.
        // Without cross-bridge serialization, Bridge 1 would interleave here
        // and Bridge 2's later upsert would reset the reservation to Unspent.
        let info_for_bridge1 = info.clone();
        let bridge1_for_task = bridge1.clone();
        let bridge1_task = tokio::spawn(async move {
            bridge1_for_task
                .update_proofs(vec![info_for_bridge1], vec![])
                .await
                .unwrap();
            bridge1_for_task
                .reserve_proofs(vec![y], &op_id)
                .await
                .unwrap();
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            update_proofs_entered.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "bridge1 must not interleave its write while bridge2 is between absence read and upsert"
        );

        resume_upsert.notify_one();

        let (r1, r2) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(bridge1_task, bridge2_task)
        })
        .await
        .expect("both bridges should complete without deadlock");
        r1.unwrap();
        r2.unwrap();

        let stored = bridge1.get_proofs_by_ys(vec![y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(stored[0].used_by_operation, Some(op_id));
    }

    #[test]
    fn ffi_wallet_outlives_dropped_repository_on_sync_caller() {
        let path = temp_sqlite_path("cdk-ffi-repo-lifetime");
        let mnemonic = bip39::Mnemonic::generate(12).unwrap().to_string();
        let repo = crate::wallet_repository::WalletRepository::new_with_config(
            mnemonic,
            WalletStore::Sqlite {
                path: path.to_string_lossy().to_string(),
            },
            crate::wallet_repository::WalletRepositoryConfig::default(),
        )
        .unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mint_url = MintUrl {
            url: "https://mint.example.com".to_string(),
        };
        let wallet = rt.block_on(async {
            repo.create_wallet(mint_url.clone(), Some(CurrencyUnit::Sat), None)
                .await
                .unwrap();
            repo.get_wallet(mint_url, CurrencyUnit::Sat).await.unwrap()
        });

        // Drop the repository; the retained wallet's store must still own the runtime.
        drop(repo);

        let balance = rt.block_on(async { wallet.total_balance().await.unwrap() });
        assert_eq!(balance.value, 0);

        drop(wallet);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn custom_wallet_store_builtin_sqlite_uses_native_dispatch_and_unregisters_on_drop() {
        let sqlite_db = crate::sqlite::WalletSqliteDatabase::new_in_memory().unwrap();
        let ffi_db: Arc<dyn WalletDatabase> = sqlite_db.clone();
        assert!(
            lookup_native_wallet_db(&ffi_db).is_some(),
            "built-in WalletSqliteDatabase must register its native handle"
        );

        let localstore = create_cdk_database_from_ffi(
            resolve_wallet_store(WalletStore::Custom { db: ffi_db.clone() }).unwrap(),
        );

        let mut reserved = make_test_proof(8, "ffi-custom-builtin-sqlite-secret");
        let op_id = uuid::Uuid::new_v4();
        reserved.state = State::Reserved;
        reserved.used_by_operation = Some(op_id);
        let y = reserved.y;

        localstore
            .update_proofs(vec![reserved.clone()], vec![])
            .await
            .unwrap();

        let mut overwrite = reserved;
        overwrite.state = State::Unspent;
        overwrite.used_by_operation = None;
        localstore
            .insert_proofs_if_absent(vec![overwrite])
            .await
            .unwrap();

        let stored = localstore.get_proofs_by_ys(vec![y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(stored[0].used_by_operation, Some(op_id));

        let key = Arc::as_ptr(&sqlite_db) as *const () as usize;
        drop(localstore);
        drop(ffi_db);
        drop(sqlite_db);

        let registry = native_wallet_db_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(
            !registry.contains_key(&key),
            "built-in FFI database handle must unregister on Drop"
        );
    }

    #[cfg(feature = "supabase")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn custom_wallet_store_builtin_supabase_uses_native_ignore_duplicates() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_server = Arc::clone(&captured);

        let server_thread = std::thread::spawn(move || {
            // Serve:
            // 1. GET wallet_encryption_metadata -> []
            // 2. POST wallet_encryption_metadata -> 201
            // 3. POST proof?on_conflict=y,wallet_id -> 201
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let first_line = req.lines().next().unwrap_or_default().to_string();
                captured_server.lock().unwrap().push(req);

                let response = if first_line.starts_with("GET ") {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]"
                } else {
                    "HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let supabase_db = crate::supabase::WalletSupabaseDatabase::new(
            format!("http://{addr}"),
            "test-api-key".to_string(),
        )
        .await
        .unwrap();
        supabase_db
            .set_encryption_password("test-password".to_string())
            .await
            .unwrap();

        let ffi_db: Arc<dyn WalletDatabase> = supabase_db.clone();
        assert!(
            lookup_native_wallet_db(&ffi_db).is_some(),
            "built-in WalletSupabaseDatabase must register its native handle"
        );

        let localstore = create_cdk_database_from_ffi(
            resolve_wallet_store(WalletStore::Custom { db: ffi_db }).unwrap(),
        );

        let info = make_test_proof(8, "ffi-custom-builtin-supabase-secret");

        localstore
            .insert_proofs_if_absent(vec![info])
            .await
            .unwrap();

        server_thread.join().unwrap();
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let insert_req = &requests[2];
        assert!(
            insert_req.starts_with("POST /rest/v1/proof?on_conflict=y,wallet_id "),
            "expected native Supabase insert-if-absent request, got: {insert_req}"
        );
        let lower = insert_req.to_ascii_lowercase();
        assert!(
            lower.contains("prefer: resolution=ignore-duplicates,missing=default"),
            "expected ignore-duplicates Prefer header, got: {insert_req}"
        );

        let key = Arc::as_ptr(&supabase_db) as *const () as usize;
        drop(localstore);
        drop(supabase_db);
        let registry = native_wallet_db_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(!registry.contains_key(&key));
    }
}
