//! FFI Database bindings

use std::collections::HashMap;
use std::sync::Arc;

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

    /// Atomically advance Keyset counter to at least `minimum_counter` and return its new value.
    ///
    /// In one atomic operation, store `max(counter, minimum_counter)` and return
    /// the stored value without decreasing an existing counter. A read followed
    /// by a separate increment does not satisfy this contract, because concurrent
    /// callers can observe the same counter and over-increment it.
    async fn advance_keyset_counter(
        &self,
        keyset_id: Id,
        minimum_counter: u32,
    ) -> Result<u32, FfiError>;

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

    /// Add or update a mint quote in storage.
    ///
    /// Inserting a new quote stores the provided `used_by_operation`. Updating
    /// an existing quote must check optimistic locking against `version`,
    /// increment `version`, and keep the stored `used_by_operation` untouched;
    /// once a quote row exists, only `reserve_mint_quote` and
    /// `release_mint_quote` may change its reservation.
    async fn add_mint_quote(&self, quote: MintQuote) -> Result<(), FfiError>;

    /// Remove mint quote from storage
    async fn remove_mint_quote(&self, quote_id: String) -> Result<(), FfiError>;

    /// Add or update a melt quote in storage.
    ///
    /// Inserting a new quote stores the provided `used_by_operation`. Updating
    /// an existing quote must check optimistic locking against `version`,
    /// increment `version`, preserve an existing `payment_proof` when the
    /// update has `None`, and keep the stored `used_by_operation` untouched;
    /// once a quote row exists, only `reserve_melt_quote` and
    /// `release_melt_quote` may change its reservation.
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

    /// Reserve a melt quote for an operation.
    ///
    /// Sets `used_by_operation` without changing `version`, and fails if the
    /// quote does not exist or is already reserved.
    async fn reserve_melt_quote(
        &self,
        quote_id: String,
        operation_id: String,
    ) -> Result<(), FfiError>;

    /// Release a melt quote reserved by an operation.
    ///
    /// Clears `used_by_operation` for quotes owned by `operation_id` without
    /// changing `version`.
    async fn release_melt_quote(&self, operation_id: String) -> Result<(), FfiError>;

    /// Reserve a mint quote for an operation.
    ///
    /// Sets `used_by_operation` without changing `version`, and fails if the
    /// quote does not exist or is already reserved.
    async fn reserve_mint_quote(
        &self,
        quote_id: String,
        operation_id: String,
    ) -> Result<(), FfiError>;

    /// Release a mint quote reserved by an operation.
    ///
    /// Clears `used_by_operation` for quotes owned by `operation_id` without
    /// changing `version`.
    async fn release_mint_quote(&self, operation_id: String) -> Result<(), FfiError>;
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

impl std::fmt::Debug for WalletDatabaseBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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
        let ffi_added: Vec<ProofInfo> = added.into_iter().map(Into::into).collect();
        let ffi_removed_ys: Vec<PublicKey> = removed_ys.into_iter().map(Into::into).collect();
        self.ffi_db
            .update_proofs(ffi_added, ffi_removed_ys)
            .await
            .map_err(into_database_error)
    }

    async fn update_proofs_state(
        &self,
        ys: Vec<cdk::nuts::PublicKey>,
        state: cdk::nuts::State,
    ) -> Result<(), cdk::cdk_database::Error> {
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

    async fn advance_keyset_counter(
        &self,
        keyset_id: &cdk::nuts::Id,
        minimum_counter: u32,
    ) -> Result<u32, cdk::cdk_database::Error> {
        let ffi_id = (*keyset_id).into();
        self.ffi_db
            .advance_keyset_counter(ffi_id, minimum_counter)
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
    inner: T,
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
            inner,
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

    async fn advance_keyset_counter(
        &self,
        keyset_id: Id,
        minimum_counter: u32,
    ) -> Result<u32, FfiError> {
        let cdk_id = keyset_id.try_into()?;
        self.inner
            .advance_keyset_counter(&cdk_id, minimum_counter)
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

            async fn advance_keyset_counter(
                &self,
                keyset_id: Id,
                minimum_counter: u32,
            ) -> Result<u32, FfiError> {
                self.inner
                    .advance_keyset_counter(keyset_id, minimum_counter)
                    .await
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
///
/// The `Sqlite` path `":memory:"` is deprecated; use `SqliteInMemory` instead.
#[derive(uniffi::Enum, Clone)]
pub enum WalletDbBackend {
    Sqlite {
        path: String,
    },
    /// A SQLite database held in memory and lost when it is dropped.
    SqliteInMemory,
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
    /// A SQLite database file at `path`.
    ///
    /// The path `":memory:"` is deprecated; use `SqliteInMemory` instead.
    Sqlite {
        path: String,
    },
    /// A SQLite database held in memory and lost when it is dropped.
    SqliteInMemory,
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
///
/// The path `":memory:"` is deprecated; use [`sqlite_in_memory_wallet_store`]
/// instead.
#[uniffi::export]
pub fn sqlite_wallet_store(path: String) -> WalletStore {
    WalletStore::Sqlite { path }
}

/// Create a wallet store backed by an in-memory SQLite database.
///
/// The database is lost when the wallet is dropped, so use it only for
/// ephemeral wallets. SQLite is called directly from Rust, unlike a
/// [`WalletSqliteDatabase`] passed to [`custom_wallet_store`], which goes
/// through foreign callbacks.
#[uniffi::export]
pub fn sqlite_in_memory_wallet_store() -> WalletStore {
    WalletStore::SqliteInMemory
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
        WalletStore::SqliteInMemory => {
            let sqlite = WalletSqliteDatabase::new_in_memory()?;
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
        WalletDbBackend::SqliteInMemory => {
            let sqlite = WalletSqliteDatabase::new_in_memory()?;
            Ok(sqlite as Arc<dyn WalletDatabase>)
        }
        #[cfg(feature = "postgres")]
        WalletDbBackend::Postgres { url } => {
            let pg = WalletPostgresDatabase::new(url)?;
            Ok(pg as Arc<dyn WalletDatabase>)
        }
    }
}

/// Helper function to create a CDK database from the FFI trait
pub fn create_cdk_database_from_ffi(
    ffi_db: Arc<dyn WalletDatabase>,
) -> Arc<dyn CdkWalletDatabase<cdk::cdk_database::Error> + Send + Sync> {
    Arc::new(WalletDatabaseBridge::new(ffi_db))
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

    #[test]
    fn in_memory_sqlite_store_and_backend_open_a_fresh_database() {
        for open in [
            || resolve_wallet_store(sqlite_in_memory_wallet_store()),
            || create_wallet_db(WalletDbBackend::SqliteInMemory),
        ] {
            let db = open().unwrap();
            run(db.kv_write(
                "memory".to_owned(),
                "".to_owned(),
                "key".to_owned(),
                vec![42],
            ))
            .unwrap();
            assert_eq!(
                run(db.kv_read("memory".to_owned(), "".to_owned(), "key".to_owned())).unwrap(),
                Some(vec![42])
            );

            let other = open().unwrap();
            assert_eq!(
                run(other.kv_read("memory".to_owned(), "".to_owned(), "key".to_owned())).unwrap(),
                None
            );
        }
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

    #[tokio::test]
    async fn quote_updates_preserve_reservations_across_ffi_boundary() {
        let native = cdk_sqlite::wallet::memory::empty().await.unwrap();
        let foreign = FfiWalletDatabaseWrapper::new(native);
        let bridge = WalletDatabaseBridge::new(foreign.clone());
        let op_a = uuid::Uuid::new_v4();
        let op_b = uuid::Uuid::new_v4();

        // Mint quote
        let mint_quote = cdk::wallet::MintQuote::new(
            "ffi-mint-quote".to_string(),
            "https://mint.example.com".parse().unwrap(),
            cdk::nuts::PaymentMethod::BOLT11,
            Some(100.into()),
            CdkCurrencyUnit::Sat,
            "lnbc100...".to_string(),
            2_000_000_000,
            None,
        );
        bridge.add_mint_quote(mint_quote.clone()).await.unwrap();
        let mut stale_mint = bridge
            .get_mint_quote(&mint_quote.id)
            .await
            .unwrap()
            .unwrap();
        bridge
            .reserve_mint_quote(&mint_quote.id, &op_a)
            .await
            .unwrap();
        stale_mint.state = cdk::nuts::MintQuoteState::Paid;
        bridge.add_mint_quote(stale_mint).await.unwrap();

        let stored_mint = bridge
            .get_mint_quote(&mint_quote.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored_mint.state, cdk::nuts::MintQuoteState::Paid);
        assert_eq!(stored_mint.version, 1);
        assert_eq!(stored_mint.used_by_operation, Some(op_a.to_string()));
        assert!(bridge
            .reserve_mint_quote(&mint_quote.id, &op_b)
            .await
            .is_err());

        let mut stale_reserved_mint = stored_mint;
        bridge.release_mint_quote(&op_a).await.unwrap();
        stale_reserved_mint.state = cdk::nuts::MintQuoteState::Issued;
        bridge.add_mint_quote(stale_reserved_mint).await.unwrap();
        let stored_mint = bridge
            .get_mint_quote(&mint_quote.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored_mint.state, cdk::nuts::MintQuoteState::Issued);
        assert_eq!(stored_mint.version, 2);
        assert_eq!(stored_mint.used_by_operation, None);

        // Inserting a new mint quote still stores used_by_operation across FFI
        let mut pre_reserved_mint = mint_quote;
        pre_reserved_mint.id = "ffi-mint-quote-pre-reserved".to_string();
        pre_reserved_mint.used_by_operation = Some(op_a.to_string());
        bridge
            .add_mint_quote(pre_reserved_mint.clone())
            .await
            .unwrap();
        let stored_pre_reserved_mint = bridge
            .get_mint_quote(&pre_reserved_mint.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored_pre_reserved_mint.used_by_operation,
            Some(op_a.to_string())
        );

        // Melt quote
        let melt_quote = cdk::wallet::MeltQuote {
            id: "ffi-melt-quote".to_string(),
            mint_url: Some("https://mint.example.com".parse().unwrap()),
            unit: CdkCurrencyUnit::Sat,
            amount: 100.into(),
            request: "lnbc100...".to_string(),
            fee_reserve: 5.into(),
            state: cdk::nuts::MeltQuoteState::Unpaid,
            expiry: 2_000_000_000,
            payment_proof: None,
            estimated_blocks: None,
            fee_index: None,
            payment_method: cdk::nuts::PaymentMethod::BOLT11,
            used_by_operation: None,
            version: 0,
        };
        bridge.add_melt_quote(melt_quote.clone()).await.unwrap();
        let mut stale_melt = bridge
            .get_melt_quote(&melt_quote.id)
            .await
            .unwrap()
            .unwrap();
        bridge
            .reserve_melt_quote(&melt_quote.id, &op_a)
            .await
            .unwrap();
        stale_melt.state = cdk::nuts::MeltQuoteState::Pending;
        bridge.add_melt_quote(stale_melt).await.unwrap();

        let stored_melt = bridge
            .get_melt_quote(&melt_quote.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored_melt.state, cdk::nuts::MeltQuoteState::Pending);
        assert_eq!(stored_melt.version, 1);
        assert_eq!(stored_melt.used_by_operation, Some(op_a.to_string()));
        assert!(bridge
            .reserve_melt_quote(&melt_quote.id, &op_b)
            .await
            .is_err());

        let mut stale_reserved_melt = stored_melt;
        bridge.release_melt_quote(&op_a).await.unwrap();
        stale_reserved_melt.state = cdk::nuts::MeltQuoteState::Paid;
        bridge.add_melt_quote(stale_reserved_melt).await.unwrap();
        let stored_melt = bridge
            .get_melt_quote(&melt_quote.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored_melt.state, cdk::nuts::MeltQuoteState::Paid);
        assert_eq!(stored_melt.version, 2);
        assert_eq!(stored_melt.used_by_operation, None);

        // Inserting a new melt quote still stores used_by_operation across FFI
        let mut pre_reserved_melt = melt_quote;
        pre_reserved_melt.id = "ffi-melt-quote-pre-reserved".to_string();
        pre_reserved_melt.used_by_operation = Some(op_a.to_string());
        bridge
            .add_melt_quote(pre_reserved_melt.clone())
            .await
            .unwrap();
        let stored_pre_reserved_melt = bridge
            .get_melt_quote(&pre_reserved_melt.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored_pre_reserved_melt.used_by_operation,
            Some(op_a.to_string())
        );
    }
}
