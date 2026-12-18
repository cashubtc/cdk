//! CDK Database

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};

use async_trait::async_trait;
use cashu::quote_id::QuoteId;
use cashu::Amount;

use super::{DbTransactionFinalizer, Error};
use crate::mint::{
    self, MeltQuote, MintKeySetInfo, MintQuote as MintMintQuote, Operation, ProofsWithState,
};
use crate::nuts::{
    BlindSignature, BlindedMessage, CurrencyUnit, DhkePoint, Id, MeltQuoteState, Proof, ProofId,
    Proofs, State,
};
use crate::payment::PaymentIdentifier;

mod auth;

#[cfg(feature = "test")]
pub mod test;

pub use auth::{DynMintAuthDatabase, MintAuthDatabase, MintAuthTransaction};

// Re-export KVStore types from shared module for backward compatibility
pub use super::kvstore::{
    validate_kvstore_params, validate_kvstore_string, KVStore, KVStoreDatabase, KVStoreTransaction,
    KVSTORE_NAMESPACE_KEY_ALPHABET, KVSTORE_NAMESPACE_KEY_MAX_LEN,
};

/// A wrapper indicating that a resource has been acquired with a database lock.
///
/// This type is returned by database operations that lock rows for update
/// (e.g., `SELECT ... FOR UPDATE`). It serves as a compile-time marker that
/// the wrapped resource was properly locked before being returned, ensuring
/// that subsequent modifications are safe from race conditions.
///
/// # Usage
///
/// When you need to modify a database record, first acquire it using a locking
/// query method. The returned `Acquired<T>` guarantees the row is locked for
/// the duration of the transaction.
///
/// ```ignore
/// // Acquire a quote with a row lock
/// let mut quote: Acquired<MintQuote> = tx.get_mint_quote_for_update(&quote_id).await?;
///
/// // Safely modify the quote (row is locked)
/// quote.state = QuoteState::Paid;
///
/// // Persist the changes
/// tx.update_mint_quote(&mut quote).await?;
/// ```
///
/// # Deref Behavior
///
/// `Acquired<T>` implements `Deref` and `DerefMut`, allowing transparent access
/// to the inner value's methods and fields.
#[derive(Debug)]
pub struct Acquired<T> {
    inner: T,
}

impl<T> From<T> for Acquired<T> {
    /// Wraps a value to indicate it has been acquired with a lock.
    ///
    /// This is typically called by database layer implementations after
    /// executing a locking query.
    fn from(value: T) -> Self {
        Acquired { inner: value }
    }
}

impl<T> Acquired<T> {
    /// Consumes the wrapper and returns the inner resource.
    ///
    /// Use this when you need to take ownership of the inner value,
    /// for example when passing it to a function that doesn't accept
    /// `Acquired<T>`.
    pub fn inner(self) -> T {
        self.inner
    }
}

impl<T> Deref for Acquired<T> {
    type Target = T;

    /// Returns a reference to the inner resource.
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<T> DerefMut for Acquired<T> {
    /// Returns a mutable reference to the inner resource.
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// Information about a melt request stored in the database
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeltRequestInfo {
    /// Total amount of all input proofs in the melt request
    pub inputs_amount: Amount<CurrencyUnit>,
    /// Fee amount associated with the input proofs
    pub inputs_fee: Amount<CurrencyUnit>,
    /// Blinded messages for change outputs
    pub change_outputs: Vec<BlindedMessage>,
}

/// Result of locking a melt quote and all related quotes atomically.
///
/// This struct is returned by [`QuotesTransaction::lock_melt_quote_and_related`]
/// and contains both the target quote and all quotes sharing the same `request_lookup_id`.
#[derive(Debug)]
pub struct LockedMeltQuotes {
    /// The target quote that was requested, if found
    pub target: Option<Acquired<MeltQuote>>,
    /// All quotes sharing the same `request_lookup_id` (including the target)
    pub all_related: Vec<Acquired<MeltQuote>>,
}

/// KeysDatabaseWriter
#[async_trait]
pub trait KeysDatabaseTransaction<'a, Error>: DbTransactionFinalizer<Err = Error> {
    /// Add Active Keyset
    async fn set_active_keyset(&mut self, unit: CurrencyUnit, id: Id) -> Result<(), Error>;

    /// Add [`MintKeySetInfo`]
    async fn add_keyset_info(&mut self, keyset: MintKeySetInfo) -> Result<(), Error>;

    /// Mark a newly derived keyset as staged for later activation.
    async fn stage_keyset(&mut self, id: Id) -> Result<(), Error>;

    /// Check whether a keyset is staged.
    async fn is_staged_keyset(&mut self, id: Id) -> Result<bool, Error>;

    /// Allocate the next derivation-path index for a unit.
    ///
    /// Returns `max(derivation_path_index) + 1` for the unit (1 when the unit
    /// has no keysets yet). The transaction holds the global keyset advisory
    /// lock (taken when it begins), so all keyset transactions serialize and two
    /// signatory instances rotating the same unit cannot allocate the same index
    /// and derive divergent keysets. This is the authoritative index source;
    /// callers must not compute it from process-local state.
    async fn next_derivation_index(&mut self, unit: &CurrencyUnit) -> Result<u32, Error>;

    /// Read a unit's keyset infos inside the transaction, under the global
    /// keyset advisory lock the transaction holds.
    ///
    /// Boot-time reactivation uses this to pick a unit's highest-index keyset
    /// and reassign the active pointer as one atomic step. Both happen inside the
    /// transaction, under the global keyset lock, so a peer rotation cannot commit
    /// a higher keyset between the read and the reassignment and get clobbered
    /// back to the older one.
    async fn get_keyset_infos_by_unit(
        &mut self,
        unit: &CurrencyUnit,
    ) -> Result<Vec<MintKeySetInfo>, Error>;

    /// Read all active keyset pointers inside the transaction.
    ///
    /// Keyset reads go through a transaction, which holds the global keyset lock,
    /// so no other keyset transaction can commit between reads. The signatory
    /// uses these transaction reads to reload its in-memory keysets, so the
    /// collision check and default amounts see peers' committed rotations rather
    /// than a stale snapshot.
    async fn get_active_keysets(&mut self) -> Result<HashMap<CurrencyUnit, Id>, Error>;

    /// Read all keyset infos inside the transaction. See
    /// [`get_active_keysets`](Self::get_active_keysets) for why keyset reads go
    /// through the transaction.
    async fn get_keyset_infos(&mut self) -> Result<Vec<MintKeySetInfo>, Error>;

    /// Read the keyset epoch inside the transaction.
    ///
    /// Transaction-scoped counterpart of [`KeysDatabase::keysets_epoch`], used to
    /// gate the reload under the global lock.
    async fn keysets_epoch(&mut self) -> Result<u64, Error>;
}

/// Mint Keys Database trait
#[async_trait]
pub trait KeysDatabase {
    /// Mint Keys Database Error
    type Err: Into<Error> + From<Error>;

    /// Begins a transaction
    ///
    /// All keyset reads and writes go through a transaction: it takes the global
    /// keyset advisory lock, so the signatory's reload sees a consistent
    /// snapshot. The autocommit reads that once existed here are gone; use the
    /// transaction's read methods instead.
    async fn begin_transaction<'a>(
        &'a self,
    ) -> Result<Box<dyn KeysDatabaseTransaction<'a, Self::Err> + Send + Sync + 'a>, Error>;

    /// An opaque epoch for the current keyset set.
    ///
    /// It must change whenever the set changes, both when a keyset is added and
    /// when the active pointer is reassigned. Callers only compare it for
    /// equality to decide whether to reload their in-memory view, so an epoch
    /// that misses reactivations would leave peers serving a stale active
    /// keyset. The storage decides how to compute it cheaply (e.g. a counter
    /// bumped inside every keyset-writing transaction); there is deliberately no
    /// default, since a count-based fallback would not move on reactivation.
    async fn keysets_epoch(&self) -> Result<u64, Self::Err>;
}

/// Mint Quote Database writer trait
#[async_trait]
pub trait QuotesTransaction {
    /// Mint Quotes Database Error
    type Err: Into<Error> + From<Error>;

    /// Add melt_request with quote_id, inputs_amount, and inputs_fee
    async fn add_melt_request(
        &mut self,
        quote_id: &QuoteId,
        inputs_amount: Amount<CurrencyUnit>,
        inputs_fee: Amount<CurrencyUnit>,
    ) -> Result<(), Self::Err>;

    /// Add blinded_messages for a quote_id
    async fn add_blinded_messages(
        &mut self,
        quote_id: Option<&QuoteId>,
        blinded_messages: &[BlindedMessage],
        operation: &Operation,
    ) -> Result<(), Self::Err>;

    /// Delete blinded_messages by their blinded secrets
    async fn delete_blinded_messages(
        &mut self,
        blinded_secrets: &[DhkePoint],
    ) -> Result<(), Self::Err>;

    /// Get melt_request and associated blinded_messages by quote_id
    async fn get_melt_request_and_blinded_messages(
        &mut self,
        quote_id: &QuoteId,
    ) -> Result<Option<MeltRequestInfo>, Self::Err>;

    /// Delete melt_request and associated blinded_messages by quote_id
    async fn delete_melt_request(&mut self, quote_id: &QuoteId) -> Result<(), Self::Err>;

    /// Get [`MintMintQuote`] and lock it for update in this transaction
    async fn get_mint_quote(
        &mut self,
        quote_id: &QuoteId,
    ) -> Result<Option<Acquired<MintMintQuote>>, Self::Err>;

    /// Get multiple [`MintMintQuote`]s by their IDs and lock them for update in this transaction.
    ///
    /// Returns results in the same order as the input IDs, with `None` for any IDs not found.
    /// This method locks all found quotes to prevent race conditions during concurrent modifications.
    async fn get_mint_quotes_by_ids(
        &mut self,
        quote_ids: &[QuoteId],
    ) -> Result<Vec<Option<Acquired<MintMintQuote>>>, Self::Err>;

    /// Add [`MintMintQuote`]
    async fn add_mint_quote(
        &mut self,
        quote: MintMintQuote,
    ) -> Result<Acquired<MintMintQuote>, Self::Err>;

    /// Persists any pending changes made to the mint quote.
    ///
    /// This method extracts changes accumulated in the quote (via [`mint::MintQuote::take_changes`])
    /// and persists them to the database. Changes may include new payments received or new
    /// issuances recorded against the quote.
    ///
    /// If no changes are pending, this method returns successfully without performing
    /// any database operations.
    ///
    /// # Arguments
    ///
    /// * `quote` - A mutable reference to an acquired (row-locked) mint quote. The quote
    ///   must be locked to ensure transactional consistency when persisting changes.
    ///
    /// # Implementation Notes
    ///
    /// Implementations should call [`mint::MintQuote::take_changes`] to retrieve pending
    /// changes, then persist each payment and issuance record, and finally update the
    /// quote's aggregate counters (`amount_paid`, `amount_issued`) in the database.
    ///
    /// The counters must only be updated if the stored row still holds the values the quote
    /// had before these changes. Otherwise return [`Error::ConcurrentUpdate`], after which the
    /// caller must not commit the transaction: the payment and issuance records may already be
    /// written.
    ///
    /// The pending changes are consumed even if this fails, so a caller that retries must reload
    /// the quote first. Calling this again with the same quote writes nothing and returns `Ok`.
    async fn update_mint_quote(
        &mut self,
        quote: &mut Acquired<mint::MintQuote>,
    ) -> Result<(), Self::Err>;

    /// Get [`mint::MeltQuote`] and lock it for update in this transaction
    async fn get_melt_quote(
        &mut self,
        quote_id: &QuoteId,
    ) -> Result<Option<Acquired<mint::MeltQuote>>, Self::Err>;

    /// Add [`mint::MeltQuote`]
    async fn add_melt_quote(&mut self, quote: mint::MeltQuote) -> Result<(), Self::Err>;

    /// Retrieves all melt quotes matching a payment lookup identifier and locks them for update.
    ///
    /// This method returns multiple quotes because certain payment methods (notably BOLT12 offers)
    /// can generate multiple payment attempts that share the same lookup identifier. Locking all
    /// related quotes prevents race conditions where concurrent melt operations could interfere
    /// with each other, potentially leading to double-spending or state inconsistencies.
    ///
    /// The returned quotes are locked within the current transaction to ensure safe concurrent
    /// modification. This is essential during melt saga initiation and finalization to guarantee
    /// atomic state transitions across all related quotes.
    ///
    /// # Arguments
    ///
    /// * `request_lookup_id` - The payment identifier used by the payment backend to track
    ///   payment state (e.g., payment hash, offer ID, or label).
    async fn get_melt_quotes_by_request_lookup_id(
        &mut self,
        request_lookup_id: &PaymentIdentifier,
    ) -> Result<Vec<Acquired<MeltQuote>>, Self::Err>;

    /// Locks a melt quote and all related quotes sharing the same request_lookup_id atomically.
    ///
    /// This method prevents deadlocks by acquiring all locks in a single query with consistent
    /// ordering, rather than locking the target quote first and then related quotes separately.
    ///
    /// # Deadlock Prevention
    ///
    /// When multiple transactions try to melt quotes sharing the same `request_lookup_id`,
    /// acquiring locks in two steps (first the target quote, then all related quotes) can cause
    /// circular wait deadlocks. This method avoids that by:
    /// 1. Using a subquery to find the `request_lookup_id` for the target quote
    /// 2. Locking ALL quotes with that `request_lookup_id` in one atomic operation
    /// 3. Ordering locks consistently by quote ID
    ///
    /// # Arguments
    ///
    /// * `quote_id` - The ID of the target melt quote
    ///
    /// # Returns
    ///
    /// A [`LockedMeltQuotes`] containing:
    /// - `target`: The target quote (if found)
    /// - `all_related`: All quotes sharing the same `request_lookup_id` (including the target)
    ///
    /// If the quote has no `request_lookup_id`, only the target quote is returned and locked.
    async fn lock_melt_quote_and_related(
        &mut self,
        quote_id: &QuoteId,
    ) -> Result<LockedMeltQuotes, Self::Err>;

    /// Updates the request lookup id for a melt quote.
    ///
    /// Requires an [`Acquired`] melt quote to ensure the row is locked before modification.
    /// Returns [`Error::ConcurrentUpdate`] if the stored state no longer matches the quote,
    /// after which the caller must not commit the transaction.
    async fn update_melt_quote_request_lookup_id(
        &mut self,
        quote: &mut Acquired<mint::MeltQuote>,
        new_request_lookup_id: &PaymentIdentifier,
    ) -> Result<(), Self::Err>;

    /// Update [`mint::MeltQuote`] state.
    ///
    /// Requires an [`Acquired`] melt quote to ensure the row is locked before modification.
    /// Returns the previous state, or [`Error::ConcurrentUpdate`] if the stored state no longer
    /// matches the quote, after which the caller must not commit the transaction.
    async fn update_melt_quote_state(
        &mut self,
        quote: &mut Acquired<mint::MeltQuote>,
        new_state: MeltQuoteState,
        payment_proof: Option<String>,
    ) -> Result<MeltQuoteState, Self::Err>;

    /// Releases the melt execution lock on a melt quote, but only when
    /// `lock_token` matches the token currently held by the quote.
    ///
    /// Called on every executor exit without changing quote or proof state.
    /// Returns `true` when ownership was released.
    async fn unlock_melt_quote(
        &mut self,
        quote_id: &QuoteId,
        lock_token: &str,
    ) -> Result<bool, Self::Err>;

    /// Releases the melt execution lock on a melt quote regardless of the
    /// held token.
    ///
    /// This is an operator override for recovering quotes whose executor is
    /// gone. Returns `true` when a lock was released.
    async fn force_unlock_melt_quote(&mut self, quote_id: &QuoteId) -> Result<bool, Self::Err>;

    /// Returns the database clock as a Unix timestamp for melt lease checks.
    async fn melt_lease_time(&mut self) -> Result<u64, Self::Err>;

    /// Claims expired or released ownership without authorizing another send.
    /// Returns the updated quote, or None while a valid owner exists.
    ///
    /// Returns [`Error::ConcurrentUpdate`] if the stored state, lock or lock expiry changed
    /// between the read and the write, after which the caller must not commit the transaction.
    async fn claim_melt_quote_lease(
        &mut self,
        quote_id: &QuoteId,
        lock_token: &str,
        lease_seconds: u64,
    ) -> Result<Option<mint::MeltQuote>, Self::Err>;

    /// Renews an unexpired lease belonging to `lock_token`.
    /// Returns false when ownership was released, replaced, or expired.
    ///
    /// Returns [`Error::ConcurrentUpdate`] if the stored state, lock or lock expiry changed
    /// between the read and the write, after which the caller must not commit the transaction.
    async fn renew_melt_quote_lease(
        &mut self,
        quote_id: &QuoteId,
        lock_token: &str,
        lease_seconds: u64,
    ) -> Result<bool, Self::Err>;

    /// Get all [`MintMintQuote`]s and lock it for update in this transaction
    async fn get_mint_quote_by_request(
        &mut self,
        request: &str,
    ) -> Result<Option<Acquired<MintMintQuote>>, Self::Err>;

    /// Get all [`MintMintQuote`]s
    async fn get_mint_quote_by_request_lookup_id(
        &mut self,
        request_lookup_id: &PaymentIdentifier,
    ) -> Result<Option<Acquired<MintMintQuote>>, Self::Err>;
}

/// Mint Quote Database trait
#[async_trait]
pub trait QuotesDatabase {
    /// Mint Quotes Database Error
    type Err: Into<Error> + From<Error>;

    /// Get [`MintMintQuote`]
    async fn get_mint_quote(&self, quote_id: &QuoteId) -> Result<Option<MintMintQuote>, Self::Err>;

    /// Atomically claim a payment backend status check for a mint quote.
    ///
    /// Returns `true` when `last_checked` was updated, or `false` when another check occurred
    /// within `min_interval` seconds.
    async fn try_update_mint_quote_last_checked(
        &self,
        quote_id: &QuoteId,
        last_checked: u64,
        min_interval: u64,
    ) -> Result<bool, Self::Err>;

    /// Get multiple [`MintMintQuote`]s by their IDs.
    ///
    /// Returns results in the same order as the input IDs, with `None` for any IDs not found.
    async fn get_mint_quotes_by_ids(
        &self,
        quote_ids: &[QuoteId],
    ) -> Result<Vec<Option<MintMintQuote>>, Self::Err>;

    /// Get all [`MintMintQuote`]s
    async fn get_mint_quote_by_request(
        &self,
        request: &str,
    ) -> Result<Option<MintMintQuote>, Self::Err>;
    /// Get all [`MintMintQuote`]s
    async fn get_mint_quote_by_request_lookup_id(
        &self,
        request_lookup_id: &PaymentIdentifier,
    ) -> Result<Option<MintMintQuote>, Self::Err>;
    /// Get Mint Quotes
    async fn get_mint_quotes(&self) -> Result<Vec<MintMintQuote>, Self::Err>;
    /// Get [`mint::MeltQuote`]
    async fn get_melt_quote(
        &self,
        quote_id: &QuoteId,
    ) -> Result<Option<mint::MeltQuote>, Self::Err>;
    /// Get all [`mint::MeltQuote`]s
    async fn get_melt_quotes(&self) -> Result<Vec<mint::MeltQuote>, Self::Err>;
}

/// Mint Proof Transaction trait
#[async_trait]
pub trait ProofsTransaction {
    /// Mint Proof Database Error
    type Err: Into<Error> + From<Error>;

    /// Add [`Proofs`] with their precomputed `Y` values.
    ///
    /// `ys` must hold the `Y` (`hash_to_curve(secret)`) of each proof in the
    /// same order as `proof`. Returns an error if the lengths differ.
    ///
    /// Adds proofs to the database. The database should error if the proof already exists, with a
    /// `AttemptUpdateSpentProof` if the proof is already spent or a `Duplicate` error otherwise.
    async fn add_proofs(
        &mut self,
        proof: Proofs,
        ys: &[ProofId],
        quote_id: Option<QuoteId>,
        operation: &Operation,
    ) -> Result<Acquired<ProofsWithState>, Self::Err>;

    /// Updates the proofs to the given state in the database.
    ///
    /// Also updates the `state` field on the [`ProofsWithState`] wrapper to reflect
    /// the new state after the database update succeeds.
    ///
    /// Returns [`Error::ConcurrentUpdate`] if any stored proof is no longer in the wrapper's
    /// state, after which the caller must not commit the transaction: the proofs that were still
    /// in that state may already be updated.
    async fn update_proofs_state(
        &mut self,
        proofs: &mut Acquired<ProofsWithState>,
        new_state: State,
    ) -> Result<(), Self::Err>;

    /// get proofs states
    async fn get_proofs(&mut self, ys: &[ProofId]) -> Result<Acquired<ProofsWithState>, Self::Err>;

    /// Remove [`Proofs`]
    async fn remove_proofs(
        &mut self,
        ys: &[ProofId],
        quote_id: Option<QuoteId>,
    ) -> Result<(), Self::Err>;

    /// Get ys by quote id
    async fn get_proof_ys_by_quote_id(
        &mut self,
        quote_id: &QuoteId,
    ) -> Result<Vec<ProofId>, Self::Err>;

    /// Get proof ys by operation id
    async fn get_proof_ys_by_operation_id(
        &mut self,
        operation_id: &uuid::Uuid,
    ) -> Result<Vec<ProofId>, Self::Err>;

    /// Record the input digest each v3 proof's witness signed (NUT-07)
    ///
    /// The proofs must already be stored. Removing a proof removes its
    /// digest with it.
    async fn add_input_digests(&mut self, digests: &[(ProofId, [u8; 32])])
        -> Result<(), Self::Err>;
}

/// Mint Proof Database trait
#[async_trait]
pub trait ProofsDatabase {
    /// Mint Proof Database Error
    type Err: Into<Error> + From<Error>;

    /// Get [`Proofs`] by ys
    ///
    /// Returns one entry per requested y, in the same order, with `None` for
    /// ys that are not stored.
    async fn get_proofs_by_ys(&self, ys: &[ProofId]) -> Result<Vec<Option<Proof>>, Self::Err>;

    /// Get ys by quote id
    async fn get_proof_ys_by_quote_id(&self, quote_id: &QuoteId)
        -> Result<Vec<ProofId>, Self::Err>;
    /// Get [`Proofs`] state
    async fn get_proofs_states(&self, ys: &[ProofId]) -> Result<Vec<Option<State>>, Self::Err>;

    /// Get each proof's stored NUT-07 state, witness, and input digest in one query.
    ///
    /// Returns one entry per requested `y`, in the same order, with `None` for
    /// proofs that are not stored. Witnesses and input digests are populated
    /// only when the stored state exposes them (`State::Spent`, or
    /// `State::Pending` for v3 proofs).
    async fn get_proof_states_with_witnesses(
        &self,
        ys: &[ProofId],
    ) -> Result<Vec<Option<crate::nuts::ProofState>>, Self::Err>;

    /// Get [`Proofs`] by state
    async fn get_proofs_by_keyset_id(
        &self,
        keyset_id: &Id,
    ) -> Result<(Proofs, Vec<Option<State>>), Self::Err>;

    /// Get total proofs redeemed by keyset id
    async fn get_total_redeemed(&self) -> Result<HashMap<Id, Amount>, Self::Err>;

    /// Get proof ys by operation id
    async fn get_proof_ys_by_operation_id(
        &self,
        operation_id: &uuid::Uuid,
    ) -> Result<Vec<ProofId>, Self::Err>;
}

#[async_trait]
/// Mint Signatures Transaction trait
pub trait SignaturesTransaction {
    /// Mint Signature Database Error
    type Err: Into<Error> + From<Error>;

    /// Add [`BlindSignature`]
    ///
    /// Returns [`Error::ConcurrentUpdate`] if a blinded message read as unsigned was signed
    /// between the read and the write, after which the caller must not commit the transaction:
    /// earlier messages in the batch and their keyset totals may already be written.
    async fn add_blind_signatures(
        &mut self,
        blinded_messages: &[DhkePoint],
        blind_signatures: &[BlindSignature],
        quote_id: Option<QuoteId>,
    ) -> Result<(), Self::Err>;

    /// Get [`BlindSignature`]s
    async fn get_blind_signatures(
        &mut self,
        blinded_messages: &[DhkePoint],
    ) -> Result<Vec<Option<BlindSignature>>, Self::Err>;
}

#[async_trait]
/// Mint Signatures Database trait
pub trait SignaturesDatabase {
    /// Mint Signature Database Error
    type Err: Into<Error> + From<Error>;

    /// Get [`BlindSignature`]s
    async fn get_blind_signatures(
        &self,
        blinded_messages: &[DhkePoint],
    ) -> Result<Vec<Option<BlindSignature>>, Self::Err>;

    /// Get [`BlindSignature`]s for keyset_id
    async fn get_blind_signatures_for_keyset(
        &self,
        keyset_id: &Id,
    ) -> Result<Vec<BlindSignature>, Self::Err>;

    /// Get [`BlindSignature`]s for quote
    async fn get_blind_signatures_for_quote(
        &self,
        quote_id: &QuoteId,
    ) -> Result<Vec<BlindSignature>, Self::Err>;

    /// Get stored [`BlindSignature`]s and their corresponding blinded secrets (B′)
    /// for a quote, ordered by output index.
    async fn get_blind_signatures_and_secret_for_quote(
        &self,
        quote_id: &QuoteId,
    ) -> Result<Vec<(BlindSignature, DhkePoint)>, Self::Err>;

    /// Get total amount issued by keyset id
    async fn get_total_issued(&self) -> Result<HashMap<Id, Amount>, Self::Err>;

    /// Get blinded secrets (B values) by operation id
    async fn get_blinded_secrets_by_operation_id(
        &self,
        operation_id: &uuid::Uuid,
    ) -> Result<Vec<DhkePoint>, Self::Err>;
}

#[async_trait]
/// Saga Transaction trait
pub trait SagaTransaction {
    /// Saga Database Error
    type Err: Into<Error> + From<Error>;

    /// Get saga by operation_id
    async fn get_saga(
        &mut self,
        operation_id: &uuid::Uuid,
    ) -> Result<Option<mint::Saga>, Self::Err>;

    /// Get a saga by operation ID and mark it as acquired for mutation.
    ///
    /// Implementations must lock the returned row for the lifetime of the
    /// transaction. Saga mutation methods require this marker so callers
    /// cannot update a stale snapshot loaded outside the transaction.
    async fn get_saga_for_update(
        &mut self,
        operation_id: &uuid::Uuid,
    ) -> Result<Option<Acquired<mint::Saga>>, Self::Err>;

    /// Add saga
    async fn add_saga(&mut self, saga: &mint::Saga) -> Result<(), Self::Err>;

    /// Update the state of an acquired saga.
    ///
    /// Returns [`Error::ConcurrentUpdate`] if the stored saga no longer exists or its state no
    /// longer matches, after which the caller must not commit the transaction.
    async fn update_acquired_saga(
        &mut self,
        saga: &mut Acquired<mint::Saga>,
        new_state: mint::SagaStateEnum,
    ) -> Result<(), Self::Err>;

    /// Update an acquired saga state and optional finalization metadata.
    ///
    /// Returns [`Error::ConcurrentUpdate`] if the stored saga no longer exists or its state no
    /// longer matches, after which the caller must not commit the transaction.
    async fn update_acquired_saga_with_finalization_data(
        &mut self,
        saga: &mut Acquired<mint::Saga>,
        new_state: mint::SagaStateEnum,
        finalization_data: Option<&mint::MeltFinalizationData>,
    ) -> Result<(), Self::Err>;

    /// Delete saga
    async fn delete_saga(&mut self, operation_id: &uuid::Uuid) -> Result<(), Self::Err>;
}

#[async_trait]
/// Saga Database trait
pub trait SagaDatabase {
    /// Saga Database Error
    type Err: Into<Error> + From<Error>;

    /// Get the melt saga associated with a melt quote id
    async fn get_melt_saga_by_quote_id(
        &self,
        quote_id: &QuoteId,
    ) -> Result<Option<mint::Saga>, Self::Err>;

    /// Get all incomplete sagas for a given operation kind
    async fn get_incomplete_sagas(
        &self,
        operation_kind: mint::OperationKind,
    ) -> Result<Vec<mint::Saga>, Self::Err>;
}

#[async_trait]
/// Completed Operations Transaction trait
pub trait CompletedOperationsTransaction {
    /// Completed Operations Database Error
    type Err: Into<Error> + From<Error>;

    /// Add completed operation
    async fn add_completed_operation(
        &mut self,
        operation: &mint::Operation,
        fee_by_keyset: &std::collections::HashMap<crate::nuts::Id, crate::Amount>,
    ) -> Result<(), Self::Err>;
}

#[async_trait]
/// Completed Operations Database trait
pub trait CompletedOperationsDatabase {
    /// Completed Operations Database Error
    type Err: Into<Error> + From<Error>;

    /// Get completed operation by operation_id
    async fn get_completed_operation(
        &self,
        operation_id: &uuid::Uuid,
    ) -> Result<Option<mint::Operation>, Self::Err>;

    /// Get completed operations by operation kind
    async fn get_completed_operations_by_kind(
        &self,
        operation_kind: mint::OperationKind,
    ) -> Result<Vec<mint::Operation>, Self::Err>;

    /// Get all completed operations
    async fn get_completed_operations(&self) -> Result<Vec<mint::Operation>, Self::Err>;
}

/// Base database writer
///
/// Quote advisory locks coordinate transactional quote updates. Callers must
/// acquire all quote locks before taking row locks, and implementations must
/// acquire a batch in stable order. Locks are held until the transaction
/// commits or rolls back.
#[async_trait]
pub trait Transaction<Error>:
    DbTransactionFinalizer<Err = Error>
    + QuotesTransaction<Err = Error>
    + SignaturesTransaction<Err = Error>
    + ProofsTransaction<Err = Error>
    + KVStoreTransaction<Error>
    + SagaTransaction<Err = Error>
    + CompletedOperationsTransaction<Err = Error>
    + RedemptionTransaction
{
    /// Lock a set of quote identifiers for this transaction.
    ///
    /// Returns `true` when the backend acquired a cross-process lock. Backends
    /// without quote advisory locks return `false`.
    async fn lock_quotes(&mut self, _quote_ids: &[QuoteId]) -> Result<bool, Error> {
        Ok(false)
    }
}

/// A committed proof-state transition in storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredProofEvent {
    /// Sequence number.
    pub seq: i64,
    /// Precomputed v3 proof identifier.
    pub y: ProofId,
    /// Committed state.
    pub state: State,
}

/// A page of stored transitions and its snapshot head.
#[derive(Debug)]
pub struct FirehosePage {
    /// Highest observed committed sequence.
    pub latest: i64,
    /// Requested transitions ordered by sequence.
    pub events: Vec<StoredProofEvent>,
}

/// Storage for the primary mint's transactional proof-state feed.
#[async_trait]
pub trait FirehoseDatabase {
    /// Enroll once and bootstrap the native proof state in the same transaction.
    async fn enroll_firehose(&self, registration: &str) -> Result<bool, Error>;

    /// Read the immutable enrollment.
    async fn firehose_registration(&self) -> Result<Option<String>, Error>;

    /// Read the committed head and matching events from one snapshot.
    async fn read_firehose(
        &self,
        ranges: &[crate::nutxx::SequenceRange],
        limit: i64,
    ) -> Result<FirehosePage, Error>;
}

/// Durable state of one issuer's mirror.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirrorCursor {
    /// Last committed sequence, or -1 before bootstrap.
    pub seq: i64,
    /// The mirror encountered incompatible source history.
    pub suspended: bool,
    /// An authenticated batch has established an initial snapshot.
    pub bootstrapped: bool,
}

/// Result of applying an ordered set of source events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorApply {
    /// The events are durably reflected in the cursor.
    Applied(MirrorCursor),
    /// Batch catch-up is needed before this event can be applied.
    Gap,
    /// Conflicting history has suspended the source.
    Suspended,
    /// A newer registration replaced the worker's source settings.
    RegistrationChanged,
}

/// Storage for a delegate's enrolled verification keys and source mirrors.
#[async_trait]
pub trait DelegationDatabase {
    /// Add a source and its keys, or extend an identical source enrollment.
    /// An update compares against the previous registration to avoid a lost update.
    /// Returns false if the registration or keyset ownership conflicts.
    async fn enroll_source(
        &self,
        issuer: &crate::mint_url::MintUrl,
        registration: &str,
        previous_registration: Option<&str>,
        keysets: &[crate::KeySet],
    ) -> Result<bool, Error>;

    /// Read one source registration.
    async fn delegation_source(
        &self,
        issuer: &crate::mint_url::MintUrl,
    ) -> Result<Option<String>, Error>;

    /// Read all source registrations.
    async fn delegation_sources(&self) -> Result<Vec<(crate::mint_url::MintUrl, String)>, Error>;

    /// Read the full keyset IDs of bootstrapped, unsuspended issuers.
    async fn delegate_coverage(&self) -> Result<Vec<crate::nutxx::DelegateFor>, Error>;

    /// Read the issuer and public keys of one covered keyset from a single snapshot.
    async fn delegated_keyset(
        &self,
        id: Id,
    ) -> Result<Option<(crate::mint_url::MintUrl, crate::KeySet)>, Error>;

    /// Resolve an enrolled keyset for scoped state queries, including suspended issuers.
    async fn delegated_keyset_issuer(
        &self,
        id: Id,
    ) -> Result<Option<crate::mint_url::MintUrl>, Error>;

    /// Merge mirrored and locally reserved states for an issuer's proof hashes.
    async fn delegated_states(
        &self,
        issuer: &crate::mint_url::MintUrl,
        hashes: &[String],
    ) -> Result<Vec<State>, Error>;

    /// Read a source's durable cursor.
    async fn mirror_cursor(&self, issuer: &crate::mint_url::MintUrl)
        -> Result<MirrorCursor, Error>;

    /// Verify overlap and commit new states and their cursor atomically.
    async fn apply_mirror_events(
        &self,
        issuer: &crate::mint_url::MintUrl,
        registration: &str,
        events: &[crate::nutxx::ProofStateEvent],
        bootstrap: bool,
    ) -> Result<MirrorApply, Error>;

    /// Persist a conflict detected when reading a source.
    async fn suspend_mirror(
        &self,
        issuer: &crate::mint_url::MintUrl,
        registration: &str,
    ) -> Result<(), Error>;

    /// Read one mirrored state. Absence conveys no proof of completeness.
    async fn mirrored_state(
        &self,
        issuer: &crate::mint_url::MintUrl,
        proof_hash: &str,
    ) -> Result<Option<State>, Error>;
}

/// A verified foreign input, scoped to its issuer by the supplied proof hash.
#[derive(Debug, Clone)]
pub struct RedemptionInput {
    /// Full keyset ID used to calculate input fees.
    pub keyset_id: Id,
    /// Issuer-specific proof hash.
    pub proof_hash: String,
    /// Full input value in millisatoshis.
    pub amount_msat: u64,
    /// Fee rate recorded at acceptance.
    pub input_fee_ppk: u64,
}

/// Settlement data for a previously reserved operation.
#[derive(Debug)]
pub struct Redemption {
    /// Original issuer of the proofs.
    pub issuer: crate::mint_url::MintUrl,
    /// Original recovered asset, stable across claim re-confirmation.
    pub asset: String,
    /// State of the reservation.
    pub state: State,
    /// Inputs covered by the reservation.
    pub inputs: Vec<RedemptionInput>,
}

/// Writes to the foreign redemption ledger within a mint saga transaction.
#[async_trait]
pub trait RedemptionTransaction {
    /// Reserve inputs against the asset budget and check the current mirror.
    async fn reserve_redemption(
        &mut self,
        operation_id: &uuid::Uuid,
        issuer: &crate::mint_url::MintUrl,
        asset: &str,
        capacity_msat: u64,
        inputs: &[RedemptionInput],
    ) -> Result<(), crate::Error>;

    /// Read the foreign inputs attached to an operation.
    async fn redemption(&mut self, operation_id: &uuid::Uuid) -> Result<Vec<Redemption>, Error>;

    /// Mark reserved inputs spent. The full debit remains allocated.
    async fn complete_redemption(&mut self, operation_id: &uuid::Uuid) -> Result<(), Error>;

    /// Release only pending inputs and return their debit to the same budget.
    async fn release_redemption(&mut self, operation_id: &uuid::Uuid) -> Result<(), Error>;
}

/// Mint Database trait
#[async_trait]
pub trait Database<Error>:
    KVStoreDatabase<Err = Error>
    + QuotesDatabase<Err = Error>
    + ProofsDatabase<Err = Error>
    + FirehoseDatabase
    + DelegationDatabase
    + SignaturesDatabase<Err = Error>
    + SagaDatabase<Err = Error>
    + CompletedOperationsDatabase<Err = Error>
{
    /// Release database resources after stopping all services that use them.
    ///
    /// The default does nothing. SQL backends permanently close the shared pool,
    /// including clones, and wait for outstanding transactions and cleanup.
    async fn close(&self) -> Result<(), Error> {
        Ok(())
    }

    /// Begins a transaction
    async fn begin_transaction(&self) -> Result<Box<dyn Transaction<Error> + Send + Sync>, Error>;
}

/// Type alias for Mint Database
pub type DynMintDatabase = std::sync::Arc<dyn Database<Error> + Send + Sync>;

/// Type alias for Mint Transaction
pub type DynMintTransaction = Box<dyn Transaction<Error> + Send + Sync>;
