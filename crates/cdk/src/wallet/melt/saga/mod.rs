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

use std::collections::{HashMap, HashSet};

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
use crate::nuts::{MeltRequest, PreMint, PreMintSecrets, Proofs, RestoreRequest, State};
use crate::util::unix_time;
use crate::wallet::blind_signature::{
    validate_mint_response_signatures, SignatureAmountValidation,
};
use crate::wallet::saga::{add_compensation, new_compensations, Compensations};
use crate::{ensure_cdk, Amount, Error, Wallet};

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
    premint_secrets: &PreMintSecrets,
    state: MeltQuoteState,
    payment_proof: Option<String>,
    change: Option<Vec<crate::nuts::BlindSignature>>,
    metadata: HashMap<String, String>,
    keyset_policy: KeysetLoadPolicy,
) -> Result<MeltSaga<'a, Finalized>, Error> {
    let active_keyset_id = wallet.active_keyset_with_policy(keyset_policy).await?.id;
    let active_keys = wallet
        .keyset_with_policy(active_keyset_id, keyset_policy)
        .await?
        .keys;

    // When finalizing a paid melt over a federated connector, status checks
    // strip change signatures if the connector no longer retains the original
    // blinded outputs (e.g. after a restart or connector rebuild). Recover any
    // signed change outputs via the output-bound `/v1/restore` endpoint using
    // the persisted `premint_secrets` before deleting the saga so change is
    // never silently burned.
    let (change_proofs, change_premints): (Option<Proofs>, Vec<&PreMint>) = match change {
        Some(change) => {
            let num_change_proof = change.len();

            let num_change_proof = match (
                premint_secrets.len() < num_change_proof,
                premint_secrets.secrets().len() < num_change_proof,
            ) {
                (true, _) | (_, true) => {
                    tracing::error!("Mismatch in change promises to change");
                    premint_secrets.len()
                }
                _ => num_change_proof,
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

            let proofs = construct_proofs(
                change,
                premint_secrets.rs()[..num_change_proof].to_vec(),
                premint_secrets.secrets()[..num_change_proof].to_vec(),
                &active_keys,
            )?;
            let matched_premints = premint_secrets.secrets[..num_change_proof].iter().collect();
            (Some(proofs), matched_premints)
        }
        None if state == MeltQuoteState::Paid
            && !premint_secrets.secrets.is_empty()
            && wallet.mint_connector().confirm_paid_melt_notification() =>
        {
            let restore_response = wallet
                .client
                .post_restore(RestoreRequest {
                    outputs: premint_secrets.blinded_messages(),
                })
                .await?;
            if restore_response.outputs.len() != restore_response.signatures.len() {
                return Err(Error::InvalidMintResponse(
                    "restore response output count does not match signature count".to_string(),
                ));
            }
            if restore_response.signatures.is_empty() {
                (None, Vec::new())
            } else {
                let mut seen = HashSet::with_capacity(restore_response.outputs.len());
                let mut matched_premints = Vec::with_capacity(restore_response.outputs.len());
                for output in &restore_response.outputs {
                    if !seen.insert(output.blinded_secret) {
                        return Err(Error::InvalidMintResponse(
                            "restore response contained duplicate change output".to_string(),
                        ));
                    }
                    let premint = premint_secrets
                        .secrets
                        .iter()
                        .find(|candidate| {
                            candidate.blinded_message.blinded_secret == output.blinded_secret
                        })
                        .ok_or_else(|| {
                            Error::InvalidMintResponse(
                                "restore response returned an unrequested change output"
                                    .to_string(),
                            )
                        })?;
                    matched_premints.push(premint);
                }

                validate_mint_response_signatures(
                    wallet,
                    &restore_response.signatures,
                    matched_premints.iter().map(|p| &p.blinded_message),
                    SignatureAmountValidation::AllowZeroAmountPlaceholder,
                )
                .await?;

                let rs = matched_premints.iter().map(|p| p.r.clone()).collect();
                let secrets = matched_premints.iter().map(|p| p.secret.clone()).collect();
                let proofs =
                    construct_proofs(restore_response.signatures, rs, secrets, &active_keys)?;
                (Some(proofs), matched_premints)
            }
        }
        None => (None, Vec::new()),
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

    let change_proof_infos = match change_proofs.clone() {
        Some(change_proofs) => change_proofs
            .into_iter()
            .zip(change_premints)
            .map(|(proof, premint)| {
                let proof_info = ProofInfo::new(
                    proof,
                    wallet.mint_url.clone(),
                    State::Unspent,
                    quote_info.unit.clone(),
                )?;
                Ok::<_, Error>(match premint.derivation_index {
                    Some(index) => proof_info.with_derivation_index(index),
                    None => proof_info,
                })
            })
            .collect::<Result<Vec<ProofInfo>, _>>()?,
        None => Vec::new(),
    };

    // Add new (change) proofs to the database
    wallet
        .localstore
        .update_proofs(change_proof_infos, vec![])
        .await?;

    // Mark input proofs as Spent instead of deleting them
    let spent_ys = final_proofs.ys()?;
    wallet
        .localstore
        .update_proofs_state(spent_ys, State::Spent)
        .await?;

    wallet
        .upsert_transaction(Transaction {
            mint_url: wallet.mint_url.clone(),
            direction: TransactionDirection::Outgoing,
            amount: quote_info.amount,
            fee,
            unit: wallet.unit.clone(),
            ys: final_proofs.ys()?,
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

    /// Initialize melt operation (common steps for prepare methods)
    async fn initialize_melt(&mut self, quote_id: &str) -> Result<MeltQuote, Error> {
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

        // Reserve the quote to prevent concurrent operations from using it
        self.wallet
            .localstore
            .reserve_melt_quote(quote_id, &self.state_data.operation_id)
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

        Ok(quote_info)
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
        tracing::info!(
            "Preparing melt for quote {} with operation {}",
            quote_id,
            self.state_data.operation_id
        );

        let quote_info = self.initialize_melt(quote_id).await?;

        let inputs_needed_amount = quote_info
            .amount
            .checked_add(quote_info.fee_reserve)
            .ok_or(Error::AmountOverflow)?;

        let keyset_policy = self.state_data.keyset_policy;

        let active_keyset_ids = self
            .wallet
            .keysets(keyset_policy)
            .await?
            .into_iter()
            .filter(|k| k.active.unwrap_or(false))
            .map(|k| k.id)
            .collect();
        let keyset_fees_and_amounts = self
            .wallet
            .get_keyset_fees_and_amounts_with_policy(keyset_policy)
            .await?;

        let available_proofs = self.wallet.get_unspent_proofs().await?;
        let derivation_indices = self.wallet.unspent_proof_derivation_indices().await?;

        let exact_input_proofs = Wallet::select_proofs_with_derivation_indices(
            inputs_needed_amount,
            available_proofs.clone(),
            &active_keyset_ids,
            &keyset_fees_and_amounts,
            true,
            &derivation_indices,
        )?;
        let proofs_total = exact_input_proofs.total_amount()?;

        if proofs_total == inputs_needed_amount {
            let proof_ys = exact_input_proofs.ys()?;
            let operation_id = self.state_data.operation_id;

            self.wallet
                .localstore
                .reserve_proofs(proof_ys.clone(), &operation_id)
                .await?;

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

            self.wallet.localstore.add_saga(saga.clone()).await?;

            add_compensation(
                &mut self.compensations,
                Box::new(RevertProofReservation {
                    localstore: self.wallet.localstore.clone(),
                    proof_ys,
                    saga_id: operation_id,
                }),
            )
            .await;

            let input_fee = self.wallet.get_proofs_fee(&exact_input_proofs).await?.total;

            return Ok(MeltSaga {
                wallet: self.wallet,
                compensations: self.compensations,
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

        let active_keyset_id = self
            .wallet
            .active_keyset_with_policy(keyset_policy)
            .await?
            .id;
        let fee_and_amounts = self
            .wallet
            .get_keyset_fees_and_amounts_by_id_with_policy(active_keyset_id, keyset_policy)
            .await?;

        let estimated_output_count = inputs_needed_amount.split(&fee_and_amounts)?.len();
        let estimated_melt_fee = self
            .wallet
            .get_keyset_count_fee_with_policy(
                &active_keyset_id,
                estimated_output_count as u64,
                keyset_policy,
            )
            .await?;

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
        let swap_fee = self.wallet.get_proofs_fee(&proofs_to_swap).await?.total;

        let proof_ys = proofs_to_swap.ys()?;
        let operation_id = self.state_data.operation_id;

        if !proof_ys.is_empty() {
            self.wallet
                .localstore
                .reserve_proofs(proof_ys.clone(), &operation_id)
                .await?;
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
                change_blinded_messages: None, // Will be set when melt is requested
            }),
        );

        self.wallet.localstore.add_saga(saga.clone()).await?;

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
            compensations: self.compensations,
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

        // Validate locked inputs before reserving the quote.
        let quote_info = self.initialize_melt(quote_id).await?;

        let metadata = options.metadata;

        let proofs_total = proofs.total_amount()?;
        let inputs_needed = quote_info
            .amount
            .checked_add(quote_info.fee_reserve)
            .ok_or(Error::AmountOverflow)?;
        if proofs_total < inputs_needed {
            return Err(Error::InsufficientFunds);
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

        self.wallet
            .localstore
            .update_proofs(proofs_info, vec![])
            .await?;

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

        self.wallet.localstore.add_saga(saga.clone()).await?;

        add_compensation(
            &mut self.compensations,
            Box::new(RevertProofReservation {
                localstore: self.wallet.localstore.clone(),
                proof_ys,
                saga_id: operation_id,
            }),
        )
        .await;

        let input_fee = self.wallet.get_proofs_fee(&proofs).await?.total;

        Ok(MeltSaga {
            wallet: self.wallet,
            compensations: self.compensations,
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
    /// # Compensation
    ///
    /// On failure, compensations revert proof states and release the quote.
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

        let keyset_policy = self.state_data.keyset_policy;
        let active_keyset_id = self
            .wallet
            .active_keyset_with_policy(keyset_policy)
            .await?
            .id;
        let mut final_proofs = self.state_data.proofs.clone();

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
                let target_swap_amount = quote_info
                    .amount
                    .checked_add(quote_info.fee_reserve)
                    .ok_or(Error::AmountOverflow)?
                    .checked_add(input_fee)
                    .ok_or(Error::AmountOverflow)?;

                tracing::debug!(
                    "Swapping {} proofs (total: {}) for target amount {}",
                    self.state_data.proofs_to_swap.len(),
                    self.state_data.proofs_to_swap.total_amount()?,
                    target_swap_amount
                );

                if let Some(swapped) = self
                    .wallet
                    .swap_no_reserve(
                        Some(target_swap_amount),
                        SplitTarget::None,
                        self.state_data.proofs_to_swap.clone(),
                        None,
                        false,
                        false,
                    )
                    .await?
                {
                    final_proofs.extend(swapped);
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
            // Insufficient funds - execute compensations
            self.compensate().await;
            return Err(Error::InsufficientFunds);
        }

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

        // Calculate change accounting for input fees
        let change_amount = proofs_total - quote_info.amount - actual_input_fee;

        let premint_secrets = if change_amount <= Amount::ZERO {
            PreMintSecrets::new(active_keyset_id)
        } else {
            let num_secrets =
                ((u64::from(change_amount) as f64).log2().ceil() as u64).max(1) as u32;

            let new_counter = self
                .wallet
                .localstore
                .increment_keyset_counter(&active_keyset_id, num_secrets)
                .await?;

            let count = new_counter - num_secrets;

            PreMintSecrets::from_seed_blank(
                active_keyset_id,
                count,
                &self.wallet.seed,
                change_amount,
            )?
        };

        // Get counter range for recovery
        let counter_end = self
            .wallet
            .localstore
            .increment_keyset_counter(&active_keyset_id, 0)
            .await?;
        let counter_start = counter_end.saturating_sub(premint_secrets.secrets.len() as u32);

        let change_blinded_messages = if change_amount > Amount::ZERO {
            Some(premint_secrets.blinded_messages())
        } else {
            None
        };

        let final_proof_ys = final_proofs.ys()?;

        // Update saga state to MeltRequested BEFORE making the melt call
        let mut saga = self.state_data.saga.clone();
        saga.update_state(WalletSagaState::Melt(MeltSagaState::MeltRequested));
        if let OperationData::Melt(ref mut data) = saga.data {
            data.counter_start = Some(counter_start);
            data.counter_end = Some(counter_end);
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

        Ok(MeltSaga {
            wallet: self.wallet,
            compensations: self.compensations,
            state_data: MeltRequested {
                operation_id,
                quote: quote_info,
                final_proofs,
                premint_secrets,
            },
        })
    }

    /// Execute compensations and cancel the melt.
    async fn compensate(self) {
        // Move compensations out of self to iterate while owning self
        let mut compensations = self.compensations;
        while let Some(action) = compensations.pop_front() {
            if let Err(e) = action.execute().await {
                tracing::warn!("Compensation {} failed: {}", action.name(), e);
            }
        }
    }

    /// Cancel the prepared melt and release reserved proofs.
    pub async fn cancel(self) -> Result<(), Error> {
        self.compensate().await;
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
            if self.state_data.premint_secrets.is_empty() {
                None
            } else {
                Some(self.state_data.premint_secrets.blinded_messages())
            },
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
                                &self.state_data.premint_secrets,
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
                    &self.state_data.premint_secrets,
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
            &self.state_data.premint_secrets,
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
        KeysetLoadPolicy, MeltPrepareOptions, OperationData, TransactionStatus,
    };
    use cdk_common::{MeltQuoteOnchainResponse, MeltQuoteResponse, MeltQuoteState, PaymentMethod};
    use uuid::Uuid;

    use super::{finalize_melt_common, MeltSaga, MeltSagaResult};
    use crate::nuts::{BlindSignature, PreMintSecrets};
    use crate::wallet::saga::new_compensations;
    use crate::wallet::test_utils::{
        create_test_db, create_test_wallet_with_mock, test_keyset_id, test_melt_quote,
        test_mint_url, test_proof_info, MockMintConnector,
    };
    use crate::wallet::MeltConfirmOptions;
    use crate::{Amount, Error};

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
            &premint_secrets,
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
            &premint_secrets,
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
            &PreMintSecrets::new(keyset_id),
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

    #[tokio::test]
    async fn test_finalize_melt_recovers_missing_change_via_restore_on_federated_connector() {
        use crate::nuts::{RestoreRequest, RestoreResponse};
        use crate::wallet::mint_connector::MintConnector;

        #[derive(Debug)]
        struct FederatedStatusWithoutChangeConnector {
            inner: Arc<MockMintConnector>,
        }

        #[async_trait::async_trait]
        impl MintConnector for FederatedStatusWithoutChangeConnector {
            fn confirm_paid_melt_notification(&self) -> bool {
                true
            }
            async fn resolve_dns_txt(&self, domain: &str) -> Result<Vec<String>, Error> {
                self.inner.resolve_dns_txt(domain).await
            }
            async fn fetch_lnurl_pay_request(
                &self,
                url: &str,
            ) -> Result<crate::wallet::LnurlPayResponse, Error> {
                self.inner.fetch_lnurl_pay_request(url).await
            }
            async fn fetch_lnurl_invoice(
                &self,
                url: &str,
            ) -> Result<crate::wallet::LnurlPayInvoiceResponse, Error> {
                self.inner.fetch_lnurl_invoice(url).await
            }
            async fn get_mint_info(&self) -> Result<cdk_common::MintInfo, Error> {
                self.inner.get_mint_info().await
            }
            async fn get_mint_keys(&self) -> Result<Vec<cdk_common::KeySet>, Error> {
                self.inner.get_mint_keys().await
            }
            async fn get_mint_keyset(
                &self,
                keyset_id: cdk_common::Id,
            ) -> Result<cdk_common::KeySet, Error> {
                self.inner.get_mint_keyset(keyset_id).await
            }
            async fn get_mint_keysets(&self) -> Result<cdk_common::KeysetResponse, Error> {
                self.inner.get_mint_keysets().await
            }
            async fn post_mint_quote(
                &self,
                request: cdk_common::MintQuoteRequest,
            ) -> Result<cdk_common::MintQuoteResponse<String>, Error> {
                self.inner.post_mint_quote(request).await
            }
            async fn get_mint_quote_status(
                &self,
                method: PaymentMethod,
                quote_id: &str,
            ) -> Result<cdk_common::MintQuoteResponse<String>, Error> {
                self.inner.get_mint_quote_status(method, quote_id).await
            }
            async fn post_mint(
                &self,
                method: &PaymentMethod,
                request: cdk_common::MintRequest<String>,
            ) -> Result<cdk_common::MintResponse, Error> {
                self.inner.post_mint(method, request).await
            }
            async fn post_batch_check_mint_quote_status(
                &self,
                method: &PaymentMethod,
                request: cdk_common::BatchCheckMintQuoteRequest<String>,
            ) -> Result<Vec<cdk_common::MintQuoteResponse<String>>, Error> {
                self.inner
                    .post_batch_check_mint_quote_status(method, request)
                    .await
            }
            async fn post_batch_mint(
                &self,
                method: &PaymentMethod,
                request: cdk_common::BatchMintRequest<String>,
            ) -> Result<cdk_common::MintResponse, Error> {
                self.inner.post_batch_mint(method, request).await
            }
            async fn post_melt_quote(
                &self,
                request: cdk_common::MeltQuoteRequest,
            ) -> Result<cdk_common::MeltQuoteCreateResponse<String>, Error> {
                self.inner.post_melt_quote(request).await
            }
            async fn get_melt_quote_status(
                &self,
                method: PaymentMethod,
                quote_id: &str,
            ) -> Result<MeltQuoteResponse<String>, Error> {
                self.inner.get_melt_quote_status(method, quote_id).await
            }
            async fn post_melt(
                &self,
                method: &PaymentMethod,
                request: cdk_common::MeltRequest<String>,
            ) -> Result<MeltQuoteResponse<String>, Error> {
                self.inner.post_melt(method, request).await
            }
            async fn post_swap(
                &self,
                swap_request: cdk_common::SwapRequest,
            ) -> Result<cdk_common::SwapResponse, Error> {
                self.inner.post_swap(swap_request).await
            }
            async fn post_check_state(
                &self,
                request: cdk_common::CheckStateRequest,
            ) -> Result<cdk_common::CheckStateResponse, Error> {
                self.inner.post_check_state(request).await
            }
            async fn post_restore(
                &self,
                request: RestoreRequest,
            ) -> Result<RestoreResponse, Error> {
                self.inner.post_restore(request).await
            }
            async fn get_auth_wallet(&self) -> Option<crate::wallet::AuthWallet> {
                self.inner.get_auth_wallet().await
            }
            async fn set_auth_wallet(&self, wallet: Option<crate::wallet::AuthWallet>) {
                self.inner.set_auth_wallet(wallet).await
            }
        }

        let db = create_test_db().await;
        let inner = Arc::new(MockMintConnector::new());
        inner.reset_default_mint_state();

        let keyset_id = test_keyset_id();
        let quote = test_melt_quote();
        let final_proofs = vec![test_proof_info(keyset_id, 1008, test_mint_url()).proof];
        let premint_secrets =
            PreMintSecrets::blank(keyset_id, Amount::from(8)).expect("blank premint secrets");
        let change_output = premint_secrets.blinded_messages()[0].clone();
        let change_sig = BlindSignature {
            amount: Amount::from(8),
            keyset_id,
            c: change_output.blinded_secret,
            dleq: None,
        };
        inner._set_restore_response(Ok(RestoreResponse {
            outputs: vec![change_output],
            signatures: vec![change_sig],
        }));

        let federated_connector = FederatedStatusWithoutChangeConnector { inner };
        let wallet = crate::wallet::WalletBuilder::new()
            .mint_url(test_mint_url())
            .unit(CurrencyUnit::Sat)
            .localstore(db.clone())
            .seed([42u8; 64])
            .client(federated_connector)
            .build()
            .expect("build federated test wallet");

        // Connector stripped change to None (e.g., connector rebuilt while melt was Pending).
        let finalized = finalize_melt_common(
            &wallet,
            new_compensations(),
            Uuid::new_v4(),
            &quote,
            &final_proofs,
            &premint_secrets,
            MeltQuoteState::Paid,
            Some("preimage-abc".to_string()),
            None,
            HashMap::new(),
            Default::default(),
        )
        .await
        .expect("finalize melt must recover change via restore");

        let recovered_change = finalized
            .into_change()
            .expect("change proofs must be recovered via /v1/restore when status stripped change");
        assert_eq!(recovered_change.len(), 1);
        assert_eq!(recovered_change[0].amount, Amount::from(8));
    }
}
