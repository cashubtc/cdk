//! CDK Database

use std::collections::HashMap;
use std::fmt::Debug;

use async_trait::async_trait;
use bitcoin::bip32::DerivationPath;
use cashu::KeySet;

use super::Error;
use crate::mint_url::MintUrl;
use crate::nuts::{
    CurrencyUnit, Id, KeySetInfo, Keys, MintInfo, PublicKey, SpendingConditions, State,
};
use crate::wallet::{
    self, MintQuote as WalletMintQuote, ProofInfo, Transaction, TransactionDirection, TransactionId,
};

#[cfg(feature = "test")]
pub mod test;

/// Keyset ID filter applied when aggregating proof balances.
///
/// An empty [`Include`](Self::Include) list matches no proofs, so the balance
/// is zero. An empty [`Exclude`](Self::Exclude) list excludes nothing, so it is
/// the same as passing no filter.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BalanceKeysetFilter {
    /// Count only proofs belonging to one of these keyset IDs.
    Include(Vec<Id>),
    /// Count all proofs except those belonging to one of these keyset IDs.
    Exclude(Vec<Id>),
}

impl BalanceKeysetFilter {
    /// Returns true if a proof on `keyset_id` matches this filter.
    pub fn matches(&self, keyset_id: &Id) -> bool {
        match self {
            Self::Include(ids) => ids.contains(keyset_id),
            Self::Exclude(ids) => !ids.contains(keyset_id),
        }
    }
}

/// Fallback [`Database::get_balance`] implementation for backends without native
/// aggregation: fetches matching proofs and sums them with `keyset_filter`.
pub async fn get_balance_from_proofs<DB, Err>(
    db: &DB,
    mint_url: Option<MintUrl>,
    unit: Option<CurrencyUnit>,
    state: Option<Vec<State>>,
    keyset_filter: Option<BalanceKeysetFilter>,
) -> Result<u64, Err>
where
    DB: Database<Err> + ?Sized,
    Err: Into<Error> + From<Error>,
{
    if matches!(&keyset_filter, Some(BalanceKeysetFilter::Include(ids)) if ids.is_empty()) {
        return Ok(0);
    }
    let proofs = db.get_proofs(mint_url, unit, state, None).await?;
    proofs
        .iter()
        .filter(|p| {
            keyset_filter
                .as_ref()
                .is_none_or(|f| f.matches(&p.proof.keyset_id))
        })
        .try_fold(0u64, |total, proof| {
            total
                .checked_add(u64::from(proof.proof.amount))
                .ok_or_else(|| Error::AmountOverflow.into())
        })
}

/// Wallet Database trait
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
pub trait Database<Err>: Debug
where
    Err: Into<Error> + From<Error>,
{
    /// Release database resources after callers have stopped wallet operations.
    ///
    /// The default does nothing. SQL backends permanently close their shared pool,
    /// including clones, and wait for outstanding database operations and cleanup.
    async fn close(&self) -> Result<(), Err> {
        Ok(())
    }

    /// Get mint from storage
    async fn get_mint(&self, mint_url: MintUrl) -> Result<Option<MintInfo>, Err>;

    /// Get all mints from storage
    async fn get_mints(&self) -> Result<HashMap<MintUrl, Option<MintInfo>>, Err>;

    /// Get mint keysets for mint url
    async fn get_mint_keysets(&self, mint_url: MintUrl) -> Result<Option<Vec<KeySetInfo>>, Err>;

    /// Get mint keyset by id
    async fn get_keyset_by_id(&self, keyset_id: &Id) -> Result<Option<KeySetInfo>, Err>;

    /// Get mint quote from storage
    async fn get_mint_quote(&self, quote_id: &str) -> Result<Option<WalletMintQuote>, Err>;

    /// Get mint quotes from storage
    async fn get_mint_quotes(&self) -> Result<Vec<WalletMintQuote>, Err>;
    /// Get unissued mint quotes from storage
    /// Returns bolt11 quotes where nothing has been issued yet (amount_issued = 0) or a paid
    /// amount is still left to issue (amount_paid > amount_issued), and all quotes of other
    /// payment methods (bolt12, onchain, custom), which can be paid more than once.
    /// Includes unpaid bolt11 quotes to allow checking with the mint if they've been paid (wallet state may be outdated).
    async fn get_unissued_mint_quotes(&self) -> Result<Vec<WalletMintQuote>, Err>;

    /// Get melt quote from storage
    async fn get_melt_quote(&self, quote_id: &str) -> Result<Option<wallet::MeltQuote>, Err>;

    /// Get melt quotes from storage
    async fn get_melt_quotes(&self) -> Result<Vec<wallet::MeltQuote>, Err>;

    /// Get [`Keys`] from storage
    async fn get_keys(&self, id: &Id) -> Result<Option<Keys>, Err>;

    /// Get proofs from storage
    async fn get_proofs(
        &self,
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        state: Option<Vec<State>>,
        spending_conditions: Option<Vec<SpendingConditions>>,
    ) -> Result<Vec<ProofInfo>, Err>;

    /// Get proofs by Y values
    async fn get_proofs_by_ys(&self, ys: Vec<PublicKey>) -> Result<Vec<ProofInfo>, Err>;

    /// Get balance, optionally filtered by keyset IDs.
    ///
    /// Filtering in storage lets callers aggregate both spendable balances
    /// (`Exclude`) and expired balances (`Include`) without loading every
    /// stored proof row into memory. Backends without native aggregation can
    /// delegate to [`get_balance_from_proofs`].
    ///
    /// Implementations must return zero for `Include` with an empty list and
    /// must treat `Exclude` with an empty list like `None`. Duplicate IDs in
    /// either list must not change the result.
    async fn get_balance(
        &self,
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        state: Option<Vec<State>>,
        keyset_filter: Option<BalanceKeysetFilter>,
    ) -> Result<u64, Err>;

    /// Get transaction from storage
    async fn get_transaction(
        &self,
        transaction_id: TransactionId,
    ) -> Result<Option<Transaction>, Err>;

    /// List transactions from storage
    async fn list_transactions(
        &self,
        mint_url: Option<MintUrl>,
        direction: Option<TransactionDirection>,
        unit: Option<CurrencyUnit>,
    ) -> Result<Vec<Transaction>, Err>;

    /// Update the proofs in storage by adding new proofs or removing proofs by
    /// their Y value
    async fn update_proofs(
        &self,
        added: Vec<ProofInfo>,
        removed_ys: Vec<PublicKey>,
    ) -> Result<(), Err>;

    /// Add proofs if none of them is stored yet.
    ///
    /// Returns `true` if all of them were added. If at least one is stored
    /// already, none is added, all rows stay exactly as they are, including their
    /// state and owner, and the result is `false`. A proof that is listed more
    /// than once is added once.
    ///
    /// The whole call must be one atomic write. Looking for the proofs first and
    /// adding them later is not enough, since another wallet instance can write
    /// in between. After a transport error the outcome is unknown, since the
    /// write may have been committed; the call can be repeated, but then returns
    /// `false` if it was.
    async fn add_proofs_if_absent(&self, proofs: Vec<ProofInfo>) -> Result<bool, Err>;

    /// Update proofs state in storage
    async fn update_proofs_state(&self, ys: Vec<PublicKey>, state: State) -> Result<(), Err>;

    /// Move proofs from one state to another if nothing else has changed them.
    ///
    /// Only proofs whose `used_by_operation` equals `operation_id` (`None`
    /// matches proofs without an operation) and whose state is `from` may be
    /// changed to `to`. All others, and unknown Y values, are left as they are
    /// without an error. The owner is kept. Returns how many proofs were changed
    /// by this call, so that a caller can tell whether it got all of them.
    ///
    /// A proof that is listed more than once counts once. If `from` and `to` are
    /// the same, matching proofs count as changed.
    ///
    /// The whole call must be one atomic write that both checks and changes the
    /// proofs: another wallet instance must not see or write a state in between,
    /// and an error reported by the database means that none of them changed.
    /// Reading first and writing later is not enough. After a transport error the
    /// outcome is unknown, since the write may have been committed.
    async fn transition_proofs_state(
        &self,
        ys: Vec<PublicKey>,
        operation_id: Option<&uuid::Uuid>,
        from: State,
        to: State,
    ) -> Result<usize, Err>;

    /// Add transaction to storage
    async fn add_transaction(&self, transaction: Transaction) -> Result<(), Err>;

    /// Add a transaction if none with its ID is stored yet.
    ///
    /// Returns `true` if it was added. If one is stored already, it stays exactly
    /// as it is, including its status, and the result is `false`.
    ///
    /// The whole call must be one atomic write. Looking for the transaction first
    /// and adding it later is not enough, since another wallet instance can write
    /// in between. After a transport error the outcome is unknown, since the
    /// write may have been committed; the call can be repeated, but then returns
    /// `false` if it was.
    async fn add_transaction_if_absent(&self, transaction: Transaction) -> Result<bool, Err>;

    /// Update mint url
    async fn update_mint_url(
        &self,
        old_mint_url: MintUrl,
        new_mint_url: MintUrl,
    ) -> Result<(), Err>;

    /// Atomically increment Keyset counter and return new value
    async fn increment_keyset_counter(&self, keyset_id: &Id, count: u32) -> Result<u32, Err>;

    /// Atomically advance Keyset counter to at least `minimum_counter` and return its new value.
    ///
    /// Stores `max(counter, minimum_counter)` in one database operation, never
    /// decreasing an existing counter.
    async fn advance_keyset_counter(
        &self,
        keyset_id: &Id,
        minimum_counter: u32,
    ) -> Result<u32, Err>;

    /// Atomically increment a namespaced derivation counter and return its new value.
    async fn increment_derivation_counter(&self, namespace: &str, count: u32) -> Result<u32, Err>;

    /// Atomically reserve and return an unused derivation index at least `minimum_index`.
    ///
    /// Advance the namespaced counter to `max(counter, minimum_index) + 1` in
    /// one database operation. Return an error without modifying the counter
    /// if its next value cannot be represented as a `u32`.
    async fn reserve_derivation_index(
        &self,
        namespace: &str,
        minimum_index: u32,
    ) -> Result<u32, Err>;

    /// Add Mint to storage
    async fn add_mint(&self, mint_url: MintUrl, mint_info: Option<MintInfo>) -> Result<(), Err>;

    /// Remove Mint from storage
    async fn remove_mint(&self, mint_url: MintUrl) -> Result<(), Err>;

    /// Add mint keysets to storage
    ///
    /// A keyset that is already stored has its unit, active flag, input fee
    /// and final expiry replaced with the given values.
    async fn add_mint_keysets(
        &self,
        mint_url: MintUrl,
        keysets: Vec<KeySetInfo>,
    ) -> Result<(), Err>;

    /// Add mint quote to storage
    async fn add_mint_quote(&self, quote: WalletMintQuote) -> Result<(), Err>;

    /// Remove mint quote from storage
    async fn remove_mint_quote(&self, quote_id: &str) -> Result<(), Err>;

    /// Add melt quote to storage
    async fn add_melt_quote(&self, quote: wallet::MeltQuote) -> Result<(), Err>;

    /// Remove melt quote from storage
    async fn remove_melt_quote(&self, quote_id: &str) -> Result<(), Err>;

    /// Add [`Keys`] to storage
    async fn add_keys(&self, keyset: KeySet) -> Result<(), Err>;

    /// Remove [`Keys`] from storage
    async fn remove_keys(&self, id: &Id) -> Result<(), Err>;

    /// Remove transaction from storage
    async fn remove_transaction(&self, transaction_id: TransactionId) -> Result<(), Err>;

    /// Add a wallet saga to storage.
    ///
    /// The saga should be created with `WalletSaga::new()` which initializes
    /// `version = 0`. This is the starting point for optimistic locking.
    async fn add_saga(&self, saga: wallet::WalletSaga) -> Result<(), Err>;

    /// Get a wallet saga by ID.
    async fn get_saga(&self, id: &uuid::Uuid) -> Result<Option<wallet::WalletSaga>, Err>;

    /// Update a wallet saga with optimistic locking.
    ///
    /// Returns `Ok(true)` if the update succeeded (version match), or `Ok(false)`
    /// if another instance modified the saga first (version mismatch).
    async fn update_saga(&self, saga: wallet::WalletSaga) -> Result<bool, Err>;

    /// Delete a wallet saga.
    async fn delete_saga(&self, id: &uuid::Uuid) -> Result<(), Err>;

    /// Get all incomplete sagas.
    async fn get_incomplete_sagas(&self) -> Result<Vec<wallet::WalletSaga>, Err>;

    /// Reserve proofs for an operation
    ///
    /// Store a saga for `operation_id` first and keep it for as long as the
    /// proofs are needed. Wallet recovery treats a reservation without a saga as
    /// abandoned and releases it.
    async fn reserve_proofs(
        &self,
        ys: Vec<PublicKey>,
        operation_id: &uuid::Uuid,
    ) -> Result<(), Err>;

    /// Release proofs reserved by an operation.
    ///
    /// Only proofs owned by `operation_id` in [`State::Reserved`] or
    /// [`State::Pending`] may be changed to [`State::Unspent`]. Implementations
    /// must preserve spent proofs and proofs owned by another operation.
    async fn release_proofs(&self, operation_id: &uuid::Uuid) -> Result<(), Err>;

    /// Get proofs reserved by an operation
    async fn get_reserved_proofs(&self, operation_id: &uuid::Uuid) -> Result<Vec<ProofInfo>, Err>;

    /// Reserve a melt quote for an operation.
    async fn reserve_melt_quote(
        &self,
        quote_id: &str,
        operation_id: &uuid::Uuid,
    ) -> Result<(), Err>;

    /// Release a melt quote reserved by an operation.
    async fn release_melt_quote(&self, operation_id: &uuid::Uuid) -> Result<(), Err>;

    /// Reserve a mint quote for an operation.
    async fn reserve_mint_quote(
        &self,
        quote_id: &str,
        operation_id: &uuid::Uuid,
    ) -> Result<(), Err>;

    /// Release a mint quote reserved by an operation.
    async fn release_mint_quote(&self, operation_id: &uuid::Uuid) -> Result<(), Err>;

    /// Read a value from the key-value store
    async fn kv_read(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> Result<Option<Vec<u8>>, Err>;

    /// List keys in a namespace
    async fn kv_list(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
    ) -> Result<Vec<String>, Err>;

    /// Write a value to the key-value store
    async fn kv_write(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        value: &[u8],
    ) -> Result<(), Err>;

    /// Remove a value from the key-value store
    async fn kv_remove(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> Result<(), Err>;

    // P2PK signing key methods

    /// Store a P2PK signing key for the wallet
    async fn add_p2pk_key(
        &self,
        pubkey: &PublicKey,
        derivation_path: DerivationPath,
        derivation_index: u32,
    ) -> Result<(), Err>;

    /// Get a stored P2PK signing key by pubkey.
    async fn get_p2pk_key(&self, pubkey: &PublicKey)
        -> Result<Option<wallet::P2PKSigningKey>, Err>;

    /// List all stored P2PK signing keys.
    async fn list_p2pk_keys(&self) -> Result<Vec<wallet::P2PKSigningKey>, Err>;

    /// Tries to get the latest p2pk key generated
    async fn latest_p2pk(&self) -> Result<Option<wallet::P2PKSigningKey>, Err>;
}
