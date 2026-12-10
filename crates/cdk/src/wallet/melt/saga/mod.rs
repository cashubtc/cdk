//! Melt Saga - Type State Pattern Implementation
//!
//! This module implements the saga pattern for melt operations using the typestate
//! pattern to enforce valid state transitions at compile-time.
//!
//! # State Flow
//!
//! ```text
//! [saga created] ──► ProofsReserved ──► MeltRequested ──► PaymentPending ──► [completed]
//!                         │                   │                 │
//!                         │                   └─────────────────┤
//!                         │                                     ├─ quote Paid ─────────► [completed]
//!                         │                                     ├─ quote Unpaid/Failed ► [compensated]
//!                         │                                     └─ quote Pending ──────► [skipped]
//!                         │
//!                         └─ recovery ────────────────────────────────────────────────► [compensated]
//! ```
//!
//! # States
//!
//! | State | Description |
//! |-------|-------------|
//! | `ProofsReserved` | Proofs reserved and quote locked, ready to initiate payment |
//! | `MeltRequested` | Melt request sent to mint, Lightning payment initiated |
//! | `PaymentPending` | Lightning payment in progress, awaiting confirmation from network |
//!
//! # Recovery Outcomes
//!
//! | Outcome | Description |
//! |---------|-------------|
//! | `[completed]` | Payment succeeded, proofs spent, change (if any) claimed |
//! | `[compensated]` | Payment failed/cancelled, proofs and quote released |
//! | `[skipped]` | Payment still pending, will retry on next recovery |

use std::collections::HashMap;

use cdk_common::amount::SplitTarget;
use cdk_common::dhke::construct_proofs;
use cdk_common::wallet::{
    KeysetLoadPolicy, MeltOperationData, MeltPrepareOptions, MeltQuote, MeltSagaState,
    OperationData, ProofInfo, Transaction, TransactionDirection, TransactionStatus, WalletSaga,
    WalletSagaState,
};
use cdk_common::{MeltQuoteState, PaymentMethod};
use tracing::instrument;
use uuid::Uuid;

use self::compensation::{ReleaseMeltQuote, RevertProofReservation};
use self::state::{Finalized, Initial, MeltRequested, PaymentPending, Prepared};
use super::MeltConfirmOptions;
use crate::nuts::nut00::{KnownMethod, ProofsMethods};
use crate::nuts::nut11::{enforce_sig_flag, SigFlag};
use crate::nuts::{MeltRequest, PreMintSecrets, Proofs, State};
use crate::util::unix_time;
use crate::wallet::blind_signature::{
    validate_mint_response_signatures, SignatureAmountValidation,
};
use crate::wallet::keysets::active_keyset_ids;
use crate::wallet::saga::{
    add_compensation, execute_compensations, new_compensations, Compensations,
};
use crate::wallet::swap::SwapFailure;
use crate::{ensure_cdk, Amount, Error, Wallet};

/// How many passes the input-fee fixed point gets before giving up.
///
/// Each pass strictly raises the estimate, and a pass adds at most one proof
/// per denomination, so this bounds a pathological keyset instead of a real
/// one. Shared by the prepare-side estimate and the confirm-side swap target.
const MELT_INPUT_FEE_FIXED_POINT_LIMIT: u32 = 16;

#[cfg(test)]
mod change_fee_tests;
pub(crate) mod compensation;
#[cfg(test)]
mod quote_change_tests;
pub(crate) mod resume;
pub(crate) mod state;

/// Result of an async melt execution
pub enum MeltSagaResult<'a> {
    /// Melt finalized (paid)
    Finalized(MeltSaga<'a, Finalized>),
    /// Melt pending
    Pending(Box<MeltSaga<'a, PaymentPending>>),
}

/// Saga pattern implementation for melt operations.
///
/// Uses the typestate pattern to enforce valid state transitions at compile-time.
/// Each state (Initial, Prepared, Confirmed) is a distinct type, and operations
/// are only available on the appropriate type.
pub(crate) struct MeltSaga<'a, S> {
    /// Wallet reference
    pub(crate) wallet: &'a Wallet,
    /// Compensating actions in LIFO order (most recent first)
    pub(crate) compensations: Compensations,
    /// State-specific data
    pub(crate) state_data: S,
}

/// Shared helper function to perform the actual melt finalization.
/// Used by `execute_async` and `PaymentPending::finalize`.
#[allow(clippy::too_many_arguments)]
async fn finalize_melt_common<'a>(
    wallet: &'a Wallet,
    compensations: Compensations,
    operation_id: Uuid,
    quote_info: &MeltQuote,
    final_proofs: &Proofs,
    premint_secrets: Option<&PreMintSecrets>,
    state: MeltQuoteState,
    payment_proof: Option<String>,
    change: Option<Vec<crate::nuts::BlindSignature>>,
    metadata: HashMap<String, String>,
    keyset_policy: KeysetLoadPolicy,
) -> Result<MeltSaga<'a, Finalized>, Error> {
    let (change_proofs, change_proof_infos) = match (change, premint_secrets) {
        (Some(change), Some(premint_secrets)) if !change.is_empty() => {
            let num_change_proof = change.len();

            let num_change_proof = if premint_secrets.len() < num_change_proof {
                tracing::error!("Mismatch in change promises to change");
                premint_secrets.len()
            } else {
                num_change_proof
            };

            validate_mint_response_signatures(
                wallet,
                &change,
                premint_secrets.secrets[..num_change_proof]
                    .iter()
                    .map(|p| &p.blinded_message),
                SignatureAmountValidation::AllowZeroAmountPlaceholder,
            )
            .await?;

            // The blanks' keyset signs the change, even if it has since rotated out (NUT-08).
            let change_keys = wallet
                .keyset_keys_with_policy(premint_secrets.keyset_id, keyset_policy)
                .await?;

            let change_proofs = construct_proofs(
                change,
                premint_secrets.secrets[..num_change_proof]
                    .iter()
                    .map(|p| p.r.clone())
                    .collect(),
                premint_secrets.secrets[..num_change_proof]
                    .iter()
                    .map(|p| p.secret.clone())
                    .collect(),
                &change_keys,
            )?;

            let change_proof_infos = change_proofs
                .iter()
                .zip(&premint_secrets.secrets)
                .map(|(proof, premint)| {
                    let proof_info = ProofInfo::new(
                        proof.clone(),
                        wallet.mint_url.clone(),
                        State::Unspent,
                        quote_info.unit.clone(),
                    )?;
                    Ok::<_, Error>(match premint.derivation_index {
                        Some(index) => proof_info.with_derivation_index(index),
                        None => proof_info,
                    })
                })
                .collect::<Result<Vec<ProofInfo>, _>>()?;

            (Some(change_proofs), change_proof_infos)
        }
        (Some(change), None) if !change.is_empty() => {
            return Err(Error::InvalidMintResponse(
                "mint returned change signatures when no change outputs were requested".to_owned(),
            ));
        }
        _ => (None, Vec::new()),
    };

    let proofs_total = final_proofs.total_amount()?;
    let change_total = change_proofs
        .as_ref()
        .map(|p| p.total_amount())
        .transpose()?
        .unwrap_or(Amount::ZERO);
    let fee = proofs_total
        .checked_sub(quote_info.amount)
        .and_then(|amount| amount.checked_sub(change_total))
        .ok_or(Error::AmountOverflow)?;

    let mut updated_quote = quote_info.clone();
    updated_quote.state = state;
    updated_quote.payment_proof = payment_proof.clone();
    wallet.localstore.add_melt_quote(updated_quote).await?;

    // Add new (change) proofs to the database
    if !change_proof_infos.is_empty() {
        wallet
            .localstore
            .update_proofs(change_proof_infos, vec![])
            .await?;
    }

    // Mark input proofs as Spent instead of deleting them
    let spent_ys = final_proofs.ys()?;
    wallet
        .localstore
        .update_proofs_state(spent_ys.clone(), State::Spent)
        .await?;

    wallet
        .upsert_transaction(Transaction {
            mint_url: wallet.mint_url.clone(),
            direction: TransactionDirection::Outgoing,
            amount: quote_info.amount,
            fee,
            unit: wallet.unit.clone(),
            ys: spent_ys,
            timestamp: unix_time(),
            memo: None,
            metadata,
            quote_id: Some(quote_info.id.clone()),
            payment_request: Some(quote_info.request.clone()),
            payment_proof: payment_proof.clone(),
            payment_method: Some(quote_info.payment_method.clone()),
            saga_id: Some(operation_id),
            status: TransactionStatus::Completed,
        })
        .await?;

    if let Err(e) = wallet.localstore.release_melt_quote(&operation_id).await {
        tracing::warn!(
            "Failed to release melt quote for operation {}: {}",
            operation_id,
            e
        );
    }

    if let Err(e) = wallet.localstore.delete_saga(&operation_id).await {
        tracing::warn!(
            "Failed to delete melt saga {}: {}. Will be cleaned up on recovery.",
            operation_id,
            e
        );
    }
    Ok(MeltSaga {
        wallet,
        compensations,
        state_data: Finalized {
            quote_id: quote_info.id.clone(),
            state,
            amount: quote_info.amount,
            fee,
            payment_proof,
            change: change_proofs,
        },
    })
}

impl<'a> MeltSaga<'a, Initial> {
    /// Create a new melt saga in the Initial state.
    pub fn new(wallet: &'a Wallet) -> Self {
        let operation_id = uuid::Uuid::now_v7();

        Self {
            wallet,
            compensations: new_compensations(),
            state_data: Initial {
                operation_id,
                keyset_policy: Default::default(),
            },
        }
    }

    async fn load_quote(&self, quote_id: &str) -> Result<MeltQuote, Error> {
        let quote_info = self
            .wallet
            .localstore
            .get_melt_quote(quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;

        ensure_cdk!(
            quote_info.expiry.gt(&unix_time()),
            Error::ExpiredQuote(quote_info.expiry, unix_time())
        );

        if quote_info.used_by_operation.is_some() {
            return Err(cdk_common::database::Error::QuoteAlreadyInUse.into());
        }
        Ok(quote_info)
    }

    async fn reserve_quote(&mut self, quote: &MeltQuote) -> Result<(), Error> {
        self.wallet
            .localstore
            .reserve_melt_quote(&quote.id, &self.state_data.operation_id)
            .await?;

        // Register compensation to release quote on failure
        add_compensation(
            &mut self.compensations,
            Box::new(ReleaseMeltQuote {
                localstore: self.wallet.localstore.clone(),
                operation_id: self.state_data.operation_id,
            }),
        )
        .await;

        let current = self
            .wallet
            .localstore
            .get_melt_quote(&quote.id)
            .await?
            .ok_or(Error::UnknownQuote)?;
        let mut expected = quote.clone();
        expected.used_by_operation = Some(self.state_data.operation_id.to_string());
        expected.version = current.version;
        ensure_cdk!(current == expected, Error::ConcurrentUpdate);
        let now = unix_time();
        ensure_cdk!(
            current.expiry > now,
            Error::ExpiredQuote(current.expiry, now)
        );
        Ok(())
    }

    /// Prepare the melt operation by selecting and reserving proofs.
    ///
    /// Loads the quote, selects and reserves proofs for the required amount.
    ///
    /// # Compensation
    ///
    /// Registers a compensation action that will revert proof reservation
    /// if later steps fail.
    #[instrument(skip_all)]
    pub async fn prepare(
        mut self,
        quote_id: &str,
        metadata: HashMap<String, String>,
    ) -> Result<MeltSaga<'a, Prepared>, Error> {
        match self.prepare_inner(quote_id, metadata).await {
            Ok(prepared) => Ok(prepared),
            Err(err) => {
                let mut compensations = self.compensations;
                if let Err(e) = execute_compensations(&mut compensations).await {
                    tracing::warn!("Failed to compensate melt prepare: {}", e);
                }
                Err(err)
            }
        }
    }

    async fn prepare_inner(
        &mut self,
        quote_id: &str,
        metadata: HashMap<String, String>,
    ) -> Result<MeltSaga<'a, Prepared>, Error> {
        tracing::info!(
            "Preparing melt for quote {} with operation {}",
            quote_id,
            self.state_data.operation_id
        );

        let quote_info = self.load_quote(quote_id).await?;

        let inputs_needed_amount = quote_info
            .amount
            .checked_add(quote_info.fee_reserve)
            .ok_or(Error::AmountOverflow)?;

        let keyset_policy = self.state_data.keyset_policy;

        let snapshot = self.wallet.load_keysets_with_active(keyset_policy).await?;
        let keyset_fees_and_amounts = snapshot.fees_and_amounts();
        let all_keysets = &snapshot.keysets;
        let signable_keyset = snapshot.active_keyset;
        let signable_keyset_id = signable_keyset.map(|keyset| keyset.id);

        let active_keyset_ids = active_keyset_ids(all_keysets);
        // Input fees need keyset information, not cached public keys.
        let fee_metadata = snapshot.metadata;

        // Share selection with sends and cloned wallets. All mint metadata is
        // loaded before taking this lock, so no network request holds it.
        let selection_guard = self.wallet.proof_selection_lock.lock().await;

        let (available_proofs, derivation_indices) = self.wallet.selectable_proofs(None).await?;

        let exact_input_proofs = Wallet::select_proofs_with_derivation_indices(
            inputs_needed_amount,
            available_proofs.clone(),
            &active_keyset_ids,
            &keyset_fees_and_amounts,
            true,
            &derivation_indices,
        )?;
        let proofs_total = exact_input_proofs.total_amount()?;
        let input_fee = fee_metadata
            .proofs_fee(&exact_input_proofs.count_by_keyset())?
            .total;

        let exact_without_change = proofs_total.checked_sub(input_fee) == Some(quote_info.amount);
        // A melt with a fee reserve keeps the swap path when the inputs carry a fee.
        if proofs_total == inputs_needed_amount || exact_without_change {
            if !exact_without_change {
                signable_keyset_id?;
            }

            let proof_ys = exact_input_proofs.ys()?;
            let operation_id = self.state_data.operation_id;

            let saga = WalletSaga::new(
                operation_id,
                WalletSagaState::Melt(MeltSagaState::ProofsReserved),
                quote_info.amount,
                self.wallet.mint_url.clone(),
                self.wallet.unit.clone(),
                OperationData::Melt(MeltOperationData {
                    quote_id: quote_id.to_string(),
                    amount: quote_info.amount,
                    fee_reserve: quote_info.fee_reserve,
                    counter_start: None,
                    counter_end: None,
                    change_amount: None,
                    metadata: metadata.clone(),
                    final_proof_ys: None,
                    change_blinded_messages: None,
                }),
            );

            self.reserve_quote(&quote_info).await?;
            // Persist recovery information before reserving proofs.
            self.wallet.localstore.add_saga(saga.clone()).await?;

            self.wallet
                .localstore
                .reserve_proofs(proof_ys.clone(), &operation_id)
                .await?;
            drop(selection_guard);

            add_compensation(
                &mut self.compensations,
                Box::new(RevertProofReservation {
                    localstore: self.wallet.localstore.clone(),
                    proof_ys,
                    saga_id: operation_id,
                }),
            )
            .await;

            return Ok(MeltSaga {
                wallet: self.wallet,
                compensations: std::mem::take(&mut self.compensations),
                state_data: Prepared {
                    operation_id: self.state_data.operation_id,
                    quote: quote_info,
                    proofs: exact_input_proofs,
                    proofs_to_swap: Proofs::new(),
                    swap_fee: Amount::ZERO,
                    input_fee,
                    input_fee_without_swap: input_fee,
                    keyset_policy,
                    saga,
                },
            });
        }

        let active_keyset_id = signable_keyset_id?;
        let fee_and_amounts = keyset_fees_and_amounts
            .get(&active_keyset_id)
            .ok_or(Error::UnknownKeySet)?;

        // Size the swap target so it covers the input fee of its own
        // outputs: iterate `T = needed + fee(split(T))` to a fixed point. A
        // single estimate from `needed` alone under-counts when `needed + fee`
        // splits into more proofs than `needed` does, so the swap lands short
        // of what the melt requires and the mint refuses the melt after the
        // swap fee is already spent (#2772). `estimated_melt_fee` rises each
        // pass, so the loop converges.
        let mut estimated_melt_fee = Amount::ZERO;
        let mut fee_converged = false;
        for _ in 0..MELT_INPUT_FEE_FIXED_POINT_LIMIT {
            let target = inputs_needed_amount
                .checked_add(estimated_melt_fee)
                .ok_or(Error::AmountOverflow)?;
            let count = target.split(fee_and_amounts)?.len() as u64;
            let fee = fee_metadata
                .proofs_fee(&[(active_keyset_id, count)].into_iter().collect())?
                .total;
            if fee <= estimated_melt_fee {
                fee_converged = true;
                break;
            }
            estimated_melt_fee = fee;
        }
        if !fee_converged {
            // No fixed point: the keyset's fee grows with every extra proof,
            // so no swap target covers its own outputs. Fail before selecting
            // and reserving proofs.
            return Err(Error::InsufficientFunds);
        }

        let selection_amount = inputs_needed_amount
            .checked_add(estimated_melt_fee)
            .ok_or(Error::AmountOverflow)?;

        let input_proofs = Wallet::select_proofs_with_derivation_indices(
            selection_amount,
            available_proofs,
            &active_keyset_ids,
            &keyset_fees_and_amounts,
            true,
            &derivation_indices,
        )?;

        let input_fee = estimated_melt_fee;

        let proofs_to_send = Proofs::new();
        let proofs_to_swap = input_proofs;
        let swap_fee = fee_metadata
            .proofs_fee(&proofs_to_swap.count_by_keyset())?
            .total;

        let proof_ys = proofs_to_swap.ys()?;
        let operation_id = self.state_data.operation_id;

        let saga = WalletSaga::new(
            operation_id,
            WalletSagaState::Melt(MeltSagaState::ProofsReserved),
            quote_info.amount,
            self.wallet.mint_url.clone(),
            self.wallet.unit.clone(),
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.to_string(),
                amount: quote_info.amount,
                fee_reserve: quote_info.fee_reserve,
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata,
                final_proof_ys: None,
                change_blinded_messages: None, // Will be set when melt is requested
            }),
        );

        self.reserve_quote(&quote_info).await?;
        // Persist recovery information before reserving proofs.
        self.wallet.localstore.add_saga(saga.clone()).await?;

        if !proof_ys.is_empty() {
            self.wallet
                .localstore
                .reserve_proofs(proof_ys.clone(), &operation_id)
                .await?;
        }
        drop(selection_guard);

        add_compensation(
            &mut self.compensations,
            Box::new(RevertProofReservation {
                localstore: self.wallet.localstore.clone(),
                proof_ys,
                saga_id: operation_id,
            }),
        )
        .await;

        let input_fee_without_swap = swap_fee;

        Ok(MeltSaga {
            wallet: self.wallet,
            compensations: std::mem::take(&mut self.compensations),
            state_data: Prepared {
                operation_id: self.state_data.operation_id,
                quote: quote_info,
                proofs: proofs_to_send,
                proofs_to_swap,
                swap_fee,
                input_fee,
                input_fee_without_swap,
                keyset_policy,
                saga,
            },
        })
    }

    /// Prepare the melt operation with specific proofs (no automatic selection).
    ///
    /// Uses the provided proofs directly without automatic proof selection.
    /// The caller must ensure the proofs cover the quote amount plus fee reserve.
    ///
    /// P2PK/HTLC-locked proofs are signed with `options.p2pk_signing_keys` plus
    /// any signing keys known to the wallet, and HTLC preimages from
    /// `options.preimages` are attached, before the proofs are reserved.
    /// SIG_ALL-locked proofs are rejected.
    ///
    /// # Compensation
    ///
    /// Registers a compensation action that will revert proof state
    /// if later steps fail.
    #[instrument(skip_all)]
    pub async fn prepare_with_proofs(
        mut self,
        quote_id: &str,
        mut proofs: Proofs,
        options: MeltPrepareOptions,
    ) -> Result<MeltSaga<'a, Prepared>, Error> {
        tracing::info!(
            "Preparing melt with specific proofs for quote {} with operation {}",
            quote_id,
            self.state_data.operation_id
        );

        // External proofs (e.g. from a token) may be P2PK/HTLC locked and
        // need witnesses before the mint will accept them as melt inputs.
        //
        // SIG_ALL cannot be satisfied here: its signature must commit to the
        // melt request's change outputs, which are only created at
        // confirmation. Reject early rather than reserving proofs the mint
        // would refuse.
        let sig_flag = enforce_sig_flag(proofs.clone()).sig_flag;
        if sig_flag == SigFlag::SigAll {
            return Err(crate::nuts::nut11::Error::SigAllNotSupportedHere.into());
        }

        crate::wallet::util::add_htlc_preimages(&mut proofs, &options.preimages)?;

        // Sign with the caller's keys plus any wallet-known signing keys,
        // mirroring how the receive path resolves keys. Signing happens at
        // prepare so reserved proofs are persisted with their witnesses and
        // crash recovery can rebuild the melt request.
        let signing_keys = crate::wallet::util::merge_keyring_keys(
            self.wallet,
            &proofs,
            &options.p2pk_signing_keys,
        )
        .await?;
        crate::wallet::util::sign_proofs(&mut proofs, &signing_keys)?;
        crate::wallet::util::verify_locked_proofs(&proofs)?;

        match self
            .prepare_with_proofs_inner(quote_id, proofs, options)
            .await
        {
            Ok(prepared) => Ok(prepared),
            Err(err) => {
                // Move the queue out first, matching `prepare`: the inner
                // method borrows `self`, so compensating through `self` after
                // the call would not compile.
                let mut compensations = self.compensations;
                if let Err(e) = execute_compensations(&mut compensations).await {
                    tracing::warn!("Failed to compensate melt prepare: {}", e);
                }
                Err(err)
            }
        }
    }

    async fn prepare_with_proofs_inner(
        &mut self,
        quote_id: &str,
        proofs: Proofs,
        options: MeltPrepareOptions,
    ) -> Result<MeltSaga<'a, Prepared>, Error> {
        let quote_info = self.load_quote(quote_id).await?;

        let metadata = options.metadata;

        let proofs_total = proofs.total_amount()?;
        let inputs_needed = quote_info
            .amount
            .checked_add(quote_info.fee_reserve)
            .ok_or(Error::AmountOverflow)?;
        ensure_cdk!(proofs_total >= inputs_needed, Error::InsufficientFunds);
        let input_fee = self.wallet.get_proofs_fee(&proofs).await?.total;
        let inputs_without_change = quote_info
            .amount
            .checked_add(input_fee)
            .ok_or(Error::AmountOverflow)?;
        if proofs_total > inputs_without_change {
            self.wallet
                .active_keyset_with_policy(self.state_data.keyset_policy)
                .await?;
        }

        let operation_id = self.state_data.operation_id;
        let proof_ys = proofs.ys()?;

        // Since proofs may be external (not in our database), add them first
        // while preserving the operation link needed for recovery.
        let existing_proofs = self
            .wallet
            .localstore
            .get_proofs_by_ys(proof_ys.clone())
            .await?;
        let mut proofs_info = proofs
            .clone()
            .into_iter()
            .map(|p| {
                ProofInfo::new_with_operations(
                    p,
                    self.wallet.mint_url.clone(),
                    State::Reserved,
                    self.wallet.unit.clone(),
                    Some(operation_id),
                    None,
                )
            })
            .collect::<Result<Vec<ProofInfo>, _>>()?;
        for proof_info in &mut proofs_info {
            proof_info.derivation_index = existing_proofs
                .iter()
                .find(|existing| existing.y == proof_info.y)
                .and_then(|existing| existing.derivation_index);
        }

        let saga = WalletSaga::new(
            operation_id,
            WalletSagaState::Melt(MeltSagaState::ProofsReserved),
            quote_info.amount,
            self.wallet.mint_url.clone(),
            self.wallet.unit.clone(),
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.to_string(),
                amount: quote_info.amount,
                fee_reserve: quote_info.fee_reserve,
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata,
                final_proof_ys: None,
                change_blinded_messages: None,
            }),
        );

        self.reserve_quote(&quote_info).await?;
        // Persist recovery information before reserving proofs.
        self.wallet.localstore.add_saga(saga.clone()).await?;

        // Registered before reserving so a refused reservation still deletes
        // the saga row. `release_proofs` only touches proofs owned by this
        // operation, so it cannot release proofs reserved elsewhere.
        add_compensation(
            &mut self.compensations,
            Box::new(RevertProofReservation {
                localstore: self.wallet.localstore.clone(),
                proof_ys,
                saga_id: operation_id,
            }),
        )
        .await;

        // Proofs the wallet already stores must be unspent. Reserve them
        // atomically first: the upsert below would otherwise overwrite a
        // spent proof, or one reserved by another operation, and a later
        // cancel would release it as unspent.
        let existing_ys: Vec<_> = existing_proofs.iter().map(|p| p.y).collect();
        if !existing_ys.is_empty() {
            self.wallet
                .localstore
                .reserve_proofs(existing_ys, &operation_id)
                .await?;
        }

        // Every stored row is now reserved by this operation, so the upsert
        // only adds external proofs and persists witnesses.
        self.wallet
            .localstore
            .update_proofs(proofs_info, vec![])
            .await?;

        Ok(MeltSaga {
            wallet: self.wallet,
            compensations: std::mem::take(&mut self.compensations),
            state_data: Prepared {
                operation_id: self.state_data.operation_id,
                quote: quote_info,
                proofs,
                proofs_to_swap: Proofs::new(),
                swap_fee: Amount::ZERO,
                input_fee,
                input_fee_without_swap: input_fee,
                keyset_policy: self.state_data.keyset_policy,
                saga,
            },
        })
    }
}

impl<'a> MeltSaga<'a, Prepared> {
    /// Create a new melt saga directly in the Prepared state.
    ///
    /// This constructor is used by `confirm_prepared_melt` to reconstruct
    /// a saga from stored state when confirming an already-prepared melt.
    ///
    /// Note: This bypasses the normal `prepare()` flow and assumes the caller
    /// has already properly reserved the proofs.
    #[allow(clippy::too_many_arguments)]
    pub fn from_prepared(
        wallet: &'a Wallet,
        operation_id: uuid::Uuid,
        quote: MeltQuote,
        proofs: Proofs,
        proofs_to_swap: Proofs,
        input_fee: Amount,
        input_fee_without_swap: Amount,
        saga: WalletSaga,
    ) -> Self {
        Self {
            wallet,
            compensations: new_compensations(),
            state_data: Prepared {
                operation_id,
                quote,
                proofs,
                proofs_to_swap,
                swap_fee: Amount::ZERO,
                input_fee,
                input_fee_without_swap,
                keyset_policy: Default::default(),
                saga,
            },
        }
    }

    /// Get the operation ID
    pub fn operation_id(&self) -> uuid::Uuid {
        self.state_data.operation_id
    }

    /// Get the quote
    pub fn quote(&self) -> &MeltQuote {
        &self.state_data.quote
    }

    /// Get the proofs that will be used
    pub fn proofs(&self) -> &Proofs {
        &self.state_data.proofs
    }

    /// Get the proofs that need to be swapped
    pub fn proofs_to_swap(&self) -> &Proofs {
        &self.state_data.proofs_to_swap
    }

    /// Get the swap fee
    pub fn swap_fee(&self) -> Amount {
        self.state_data.swap_fee
    }

    /// Get the input fee
    pub fn input_fee(&self) -> Amount {
        self.state_data.input_fee
    }

    /// Get the input fee if swap is skipped
    pub fn input_fee_without_swap(&self) -> Amount {
        self.state_data.input_fee_without_swap
    }

    /// Build the melt request with options and transition to MeltRequested state.
    ///
    /// Performs swap if needed, sets proofs to Pending, creates pre-mint secrets for change.
    ///
    /// # Options
    ///
    /// - `skip_swap`: If true, skips the pre-melt swap and sends proofs directly.
    ///
    /// Claims the saga into `Confirming` before any of it. The nested swap
    /// leaves the parent untouched while it runs, so a second confirm reading
    /// a prepared melt, or a cancel, would otherwise release the inputs under
    /// a swap the mint is already settling and strand its outputs with no saga
    /// to recover them.
    ///
    /// # Compensation
    ///
    /// No melt reaches the mint here, so a failure releases the quote and the
    /// operation's proofs through [`Wallet::claim_and_compensate_melt`], which
    /// reads them back from storage rather than from the saga's own queue:
    /// [`MeltSaga::from_prepared`] rebuilds the saga with that queue empty, so
    /// on the path the FFI takes it would release nothing.
    ///
    /// The exception is a swap that reported the mint may hold the inputs,
    /// since releasing inputs the mint may have spent is the one unsafe
    /// direction; that one is left to recovery. A swap that failed before its
    /// request went out releases here like anything else.
    #[instrument(skip_all)]
    pub async fn request_melt_with_options(
        mut self,
        options: MeltConfirmOptions,
    ) -> Result<MeltSaga<'a, MeltRequested>, Error> {
        let operation_id = self.state_data.operation_id;
        let quote_info = self.state_data.quote.clone();
        let input_fee = self.state_data.input_fee;

        tracing::info!(
            "Building melt request for quote {} with operation {} (skip_swap: {})",
            quote_info.id,
            operation_id,
            options.skip_swap
        );

        let mut claimed = self.state_data.saga.clone();
        claimed.update_state(WalletSagaState::Melt(MeltSagaState::Confirming));
        if !self.wallet.localstore.update_saga(claimed.clone()).await? {
            return Err(Error::ConcurrentUpdate);
        }

        let mut swap_outcome_unknown = false;

        let logic_res = async {
            let keyset_policy = self.state_data.keyset_policy;
            let mut final_proofs = self.state_data.proofs.clone();
            let mut swap_keyset_id = None;

            // Handle proofs_to_swap based on skip_swap option
            if !self.state_data.proofs_to_swap.is_empty() {
                if options.skip_swap {
                    // Skip swap: use proofs_to_swap directly
                    // The mint will return change from the melt
                    tracing::debug!(
                        "Skipping swap, using {} proofs directly (total: {})",
                        self.state_data.proofs_to_swap.len(),
                        self.state_data.proofs_to_swap.total_amount()?,
                    );
                    final_proofs.extend(self.state_data.proofs_to_swap.clone());
                } else {
                    // Current behavior: swap first to get optimal denominations
                    // The swap's own outputs charge an input fee that must be
                    // paid out of the swapped value, otherwise `final_proofs`
                    // lands short of `amount + fee_reserve + actual_input_fee`
                    // and the melt is refused after the swap fee is spent
                    // (#2772). Solve `T = needed + fee(split(T))` to a fixed
                    // point; `input_fee` stays as the floor so a conservative
                    // prepare-side reservation is never dropped.
                    let needed = quote_info
                        .amount
                        .checked_add(quote_info.fee_reserve)
                        .ok_or(Error::AmountOverflow)?;
                    let mut target_swap_amount =
                        needed.checked_add(input_fee).ok_or(Error::AmountOverflow)?;
                    let active_keyset_id = self
                        .wallet
                        .active_keyset_with_policy(keyset_policy)
                        .await?
                        .id;
                    swap_keyset_id = Some(active_keyset_id);
                    let swap_output_fees = self
                        .wallet
                        .get_keyset_fees_and_amounts_by_id_with_policy(
                            active_keyset_id,
                            keyset_policy,
                        )
                        .await?;
                    let mut target_converged = false;
                    for _ in 0..MELT_INPUT_FEE_FIXED_POINT_LIMIT {
                        let count = target_swap_amount.split(&swap_output_fees)?.len() as u64;
                        let fee = self
                            .wallet
                            .get_keyset_count_fee_with_policy(
                                &active_keyset_id,
                                count,
                                keyset_policy,
                            )
                            .await?;
                        let next = needed.checked_add(fee).ok_or(Error::AmountOverflow)?;
                        if next <= target_swap_amount {
                            target_converged = true;
                            break;
                        }
                        target_swap_amount = next;
                    }
                    if !target_converged {
                        // No target covers its own outputs' fee. Refuse before the
                        // swap goes out, so its fee is not spent on a melt the
                        // wallet already knows it cannot afford.
                        return Err(Error::InsufficientFunds);
                    }

                    tracing::debug!(
                        "Swapping {} proofs (total: {}) for target amount {}",
                        self.state_data.proofs_to_swap.len(),
                        self.state_data.proofs_to_swap.total_amount()?,
                        target_swap_amount
                    );

                    let swapped = self
                        .wallet
                        .swap_no_reserve(
                            Some(target_swap_amount),
                            SplitTarget::None,
                            self.state_data.proofs_to_swap.clone(),
                            None,
                            false,
                            false,
                            operation_id,
                        )
                        .await;

                    let swapped = match swapped {
                        Ok(swapped) => swapped,
                        Err(SwapFailure::InputsUnspent(err)) => return Err(err),
                        Err(SwapFailure::MintStateUnknown(err)) => {
                            swap_outcome_unknown = true;
                            return Err(err);
                        }
                    };

                    if let Some(swapped_proofs) = swapped {
                        final_proofs.extend(swapped_proofs);
                    }
                }
            }

            // Recalculate the actual input_fee based on final_proofs
            let actual_input_fee = self.wallet.get_proofs_fee(&final_proofs).await?.total;
            let inputs_needed_amount = quote_info
                .amount
                .checked_add(quote_info.fee_reserve)
                .ok_or(Error::AmountOverflow)?
                .checked_add(actual_input_fee)
                .ok_or(Error::AmountOverflow)?;

            let proofs_total = final_proofs.total_amount()?;
            if proofs_total < inputs_needed_amount {
                return Err(Error::InsufficientFunds);
            }

            // Calculate change accounting for input fees before mutating proofs.
            let change_amount = proofs_total - quote_info.amount - actual_input_fee;
            let change_keyset_id = if change_amount > Amount::ZERO {
                Some(match swap_keyset_id {
                    Some(id) => id,
                    None => {
                        self.wallet
                            .active_keyset_with_policy(keyset_policy)
                            .await?
                            .id
                    }
                })
            } else {
                None
            };

            // Set proofs to Pending state before making melt request
            let final_proof_ys = final_proofs.ys()?;
            let existing_proofs = self
                .wallet
                .localstore
                .get_proofs_by_ys(final_proof_ys)
                .await?;
            let mut proofs_info = final_proofs
                .clone()
                .into_iter()
                .map(|p| {
                    ProofInfo::new_with_operations(
                        p,
                        self.wallet.mint_url.clone(),
                        State::Pending,
                        self.wallet.unit.clone(),
                        Some(operation_id),
                        None,
                    )
                })
                .collect::<Result<Vec<ProofInfo>, _>>()?;
            for proof_info in &mut proofs_info {
                proof_info.derivation_index = existing_proofs
                    .iter()
                    .find(|existing| existing.y == proof_info.y)
                    .and_then(|existing| existing.derivation_index);
            }

            self.wallet
                .localstore
                .update_proofs(proofs_info, vec![])
                .await?;

            // Add compensation to revert the new proofs if the saga fails later
            add_compensation(
                &mut self.compensations,
                Box::new(RevertProofReservation {
                    localstore: self.wallet.localstore.clone(),
                    proof_ys: final_proofs.ys()?,
                    saga_id: operation_id,
                }),
            )
            .await;

            let (premint_secrets, counter_start, counter_end) = match change_keyset_id {
                Some(output_keyset_id) => {
                    let num_secrets =
                        ((u64::from(change_amount) as f64).log2().ceil() as u64).max(1) as u32;

                    let new_counter = self
                        .wallet
                        .localstore
                        .increment_keyset_counter(&output_keyset_id, num_secrets)
                        .await?;

                    let count = new_counter - num_secrets;

                    let secrets = PreMintSecrets::from_seed_blank(
                        output_keyset_id,
                        count,
                        &self.wallet.seed,
                        change_amount,
                    )?;

                    (Some(secrets), Some(count), Some(new_counter))
                }
                None => (None, None, None),
            };

            let change_blinded_messages = premint_secrets
                .as_ref()
                .map(PreMintSecrets::blinded_messages);

            let final_proof_ys = final_proofs.ys()?;

            // Update saga state to MeltRequested BEFORE making the melt call
            let mut saga = claimed.clone();
            saga.update_state(WalletSagaState::Melt(MeltSagaState::MeltRequested));
            if let OperationData::Melt(ref mut data) = saga.data {
                data.counter_start = counter_start;
                data.counter_end = counter_end;
                data.change_amount = if change_amount > Amount::ZERO {
                    Some(change_amount)
                } else {
                    None
                };
                data.final_proof_ys = Some(final_proof_ys);
                data.change_blinded_messages = change_blinded_messages.clone();
            }

            let metadata = match &saga.data {
                OperationData::Melt(data) => data.metadata.clone(),
                _ => HashMap::new(),
            };

            if !self.wallet.localstore.update_saga(saga.clone()).await? {
                return Err(Error::ConcurrentUpdate);
            }

            self.wallet
                .upsert_transaction(Transaction {
                    mint_url: self.wallet.mint_url.clone(),
                    direction: TransactionDirection::Outgoing,
                    amount: quote_info.amount,
                    fee: quote_info.fee_reserve,
                    unit: self.wallet.unit.clone(),
                    ys: final_proofs.ys()?,
                    timestamp: unix_time(),
                    memo: None,
                    metadata,
                    quote_id: Some(quote_info.id.clone()),
                    payment_request: Some(quote_info.request.clone()),
                    payment_proof: None,
                    payment_method: Some(quote_info.payment_method.clone()),
                    saga_id: Some(operation_id),
                    status: TransactionStatus::Pending,
                })
                .await?;

            Ok(MeltRequested {
                operation_id,
                quote: quote_info,
                final_proofs,
                premint_secrets,
            })
        }
        .await;

        match logic_res {
            Ok(state_data) => Ok(MeltSaga {
                wallet: self.wallet,
                compensations: self.compensations,
                state_data,
            }),
            Err(e) => {
                if swap_outcome_unknown {
                    tracing::warn!(
                        "Melt saga {} failed with the swap outcome unknown: {}. Leaving its proofs to recovery.",
                        operation_id,
                        e
                    );
                } else {
                    match self
                        .wallet
                        .claim_and_compensate_melt(&operation_id, &[MeltSagaState::Confirming])
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => tracing::warn!(
                            "Melt saga {} failed with {} but another task holds it. Leaving its proofs to recovery.",
                            operation_id,
                            e
                        ),
                        Err(cleanup) => tracing::warn!(
                            "Failed to release melt saga {} after {}: {}",
                            operation_id,
                            e,
                            cleanup
                        ),
                    }
                }
                Err(e)
            }
        }
    }

    /// Cancel the prepared melt and release reserved proofs.
    ///
    /// Goes through the same claim a confirm takes, and releases what the
    /// operation owns in storage rather than the queue this saga carries: that
    /// queue is empty on the path the FFI takes, and a cancel that wrote the
    /// proofs it was handed would hand back inputs a confirm in flight is
    /// already swapping.
    pub async fn cancel(self) -> Result<(), Error> {
        let operation_id = self.state_data.operation_id;
        tracing::info!("Cancelling prepared melt for operation {}", operation_id);

        if !self
            .wallet
            .claim_and_compensate_melt(&operation_id, &[MeltSagaState::ProofsReserved])
            .await?
        {
            return Err(Error::ConcurrentUpdate);
        }

        Ok(())
    }
}

impl std::fmt::Debug for MeltSaga<'_, Prepared> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeltSaga<Prepared>")
            .field("operation_id", &self.state_data.operation_id)
            .field("quote_id", &self.state_data.quote.id)
            .field("amount", &self.state_data.quote.amount)
            .field(
                "proofs",
                &self
                    .state_data
                    .proofs
                    .iter()
                    .map(|p| p.amount)
                    .collect::<Vec<_>>(),
            )
            .field(
                "proofs_to_swap",
                &self
                    .state_data
                    .proofs_to_swap
                    .iter()
                    .map(|p| p.amount)
                    .collect::<Vec<_>>(),
            )
            .field("swap_fee", &self.state_data.swap_fee)
            .field("input_fee", &self.state_data.input_fee)
            .finish()
    }
}

impl std::fmt::Debug for MeltSaga<'_, PaymentPending> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeltSaga<PaymentPending>")
            .field("operation_id", &self.state_data.operation_id)
            .field("quote_id", &self.state_data.quote.id)
            .field("amount", &self.state_data.quote.amount)
            .finish()
    }
}

impl<'a> MeltSaga<'a, MeltRequested> {
    /// Execute the melt request with async support.
    #[instrument(skip_all)]
    pub async fn execute_async(
        self,
        metadata: HashMap<String, String>,
    ) -> Result<MeltSagaResult<'a>, Error> {
        let operation_id = self.state_data.operation_id;
        let quote_info = &self.state_data.quote;

        tracing::info!(
            "Executing async melt request for quote {} with operation {}",
            quote_info.id,
            operation_id
        );

        let request = MeltRequest::new(
            quote_info.id.clone(),
            self.state_data.final_proofs.clone(),
            self.state_data
                .premint_secrets
                .as_ref()
                .filter(|secrets| !secrets.is_empty())
                .map(PreMintSecrets::blinded_messages),
        )
        .prefer_async(true);

        let request = if quote_info.payment_method == PaymentMethod::Known(KnownMethod::Onchain) {
            request.fee_index(quote_info.fee_index.ok_or(Error::InvalidPaymentRequest)?)
        } else {
            request
        };

        let melt_result = self
            .wallet
            .client
            .post_melt(&quote_info.payment_method, request)
            .await;

        let melt_response = match melt_result {
            Ok(response) => response,
            Err(error) => {
                // Check for known unrecoverable errors first
                if matches!(error, Error::RequestAlreadyPaid) {
                    tracing::info!("Invoice already paid by another wallet - releasing proofs");
                    self.handle_failure().await?;
                    return Err(error);
                }

                // On HTTP error, check quote status to determine if payment failed
                tracing::warn!(
                    "Melt request failed with error: {}. Checking quote status...",
                    error
                );

                match self.wallet.internal_check_melt_status(&quote_info.id).await {
                    Ok(response) => match response.state() {
                        MeltQuoteState::Failed
                        | MeltQuoteState::Unknown
                        | MeltQuoteState::Unpaid => {
                            // Safety invariant across all payment methods: if
                            // the mint has a `payment_proof` for this quote,
                            // an irreversible settlement artifact has been
                            // produced (Lightning preimage or Onchain
                            // outpoint). Compensating here — reverting proofs
                            // to Unspent — would let the wallet re-spend
                            // proofs the mint has already used. Route to
                            // pending instead and let
                            // `reconcile_pending_melt_quote` resolve the
                            // final state. In practice this only fires for
                            // Onchain today (Bolt11/Bolt12 do not report a
                            // preimage in non-Paid states), but the rule is
                            // correct for any method whose proof precedes
                            // the Paid transition.
                            if response.payment_proof().is_some() {
                                tracing::warn!(
                                    "Quote {} status is {:?} but mint reports a \
                                     payment proof; keeping proofs pending to \
                                     avoid loss",
                                    quote_info.id,
                                    response.state()
                                );
                                self.handle_pending().await;
                                return Ok(MeltSagaResult::Pending(Box::new(MeltSaga {
                                    wallet: self.wallet,
                                    compensations: self.compensations,
                                    state_data: PaymentPending {
                                        operation_id: self.state_data.operation_id,
                                        quote: self.state_data.quote,
                                        final_proofs: self.state_data.final_proofs.clone(),
                                        premint_secrets: self.state_data.premint_secrets.clone(),
                                    },
                                })));
                            }

                            tracing::info!(
                                "Quote {} status is {:?} - releasing proofs",
                                quote_info.id,
                                response.state()
                            );
                            self.handle_failure().await?;
                            return Err(Error::PaymentFailed);
                        }
                        MeltQuoteState::Paid => {
                            tracing::info!(
                                "Quote {} confirmed paid - finalizing with change",
                                quote_info.id
                            );
                            let standard_response = response.into_standard()?;
                            let finalized = finalize_melt_common(
                                self.wallet,
                                self.compensations,
                                self.state_data.operation_id,
                                &self.state_data.quote,
                                &self.state_data.final_proofs,
                                self.state_data.premint_secrets.as_ref(),
                                standard_response.state,
                                standard_response.payment_preimage,
                                standard_response.change,
                                metadata,
                                Default::default(),
                            )
                            .await?;
                            return Ok(MeltSagaResult::Finalized(finalized));
                        }
                        MeltQuoteState::Pending => {
                            tracing::info!(
                                "Quote {} status is Pending - keeping proofs pending",
                                quote_info.id
                            );
                            self.handle_pending().await;
                            return Ok(MeltSagaResult::Pending(Box::new(MeltSaga {
                                wallet: self.wallet,
                                compensations: self.compensations,
                                state_data: PaymentPending {
                                    operation_id: self.state_data.operation_id,
                                    quote: self.state_data.quote,
                                    final_proofs: self.state_data.final_proofs.clone(),
                                    premint_secrets: self.state_data.premint_secrets.clone(),
                                },
                            })));
                        }
                    },
                    Err(check_err) => {
                        tracing::warn!(
                            "Failed to check quote {} status: {}. Keeping proofs pending.",
                            quote_info.id,
                            check_err
                        );
                        self.handle_pending().await;
                        return Ok(MeltSagaResult::Pending(Box::new(MeltSaga {
                            wallet: self.wallet,
                            compensations: self.compensations,
                            state_data: PaymentPending {
                                operation_id: self.state_data.operation_id,
                                quote: self.state_data.quote,
                                final_proofs: self.state_data.final_proofs.clone(),
                                premint_secrets: self.state_data.premint_secrets.clone(),
                            },
                        })));
                    }
                }
            }
        };

        match melt_response.state() {
            MeltQuoteState::Paid => {
                let finalized = finalize_melt_common(
                    self.wallet,
                    self.compensations,
                    self.state_data.operation_id,
                    &self.state_data.quote,
                    &self.state_data.final_proofs,
                    self.state_data.premint_secrets.as_ref(),
                    melt_response.state(),
                    melt_response.payment_proof().map(|s| s.to_string()),
                    melt_response.change().cloned(),
                    metadata,
                    Default::default(),
                )
                .await?;
                Ok(MeltSagaResult::Finalized(finalized))
            }
            MeltQuoteState::Pending => {
                self.handle_pending().await;
                Ok(MeltSagaResult::Pending(Box::new(MeltSaga {
                    wallet: self.wallet,
                    compensations: self.compensations,
                    state_data: PaymentPending {
                        operation_id: self.state_data.operation_id,
                        quote: self.state_data.quote,
                        final_proofs: self.state_data.final_proofs.clone(),
                        premint_secrets: self.state_data.premint_secrets.clone(),
                    },
                })))
            }
            MeltQuoteState::Failed => {
                // Safety: even on a `Failed` response, if the mint has
                // emitted a `payment_proof` (Bolt11/Bolt12 preimage or
                // Onchain outpoint), an irreversible settlement artifact
                // exists and the mint may still re-observe success
                // (Onchain: mempool replacement, reorg). Never revert
                // proofs while a payment proof is present — keep them
                // pending instead.
                if melt_response.payment_proof().is_some() {
                    tracing::warn!(
                        "Melt quote {} reported Failed state but mint holds a \
                         payment proof; keeping proofs pending to avoid loss",
                        quote_info.id
                    );
                    self.handle_pending().await;
                    return Ok(MeltSagaResult::Pending(Box::new(MeltSaga {
                        wallet: self.wallet,
                        compensations: self.compensations,
                        state_data: PaymentPending {
                            operation_id: self.state_data.operation_id,
                            quote: self.state_data.quote,
                            final_proofs: self.state_data.final_proofs.clone(),
                            premint_secrets: self.state_data.premint_secrets.clone(),
                        },
                    })));
                }
                self.handle_failure().await?;
                Err(Error::PaymentFailed)
            }
            MeltQuoteState::Unpaid => {
                if melt_response.payment_proof().is_some() {
                    tracing::warn!(
                        "Melt quote {} reported Unpaid state but mint holds a \
                         payment proof; keeping proofs pending to avoid loss",
                        quote_info.id
                    );
                    self.handle_pending().await;
                    return Ok(MeltSagaResult::Pending(Box::new(MeltSaga {
                        wallet: self.wallet,
                        compensations: self.compensations,
                        state_data: PaymentPending {
                            operation_id: self.state_data.operation_id,
                            quote: self.state_data.quote,
                            final_proofs: self.state_data.final_proofs.clone(),
                            premint_secrets: self.state_data.premint_secrets.clone(),
                        },
                    })));
                }

                tracing::warn!(
                    "Melt quote {} returned Unpaid state - releasing proofs",
                    quote_info.id
                );
                self.handle_failure().await?;
                Err(Error::PaymentFailed)
            }
            MeltQuoteState::Unknown => {
                tracing::warn!(
                    "Melt quote {} returned Unknown state - keeping proofs pending",
                    quote_info.id
                );
                self.handle_pending().await;
                Ok(MeltSagaResult::Pending(Box::new(MeltSaga {
                    wallet: self.wallet,
                    compensations: self.compensations,
                    state_data: PaymentPending {
                        operation_id: self.state_data.operation_id,
                        quote: self.state_data.quote,
                        final_proofs: self.state_data.final_proofs.clone(),
                        premint_secrets: self.state_data.premint_secrets.clone(),
                    },
                })))
            }
        }
    }

    /// Handle pending payment state.
    async fn handle_pending(&self) {
        let quote_info = &self.state_data.quote;

        tracing::info!(
            "Melt quote {} is pending - proofs kept in pending state",
            quote_info.id
        );
    }

    /// Handle failed payment - release proofs and clean up.
    async fn handle_failure(&self) -> Result<(), Error> {
        let operation_id = self.state_data.operation_id;

        self.wallet
            .claim_and_compensate_melt(&operation_id, &[MeltSagaState::MeltRequested])
            .await?;
        Ok(())
    }
}

impl<'a> MeltSaga<'a, PaymentPending> {
    /// Get the quote
    pub fn quote(&self) -> &MeltQuote {
        &self.state_data.quote
    }

    /// Finalize the melt with the response from subscription
    pub async fn finalize(
        self,
        state: MeltQuoteState,
        payment_proof: Option<String>,
        change: Option<Vec<crate::nuts::BlindSignature>>,
        metadata: HashMap<String, String>,
    ) -> Result<MeltSaga<'a, Finalized>, Error> {
        finalize_melt_common(
            self.wallet,
            self.compensations,
            self.state_data.operation_id,
            &self.state_data.quote,
            &self.state_data.final_proofs,
            self.state_data.premint_secrets.as_ref(),
            state,
            payment_proof,
            change,
            metadata,
            Default::default(),
        )
        .await
    }
    /// Handle failed payment - release proofs and clean up.
    pub async fn handle_failure(&self) -> Result<(), Error> {
        let operation_id = self.state_data.operation_id;
        let final_proofs = &self.state_data.final_proofs;

        tracing::info!(
            "Handling failure for melt operation {}. Restoring {} proofs. Total amount: {}",
            operation_id,
            final_proofs.len(),
            final_proofs.total_amount().unwrap_or(Amount::ZERO)
        );

        match self
            .wallet
            .claim_and_compensate_melt(
                &operation_id,
                &[MeltSagaState::MeltRequested, MeltSagaState::PaymentPending],
            )
            .await
        {
            Ok(true) => tracing::info!("Successfully restored owned proofs to Unspent"),
            Ok(false) => tracing::info!(
                "Skipped stale failure cleanup for melt operation {}",
                operation_id
            ),
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

impl<'a> MeltSaga<'a, Finalized> {
    /// Get the quote ID
    pub fn quote_id(&self) -> &str {
        &self.state_data.quote_id
    }

    /// Get the melt quote state
    pub fn state(&self) -> MeltQuoteState {
        self.state_data.state
    }

    /// Get the amount that was melted
    pub fn amount(&self) -> Amount {
        self.state_data.amount
    }

    /// Get the fee paid
    pub fn fee_paid(&self) -> Amount {
        self.state_data.fee
    }

    /// Get the payment proof (e.g., Lightning preimage)
    pub fn payment_proof(&self) -> Option<&str> {
        self.state_data.payment_proof.as_deref()
    }

    /// Consume the saga and return the change proofs
    pub fn into_change(self) -> Option<Proofs> {
        self.state_data.change
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use cdk_common::amount::{FeeAndAmounts, SplitTarget};
    use cdk_common::nut00::KnownMethod;
    use cdk_common::nuts::nut30::MeltQuoteOnchainFeeOption;
    use cdk_common::nuts::{CurrencyUnit, State};
    use cdk_common::wallet::{
        KeysetLoadPolicy, MeltPrepareOptions, MeltSagaState, OperationData, TransactionStatus,
        WalletSaga, WalletSagaState,
    };
    use cdk_common::{MeltQuoteOnchainResponse, MeltQuoteResponse, MeltQuoteState, PaymentMethod};
    use uuid::Uuid;

    use super::{construct_proofs, finalize_melt_common, MeltSaga, MeltSagaResult, Wallet};
    use crate::nuts::{BlindSignature, PreMintSecrets};
    use crate::wallet::saga::new_compensations;
    use crate::wallet::test_utils::{
        create_test_db, create_test_wallet_with_mock, make_expired_keyset, make_inactive_keyset,
        mint_signing_keyset, test_keyset, test_keyset_id, test_keyset_with_fee, test_melt_quote,
        test_mint_url, test_proof_info, MockMintConnector,
    };
    use crate::wallet::MeltConfirmOptions;
    use crate::{Amount, Error};

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_preparations_reserve_disjoint_proofs() {
        check_concurrent_preparations(2).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_preparations_requiring_swap_reserve_disjoint_proofs() {
        check_concurrent_preparations(4).await;
    }

    async fn check_concurrent_preparations(proof_amount: u64) {
        let db = create_test_db().await;
        let proofs = (0..4)
            .map(|index| {
                test_proof_info(test_keyset_id(), proof_amount, test_mint_url())
                    .with_derivation_index(index)
            })
            .collect();
        db.update_proofs(proofs, vec![]).await.unwrap();

        let mut first_quote = test_melt_quote();
        first_quote.amount = Amount::from(2);
        first_quote.fee_reserve = Amount::ZERO;
        let mut second_quote = first_quote.clone();
        second_quote.id = Uuid::new_v4().to_string();
        db.add_melt_quote(first_quote.clone()).await.unwrap();
        db.add_melt_quote(second_quote.clone()).await.unwrap();

        let client = Arc::new(MockMintConnector::new());
        client.reset_default_mint_state();
        let mut keyset = test_keyset();
        keyset.input_fee_ppk = 0;
        client.set_active_keyset(keyset);
        let wallet = Arc::new(create_test_wallet_with_mock(db.clone(), client).await);
        // Warm metadata so only proof selection and reservation overlap.
        wallet.keysets(KeysetLoadPolicy::default()).await.unwrap();
        let start = Arc::new(tokio::sync::Barrier::new(4));
        let mut operations = Vec::new();
        for quote_id in [None, None, Some(first_quote.id), Some(second_quote.id)] {
            let wallet = wallet.clone();
            let start = start.clone();
            operations.push(tokio::spawn(async move {
                start.wait().await;
                match quote_id {
                    Some(quote_id) => wallet
                        .prepare_melt(&quote_id, HashMap::new())
                        .await
                        .unwrap()
                        .operation_id(),
                    None => wallet
                        .prepare_send(Amount::from(2), Default::default())
                        .await
                        .unwrap()
                        .operation_id(),
                }
            }));
        }
        let mut reserved_ys = std::collections::HashSet::new();
        for operation in operations {
            let operation = operation.await.unwrap();
            let reserved = db.get_reserved_proofs(&operation).await.unwrap();
            assert_eq!(reserved.len(), 1);
            assert!(reserved_ys.insert(reserved[0].y));
        }
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);
    }

    #[tokio::test]
    async fn test_prepare_melt_reserves_exact_input_proofs_for_operation() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 2000, mint_url.clone());
        let proof_y = proof_info.y;
        let proof = proof_info.proof.clone();
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let saga = MeltSaga::new(&wallet);
        let prepared = saga
            .prepare_with_proofs(&quote_id, vec![proof], MeltPrepareOptions::default())
            .await
            .unwrap();

        let reserved = db
            .get_reserved_proofs(&prepared.state_data.operation_id)
            .await
            .unwrap();
        assert_eq!(reserved.len(), 1);
        assert_eq!(reserved[0].y, proof_y);
        assert_eq!(reserved[0].state, State::Reserved);

        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(
            stored[0].used_by_operation,
            Some(prepared.state_data.operation_id)
        );
    }

    fn p2pk_locked_proof(
        keyset_id: cdk_common::Id,
        amount: u64,
        pubkey: crate::nuts::PublicKey,
        conditions: Option<crate::nuts::Conditions>,
    ) -> crate::nuts::Proof {
        let spending_conditions = crate::nuts::SpendingConditions::new_p2pk(pubkey, conditions);
        let nut10_secret: crate::nuts::nut10::Secret = spending_conditions.try_into().unwrap();
        let secret: crate::secret::Secret = nut10_secret.try_into().unwrap();
        crate::nuts::Proof::new(
            Amount::from(amount),
            keyset_id,
            secret,
            crate::nuts::SecretKey::generate().public_key(),
        )
    }

    #[tokio::test]
    async fn test_prepare_melt_signs_p2pk_locked_external_proofs() {
        let db = create_test_db().await;
        let keyset_id = test_keyset_id();

        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        // Build an external P2PK-locked proof, as extracted from a token
        let signing_key = crate::nuts::SecretKey::generate();
        let proof = p2pk_locked_proof(keyset_id, 2000, signing_key.public_key(), None);
        let proof_y = proof.y().unwrap();
        assert!(proof.witness.is_none());

        let saga = MeltSaga::new(&wallet);
        saga.prepare_with_proofs(
            &quote_id,
            vec![proof],
            MeltPrepareOptions {
                p2pk_signing_keys: vec![signing_key],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // The reserved proof must carry a witness so the mint will accept
        // it as a melt input
        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert!(stored[0].proof.witness.is_some());
        assert!(stored[0].proof.verify_p2pk().is_ok());
    }

    #[tokio::test]
    async fn test_prepare_melt_rejects_unsigned_p2pk_proofs() {
        let db = create_test_db().await;
        let keyset_id = test_keyset_id();

        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let signing_key = crate::nuts::SecretKey::generate();
        let proof = p2pk_locked_proof(keyset_id, 2000, signing_key.public_key(), None);
        let proof_y = proof.y().unwrap();

        let result = MeltSaga::new(&wallet)
            .prepare_with_proofs(&quote_id, vec![proof], MeltPrepareOptions::default())
            .await;

        assert!(matches!(
            result,
            Err(Error::NUT11(
                crate::nuts::nut11::Error::SignaturesNotProvided
            ))
        ));
        assert!(db.get_proofs_by_ys(vec![proof_y]).await.unwrap().is_empty());
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert!(quote.used_by_operation.is_none());
    }

    #[tokio::test]
    async fn test_prepare_melt_rejects_sig_all_proofs() {
        let db = create_test_db().await;
        let keyset_id = test_keyset_id();

        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        // A SIG_ALL witness must commit to the melt request's change outputs,
        // which do not exist at prepare time, so prepare must reject it.
        let signing_key = crate::nuts::SecretKey::generate();
        let conditions = crate::nuts::Conditions {
            sig_flag: crate::nuts::nut11::SigFlag::SigAll,
            ..Default::default()
        };
        let proof = p2pk_locked_proof(keyset_id, 2000, signing_key.public_key(), Some(conditions));
        let proof_y = proof.y().unwrap();

        let saga = MeltSaga::new(&wallet);
        let result = saga
            .prepare_with_proofs(
                &quote_id,
                vec![proof],
                MeltPrepareOptions {
                    p2pk_signing_keys: vec![signing_key],
                    ..Default::default()
                },
            )
            .await;

        assert!(matches!(
            result,
            Err(Error::NUT11(
                crate::nuts::nut11::Error::SigAllNotSupportedHere
            ))
        ));

        // Nothing should have been reserved
        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert!(stored.is_empty());
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert!(quote.used_by_operation.is_none());
    }

    #[tokio::test]
    async fn test_prepare_melt_persists_metadata_in_saga() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 2000, mint_url.clone());
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let mut metadata = HashMap::new();
        metadata.insert("purpose".to_string(), "ffi-pending".to_string());

        let prepared = MeltSaga::new(&wallet)
            .prepare(&quote_id, metadata.clone())
            .await
            .unwrap();

        let saga = db
            .get_saga(&prepared.state_data.operation_id)
            .await
            .unwrap()
            .expect("saga should be stored");
        match saga.data {
            OperationData::Melt(data) => assert_eq!(data.metadata, metadata),
            _ => panic!("expected melt saga data"),
        }
    }

    #[tokio::test]
    async fn test_prepare_melt_proofs_persists_metadata_in_saga() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 1010, mint_url.clone());
        let proof = proof_info.proof.clone();
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let mut metadata = HashMap::new();
        metadata.insert("purpose".to_string(), "ffi-pending-proofs".to_string());

        let prepared = MeltSaga::new(&wallet)
            .prepare_with_proofs(
                &quote_id,
                vec![proof],
                MeltPrepareOptions {
                    metadata: metadata.clone(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let saga = db
            .get_saga(&prepared.state_data.operation_id)
            .await
            .unwrap()
            .expect("saga should be stored");
        match saga.data {
            OperationData::Melt(data) => assert_eq!(data.metadata, metadata),
            _ => panic!("expected melt saga data"),
        }
    }

    /// Verify the Amount arithmetic used in prepare/request_melt does not panic on overflow.
    ///
    /// The saga uses checked_add to guard against malicious mint responses returning
    /// quote amounts that would overflow u64.  Two storable i64-positive values cannot
    /// overflow u64 when added, but three can (the triple-operand path in
    /// request_melt_with_options).  This test documents both invariants.
    #[test]
    fn test_melt_amount_overflow_handled_gracefully() {
        // Two-operand path (prepare / prepare_with_proofs): i64::MAX + i64::MAX = u64::MAX - 1
        let a = Amount::from(i64::MAX as u64);
        let b = Amount::from(i64::MAX as u64);
        assert!(
            a.checked_add(b).is_some(),
            "two i64::MAX values must not overflow u64"
        );

        // Three-operand path (request_melt_with_options): can overflow when combined
        let c = Amount::from(2u64); // pushes u64::MAX-1 over the top
        assert!(
            a.checked_add(b)
                .expect("two i64::MAX fit in u64")
                .checked_add(c)
                .is_none(),
            "three amounts summing to > u64::MAX must return None"
        );

        // Single overflow: u64::MAX + 1 must return None
        assert!(Amount::from(u64::MAX)
            .checked_add(Amount::from(1u64))
            .is_none());
    }

    #[tokio::test]
    async fn test_prepare_melt_reserves_swap_input_proofs_for_operation() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 2000, mint_url.clone());
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let saga = MeltSaga::new(&wallet);
        let prepared = saga.prepare(&quote_id, HashMap::new()).await.unwrap();

        assert_eq!(prepared.state_data.proofs_to_swap.len(), 1);

        let reserved = db
            .get_reserved_proofs(&prepared.state_data.operation_id)
            .await
            .unwrap();
        assert_eq!(reserved.len(), 1);
        assert_eq!(reserved[0].y, proof_y);
        assert_eq!(reserved[0].state, State::Reserved);

        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(
            stored[0].used_by_operation,
            Some(prepared.state_data.operation_id)
        );
    }

    #[tokio::test]
    async fn test_onchain_melt_sends_change_outputs_when_change_expected() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 1200, mint_url.clone());
        let proof = proof_info.proof.clone();

        let mut quote = test_melt_quote();
        quote.amount = Amount::from(1000);
        quote.fee_reserve = Amount::from(10);
        quote.payment_method = PaymentMethod::Known(KnownMethod::Onchain);
        quote.request = "bcrt1qtestaddress".to_string();
        quote.estimated_blocks = Some(6);
        quote.fee_index = Some(0);
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote.clone()).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        mock_client.set_post_melt_response(Ok(MeltQuoteResponse::Onchain(
            MeltQuoteOnchainResponse {
                quote: quote_id.clone(),
                amount: quote.amount,
                unit: CurrencyUnit::Sat,
                method: PaymentMethod::Known(KnownMethod::Onchain),
                state: MeltQuoteState::Pending,
                expiry: quote.expiry,
                request: quote.request.clone(),
                fee_options: vec![MeltQuoteOnchainFeeOption {
                    fee_index: 0,
                    fee_reserve: quote.fee_reserve,
                    estimated_blocks: 6,
                }],
                selected_fee_index: Some(0),
                outpoint: None,
                change: None,
            },
        )));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let saga = MeltSaga::new(&wallet);
        let requested = saga
            .prepare_with_proofs(&quote_id, vec![proof], MeltPrepareOptions::default())
            .await
            .unwrap()
            .request_melt_with_options(MeltConfirmOptions::new())
            .await
            .unwrap();

        let stored_saga = db
            .get_saga(&requested.state_data.operation_id)
            .await
            .unwrap()
            .expect("melt saga must be stored");
        let OperationData::Melt(data) = stored_saga.data else {
            panic!("stored saga must contain melt operation data");
        };
        assert!(
            data.change_amount
                .is_some_and(|amount| amount > Amount::ZERO),
            "onchain melt should record expected change amount"
        );
        assert!(
            data.change_blinded_messages
                .as_ref()
                .is_some_and(|outputs| !outputs.is_empty()),
            "onchain melt should persist blinded change outputs for recovery"
        );

        let _result = requested.execute_async(HashMap::new()).await.unwrap();
        let (method, request) = mock_client
            .last_post_melt_request()
            .expect("post_melt request must be captured");

        assert_eq!(method, PaymentMethod::Known(KnownMethod::Onchain));
        assert_eq!(request.selected_fee_index(), Some(0));
        assert!(
            request
                .outputs()
                .as_ref()
                .is_some_and(|outputs| !outputs.is_empty()),
            "onchain melt request should include blinded change outputs"
        );
    }

    fn onchain_melt_response(
        quote: &cdk_common::wallet::MeltQuote,
        state: MeltQuoteState,
    ) -> MeltQuoteResponse<String> {
        MeltQuoteResponse::Onchain(MeltQuoteOnchainResponse {
            quote: quote.id.clone(),
            amount: quote.amount,
            unit: CurrencyUnit::Sat,
            method: PaymentMethod::Known(KnownMethod::Onchain),
            state,
            expiry: quote.expiry,
            request: quote.request.clone(),
            fee_options: vec![MeltQuoteOnchainFeeOption {
                fee_index: quote.fee_index.unwrap_or(0),
                fee_reserve: quote.fee_reserve,
                estimated_blocks: quote
                    .estimated_blocks
                    .expect("test onchain quote must set estimated_blocks"),
            }],
            selected_fee_index: quote.fee_index,
            outpoint: None,
            change: None,
        })
    }

    async fn requested_onchain_melt_with_response(
        state: MeltQuoteState,
    ) -> (
        Arc<dyn cdk_common::database::WalletDatabase<cdk_common::database::Error> + Send + Sync>,
        crate::nuts::PublicKey,
        super::MeltSaga<'static, super::state::MeltRequested>,
    ) {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 1200, mint_url);
        let proof_y = proof_info.y;
        let proof = proof_info.proof.clone();

        let mut quote = test_melt_quote();
        quote.amount = Amount::from(1000);
        quote.fee_reserve = Amount::from(10);
        quote.payment_method = PaymentMethod::Known(KnownMethod::Onchain);
        quote.request = "bcrt1qtestaddress".to_string();
        quote.estimated_blocks = Some(6);
        quote.fee_index = Some(0);
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote.clone()).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        mock_client.set_post_melt_response(Ok(onchain_melt_response(&quote, state)));
        let wallet = Box::leak(Box::new(
            create_test_wallet_with_mock(db.clone(), mock_client).await,
        ));

        let requested = MeltSaga::new(wallet)
            .prepare_with_proofs(&quote_id, vec![proof], MeltPrepareOptions::default())
            .await
            .unwrap()
            .request_melt_with_options(MeltConfirmOptions::new())
            .await
            .unwrap();

        (db, proof_y, requested)
    }

    #[tokio::test]
    async fn test_execute_async_unpaid_response_compensates_instead_of_finalizing() {
        let (db, proof_y, requested) =
            requested_onchain_melt_with_response(MeltQuoteState::Unpaid).await;
        let operation_id = requested.state_data.operation_id;

        let result = requested.execute_async(HashMap::new()).await;
        assert!(matches!(result, Err(Error::PaymentFailed)));

        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Unspent);
        assert!(
            db.get_saga(&operation_id).await.unwrap().is_none(),
            "compensated melt saga should be deleted"
        );
        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Failed);
    }

    #[tokio::test]
    async fn test_execute_async_unknown_response_stays_pending_instead_of_finalizing() {
        let (db, proof_y, requested) =
            requested_onchain_melt_with_response(MeltQuoteState::Unknown).await;
        let operation_id = requested.state_data.operation_id;

        let result = requested.execute_async(HashMap::new()).await.unwrap();
        assert!(matches!(result, MeltSagaResult::Pending(_)));

        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Pending);
        assert_eq!(stored[0].used_by_operation, Some(operation_id));
        assert!(
            db.get_saga(&operation_id).await.unwrap().is_some(),
            "pending melt saga should remain for recovery"
        );
        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Pending);
    }

    #[tokio::test]
    async fn test_finalize_melt_rejects_oversized_change_from_mint() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        let keyset_id = test_keyset_id();
        let quote = test_melt_quote();
        let final_proofs = vec![test_proof_info(keyset_id, 1000, test_mint_url()).proof];
        let fee_and_amounts = FeeAndAmounts::from((0, vec![1]));
        let premint_secrets = PreMintSecrets::random(
            keyset_id,
            Amount::from(1),
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();
        let oversized_change = vec![BlindSignature {
            amount: Amount::from(1),
            keyset_id,
            c: premint_secrets.blinded_messages()[0].blinded_secret,
            dleq: None,
        }];

        let result = finalize_melt_common(
            &wallet,
            new_compensations(),
            Uuid::new_v4(),
            &quote,
            &final_proofs,
            Some(&premint_secrets),
            MeltQuoteState::Paid,
            None,
            Some(oversized_change),
            HashMap::new(),
            Default::default(),
        )
        .await;

        assert!(matches!(result, Err(Error::AmountOverflow)));
    }

    #[tokio::test]
    async fn test_finalize_melt_accepts_change_amount_for_zero_amount_output() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        let keyset_id = test_keyset_id();
        let quote = test_melt_quote();
        let final_proofs = vec![test_proof_info(keyset_id, 1008, test_mint_url()).proof];
        let premint_secrets =
            PreMintSecrets::blank(keyset_id, Amount::from(8)).expect("blank premint secrets");
        let change = vec![BlindSignature {
            amount: Amount::from(8),
            keyset_id,
            c: premint_secrets.blinded_messages()[0].blinded_secret,
            dleq: None,
        }];

        let result = finalize_melt_common(
            &wallet,
            new_compensations(),
            Uuid::new_v4(),
            &quote,
            &final_proofs,
            Some(&premint_secrets),
            MeltQuoteState::Paid,
            None,
            Some(change),
            HashMap::new(),
            Default::default(),
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(
            result.unwrap().into_change().expect("change proofs")[0].amount,
            Amount::from(8)
        );
    }

    /// The mint returning no change signatures leaves nothing to unblind, so
    /// needing the blanks' keyset here would fail a melt it already settled.
    #[tokio::test]
    async fn test_finalize_melt_without_change_needs_no_change_keyset() {
        let unserved_keyset = make_inactive_keyset();
        let no_change: [Option<Vec<BlindSignature>>; 2] = [None, Some(Vec::new())];

        for change in no_change {
            let db = create_test_db().await;
            let mock_client = Arc::new(MockMintConnector::new());
            mock_client.set_mint_keys_response(Ok(vec![test_keyset()]));
            let wallet = create_test_wallet_with_mock(db, mock_client).await;

            let quote = test_melt_quote();
            let final_proofs = vec![test_proof_info(test_keyset_id(), 1008, test_mint_url()).proof];
            let premint_secrets = PreMintSecrets::blank(unserved_keyset.id, Amount::from(8))
                .expect("blank premint secrets");

            let finalized = finalize_melt_common(
                &wallet,
                new_compensations(),
                Uuid::new_v4(),
                &quote,
                &final_proofs,
                Some(&premint_secrets),
                MeltQuoteState::Paid,
                None,
                change,
                HashMap::new(),
                Default::default(),
            )
            .await
            .expect("a melt with no change does not need the blanks' keyset");

            assert!(finalized.into_change().is_none());
        }
    }

    /// The change outputs were blinded on the keyset the melt built them with,
    /// so unblinding them with the active keyset's keys would store proofs that
    /// look right and cannot be spent.
    #[tokio::test]
    async fn test_finalize_melt_unblinds_change_with_the_keyset_it_was_built_on() {
        let change_keyset = make_inactive_keyset();

        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_mint_keys_response(Ok(vec![test_keyset(), change_keyset.clone()]));
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        let quote = test_melt_quote();
        let final_proofs = vec![test_proof_info(test_keyset_id(), 1008, test_mint_url()).proof];
        let premint_secrets = PreMintSecrets::blank(change_keyset.id, Amount::from(8))
            .expect("blank premint secrets");
        let change = vec![BlindSignature {
            amount: Amount::from(8),
            keyset_id: change_keyset.id,
            c: premint_secrets.blinded_messages()[0].blinded_secret,
            dleq: None,
        }];

        let change_proofs = finalize_melt_common(
            &wallet,
            new_compensations(),
            Uuid::new_v4(),
            &quote,
            &final_proofs,
            Some(&premint_secrets),
            MeltQuoteState::Paid,
            None,
            Some(change.clone()),
            HashMap::new(),
            Default::default(),
        )
        .await
        .expect("the change keyset is known to the wallet")
        .into_change()
        .expect("change proofs");

        let rs = premint_secrets.rs()[..1].to_vec();
        let secrets = premint_secrets.secrets()[..1].to_vec();
        let expected = construct_proofs(
            change.clone(),
            rs.clone(),
            secrets.clone(),
            &change_keyset.keys,
        )
        .expect("the change keyset unblinds its own signatures");
        let with_active_keys = construct_proofs(change, rs, secrets, &test_keyset().keys)
            .expect("the active keyset has a key for this amount too");

        assert_eq!(change_proofs[0].c, expected[0].c);
        assert_ne!(
            change_proofs[0].c, with_active_keys[0].c,
            "the active keyset's keys must not be the ones used"
        );
    }

    #[tokio::test]
    async fn test_finalize_melt_unblinds_change_with_its_own_keyset() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        // A newer keyset is active and the change keyset has rotated out
        mock_client.enable_mint_signing();
        let mut change_keyset = test_keyset();
        change_keyset.active = Some(false);
        mock_client.set_mint_keyset_response(Ok(change_keyset.clone()));
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        let quote = test_melt_quote();
        let final_proofs = vec![test_proof_info(change_keyset.id, 1008, test_mint_url()).proof];
        let premint_secrets =
            PreMintSecrets::blank(change_keyset.id, Amount::from(8)).expect("blank premint");
        let blinded = premint_secrets.blinded_messages()[0].blinded_secret;
        let change = vec![BlindSignature {
            amount: Amount::from(8),
            keyset_id: change_keyset.id,
            c: blinded,
            dleq: None,
        }];

        let finalized = finalize_melt_common(
            &wallet,
            new_compensations(),
            Uuid::new_v4(),
            &quote,
            &final_proofs,
            Some(&premint_secrets),
            MeltQuoteState::Paid,
            None,
            Some(change),
            HashMap::new(),
            Default::default(),
        )
        .await
        .expect("finalize");

        let expected = cdk_common::dhke::unblind_message(
            &blinded,
            &premint_secrets.rs()[0],
            &change_keyset.keys.amount_key(Amount::from(8)).expect("key"),
        )
        .expect("unblind");
        assert_eq!(finalized.into_change().expect("change")[0].c, expected);
    }

    #[tokio::test]
    async fn test_finalize_melt_persists_payment_proof_on_quote() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let keyset_id = test_keyset_id();
        let operation_id = Uuid::new_v4();
        let mut proof_info = test_proof_info(keyset_id, 1000, test_mint_url());
        proof_info.state = State::Pending;
        proof_info.used_by_operation = Some(operation_id);
        let final_proofs = vec![proof_info.proof.clone()];
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote.clone()).await.unwrap();

        finalize_melt_common(
            &wallet,
            new_compensations(),
            operation_id,
            &quote,
            &final_proofs,
            None,
            MeltQuoteState::Paid,
            Some("preimage123".to_string()),
            None,
            HashMap::new(),
            KeysetLoadPolicy::default(),
        )
        .await
        .unwrap();

        let stored_quote = db
            .get_melt_quote(&quote_id)
            .await
            .unwrap()
            .expect("quote should be stored");
        assert_eq!(stored_quote.state, MeltQuoteState::Paid);
        assert_eq!(stored_quote.payment_proof.as_deref(), Some("preimage123"));
    }

    #[tokio::test]
    async fn test_add_melt_quote_preserves_existing_payment_proof_when_update_has_none() {
        let db = create_test_db().await;
        let mut quote = test_melt_quote();
        quote.payment_proof = Some("preimage123".to_string());
        db.add_melt_quote(quote.clone()).await.unwrap();

        quote.state = MeltQuoteState::Paid;
        quote.payment_proof = None;
        db.add_melt_quote(quote.clone()).await.unwrap();

        let stored_quote = db
            .get_melt_quote(&quote.id)
            .await
            .unwrap()
            .expect("quote should be stored");
        assert_eq!(stored_quote.state, MeltQuoteState::Paid);
        assert_eq!(stored_quote.payment_proof.as_deref(), Some("preimage123"));
    }

    // Repeating a preparation with insufficient funds should still return
    // InsufficientFunds and leave the quote available.
    #[tokio::test]
    async fn prepare_insufficient_funds_releases_the_quote() {
        let db = create_test_db().await;
        let keyset_id = test_keyset_id();
        // 64 sats cannot cover the quote's 1000 plus its 10 reserve.
        db.update_proofs(
            vec![test_proof_info(keyset_id, 64, test_mint_url())],
            vec![],
        )
        .await
        .unwrap();

        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let first = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await;
        assert!(
            matches!(first, Err(Error::InsufficientFunds)),
            "{:?}",
            first.err()
        );

        // Same quote, same wallet: should fail for the same reason.
        let second = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await;
        assert!(
            matches!(second, Err(Error::InsufficientFunds)),
            "second prepare: {:?}",
            second.err()
        );

        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert!(
            quote.used_by_operation.is_none(),
            "failed prepare left the quote reserved by {:?}",
            quote.used_by_operation
        );
    }

    // Caller-supplied proofs that cannot cover a quote leave it available
    // for another attempt.
    #[tokio::test]
    async fn prepare_with_proofs_insufficient_funds_releases_quote() {
        let db = create_test_db().await;
        let keyset_id = test_keyset_id();
        let proof = test_proof_info(keyset_id, 64, test_mint_url()).proof;

        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let first = MeltSaga::new(&wallet)
            .prepare_with_proofs(&quote_id, vec![proof], MeltPrepareOptions::default())
            .await;
        assert!(
            matches!(first, Err(Error::InsufficientFunds)),
            "{:?}",
            first.err()
        );

        // Same quote, same wallet: the reservation must be free again.
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert!(
            quote.used_by_operation.is_none(),
            "failed prepare left the quote reserved by {:?}",
            quote.used_by_operation
        );
    }
    // Regression coverage for #2772: on a keyset charging 1000 ppk (1 sat per
    // input), 1010 splits into 7 proofs but `1010 + 7` splits into 8, so the
    // melt needs 1018. The old single-pass estimate left the swap one sat
    // short and the mint refused the melt after the swap fee was paid.
    #[tokio::test]
    async fn melt_swap_covers_input_fee_of_swapped_outputs() {
        let db = create_test_db().await;

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let mut keyset = mock_client.keysets.lock().unwrap()[0].clone();
        keyset.input_fee_ppk = 1000;
        let keyset_id = keyset.id;
        mock_client.set_active_keyset(keyset);

        // One 2048-sat proof: plenty for 1000 + 10 reserve plus fees.
        db.update_proofs(
            vec![test_proof_info(keyset_id, 2048, test_mint_url())],
            vec![],
        )
        .await
        .unwrap();
        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let prepared = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await
            .unwrap();
        assert_eq!(prepared.state_data.proofs_to_swap.len(), 1);

        let result = prepared
            .request_melt_with_options(MeltConfirmOptions::default())
            .await;
        assert!(
            result.is_ok(),
            "melt refused after swap: {:?}",
            result.err()
        );
    }

    async fn setup_melt_with_keysets(
        keysets: Vec<crate::nuts::KeySet>,
        stored_proof: Option<(crate::nuts::Id, u64)>,
        quote_amount: u64,
        fee_reserve: u64,
    ) -> (
        crate::Wallet,
        Arc<dyn cdk_common::database::WalletDatabase<cdk_common::database::Error> + Send + Sync>,
        Arc<MockMintConnector>,
        String,
    ) {
        let db = create_test_db().await;
        db.add_mint(test_mint_url(), None).await.unwrap();
        if let Some((keyset_id, amount)) = stored_proof {
            db.update_proofs(
                vec![test_proof_info(keyset_id, amount, test_mint_url())],
                vec![],
            )
            .await
            .unwrap();
        }

        let mut quote = test_melt_quote();
        quote.amount = Amount::from(quote_amount);
        quote.fee_reserve = Amount::from(fee_reserve);
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(keysets));
        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;

        (wallet, db, mock, quote_id)
    }

    fn inactive_free_keyset() -> crate::nuts::KeySet {
        let mut free = test_keyset_with_fee(0);
        free.active = Some(false);
        free
    }

    /// A melt that has to swap needs a keyset the mint would sign outputs on,
    /// and the cached verdict that none exists is not final: an operator may
    /// rotate behind an expired keyset.
    #[tokio::test]
    async fn prepare_melt_requiring_a_swap_refreshes_a_stale_expired_active_keyset() {
        let expired = make_expired_keyset();
        let spendable = make_inactive_keyset();
        let (wallet, _db, mock, quote_id) = setup_melt_with_keysets(
            vec![expired.clone(), spendable.clone()],
            Some((spendable.id, 8)),
            3,
            0,
        )
        .await;
        wallet.set_metadata_cache_ttl(None);
        wallet
            .keysets(KeysetLoadPolicy::CacheThenNetwork)
            .await
            .unwrap();

        let rotated = test_keyset();
        let mut deactivated = expired;
        deactivated.active = Some(false);
        mock.set_mint_keys_response(Ok(vec![deactivated, spendable, rotated.clone()]));

        let cached = wallet
            .keysets(KeysetLoadPolicy::CacheThenNetwork)
            .await
            .unwrap();
        assert!(
            cached.iter().all(|k| k.id != rotated.id),
            "the cache has to still be stale for this to test anything"
        );

        let prepared = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await
            .expect("the rotation the mint published is reachable");

        assert!(!prepared.state_data.proofs_to_swap.is_empty());
    }

    /// A mint that really has only an expired active keyset reports expiry.
    #[tokio::test]
    async fn prepare_melt_requiring_a_swap_reports_expiry_when_the_mint_confirms_it() {
        let spendable = make_inactive_keyset();
        let (wallet, _db, _mock, quote_id) = setup_melt_with_keysets(
            vec![make_expired_keyset(), spendable.clone()],
            Some((spendable.id, 8)),
            3,
            0,
        )
        .await;

        assert!(matches!(
            MeltSaga::new(&wallet)
                .prepare(&quote_id, HashMap::new())
                .await,
            Err(Error::ExpiredKeyset)
        ));
    }

    /// A melt whose inputs cover the quote exactly leaves no change, so it
    /// builds no outputs and needs no keyset the mint would sign on.
    #[tokio::test]
    async fn exact_melt_without_change_does_not_need_a_signable_keyset() {
        let free = inactive_free_keyset();
        let (wallet, _db, _mock, quote_id) = setup_melt_with_keysets(
            vec![make_expired_keyset(), free.clone()],
            Some((free.id, 64)),
            64,
            0,
        )
        .await;

        let prepared = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await
            .unwrap();
        assert!(prepared.state_data.proofs_to_swap.is_empty());

        let requested = prepared
            .request_melt_with_options(MeltConfirmOptions::default())
            .await
            .expect("a melt that signs nothing must not need a signable keyset");

        assert!(requested.state_data.premint_secrets.is_none());
    }

    #[tokio::test]
    async fn exact_melt_with_input_fee_does_not_need_a_signable_keyset() {
        let mut spendable = test_keyset_with_fee(1000);
        spendable.active = Some(false);
        let (wallet, _db, _mock, quote_id) = setup_melt_with_keysets(
            vec![make_expired_keyset(), spendable.clone()],
            Some((spendable.id, 64)),
            63,
            0,
        )
        .await;

        let prepared = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await
            .expect("the selected proofs cover the melt and their input fee exactly");

        assert!(prepared.proofs_to_swap().is_empty());
        assert_eq!(prepared.input_fee(), Amount::from(1));
        let requested = prepared
            .request_melt_with_options(MeltConfirmOptions::default())
            .await
            .unwrap();
        assert!(requested.state_data.premint_secrets.is_none());
    }

    /// Change does have to be signed, so the same wallet is refused once the
    /// melt leaves a fee reserve to return, before reserving proofs or quote.
    #[tokio::test]
    async fn melt_with_change_is_refused_before_proofs_are_reserved() {
        let free = inactive_free_keyset();
        let (wallet, db, _mock, quote_id) = setup_melt_with_keysets(
            vec![make_expired_keyset(), free.clone()],
            Some((free.id, 74)),
            64,
            10,
        )
        .await;

        let err = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await
            .map(|_| ())
            .expect_err("the mint has no keyset left to sign change on");
        assert!(matches!(err, Error::ExpiredKeyset), "got: {err:?}");

        assert_eq!(wallet.get_unspent_proofs().await.unwrap().len(), 1);
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert!(quote.used_by_operation.is_none());
    }

    #[tokio::test]
    async fn confirm_melt_releases_reservations_if_the_change_keyset_is_deactivated() {
        let mut active = test_keyset_with_fee(0);
        let expired = make_expired_keyset();
        let (wallet, db, mock, quote_id) = setup_melt_with_keysets(
            vec![active.clone(), expired.clone()],
            Some((active.id, 64)),
            60,
            4,
        )
        .await;

        let prepared = wallet
            .prepare_melt(&quote_id, HashMap::new())
            .await
            .unwrap();
        let operation_id = prepared.operation_id();
        active.active = Some(false);
        mock.set_mint_keys_response(Ok(vec![active, expired]));
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        assert!(matches!(
            prepared.confirm().await,
            Err(Error::ExpiredKeyset)
        ));
        assert!(mock.last_post_melt_request().is_none());
        assert_eq!(wallet.get_unspent_proofs().await.unwrap().len(), 1);
        assert!(db.get_saga(&operation_id).await.unwrap().is_none());
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert!(quote.used_by_operation.is_none());
    }

    /// Caller-supplied inputs take the same refusal, since a melt that returns
    /// change signs it on the wallet's active keyset either way.
    #[tokio::test]
    async fn melt_with_proofs_and_change_is_refused_before_proofs_are_reserved() {
        let free = inactive_free_keyset();
        let proof_info = test_proof_info(free.id, 74, test_mint_url());
        let proof_y = proof_info.y;
        let (wallet, db, _mock, quote_id) =
            setup_melt_with_keysets(vec![make_expired_keyset(), free], None, 64, 10).await;

        let err = MeltSaga::new(&wallet)
            .prepare_with_proofs(
                &quote_id,
                vec![proof_info.proof],
                MeltPrepareOptions::default(),
            )
            .await
            .map(|_| ())
            .expect_err("the mint has no keyset left to sign change on");
        assert!(matches!(err, Error::ExpiredKeyset), "got: {err:?}");

        assert!(db.get_proofs_by_ys(vec![proof_y]).await.unwrap().is_empty());
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert!(quote.used_by_operation.is_none());
    }

    /// Inputs that cover the quote and their own fee leave no change, so
    /// caller-supplied proofs are accepted on a wallet whose only active
    /// keyset has expired.
    #[tokio::test]
    async fn melt_with_proofs_and_no_change_does_not_need_a_signable_keyset() {
        let free = inactive_free_keyset();
        let proof = test_proof_info(free.id, 64, test_mint_url()).proof;
        let (wallet, _db, _mock, quote_id) =
            setup_melt_with_keysets(vec![make_expired_keyset(), free], None, 64, 0).await;

        let prepared = MeltSaga::new(&wallet)
            .prepare_with_proofs(&quote_id, vec![proof], MeltPrepareOptions::default())
            .await
            .expect("a melt that leaves no change must not need a signable keyset");

        assert!(prepared.state_data.proofs_to_swap.is_empty());
    }

    /// Nothing between the swap and the melt request reaches the mint, so an
    /// error there has to release the quote and the swapped proofs rather than
    /// hold both until recovery. It goes through `from_prepared` because that
    /// is the path the FFI takes: the saga's own compensation queue is empty
    /// there, so cleanup has to come from storage.
    #[tokio::test]
    async fn melt_failing_after_its_swap_releases_the_quote_and_the_swapped_proofs() {
        let free = mint_signing_keyset(0);
        let rotated = mint_signing_keyset(1000);

        let db = create_test_db().await;
        db.update_proofs(
            vec![test_proof_info(free.id, 2048, test_mint_url())],
            vec![],
        )
        .await
        .unwrap();
        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![free.clone()]));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let prepared = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await
            .unwrap();
        assert_eq!(prepared.state_data.proofs_to_swap.len(), 1);

        let operation_id = prepared.operation_id();
        let stale = wallet
            .localstore
            .get_saga(&operation_id)
            .await
            .unwrap()
            .expect("prepare persisted the saga");
        let rebuilt = MeltSaga::from_prepared(
            &wallet,
            operation_id,
            prepared.state_data.quote.clone(),
            prepared.state_data.proofs.clone(),
            prepared.state_data.proofs_to_swap.clone(),
            prepared.state_data.input_fee,
            prepared.state_data.input_fee_without_swap,
            stale,
        );

        let mut deactivated = free.clone();
        deactivated.active = Some(false);
        mock_client.set_mint_keys_response(Ok(vec![deactivated, rotated]));
        mock_client.push_post_swap_response(Err(Error::InactiveKeyset));

        let err = rebuilt
            .request_melt_with_options(MeltConfirmOptions::default())
            .await
            .map(|_| ())
            .expect_err(
                "the retry signs proofs that cost more to melt than the melt was sized for",
            );
        assert!(
            matches!(err, Error::InsufficientFunds),
            "expected InsufficientFunds, got: {err:?}"
        );

        assert!(
            !mock_client.captured_swap_requests().is_empty(),
            "the swap has to have settled for this to be the post-swap window"
        );

        assert_eq!(
            wallet.total_reserved_balance().await.unwrap(),
            Amount::ZERO,
            "the swapped proofs come back rather than waiting for recovery"
        );
        assert_eq!(
            wallet.total_balance().await.unwrap(),
            Amount::from(2048),
            "the free keyset charged nothing, so the whole input is spendable again"
        );
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert!(
            quote.used_by_operation.is_none(),
            "the quote is free to retry, not held until recovery"
        );
    }

    /// The release above has to be claimed, because the same window is reached
    /// by a second confirm of one prepared melt: `PreparedMelt::confirm` takes
    /// `&self`, so two callers can both read `ProofsReserved` and the loser's
    /// claim is what fails. The winner is already posting the melt with those
    /// proofs, so releasing them would hand the wallet proofs the mint is
    /// spending and leave nothing for `wait_pending_melt` to settle.
    #[tokio::test]
    async fn melt_losing_a_confirm_race_leaves_the_proofs_to_the_winner() {
        let free = mint_signing_keyset(0);

        let db = create_test_db().await;
        db.update_proofs(
            vec![test_proof_info(free.id, 2048, test_mint_url())],
            vec![],
        )
        .await
        .unwrap();
        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![free.clone()]));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let prepared = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await
            .unwrap();

        let operation_id = prepared.operation_id();
        let stale = wallet
            .localstore
            .get_saga(&operation_id)
            .await
            .unwrap()
            .expect("prepare persisted the saga");
        let rebuilt = MeltSaga::from_prepared(
            &wallet,
            operation_id,
            prepared.state_data.quote.clone(),
            prepared.state_data.proofs.clone(),
            prepared.state_data.proofs_to_swap.clone(),
            prepared.state_data.input_fee,
            prepared.state_data.input_fee_without_swap,
            stale.clone(),
        );

        let mut winner = stale;
        winner.update_state(WalletSagaState::Melt(MeltSagaState::MeltRequested));
        assert!(
            wallet.localstore.update_saga(winner).await.unwrap(),
            "the winner takes the version by advancing the saga, the write it \
             makes right before the melt goes out"
        );

        let err = rebuilt
            .request_melt_with_options(MeltConfirmOptions::default())
            .await
            .map(|_| ())
            .expect_err("the saga write fails once the winner has the version");
        assert!(
            matches!(err, Error::ConcurrentUpdate),
            "expected ConcurrentUpdate, got: {err:?}"
        );

        let owned = db.get_reserved_proofs(&operation_id).await.unwrap();
        assert!(
            !owned.is_empty(),
            "the melt in flight still has to own its proofs"
        );
        assert!(
            owned
                .iter()
                .all(|proof| matches!(proof.state, State::Reserved | State::Pending)),
            "the loser must not hand back proofs the winner is melting: {:?}",
            owned.iter().map(|proof| proof.state).collect::<Vec<_>>()
        );
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(
            quote.used_by_operation,
            Some(operation_id.to_string()),
            "the winner's quote reservation survives the loser's cleanup"
        );
        let saga = wallet
            .localstore
            .get_saga(&operation_id)
            .await
            .unwrap()
            .expect("the saga has to survive for the winner and recovery to settle it");
        assert_eq!(
            saga.state,
            WalletSagaState::Melt(MeltSagaState::MeltRequested)
        );
    }

    /// Only the mint can tell that a keyset it still lists as active was
    /// deactivated, so the swap retries on a keyset the melt never sized
    /// against. A dearer one makes the swapped proofs cost more to melt than
    /// they hold, and the melt is refused after the swap already settled.
    /// Its outputs have to come back to the wallet rather than sit reserved.
    #[tokio::test]
    async fn melt_refused_after_its_swap_releases_the_swapped_proofs() {
        let free = mint_signing_keyset(0);
        let rotated = mint_signing_keyset(1000);
        let rotated_id = rotated.id;

        let db = create_test_db().await;
        db.update_proofs(
            vec![test_proof_info(free.id, 2048, test_mint_url())],
            vec![],
        )
        .await
        .unwrap();
        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![free.clone()]));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let prepared = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await
            .unwrap();
        assert_eq!(prepared.state_data.proofs_to_swap.len(), 1);

        let mut deactivated = free.clone();
        deactivated.active = Some(false);
        mock_client.set_mint_keys_response(Ok(vec![deactivated, rotated]));
        mock_client.push_post_swap_response(Err(Error::InactiveKeyset));

        let err = prepared
            .request_melt_with_options(MeltConfirmOptions::default())
            .await
            .map(|_| ())
            .expect_err(
                "the retry signs proofs that cost more to melt than the melt was sized for",
            );
        assert!(
            matches!(err, Error::InsufficientFunds),
            "expected InsufficientFunds, got: {err:?}"
        );

        let requests = mock_client.captured_swap_requests();
        assert_eq!(
            requests.len(),
            2,
            "the swap has to retry for this to be a test of the retry"
        );
        assert!(
            requests[1]
                .outputs()
                .iter()
                .all(|output| output.keyset_id == rotated_id),
            "the retry signs on the rotated keyset, which the melt never sized against"
        );

        assert_eq!(
            wallet.total_reserved_balance().await.unwrap(),
            Amount::ZERO,
            "the swapped proofs are released, not stranded"
        );
        assert_eq!(
            wallet.total_balance().await.unwrap(),
            Amount::from(2048),
            "the free keyset charged nothing, so the whole input comes back spendable"
        );
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert!(
            quote.used_by_operation.is_none(),
            "a refused melt leaves the quote free to retry"
        );
    }

    /// Leave the operation claimed the way a confirm does before its swap.
    async fn claim_for_recovery(wallet: &Wallet, operation_id: &uuid::Uuid) -> WalletSaga {
        let mut claimed = wallet
            .localstore
            .get_saga(operation_id)
            .await
            .unwrap()
            .expect("the prepared melt persisted its saga");
        claimed.update_state(WalletSagaState::Melt(MeltSagaState::Confirming));
        assert!(wallet
            .localstore
            .update_saga(claimed.clone())
            .await
            .unwrap());
        claimed
    }

    /// A confirm claims the operation before its nested swap, so a second
    /// confirm has nothing to release. Without the claim it released the
    /// operation's proofs and deleted the saga under the swap in flight, and
    /// the outputs the mint then signed were left reserved with no saga to
    /// recover them.
    #[tokio::test]
    async fn melt_a_failing_confirm_leaves_a_swap_in_flight_alone() {
        let free = mint_signing_keyset(0);

        let db = create_test_db().await;
        db.update_proofs(
            vec![test_proof_info(free.id, 2048, test_mint_url())],
            vec![],
        )
        .await
        .unwrap();
        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![free.clone()]));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let prepared = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await
            .unwrap();
        assert_eq!(
            prepared.state_data.proofs_to_swap.len(),
            1,
            "the window to protect is the one a nested swap is in"
        );

        let operation_id = prepared.operation_id();
        let stale = wallet
            .localstore
            .get_saga(&operation_id)
            .await
            .unwrap()
            .expect("prepare persisted the saga");
        let second = MeltSaga::from_prepared(
            &wallet,
            operation_id,
            prepared.state_data.quote.clone(),
            prepared.state_data.proofs.clone(),
            prepared.state_data.proofs_to_swap.clone(),
            prepared.state_data.input_fee,
            prepared.state_data.input_fee_without_swap,
            stale,
        );

        mock_client.hold_swap();

        let winner = prepared.request_melt_with_options(MeltConfirmOptions::default());
        let loser = async {
            mock_client.swap_entered().await;
            let result = second
                .request_melt_with_options(MeltConfirmOptions::default())
                .await
                .map(|_| ());
            mock_client.release_swap();
            result
        };
        let (winner, loser) = tokio::join!(winner, loser);

        winner
            .map(|_| ())
            .expect("the confirm that claimed the operation still finishes");

        let err = loser.expect_err("the second confirm does not hold the operation");
        assert!(
            matches!(err, Error::ConcurrentUpdate),
            "expected ConcurrentUpdate, got: {err:?}"
        );

        let owned = db.get_reserved_proofs(&operation_id).await.unwrap();
        assert!(
            !owned.is_empty(),
            "the melt in flight still has to own its proofs"
        );
        assert!(
            owned.iter().all(|proof| proof.state == State::Pending),
            "the loser must not hand back proofs the winner is melting: {:?}",
            owned.iter().map(|proof| proof.state).collect::<Vec<_>>()
        );
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(
            quote.used_by_operation,
            Some(operation_id.to_string()),
            "the winner's quote reservation survives the loser's cleanup"
        );
        assert_eq!(
            wallet
                .localstore
                .get_saga(&operation_id)
                .await
                .unwrap()
                .expect("the saga survives for the winner and recovery to settle it")
                .state,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            "the loser must not roll the winner back or delete it"
        );
    }

    /// Cancel releases what the operation owns in storage rather than the
    /// caller's copy, so a cancel racing a confirm has to lose the operation or
    /// it hands back proofs the mint is being asked to melt.
    #[tokio::test]
    async fn melt_a_cancel_cannot_release_a_confirm_in_flight() {
        let free = mint_signing_keyset(0);

        let db = create_test_db().await;
        db.update_proofs(
            vec![test_proof_info(free.id, 2048, test_mint_url())],
            vec![],
        )
        .await
        .unwrap();
        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![free.clone()]));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let prepared = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await
            .unwrap();
        let operation_id = prepared.operation_id();

        mock_client.hold_swap();

        let confirming = prepared.request_melt_with_options(MeltConfirmOptions::default());
        let cancelling = async {
            mock_client.swap_entered().await;
            let result = wallet.cancel_prepared_melt(operation_id).await;
            mock_client.release_swap();
            result
        };
        let (confirming, cancelling) = tokio::join!(confirming, cancelling);

        confirming
            .map(|_| ())
            .expect("the confirm that claimed the operation still finishes");

        let err = cancelling.expect_err("a cancel cannot take an operation a confirm holds");
        assert!(
            matches!(err, Error::InvalidOperationState),
            "expected InvalidOperationState, got: {err:?}"
        );

        let owned = db.get_reserved_proofs(&operation_id).await.unwrap();
        assert!(
            owned.iter().all(|proof| proof.state == State::Pending),
            "the cancel must not hand back proofs the melt is about to spend: {:?}",
            owned.iter().map(|proof| proof.state).collect::<Vec<_>>()
        );
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(
            quote.used_by_operation,
            Some(operation_id.to_string()),
            "the quote stays with the melt in flight"
        );
    }

    /// A confirm that died leaves the saga claimed. Its inputs may be anywhere,
    /// so recovery releases them only on the mint's word that they are unspent.
    #[tokio::test]
    async fn melt_recovery_releases_a_claimed_melt_the_mint_never_took() {
        let free = mint_signing_keyset(0);

        let db = create_test_db().await;
        let input = test_proof_info(free.id, 2048, test_mint_url());
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![free.clone()]));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let prepared = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await
            .unwrap();
        let operation_id = prepared.operation_id();
        let claimed = claim_for_recovery(&wallet, &operation_id).await;

        mock_client.set_proof_state(input_y, State::Unspent);

        let finalized = wallet
            .resume_melt_saga(&claimed)
            .await
            .expect("recovery settles a claimed melt")
            .expect("the operation is rolled back rather than left pending");
        assert_eq!(finalized.state(), MeltQuoteState::Unpaid);

        assert_eq!(
            wallet.total_balance().await.unwrap(),
            Amount::from(2048),
            "an input the mint never took is spendable again"
        );
        assert!(
            wallet
                .localstore
                .get_saga(&operation_id)
                .await
                .unwrap()
                .is_none(),
            "the released saga is gone"
        );
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert!(
            quote.used_by_operation.is_none(),
            "the quote is free to retry"
        );
    }

    /// The nested swap can settle at the mint without its write landing. The
    /// inputs are still reserved to the melt then, and recovery that released
    /// them would show the wallet a balance the mint has already taken.
    #[tokio::test]
    async fn melt_recovery_keeps_what_the_mint_took_from_a_claimed_melt() {
        let free = mint_signing_keyset(0);

        let db = create_test_db().await;
        let input = test_proof_info(free.id, 2048, test_mint_url());
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();
        let quote = test_melt_quote();
        let quote_id = quote.id.clone();
        db.add_melt_quote(quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![free.clone()]));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let prepared = MeltSaga::new(&wallet)
            .prepare(&quote_id, HashMap::new())
            .await
            .unwrap();
        let operation_id = prepared.operation_id();
        let claimed = claim_for_recovery(&wallet, &operation_id).await;

        mock_client.set_proof_state(input_y, State::Spent);

        wallet
            .resume_melt_saga(&claimed)
            .await
            .expect("recovery settles a claimed melt")
            .expect("the operation is rolled back rather than left pending");

        assert_eq!(
            wallet.total_balance().await.unwrap(),
            Amount::ZERO,
            "what the mint spent must not come back as spendable"
        );
        assert_eq!(
            wallet.total_reserved_balance().await.unwrap(),
            Amount::ZERO,
            "and it must not stay reserved to a saga that is gone"
        );
        assert_eq!(
            wallet
                .localstore
                .get_proofs_by_ys(vec![input_y])
                .await
                .unwrap()
                .first()
                .expect("the input is still on record")
                .state,
            State::Spent,
            "the input is recorded as the mint reports it"
        );
    }
}
