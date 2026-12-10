//! Send Saga - Type State Pattern Implementation
//!
//! This module implements the saga pattern for send operations using the typestate
//! pattern to enforce valid state transitions at compile-time.
//!
//! # State Flow
//!
//! ```text
//!                                  Normal Flow
//!                                  ===========
//!
//! [saga created] ──► ProofsReserved ──► Confirming ──► TokenCreated ──► [recipient claims] ──► [completed]
//!                                                           │
//!                                                           └──► [user revokes]
//!                                                                      │
//!                                                                      ├─ proofs already spent ──► [completed] + error
//!                                                                      │
//!                                                                      └─ proofs not spent
//!                                                                                │
//!                                                                                ▼
//!                                                                          RollingBack
//!                                                                                │
//!                                                                      ┌─────────┴─────────┐
//!                                                                      │                   │
//!                                                                 swap succeeds       swap fails
//!                                                                      │                   │
//!                                                                      ▼                   ▼
//!                                                                 [completed]        TokenCreated
//!                                                               (proofs reclaimed)   (revert, retry)
//!
//!
//!                                  Recovery Flow
//!                                  =============
//!
//! ProofsReserved ─────────────────────────────────────────► [compensated]
//!
//! Confirming
//!     ├─ inputs unspent ──────► [compensated]
//!     ├─ inputs spent ────────► [compensated] (inputs recorded spent, not released)
//!     └─ mint unreachable ────► [skipped]
//!
//! TokenCreated
//!     ├─ proofs spent ────────► [completed] (recipient claimed)
//!     ├─ proofs not spent ────► [completed] (saga deleted, token still valid)
//!     └─ mint unreachable ────► [skipped]
//!
//! RollingBack
//!     ├─ proofs spent ────────► [completed] (revoke swap succeeded)
//!     ├─ proofs not spent ────► TokenCreated (revert state, keep monitoring)
//!     └─ mint unreachable ────► [skipped]
//! ```
//!
//! # States
//!
//! | State | Description |
//! |-------|-------------|
//! | `ProofsReserved` | Proofs selected and reserved for sending, ready to create token |
//! | `Confirming` | A confirm owns the operation and is building the token, nested swap included |
//! | `TokenCreated` | Token created and ready to share, proofs marked as pending spent awaiting claim |
//! | `RollingBack` | Rollback in progress, reclaiming proofs via swap (transient state) |
//!
//! # Recovery Outcomes
//!
//! | Outcome | Description |
//! |---------|-------------|
//! | `[completed]` | Send finalized - either recipient claimed, or user successfully revoked |
//! | `[compensated]` | Send cancelled before token created, reserved proofs released |
//! | `[skipped]` | Recovery deferred (mint unreachable), will retry on next recovery |

use std::collections::HashMap;

use cdk_common::amount::{FeeAndAmounts, KeysetFeeAndAmounts};
use cdk_common::util::unix_time;
use cdk_common::wallet::{
    KeysetLoadPolicy, OperationData, P2PKLockedProofSendMode, SendOperationData, SendSagaState,
    Transaction, TransactionDirection, TransactionStatus, WalletSaga, WalletSagaState,
};
use cdk_common::Id;
use tracing::instrument;

use self::state::{Initial, Prepared, TokenCreated};
use super::{split_proofs_for_send, SendMemo, SendOptions};
use crate::amount::{Error as AmountError, SplitTarget};
use crate::fees::calculate_fee;
use crate::nuts::nut00::ProofsMethods;
use crate::nuts::nut11::{enforce_sig_flag, SigFlag};
use crate::nuts::{Proof, Proofs, State, Token};
use crate::wallet::keysets::active_keyset_ids;
use crate::wallet::saga::{
    add_compensation, new_compensations, Compensations, RevertProofReservation,
};
use crate::wallet::swap::SwapFailure;
use crate::wallet::util::merge_keyring_keys;
use crate::wallet::SendKind;
use crate::{Amount, Error, Wallet};

pub(crate) mod resume;
pub(crate) mod state;

fn verify_p2pk_proofs(proofs: &crate::nuts::Proofs) -> Result<(), Error> {
    for proof in proofs {
        if crate::wallet::util::is_p2pk_locked(proof) {
            proof.verify_p2pk()?;
        }
    }

    Ok(())
}

/// Filter a proof pool to retain only proofs that the wallet can sign and verify.
///
/// P2PK-locked proofs with no matching key (neither in `explicit_keys` nor the wallet keyring)
/// are removed. All other proofs (plain, HTLC) pass through unchanged.
async fn filter_signable_proofs(
    wallet: &Wallet,
    proofs: crate::nuts::Proofs,
    explicit_keys: &[crate::nuts::SecretKey],
) -> Result<crate::nuts::Proofs, Error> {
    let mut out = Vec::with_capacity(proofs.len());

    for proof in proofs {
        // Fast path: non-P2PK proofs are always included.
        if !crate::wallet::util::is_p2pk_locked(&proof) {
            out.push(proof);
            continue;
        }

        let mut signed = vec![proof.clone()];
        let keys = match merge_keyring_keys(wallet, &signed, explicit_keys).await {
            Ok(keys) => keys,
            Err(Error::NUT01(_)) => continue,
            Err(err) => return Err(err),
        };
        match crate::wallet::util::sign_proofs(&mut signed, &keys) {
            Ok(()) => {}
            Err(Error::NUT01(_)) => continue,
            Err(err) => return Err(err),
        }

        if verify_p2pk_proofs(&signed).is_ok() {
            out.push(proof);
        }
    }

    Ok(out)
}

struct SendSplitContext<'a> {
    send_amounts: &'a [Amount],
    amount: Amount,
    send_fee: Amount,
    keyset_fees: &'a HashMap<Id, u64>,
    force_swap: bool,
    is_exact_or_offline: bool,
}

struct InputFeeCoverageContext<'a> {
    amount: Amount,
    send_fee: Amount,
    active_keyset_ids: &'a Vec<Id>,
    keyset_fees: &'a KeysetFeeAndAmounts,
    send_amounts: &'a [Amount],
    force_swap: bool,
    is_exact_or_offline: bool,
    derivation_indices: &'a HashMap<Proof, u32>,
}

/// The keyset a send prices its denominations and its recipient fee against.
struct SplitBasis {
    id: Id,
    /// Why no keyset can sign outputs, when the basis is only a handover fallback.
    unsignable: Option<Error>,
}

fn ensure_selected_proofs_cover_input_fees(
    mut selected_proofs: Proofs,
    proof_pool: Proofs,
    context: InputFeeCoverageContext<'_>,
) -> Result<Proofs, Error> {
    let keyset_fee_map: HashMap<Id, u64> = context
        .keyset_fees
        .iter()
        .map(|(key, values)| (*key, values.fee()))
        .collect();
    let mut remaining_proofs: Proofs = proof_pool
        .into_iter()
        .filter(|proof| !selected_proofs.contains(proof))
        .collect();

    loop {
        let selected_net = selected_proofs_net_after_swap_fees(
            selected_proofs.clone(),
            SendSplitContext {
                send_amounts: context.send_amounts,
                amount: context.amount,
                send_fee: context.send_fee,
                keyset_fees: &keyset_fee_map,
                force_swap: context.force_swap,
                is_exact_or_offline: context.is_exact_or_offline,
            },
        )?;

        if selected_net >= context.amount + context.send_fee {
            return Ok(selected_proofs);
        }

        if remaining_proofs.is_empty() {
            return Err(Error::InsufficientFunds);
        }

        let shortfall = (context.amount + context.send_fee)
            .checked_sub(selected_net)
            .unwrap_or(Amount::ZERO);
        let additional = Wallet::select_proofs_with_derivation_indices(
            shortfall,
            remaining_proofs.clone(),
            context.active_keyset_ids,
            context.keyset_fees,
            false,
            context.derivation_indices,
        )?;

        if additional.is_empty() {
            return Err(Error::InsufficientFunds);
        }

        remaining_proofs.retain(|proof| !additional.contains(proof));
        selected_proofs.extend(additional);
    }
}

fn split_proofs_for_send_respecting_p2pk_locks(
    proofs: Proofs,
    p2pk_locked_proof_send_mode: P2PKLockedProofSendMode,
    context: SendSplitContext<'_>,
) -> Result<super::ProofSplitResult, Error> {
    // When the wallet holds P2PK-locked proofs and passthrough is not opted in, route them
    // through a swap so the token contains fresh, unlocked proofs. The signing key may come
    // from `SendOptions.p2pk_signing_keys` or be discovered automatically from the wallet
    // keyring at confirm time; we partition eagerly regardless so that the swap is set up
    // correctly even when only keyring keys will be used.
    //
    // Unlocked proofs bypass the swap entirely — they are already bearer.
    //
    // HTLC-locked proofs are intentionally excluded from this forced-swap path even though
    // they also carry a NUT-10 secret. Spending an HTLC requires a preimage that signing
    // keys alone cannot provide; routing HTLC proofs to a swap here would cause a mint
    // rejection. HTLC support in the send path (including a `htlc_preimages` field on
    // `SendOptions` and its own partition logic) is left for a follow-up PR.
    let has_p2pk_locked = proofs.iter().any(crate::wallet::util::is_p2pk_locked);
    if has_p2pk_locked && p2pk_locked_proof_send_mode == P2PKLockedProofSendMode::Swap {
        let (p2pk_locked, rest): (Proofs, Proofs) = proofs
            .into_iter()
            .partition(crate::wallet::util::is_p2pk_locked);
        let mut proofs_to_swap = p2pk_locked;
        let mut proofs_to_send = Proofs::new();

        if context.force_swap {
            proofs_to_swap.extend(rest);
        } else if context.is_exact_or_offline {
            proofs_to_send = rest;
        } else {
            let mut remaining_send_amounts: Vec<Amount> = context.send_amounts.to_vec();
            for proof in rest {
                if let Some(idx) = remaining_send_amounts
                    .iter()
                    .position(|a| a == &proof.amount)
                {
                    proofs_to_send.push(proof);
                    remaining_send_amounts.remove(idx);
                } else {
                    proofs_to_swap.push(proof);
                }
            }

            if !proofs_to_swap.is_empty() {
                let swap_output_needed = (context.amount + context.send_fee)
                    .checked_sub(proofs_to_send.total_amount()?)
                    .unwrap_or(Amount::ZERO);

                if swap_output_needed != Amount::ZERO {
                    loop {
                        let swap_input_fee =
                            calculate_fee(&proofs_to_swap.count_by_keyset(), context.keyset_fees)?
                                .total;
                        let swap_total = proofs_to_swap.total_amount()?;
                        let swap_can_produce = swap_total.checked_sub(swap_input_fee);

                        match swap_can_produce {
                            Some(can_produce) if can_produce >= swap_output_needed => {
                                break;
                            }
                            _ => {
                                if proofs_to_send.is_empty() {
                                    return Err(Error::InsufficientFunds);
                                }

                                proofs_to_send.sort_by_key(|a| a.amount);
                                let proof_to_move = proofs_to_send.remove(0);
                                proofs_to_swap.push(proof_to_move);
                            }
                        }
                    }
                }
            }
        }

        let swap_fee = calculate_fee(&proofs_to_swap.count_by_keyset(), context.keyset_fees)?.total;
        Ok(super::ProofSplitResult {
            proofs_to_send,
            proofs_to_swap,
            swap_fee,
        })
    } else {
        split_proofs_for_send(
            proofs,
            context.send_amounts,
            context.amount,
            context.send_fee,
            context.keyset_fees,
            context.force_swap,
            context.is_exact_or_offline,
        )
    }
}

fn selected_proofs_net_after_swap_fees(
    selected_proofs: Proofs,
    context: SendSplitContext<'_>,
) -> Result<Amount, Error> {
    let split = split_proofs_for_send_respecting_p2pk_locks(
        selected_proofs,
        P2PKLockedProofSendMode::Swap,
        context,
    )?;
    let direct_total = split.proofs_to_send.total_amount()?;
    let swap_total = split.proofs_to_swap.total_amount()?;
    let swap_net = swap_total
        .checked_sub(split.swap_fee)
        .unwrap_or(Amount::ZERO);

    Ok(direct_total + swap_net)
}

/// What a send's split and its fee are priced against.
struct SendPricing<'a> {
    amount: Amount,
    /// The swap signs its outputs on this keyset, so it prices that part of
    /// the token.
    swap_output_keyset: Id,
    fee_and_amounts: &'a FeeAndAmounts,
    keyset_fees: &'a HashMap<Id, u64>,
    opts: &'a SendOptions,
    force_swap: bool,
    swap_allowed: bool,
}

impl SendPricing<'_> {
    /// Split the proofs for a token worth `target = amount + send_fee`.
    ///
    /// The fee decides what the token must hold, so a send counts as exact
    /// against that total and not against the amount alone.
    fn split_for_send_fee(
        &self,
        proofs: Proofs,
        total: Amount,
        send_fee: Amount,
        target: Amount,
    ) -> Result<super::ProofSplitResult, Error> {
        let send_amounts = target.split(self.fee_and_amounts)?;
        let exact_proofs =
            total == target && self.opts.max_proofs.is_none_or(|max| proofs.len() <= max);
        let is_exact_or_offline =
            exact_proofs || self.opts.send_kind.is_offline() || self.opts.send_kind.has_tolerance();

        split_proofs_for_send_respecting_p2pk_locks(
            proofs,
            self.opts.p2pk_locked_proof_send_mode,
            SendSplitContext {
                send_amounts: &send_amounts,
                amount: self.amount,
                send_fee,
                keyset_fees: self.keyset_fees,
                force_swap: self.force_swap,
                is_exact_or_offline,
            },
        )
    }

    /// Price a candidate against the proofs the receiver will redeem.
    /// Insufficient funds and gaps in the denominations can rule out one
    /// candidate while a higher allowance still produces a valid token.
    fn price_candidate(
        &self,
        proofs: Proofs,
        total: Amount,
        send_fee: Amount,
    ) -> Result<Option<(Amount, super::ProofSplitResult)>, Error> {
        let target = self
            .amount
            .checked_add(send_fee)
            .ok_or(Error::AmountOverflow)?;
        let split = match self.split_for_send_fee(proofs, total, send_fee, target) {
            Ok(split) => split,
            Err(
                Error::InsufficientFunds | Error::AmountError(AmountError::CannotSplitAmount(..)),
            ) => return Ok(None),
            Err(err) => return Err(err),
        };
        let direct_total = split.proofs_to_send.total_amount()?;
        let swap_output = target.saturating_sub(direct_total);

        let swap_net = split
            .proofs_to_swap
            .total_amount()?
            .checked_sub(split.swap_fee);
        if !swap_net.is_some_and(|net| net >= swap_output) {
            return Ok(None);
        }

        let output_count = if swap_output == Amount::ZERO {
            0
        } else {
            match swap_output.split(self.fee_and_amounts) {
                Ok(outputs) => outputs.len(),
                Err(AmountError::CannotSplitAmount(..)) => return Ok(None),
                Err(err) => return Err(err.into()),
            }
        };
        let token_len = split
            .proofs_to_send
            .len()
            .checked_add(output_count)
            .ok_or(Error::AmountOverflow)?;
        if self.opts.max_proofs.is_some_and(|max| token_len > max) {
            return Ok(None);
        }

        let mut token_counts = split.proofs_to_send.count_by_keyset();
        if output_count > 0 {
            *token_counts.entry(self.swap_output_keyset).or_default() += output_count as u64;
        }

        if calculate_fee(&token_counts, self.keyset_fees)?.total > send_fee {
            return Ok(None);
        }

        let cost = send_fee
            .checked_add(split.swap_fee)
            .ok_or(Error::AmountOverflow)?;
        Ok(Some((cost, split)))
    }

    /// The largest fee any token built from `proofs` can cost to redeem.
    ///
    /// Bound each denomination in the order used by `Amount::split`. After
    /// taking all copies of a denomination, the remainder is smaller than
    /// that denomination. Gaps can therefore require several smaller outputs.
    fn redemption_fee_ceiling(&self, proofs: &Proofs, total: Amount) -> Result<Amount, Error> {
        let mut max_remainder = u64::from(total);
        let mut swap_outputs = 0u64;
        for &denomination in self.fee_and_amounts.amounts().iter().rev() {
            let copies = max_remainder.checked_div(denomination).ok_or_else(|| {
                AmountError::InvalidAmount("denominations must be greater than zero".to_owned())
            })?;
            swap_outputs = swap_outputs
                .checked_add(copies)
                .ok_or(Error::AmountOverflow)?;
            max_remainder = max_remainder.min(denomination - 1);
        }

        let mut token_counts = proofs.count_by_keyset();
        let swap_keyset_count = token_counts.entry(self.swap_output_keyset).or_default();
        *swap_keyset_count = swap_keyset_count
            .checked_add(swap_outputs)
            .ok_or(Error::AmountOverflow)?;

        Ok(calculate_fee(&token_counts, self.keyset_fees)?.total)
    }

    /// Split the proofs and price the fee the send covers for the receiver.
    ///
    /// Tries every fee from zero up and keeps the split that costs the sender
    /// the least, counting the fee the swap pays the mint beside the fee left
    /// for the receiver. Between splits of equal cost the lower send fee wins.
    /// A split that swaps is only a last resort when `swap_allowed` is false,
    /// so a send that can hand its proofs over never depends on a keyset that
    /// cannot sign. Reports [`Error::InsufficientFunds`] if no covering token
    /// can be built.
    fn split_covering_redemption_fee(
        &self,
        proofs: &[Proof],
    ) -> Result<(Amount, super::ProofSplitResult), Error> {
        // The split hands over the first proof it meets of each denomination,
        // and selection returns proofs in no fixed order. Putting the proof
        // that is cheapest to redeem first keeps the fee the same on every run.
        let mut proofs = proofs.to_vec();
        proofs.sort_by(|a, b| {
            let redemption_fee =
                |proof: &Proof| self.keyset_fees.get(&proof.keyset_id).copied().unwrap_or(0);
            b.amount
                .cmp(&a.amount)
                .then_with(|| redemption_fee(a).cmp(&redemption_fee(b)))
        });

        let total = proofs.total_amount()?;
        let Some(surplus) = total.checked_sub(self.amount) else {
            return Err(Error::InsufficientFunds);
        };
        let max_fee = self.redemption_fee_ceiling(&proofs, total)?.min(surplus);

        let mut best: Option<(Amount, Amount, super::ProofSplitResult)> = None;
        let mut blocked_swap: Option<(Amount, super::ProofSplitResult)> = None;

        for send_fee in (0..=u64::from(max_fee)).map(Amount::from) {
            // A split costs at least its send fee, so no later one is cheaper.
            if best.as_ref().is_some_and(|(cost, ..)| send_fee >= *cost) {
                break;
            }

            let Some((cost, split)) = self.price_candidate(proofs.clone(), total, send_fee)? else {
                continue;
            };
            if !self.swap_allowed && !split.proofs_to_swap.is_empty() {
                blocked_swap.get_or_insert((send_fee, split));
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|(best_cost, ..)| cost < *best_cost)
            {
                best = Some((cost, send_fee, split));
            }
        }

        if let Some((_, send_fee, split)) = best {
            return Ok((send_fee, split));
        }

        // With no keyset to sign a swap on, handing over every proof is the one
        // token left to try. Its fee is whatever the proofs hold beyond the
        // amount, which can lie past the ceiling. A send that can swap leaves
        // this to `prepare`, which selects again for a cheaper token.
        if !self.swap_allowed && surplus > max_fee {
            if let Some((_, split)) = self.price_candidate(proofs, total, surplus)? {
                if split.proofs_to_swap.is_empty() {
                    return Ok((surplus, split));
                }
            }
        }

        blocked_swap.ok_or(Error::InsufficientFunds)
    }

    fn split_for_options(
        &self,
        proofs: Proofs,
    ) -> Result<(Amount, super::ProofSplitResult), Error> {
        if self.opts.include_fee {
            self.split_covering_redemption_fee(&proofs)
        } else {
            let total = proofs.total_amount()?;
            let split = self.split_for_send_fee(proofs, total, Amount::ZERO, self.amount)?;
            Ok((Amount::ZERO, split))
        }
    }
}

/// Saga pattern implementation for send operations.
///
/// Uses the typestate pattern to enforce valid state transitions at compile-time.
/// Each state (Initial, Prepared, Confirmed) is a distinct type, and operations
/// are only available on the appropriate type.
pub(crate) struct SendSaga<'a, S> {
    /// Wallet reference
    pub(crate) wallet: &'a Wallet,
    /// Compensating actions in LIFO order (most recent first)
    pub(crate) compensations: Compensations,
    /// State-specific data
    pub(crate) state_data: S,
}

impl<'a> SendSaga<'a, Initial> {
    /// Create a new send saga in the Initial state.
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

    /// Override the keyset load policy for this saga.
    pub fn with_keyset_policy(mut self, policy: KeysetLoadPolicy) -> Self {
        self.state_data.keyset_policy = policy;
        self
    }

    /// Prepare the send operation by selecting and reserving proofs.
    ///
    /// Refreshes keysets (if online), selects and reserves proofs for the
    /// requested amount, and splits proofs between direct send and swap.
    ///
    /// Registers compensation to revert proof reservation on failure.
    #[instrument(skip_all)]
    pub async fn prepare(
        self,
        amount: Amount,
        opts: SendOptions,
    ) -> Result<SendSaga<'a, Prepared>, Error> {
        tracing::info!(
            "Preparing send for {} with operation {}",
            amount,
            self.state_data.operation_id
        );

        let keyset_policy = self.state_data.keyset_policy;

        let snapshot = self.wallet.load_keysets_with_active(keyset_policy).await?;
        let keyset_fees = snapshot.fees_and_amounts();
        let all_keysets = &snapshot.keysets;
        let signable_keyset = snapshot.active_keyset;

        let basis = match signable_keyset {
            Ok(keyset) => SplitBasis {
                id: keyset.id,
                unsignable: None,
            },
            Err(verdict) => {
                let fallback_id = all_keysets
                    .iter()
                    .filter(|k| !k.is_expired())
                    .min_by_key(|k| k.input_fee_ppk)
                    .ok_or(Error::ExpiredKeyset)?
                    .id;
                SplitBasis {
                    id: fallback_id,
                    unsignable: Some(verdict),
                }
            }
        };

        let active_keyset_ids = active_keyset_ids(all_keysets);

        let fee_and_amounts = keyset_fees
            .get(&basis.id)
            .cloned()
            .ok_or(Error::UnknownKeySet)?;
        // Input fees need keyset information, not cached public keys.
        let fee_metadata = snapshot.metadata;

        // Load metadata before locking; selection through reservation only needs
        // this snapshot and local storage, never a mint request.
        let _selection_guard = self.wallet.proof_selection_lock.lock().await;

        let (mut available_proofs, mut derivation_indices) = self
            .wallet
            .selectable_proofs(opts.conditions.clone().map(|c| vec![c]))
            .await?;

        // When passthrough is not opted in, exclude P2PK-locked proofs for which the wallet
        // holds no signing key (neither explicit nor in the keyring). Without a key, such proofs
        // cannot be signed before the swap and would cause a mint rejection at confirm time.
        // Excluding them here lets the selection algorithm work with only spendable proofs and
        // surfaces a clean InsufficientFunds error if nothing else is available.
        if opts.p2pk_locked_proof_send_mode == P2PKLockedProofSendMode::Swap {
            available_proofs =
                filter_signable_proofs(self.wallet, available_proofs, &opts.p2pk_signing_keys)
                    .await?;
            if opts.send_kind.is_offline() {
                available_proofs.retain(|proof| !crate::wallet::util::is_p2pk_locked(proof));
            }
        }

        let mut force_swap = false;
        let available_sum = available_proofs.total_amount()?;
        if available_sum < amount {
            if opts.conditions.is_none() || opts.send_kind.is_offline() {
                return Err(Error::InsufficientFunds);
            } else {
                tracing::debug!("Insufficient proofs matching conditions");
                force_swap = true;
                (available_proofs, derivation_indices) =
                    self.wallet.selectable_proofs(Some(vec![])).await?;

                if opts.p2pk_locked_proof_send_mode == P2PKLockedProofSendMode::Swap {
                    available_proofs = filter_signable_proofs(
                        self.wallet,
                        available_proofs,
                        &opts.p2pk_signing_keys,
                    )
                    .await?;
                }
            }
        }

        let send_amounts = if opts.include_fee {
            let send_split = amount.split_with_fee(&fee_and_amounts)?;
            let send_fee = fee_metadata
                .proofs_fee(&[(basis.id, send_split.len() as u64)].into_iter().collect())?;
            (send_split, send_fee.total)
        } else {
            (amount.split(&fee_and_amounts)?, Amount::ZERO)
        };

        let keyset_fee_map: HashMap<Id, u64> = keyset_fees
            .iter()
            .map(|(key, values)| (*key, values.fee()))
            .collect();
        let pricing = SendPricing {
            amount,
            swap_output_keyset: basis.id,
            fee_and_amounts: &fee_and_amounts,
            keyset_fees: &keyset_fee_map,
            opts: &opts,
            force_swap,
            swap_allowed: basis.unsignable.is_none(),
        };

        // Sends that hand over every selected proof do not widen selection.
        let prices_redemption =
            opts.include_fee && !opts.send_kind.is_offline() && !opts.send_kind.has_tolerance();
        let (send_fee, split_result) = if prices_redemption {
            // The estimate on the basis keyset can fall short of what the token
            // costs to redeem, so selection asks for more until the proofs it
            // returns can pay for a covering token or the wallet runs out.
            let mut selection_fee = send_amounts.1;
            loop {
                let selection_amount = amount
                    .checked_add(selection_fee)
                    .ok_or(Error::AmountOverflow)?;

                let selected_proofs = match Wallet::select_proofs_with_derivation_indices(
                    selection_amount,
                    available_proofs.clone(),
                    &active_keyset_ids,
                    &keyset_fees,
                    true,
                    &derivation_indices,
                ) {
                    Ok(selected_proofs) => selected_proofs,
                    // Selection nets its request after the fee of every proof it
                    // picks, which a token that hands some of them over never pays.
                    // When it finds too little, every proof is the last selection
                    // left to price.
                    Err(Error::InsufficientFunds) => available_proofs.clone(),
                    Err(err) => return Err(err),
                };

                let tried_all = selected_proofs.len() == available_proofs.len();
                match pricing.split_covering_redemption_fee(&selected_proofs) {
                    Ok(priced) => break priced,
                    Err(Error::InsufficientFunds) if !tried_all => {
                        let input_fee = fee_metadata
                            .proofs_fee(&selected_proofs.count_by_keyset())?
                            .total;
                        let selected_net =
                            selected_proofs.total_amount()?.saturating_sub(input_fee);
                        let past_selection = selected_net
                            .checked_add(Amount::ONE)
                            .ok_or(Error::AmountOverflow)?
                            .saturating_sub(amount);
                        let next_unit = selection_fee
                            .checked_add(Amount::ONE)
                            .ok_or(Error::AmountOverflow)?;
                        selection_fee = past_selection.max(next_unit);
                    }
                    Err(err) => return Err(err),
                }
            }
        } else {
            let may_swap_p2pk_locked = opts.p2pk_locked_proof_send_mode
                == P2PKLockedProofSendMode::Swap
                && available_proofs
                    .iter()
                    .any(crate::wallet::util::is_p2pk_locked);
            let proof_pool = may_swap_p2pk_locked.then(|| available_proofs.clone());
            let selection_amount = amount
                .checked_add(send_amounts.1)
                .ok_or(Error::AmountOverflow)?;
            let mut selected_proofs = Wallet::select_proofs_with_derivation_indices(
                selection_amount,
                available_proofs,
                &active_keyset_ids,
                &keyset_fees,
                opts.include_fee || force_swap,
                &derivation_indices,
            )?;

            let selection_send_fee = if opts.include_fee {
                fee_metadata
                    .proofs_fee(&selected_proofs.count_by_keyset())?
                    .total
            } else {
                Amount::ZERO
            };

            if let Some(proof_pool) = proof_pool {
                let is_exact_or_offline = selected_proofs.total_amount()?
                    == amount + selection_send_fee
                    || opts.send_kind.is_offline()
                    || opts.send_kind.has_tolerance();
                selected_proofs = ensure_selected_proofs_cover_input_fees(
                    selected_proofs,
                    proof_pool,
                    InputFeeCoverageContext {
                        amount,
                        send_fee: selection_send_fee,
                        active_keyset_ids: &active_keyset_ids,
                        keyset_fees: &keyset_fees,
                        send_amounts: &send_amounts.0,
                        force_swap,
                        is_exact_or_offline,
                        derivation_indices: &derivation_indices,
                    },
                )?;
            }

            let selected_total = selected_proofs.total_amount()?;
            if selected_total != amount + selection_send_fee {
                match opts.send_kind {
                    SendKind::OfflineExact => return Err(Error::InsufficientFunds),
                    SendKind::OfflineTolerance(tolerance)
                        if selected_total - amount > tolerance =>
                    {
                        return Err(Error::InsufficientFunds);
                    }
                    _ => {}
                }
            }

            pricing.split_for_options(selected_proofs)?
        };

        self.reserve_prepared(amount, opts, basis, send_fee, split_result)
            .await
    }

    /// Reserve the split proofs and persist the saga.
    ///
    /// Refuses a basis that no keyset can sign on only once the split shows the
    /// send swaps, since a pure handover needs no signable keyset, and refuses
    /// it before the proofs are reserved so nothing has to be compensated.
    async fn reserve_prepared(
        mut self,
        amount: Amount,
        opts: SendOptions,
        basis: SplitBasis,
        send_fee: Amount,
        split_result: super::ProofSplitResult,
    ) -> Result<SendSaga<'a, Prepared>, Error> {
        if !split_result.proofs_to_swap.is_empty() {
            if let Some(verdict) = basis.unsignable {
                return Err(verdict);
            }
        }

        let mut proof_ys = split_result.proofs_to_swap.ys()?;
        proof_ys.extend(split_result.proofs_to_send.ys()?);

        let memo_text = opts.memo.as_ref().map(|m| m.memo.clone());
        let saga = WalletSaga::new(
            self.state_data.operation_id,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            amount,
            self.wallet.mint_url.clone(),
            self.wallet.unit.clone(),
            OperationData::Send(SendOperationData {
                amount,
                memo: memo_text.clone(),
                counter_start: None,
                counter_end: None,
                token: None,
                proofs: None,
            }),
        );

        // Persist recovery information before a reservation can commit, even if
        // preparation is cancelled before the database acknowledges the write.
        self.wallet.localstore.add_saga(saga.clone()).await?;

        self.wallet
            .localstore
            .reserve_proofs(proof_ys.clone(), &self.state_data.operation_id)
            .await?;

        add_compensation(
            &mut self.compensations,
            Box::new(RevertProofReservation {
                localstore: self.wallet.localstore.clone(),
                proof_ys,
                saga_id: self.state_data.operation_id,
            }),
        )
        .await;

        Ok(SendSaga {
            wallet: self.wallet,
            compensations: self.compensations,
            state_data: Prepared {
                operation_id: self.state_data.operation_id,
                amount,
                options: opts,
                proofs_to_swap: split_result.proofs_to_swap,
                swap_fee: split_result.swap_fee,
                proofs_to_send: split_result.proofs_to_send,
                send_fee,
                saga,
            },
        })
    }
}

impl<'a> SendSaga<'a, Prepared> {
    /// Create a new send saga directly in the Prepared state.
    ///
    /// Used when reconstructing a saga from stored state for confirmation.
    #[allow(clippy::too_many_arguments)]
    pub fn from_prepared(
        wallet: &'a Wallet,
        operation_id: uuid::Uuid,
        amount: Amount,
        options: SendOptions,
        proofs_to_swap: Proofs,
        proofs_to_send: Proofs,
        swap_fee: Amount,
        send_fee: Amount,
        saga: WalletSaga,
    ) -> Result<Self, Error> {
        if saga.id != operation_id {
            return Err(Error::Custom(format!(
                "Saga id {} does not match operation id {}",
                saga.id, operation_id
            )));
        }

        if saga.state != WalletSagaState::Send(SendSagaState::ProofsReserved) {
            return Err(Error::Custom(format!(
                "Operation is not a prepared send, it is {}",
                saga.state.state_str()
            )));
        }

        Ok(Self {
            wallet,
            compensations: new_compensations(),
            state_data: Prepared {
                operation_id,
                amount,
                options,
                proofs_to_swap,
                proofs_to_send,
                swap_fee,
                send_fee,
                saga,
            },
        })
    }

    /// Get the operation ID
    pub fn operation_id(&self) -> uuid::Uuid {
        self.state_data.operation_id
    }

    /// Get the amount to be sent
    pub fn amount(&self) -> Amount {
        self.state_data.amount
    }

    /// Get the send options
    pub fn options(&self) -> &SendOptions {
        &self.state_data.options
    }

    /// Get the proofs that will be swapped
    pub fn proofs_to_swap(&self) -> &Proofs {
        self.state_data.proofs_to_swap.as_ref()
    }

    /// Get the swap fee
    pub fn swap_fee(&self) -> Amount {
        self.state_data.swap_fee
    }

    /// Get the proofs that will be sent directly
    pub fn proofs_to_send(&self) -> &Proofs {
        self.state_data.proofs_to_send.as_ref()
    }

    /// Get the send fee
    pub fn send_fee(&self) -> Amount {
        self.state_data.send_fee
    }

    /// Confirm the prepared send and create a token.
    ///
    /// Performs necessary swaps, marks proofs as pending spent, creates the
    /// token, and persists the saga in TokenCreated state.
    ///
    /// Claims the saga into `Confirming` before any of it. The nested swap
    /// leaves the parent untouched while it runs, so a second confirm reading
    /// a prepared send, or a cancel, would otherwise release the inputs under
    /// a swap the mint is already settling and strand its outputs with no saga
    /// to recover them.
    ///
    /// Sizes the swap on the fee quoted when the send was prepared. Whether a
    /// keyset rotation since then leaves the recipient short of the requested
    /// amount is not settled here, because the figure to check against is the
    /// net value of the token the swap actually builds rather than of the split
    /// this send was quoted.
    ///
    /// # Errors
    ///
    /// A failure releases the operation's proofs, the swap's outputs among
    /// them, unless the swap reported that the mint may hold the inputs, which
    /// only recovery can settle. A swap that failed before its request went out
    /// released nothing and so is released here, which is most of what can go
    /// wrong inside it. The release is best-effort because it only beats
    /// recovery to the same work.
    #[instrument(skip(self), err)]
    pub async fn confirm(
        self,
        memo: Option<SendMemo>,
    ) -> Result<(Token, SendSaga<'a, TokenCreated>), Error> {
        let operation_id = self.state_data.operation_id;
        let amount = self.state_data.amount;
        let options = self.state_data.options.clone();
        let mut proofs_to_swap = self.state_data.proofs_to_swap.clone();
        let proofs_to_send = self.state_data.proofs_to_send.clone();
        let swap_fee = self.state_data.swap_fee;
        let send_fee = self.state_data.send_fee;

        tracing::info!("Confirming prepared send for operation {}", operation_id);

        if !proofs_to_send.is_empty() {
            let expired = self.wallet.expired_keyset_ids().await?;
            if proofs_to_send
                .iter()
                .any(|proof| expired.contains(&proof.keyset_id))
            {
                self.cancel().await?;
                return Err(Error::ExpiredKeyset);
            }
        }

        let mut claimed = self.state_data.saga.clone();
        claimed.update_state(WalletSagaState::Send(SendSagaState::Confirming));
        if !self.wallet.localstore.update_saga(claimed.clone()).await? {
            return Err(Error::ConcurrentUpdate);
        }

        let mut swap_outcome_unknown = false;

        let logic_res = async {
            let mut final_proofs_to_send = proofs_to_send.clone();

            let mut counter_start = None;
            let mut counter_end = None;

            // When locked-proof passthrough is opted in, sign proofs that bypass the swap
            // before including them in the token. Signing is not optional: an unsigned
            // P2PK-locked proof in a token is unspendable by the recipient because they
            // do not hold the private key. Once signed, the proof becomes bearer — the
            // mint will accept it from anyone who presents it.
            //
            // SIG_ALL is incompatible with passthrough: the signature would need to commit
            // to the swap outputs, which do not exist at signing time. The recipient cannot
            // create valid outputs for a proof signed with SIG_ALL, so any attempt to redeem
            // it at the mint would fail. Reject early with a clear error rather than silently
            // producing an unspendable token.
            if options.p2pk_locked_proof_send_mode == P2PKLockedProofSendMode::SignAndSend {
                let sig_flag = enforce_sig_flag(final_proofs_to_send.clone()).sig_flag;
                if sig_flag == SigFlag::SigAll {
                    return Err(crate::nuts::nut11::Error::SigAllNotSupportedHere.into());
                }
                let keys = merge_keyring_keys(
                    self.wallet,
                    &final_proofs_to_send,
                    &options.p2pk_signing_keys,
                )
                .await?;
                if !keys.is_empty() {
                    crate::wallet::util::sign_proofs(&mut final_proofs_to_send, &keys)?;
                }
                verify_p2pk_proofs(&final_proofs_to_send)?;
            }

            if !proofs_to_swap.is_empty() {
                if options.send_kind.is_offline() {
                    return Err(Error::InsufficientFunds);
                }

                let keyset_id = self.wallet.active_keyset().await?.id;

                let swap_amount = (amount + send_fee)
                    .checked_sub(final_proofs_to_send.total_amount()?)
                    .unwrap_or(Amount::ZERO);

                let swap_inputs_total = proofs_to_swap.total_amount()?;
                let swap_cost = swap_amount
                    .checked_add(self.wallet.get_proofs_fee(&proofs_to_swap).await?.total)
                    .ok_or(Error::AmountOverflow)?;
                if swap_cost > swap_inputs_total {
                    tracing::warn!(
                        "Keyset {} prices this send at {}, past the {} reserved to swap",
                        keyset_id,
                        swap_cost,
                        swap_inputs_total
                    );
                    return Err(Error::InsufficientFunds);
                }

                tracing::debug!("Swapping proofs; swap_amount={:?}", swap_amount);

                let keys =
                    merge_keyring_keys(self.wallet, &proofs_to_swap, &options.p2pk_signing_keys)
                        .await?;
                if !keys.is_empty() {
                    crate::wallet::util::sign_proofs(&mut proofs_to_swap, &keys)?;
                }

                // Capture counter start before swap
                counter_start = Some(
                    self.wallet
                        .localstore
                        .increment_keyset_counter(&keyset_id, 0)
                        .await?,
                );

                let swapped = self
                    .wallet
                    .swap_no_reserve(
                        Some(swap_amount),
                        SplitTarget::None,
                        proofs_to_swap,
                        options.conditions.clone(),
                        false,
                        options.use_p2bk,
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
                    final_proofs_to_send.extend(swapped_proofs);
                }

                // Capture counter end after swap
                counter_end = Some(
                    self.wallet
                        .localstore
                        .increment_keyset_counter(&keyset_id, 0)
                        .await?,
                );
            }

            if amount > final_proofs_to_send.total_amount()? {
                return Err(Error::InsufficientFunds);
            }

            let sent_ys = final_proofs_to_send.ys()?;
            self.wallet
                .localstore
                .update_proofs_state(sent_ys.clone(), State::PendingSpent)
                .await?;

            let send_memo = options.memo.clone().or(memo);
            let token_memo =
                send_memo.and_then(|m| if m.include_memo { Some(m.memo) } else { None });

            self.wallet
                .localstore
                .add_transaction(Transaction {
                    mint_url: self.wallet.mint_url.clone(),
                    direction: TransactionDirection::Outgoing,
                    amount,
                    fee: swap_fee + send_fee,
                    unit: self.wallet.unit.clone(),
                    ys: sent_ys,
                    timestamp: unix_time(),
                    memo: token_memo.clone(),
                    metadata: options.metadata.clone(),
                    quote_id: None,
                    payment_request: None,
                    payment_proof: None,
                    payment_method: None,
                    saga_id: Some(operation_id),
                    status: TransactionStatus::Pending,
                })
                .await?;

            let token = Token::new(
                self.wallet.mint_url.clone(),
                final_proofs_to_send.clone(),
                token_memo,
                self.wallet.unit.clone(),
            );

            let mut saga = claimed.clone();
            saga.data = OperationData::Send(SendOperationData {
                amount,
                memo: options.memo.as_ref().map(|m| m.memo.clone()),
                counter_start,
                counter_end,
                token: Some(token.to_string()),
                proofs: Some(final_proofs_to_send.clone()),
            });
            saga.update_state(WalletSagaState::Send(SendSagaState::TokenCreated));

            if !self.wallet.localstore.update_saga(saga.clone()).await? {
                return Err(Error::ConcurrentUpdate);
            }

            Ok((token, final_proofs_to_send, saga))
        }
        .await;

        match logic_res {
            Ok((token, final_proofs_to_send, saga)) => {
                let send_saga = SendSaga {
                    wallet: self.wallet,
                    compensations: self.compensations,
                    state_data: TokenCreated {
                        operation_id,
                        proofs: final_proofs_to_send,
                        saga,
                    },
                };

                Ok((token, send_saga))
            }
            Err(e) => {
                if swap_outcome_unknown {
                    tracing::warn!(
                        "Send saga {} failed with the swap outcome unknown: {}. Leaving its proofs to recovery.",
                        operation_id,
                        e
                    );
                } else {
                    tracing::warn!(
                        "Send saga {} confirmation failed: {}. Releasing its proofs.",
                        operation_id,
                        e
                    );
                    match self
                        .wallet
                        .claim_and_compensate_send(&operation_id, &[SendSagaState::Confirming])
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => tracing::warn!(
                            "Send saga {} failed with {} but another task holds it. Leaving its proofs to recovery.",
                            operation_id,
                            e
                        ),
                        Err(cleanup) => tracing::warn!(
                            "Failed to release send saga {}: {}",
                            operation_id,
                            cleanup
                        ),
                    }
                }
                Err(e)
            }
        }
    }

    /// Cancel the prepared send and release reserved proofs.
    ///
    /// Claims the saga first, so a cancel racing a confirm that already holds
    /// it releases nothing and says so instead of taking proofs out from under
    /// a swap in flight.
    #[instrument(skip(self))]
    pub async fn cancel(self) -> Result<(), Error> {
        let operation_id = self.state_data.operation_id;
        tracing::info!("Cancelling prepared send for operation {}", operation_id);

        if !self
            .wallet
            .claim_and_compensate_send(&operation_id, &[SendSagaState::ProofsReserved])
            .await?
        {
            return Err(Error::ConcurrentUpdate);
        }

        Ok(())
    }
}

impl<'a> SendSaga<'a, TokenCreated> {
    /// Revoke the sent token if not yet claimed by recipient.
    ///
    /// Swaps proofs back to the wallet. On success, the saga is completed.
    pub async fn revoke(self) -> Result<Amount, Error> {
        tracing::info!("Revoking send operation {}", self.state_data.operation_id);

        // Check with mint if proofs are still unspent. Skip local check to force mint validation.
        let states = self
            .wallet
            .check_proofs_spent(self.state_data.proofs.clone())
            .await?;

        if states.iter().any(|s| s.state == State::Spent) {
            // Already spent by recipient
            tracing::info!("Cannot revoke: token already claimed by recipient");
            // We should finalize the saga as "Spent"
            self.finalize(TransactionStatus::Completed).await?;
            return Err(Error::Custom("Token already claimed".to_string()));
        }

        // Lock saga in RollingBack state to prevent proof watcher from treating swap as recipient claim
        let operation_id = self.state_data.operation_id;
        let mut saga = self.state_data.saga.clone();
        saga.update_state(WalletSagaState::Send(SendSagaState::RollingBack));
        if let OperationData::Send(ref mut data) = saga.data {
            data.proofs = Some(self.state_data.proofs.clone());
        }

        if !self.wallet.localstore.update_saga(saga).await? {
            return Err(Error::ConcurrentUpdate);
        }

        // Swap proofs back to wallet with fresh secrets
        let swap_result = self
            .wallet
            .swap_no_reserve(
                None, // Swap all
                SplitTarget::default(),
                self.state_data.proofs.clone(),
                None,
                false,
                false,
                operation_id,
            )
            .await
            .map_err(SwapFailure::into_error);

        match swap_result {
            Ok(swapped_proofs) => {
                let amount_recovered = match swapped_proofs {
                    Some(proofs) => proofs.total_amount()?,
                    None => {
                        // All proofs kept (refreshed). Recovered amount is input minus fees.
                        let input_amount = self.state_data.proofs.total_amount()?;
                        let fee = self
                            .wallet
                            .get_proofs_fee(&self.state_data.proofs)
                            .await?
                            .total;
                        input_amount.checked_sub(fee).unwrap_or(Amount::ZERO)
                    }
                };

                self.finalize(TransactionStatus::Failed).await?;

                Ok(amount_recovered)
            }
            Err(e) => {
                tracing::error!("Revoke swap failed: {}. Reverting lock.", e);

                // Revert state to TokenCreated and mark proofs as PendingSpent to resume monitoring.
                // Fetch fresh saga from DB since earlier update succeeded.
                let current_saga = self
                    .wallet
                    .localstore
                    .get_saga(&operation_id)
                    .await?
                    .ok_or(Error::Custom("Saga not found during revert".to_string()))?;

                let mut revert_saga = current_saga;
                revert_saga.update_state(WalletSagaState::Send(SendSagaState::TokenCreated));

                self.wallet.localstore.update_saga(revert_saga).await?;

                self.wallet
                    .localstore
                    .update_proofs_state(self.state_data.proofs.ys()?, State::PendingSpent)
                    .await?;

                Err(e)
            }
        }
    }

    /// Check the status of the sent token.
    ///
    /// Finalizes and removes the saga if the token has been claimed.
    /// Returns true if claimed, false if still pending.
    pub async fn check_status(self) -> Result<bool, Error> {
        let states = self
            .wallet
            .check_proofs_spent(self.state_data.proofs.clone())
            .await?;

        let all_spent = states.iter().all(|s| s.state == State::Spent);

        if all_spent {
            tracing::info!(
                "Token for operation {} has been claimed",
                self.state_data.operation_id
            );
            self.finalize(TransactionStatus::Completed).await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Finalize the saga (delete from DB)
    async fn finalize(self, status: TransactionStatus) -> Result<(), Error> {
        self.wallet
            .update_transaction_status_by_saga_id(self.state_data.operation_id, status)
            .await?;

        if let Err(e) = self
            .wallet
            .localstore
            .delete_saga(&self.state_data.operation_id)
            .await
        {
            tracing::warn!(
                "Failed to delete completed send saga {}: {}",
                self.state_data.operation_id,
                e
            );
        }
        Ok(())
    }
}

impl std::fmt::Debug for SendSaga<'_, Prepared> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendSaga<Prepared>")
            .field("operation_id", &self.state_data.operation_id)
            .field("amount", &self.state_data.amount)
            .field("options", &self.state_data.options)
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
            .field(
                "proofs_to_send",
                &self
                    .state_data
                    .proofs_to_send
                    .iter()
                    .map(|p| p.amount)
                    .collect::<Vec<_>>(),
            )
            .field("send_fee", &self.state_data.send_fee)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use cdk_common::amount::{FeeAndAmounts, KeysetFeeAndAmounts};
    use cdk_common::database::{Error as DatabaseError, WalletDatabase};
    use cdk_common::nuts::State;
    use cdk_common::wallet::{
        KeysetLoadPolicy, OperationData, ProofInfo, SendKind, SendOperationData, SendSagaState,
        TransactionStatus, WalletSaga, WalletSagaState,
    };
    use cdk_common::{CurrencyUnit, ProofsMethods};

    use super::{
        calculate_fee, ensure_selected_proofs_cover_input_fees, InputFeeCoverageContext,
        SendPricing, SendSaga, SplitBasis, Wallet,
    };
    use crate::nuts::{Id, Proof, Proofs, SecretKey, SpendingConditions};
    use crate::wallet::faulty_database::FaultyDatabase;
    use crate::wallet::recovery::RecoveryAction;
    use crate::wallet::send::SendOptions;
    use crate::wallet::test_utils::{
        create_test_db, create_test_wallet_with_mock, make_expired_keyset, make_inactive_keyset,
        mint_signing_keyset, test_keyset, test_keyset_id, test_keyset_with_fee, test_mint_url,
        test_proof, test_proof_info, MockMintConnector,
    };
    use crate::{Amount, Error};

    #[tokio::test]
    async fn test_send_saga_new_uses_uuid_v7_operation_id() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        let saga = SendSaga::new(&wallet);

        assert_eq!(
            saga.state_data.operation_id.get_version(),
            Some(uuid::Version::SortRand)
        );
    }

    fn fee_and_amounts(fee_ppk: u64) -> FeeAndAmounts {
        (fee_ppk, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into()
    }

    /// Leave the operation claimed the way a confirm does before its swap.
    async fn claim_for_recovery(wallet: &Wallet, operation_id: &uuid::Uuid) -> WalletSaga {
        let mut claimed = wallet
            .localstore
            .get_saga(operation_id)
            .await
            .unwrap()
            .expect("the prepared send persisted its saga");
        claimed.update_state(WalletSagaState::Send(SendSagaState::Confirming));
        assert!(wallet
            .localstore
            .update_saga(claimed.clone())
            .await
            .unwrap());
        claimed
    }

    fn keyset_fees_with_ppk(fee_ppk: u64) -> KeysetFeeAndAmounts {
        let mut fees = KeysetFeeAndAmounts::new();
        fees.insert(test_keyset_id(), fee_and_amounts(fee_ppk));
        fees
    }

    fn test_p2pk_proof(keyset_id: crate::nuts::Id, amount: u64) -> Proof {
        let secret_key = SecretKey::generate();
        let spending_conditions = SpendingConditions::new_p2pk(secret_key.public_key(), None);
        let nut10_secret: crate::nuts::nut10::Secret = spending_conditions.try_into().unwrap();
        let secret: crate::secret::Secret = nut10_secret.try_into().unwrap();
        let mut proof = test_proof(keyset_id, amount);
        proof.secret = secret;
        proof
    }

    #[tokio::test]
    async fn test_prepare_send_reserves_proofs_for_operation() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 100, mint_url);
        let proof_y = proof_info.y;

        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let saga = SendSaga::new(&wallet);
        let prepared = saga
            .prepare(Amount::from(100), SendOptions::default())
            .await
            .unwrap();

        let reserved = db
            .get_reserved_proofs(&prepared.operation_id())
            .await
            .unwrap();
        assert_eq!(reserved.len(), 1);
        assert_eq!(reserved[0].y, proof_y);
        assert_eq!(reserved[0].state, State::Reserved);

        let stored_proofs = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored_proofs.len(), 1);
        assert_eq!(stored_proofs[0].state, State::Reserved);
        assert_eq!(
            stored_proofs[0].used_by_operation,
            Some(prepared.operation_id())
        );
    }

    #[tokio::test]
    async fn test_internal_prepare_reserves_only_split_proofs_for_operation() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();

        let unused_proof = test_proof(keyset_id, 4);
        let send_8_proof = test_proof(keyset_id, 8);
        let send_2_proof = test_proof(keyset_id, 2);

        let unused_info = ProofInfo::new(
            unused_proof.clone(),
            mint_url.clone(),
            State::Unspent,
            CurrencyUnit::Sat,
        )
        .unwrap();
        let send_8_info = ProofInfo::new(
            send_8_proof.clone(),
            mint_url.clone(),
            State::Unspent,
            CurrencyUnit::Sat,
        )
        .unwrap();
        let send_2_info = ProofInfo::new(
            send_2_proof.clone(),
            mint_url,
            State::Unspent,
            CurrencyUnit::Sat,
        )
        .unwrap();
        let unused_y = unused_info.y;
        let send_8_y = send_8_info.y;
        let send_2_y = send_2_info.y;

        db.update_proofs(vec![unused_info, send_8_info, send_2_info], vec![])
            .await
            .unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let basis = SplitBasis {
            id: wallet.active_keyset().await.unwrap().id,
            unsignable: None,
        };
        let keyset_fees_and_amounts = wallet.get_keyset_fees_and_amounts().await.unwrap();
        let fee_and_amounts = keyset_fees_and_amounts.get(&basis.id).unwrap();
        let keyset_fees: HashMap<Id, u64> = keyset_fees_and_amounts
            .iter()
            .map(|(key, values)| (*key, values.fee()))
            .collect();
        let amount = Amount::from(10);
        let opts = SendOptions::default();
        let pricing = SendPricing {
            amount,
            swap_output_keyset: basis.id,
            fee_and_amounts,
            keyset_fees: &keyset_fees,
            opts: &opts,
            force_swap: false,
            swap_allowed: true,
        };
        let (send_fee, split_result) = pricing
            .split_for_options(vec![unused_proof, send_8_proof, send_2_proof])
            .unwrap();
        let prepared = SendSaga::new(&wallet)
            .reserve_prepared(amount, opts, basis, send_fee, split_result)
            .await
            .unwrap();

        let reserved = db
            .get_reserved_proofs(&prepared.operation_id())
            .await
            .unwrap();
        let mut reserved_amounts = reserved
            .iter()
            .map(|proof| proof.proof.amount)
            .collect::<Vec<_>>();
        reserved_amounts.sort();
        assert_eq!(reserved_amounts, vec![Amount::from(2), Amount::from(8)]);

        let stored_proofs = db
            .get_proofs_by_ys(vec![unused_y, send_8_y, send_2_y])
            .await
            .unwrap();
        assert_eq!(stored_proofs.len(), 3);

        for stored in stored_proofs {
            match stored.proof.amount {
                amount if amount == Amount::from(4) => {
                    assert_eq!(stored.state, State::Unspent);
                    assert_eq!(stored.used_by_operation, None);
                }
                amount if amount == Amount::from(8) || amount == Amount::from(2) => {
                    assert_eq!(stored.state, State::Reserved);
                    assert_eq!(stored.used_by_operation, Some(prepared.operation_id()));
                }
                amount => panic!("unexpected proof amount: {amount}"),
            }
        }
    }

    #[tokio::test]
    async fn test_cancel_send_rejects_token_created_saga() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();

        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());
        let proof_y = proof_info.y;
        let proof = proof_info.proof.clone();
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();
        db.update_proofs_state(vec![proof_y], State::PendingSpent)
            .await
            .unwrap();

        let saga_record = WalletSaga::new(
            saga_id,
            WalletSagaState::Send(SendSagaState::TokenCreated),
            Amount::from(100),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(100),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: Some("cashuA...".to_string()),
                proofs: Some(vec![proof.clone()]),
            }),
        );
        db.add_saga(saga_record).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let err = wallet
            .cancel_send(saga_id)
            .await
            .expect_err("cancel_send must reject a token-created send saga");

        assert!(matches!(err, Error::InvalidOperationState));

        let after = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].state, State::PendingSpent);
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
    }

    /// A cancel now reads the operation out of storage, so an id storage does
    /// not know is the same refusal as one in the wrong state.
    #[tokio::test]
    async fn test_cancel_send_rejects_an_unknown_operation() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        let err = wallet
            .cancel_send(uuid::Uuid::new_v4())
            .await
            .expect_err("cancel_send has nothing to release for an unknown operation");

        assert!(matches!(err, Error::InvalidOperationState));
    }

    #[tokio::test]
    async fn test_offline_confirm_rejects_prepared_swap_inputs() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let operation_id = uuid::Uuid::new_v4();
        let proof = test_proof(keyset_id, 8);

        let saga_record = WalletSaga::new(
            operation_id,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            Amount::from(8),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(8),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: None,
                proofs: None,
            }),
        );
        db.add_saga(saga_record.clone()).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db, mock_client).await;
        let saga = SendSaga::from_prepared(
            &wallet,
            operation_id,
            Amount::from(8),
            SendOptions {
                send_kind: SendKind::OfflineExact,
                ..Default::default()
            },
            vec![proof],
            vec![],
            Amount::ZERO,
            Amount::ZERO,
            saga_record,
        )
        .unwrap();

        let err = match saga.confirm(None).await {
            Ok(_) => panic!("offline confirm must reject swap inputs before contacting mint"),
            Err(err) => err,
        };

        assert!(matches!(err, crate::Error::InsufficientFunds));
    }

    #[tokio::test]
    async fn test_offline_send_excludes_locked_proofs_without_passthrough() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof = test_p2pk_proof(keyset_id, 8);
        let proof_info =
            ProofInfo::new(proof, mint_url, State::Unspent, CurrencyUnit::Sat).unwrap();

        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();

        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        // Prime the keyset cache — offline sends use CacheOnly and require
        // keysets to already be cached.
        wallet
            .keysets(cdk_common::wallet::KeysetLoadPolicy::Refresh)
            .await
            .unwrap();

        let saga = SendSaga::new(&wallet).with_keyset_policy(KeysetLoadPolicy::CacheOnly);
        let err = saga
            .prepare(
                Amount::from(8),
                SendOptions {
                    send_kind: SendKind::OfflineExact,
                    ..Default::default()
                },
            )
            .await
            .expect_err("offline send must not prepare a locked-proof swap by default");

        assert!(matches!(err, crate::Error::InsufficientFunds));
    }

    /// Offline send with an empty keyset cache must fail because it uses
    /// CacheOnly and never contacts the network.
    #[tokio::test]
    async fn test_offline_send_fails_without_cached_keysets() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();

        let proof_info = test_proof_info(keyset_id, 64, mint_url);
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        // Do NOT prime the cache — offline send should fail with UnknownKeySet
        // because CacheOnly has nothing to return.
        let saga = SendSaga::new(&wallet).with_keyset_policy(KeysetLoadPolicy::CacheOnly);
        let err = saga
            .prepare(
                Amount::from(64),
                SendOptions {
                    send_kind: SendKind::OfflineExact,
                    ..Default::default()
                },
            )
            .await
            .expect_err("offline send without cached keysets should fail");

        assert!(
            matches!(err, crate::Error::UnknownKeySet),
            "expected UnknownKeySet, got: {err:?}"
        );
    }

    /// Offline send with a primed keyset cache succeeds without network access.
    #[tokio::test]
    async fn test_offline_send_succeeds_with_cached_keysets() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();

        let proof_info = test_proof_info(keyset_id, 64, mint_url);
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        // Prime the cache so CacheOnly can serve keyset data
        wallet
            .keysets(cdk_common::wallet::KeysetLoadPolicy::Refresh)
            .await
            .unwrap();

        let saga = SendSaga::new(&wallet).with_keyset_policy(KeysetLoadPolicy::CacheOnly);
        let prepared = saga
            .prepare(
                Amount::from(64),
                SendOptions {
                    send_kind: SendKind::OfflineExact,
                    ..Default::default()
                },
            )
            .await;

        assert!(
            prepared.is_ok(),
            "offline send with cached keysets should succeed"
        );
    }

    /// Online send loads keysets from network when cache is empty.
    #[tokio::test]
    async fn test_online_send_loads_keysets_from_network() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();

        let proof_info = test_proof_info(keyset_id, 64, mint_url);
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_post_swap_response(Ok(cdk_common::SwapResponse { signatures: vec![] }));
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        // Do NOT prime the cache — online send should fetch from the mock
        let saga = SendSaga::new(&wallet);
        let prepared = saga
            .prepare(
                Amount::from(64),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    ..Default::default()
                },
            )
            .await;

        assert!(
            prepared.is_ok(),
            "online send should succeed by fetching keysets from network"
        );
    }

    #[test]
    fn test_ensure_selected_proofs_cover_input_fees_adds_remaining_proofs() {
        let keyset_id = test_keyset_id();
        let selected_proofs = vec![
            test_proof(keyset_id, 32),
            test_proof(keyset_id, 16),
            test_proof(keyset_id, 8),
            test_proof(keyset_id, 4),
            test_proof(keyset_id, 2),
            test_proof(keyset_id, 1),
        ];
        let mut proof_pool = selected_proofs.clone();
        proof_pool.push(test_proof(keyset_id, 8));
        let active_keyset_ids = vec![keyset_id];
        let keyset_fees = keyset_fees_with_ppk(1000);
        let send_amounts = vec![Amount::from(63)];

        let selected = ensure_selected_proofs_cover_input_fees(
            selected_proofs,
            proof_pool,
            InputFeeCoverageContext {
                amount: Amount::from(63),
                send_fee: Amount::ZERO,
                active_keyset_ids: &active_keyset_ids,
                keyset_fees: &keyset_fees,
                send_amounts: &send_amounts,
                force_swap: true,
                is_exact_or_offline: false,
                derivation_indices: &HashMap::new(),
            },
        )
        .unwrap();

        assert_eq!(selected.total_amount().unwrap(), Amount::from(71));
        assert_eq!(selected.len(), 7);
    }

    #[test]
    fn test_ensure_selected_proofs_cover_input_fees_errors_when_short() {
        let keyset_id = test_keyset_id();
        let selected_proofs = vec![
            test_proof(keyset_id, 32),
            test_proof(keyset_id, 16),
            test_proof(keyset_id, 8),
            test_proof(keyset_id, 4),
            test_proof(keyset_id, 2),
            test_proof(keyset_id, 1),
        ];
        let active_keyset_ids = vec![keyset_id];
        let keyset_fees = keyset_fees_with_ppk(1000);
        let send_amounts = vec![Amount::from(63)];

        let err = ensure_selected_proofs_cover_input_fees(
            selected_proofs.clone(),
            selected_proofs,
            InputFeeCoverageContext {
                amount: Amount::from(63),
                send_fee: Amount::ZERO,
                active_keyset_ids: &active_keyset_ids,
                keyset_fees: &keyset_fees,
                send_amounts: &send_amounts,
                force_swap: true,
                is_exact_or_offline: false,
                derivation_indices: &HashMap::new(),
            },
        )
        .expect_err("selected proofs cannot cover input fees without extra proofs");

        assert!(matches!(err, crate::Error::InsufficientFunds));
    }

    #[test]
    fn test_ensure_selected_proofs_only_charges_actual_swap_inputs() {
        let keyset_id = test_keyset_id();
        let selected_proofs = vec![
            test_p2pk_proof(keyset_id, 8),
            test_proof(keyset_id, 2),
            test_proof(keyset_id, 2),
        ];
        let active_keyset_ids = vec![keyset_id];
        let keyset_fees = keyset_fees_with_ppk(1000);
        let send_amounts = vec![Amount::from(8), Amount::from(2)];

        let selected = ensure_selected_proofs_cover_input_fees(
            selected_proofs.clone(),
            selected_proofs,
            InputFeeCoverageContext {
                amount: Amount::from(10),
                send_fee: Amount::ZERO,
                active_keyset_ids: &active_keyset_ids,
                keyset_fees: &keyset_fees,
                send_amounts: &send_amounts,
                force_swap: false,
                is_exact_or_offline: false,
                derivation_indices: &HashMap::new(),
            },
        )
        .unwrap();

        assert_eq!(selected.total_amount().unwrap(), Amount::from(12));
        assert_eq!(selected.len(), 3);
    }

    async fn setup_send_wallet_with_proof(
        keysets: Vec<crate::nuts::KeySet>,
        proof_keyset_id: crate::nuts::Id,
        amount: u64,
    ) -> (
        crate::Wallet,
        Arc<dyn cdk_common::database::WalletDatabase<cdk_common::database::Error> + Send + Sync>,
        Arc<MockMintConnector>,
    ) {
        let db = create_test_db().await;
        db.update_proofs(
            vec![test_proof_info(proof_keyset_id, amount, test_mint_url())],
            vec![],
        )
        .await
        .unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_mint_keys_response(Ok(keysets));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        (wallet, db, mock_client)
    }

    /// An offline send hands over proofs the wallet already holds, so it builds
    /// no outputs and needs no keyset the mint will sign on.
    #[tokio::test]
    async fn test_offline_send_succeeds_when_every_active_keyset_is_expired() {
        let inactive = make_inactive_keyset();
        let (wallet, _db, _mock) = setup_send_wallet_with_proof(
            vec![make_expired_keyset(), inactive.clone()],
            inactive.id,
            64,
        )
        .await;
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        let prepared = SendSaga::new(&wallet)
            .with_keyset_policy(KeysetLoadPolicy::CacheOnly)
            .prepare(
                Amount::from(64),
                SendOptions {
                    send_kind: SendKind::OfflineExact,
                    ..Default::default()
                },
            )
            .await
            .expect("offline send needs no signable keyset");

        assert_eq!(prepared.state_data.proofs_to_swap, Vec::new());
        let (token, _) = prepared.confirm(None).await.unwrap();
        assert_eq!(token.value().unwrap(), Amount::from(64));
    }

    #[tokio::test]
    async fn offline_confirm_releases_proofs_that_expired_after_preparation() {
        // A v1 ID stays the same when the mint updates the expiry metadata.
        let mut keyset = test_keyset();
        keyset.id = crate::nuts::Id::v1_from_keys(&keyset.keys);
        let (wallet, db, mock) =
            setup_send_wallet_with_proof(vec![keyset.clone()], keyset.id, 64).await;
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();
        let prepared = wallet
            .prepare_send(
                Amount::from(64),
                SendOptions {
                    send_kind: SendKind::OfflineExact,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let operation = prepared.operation_id();

        keyset.final_expiry = Some(1);
        mock.set_mint_keys_response(Ok(vec![keyset]));
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        assert!(matches!(
            prepared.confirm(None).await,
            Err(crate::Error::ExpiredKeyset)
        ));
        assert!(mock.captured_swap_requests().is_empty());
        assert!(wallet.list_transactions(None).await.unwrap().is_empty());
        assert!(db.get_saga(&operation).await.unwrap().is_none());
        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].state, State::Unspent);
        assert!(proofs[0].used_by_operation.is_none());
    }

    /// The same wallet still cannot complete an online send that has to swap,
    /// because a swap does build outputs. Preparing reports that the keyset
    /// expired rather than claiming the wallet has none, and does so before
    /// reserving anything.
    #[tokio::test]
    async fn test_online_send_reports_expiry_when_every_active_keyset_is_expired() {
        let inactive = make_inactive_keyset();
        let (wallet, db, _mock) = setup_send_wallet_with_proof(
            vec![make_expired_keyset(), inactive.clone()],
            inactive.id,
            64,
        )
        .await;

        let err = SendSaga::new(&wallet)
            .prepare(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    ..Default::default()
                },
            )
            .await
            .expect_err("a 32 send from a single 64 proof has to swap");

        assert!(
            matches!(err, crate::Error::ExpiredKeyset),
            "expected ExpiredKeyset, got: {err:?}"
        );

        assert!(
            db.get_incomplete_sagas().await.unwrap().is_empty(),
            "a send refused at prepare leaves no saga behind"
        );
        let unspent = wallet
            .get_proofs_with(Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(
            unspent.total_amount().unwrap(),
            Amount::from(64),
            "a send refused at prepare reserves nothing"
        );
    }

    /// The swap in `confirm` resolves the active keyset from a cache that can be
    /// configured never to go stale, so it has to reach the keyset the operator
    /// rotated to behind the expired one and price its recipient fee against it.
    #[tokio::test]
    async fn test_online_send_swaps_on_the_keyset_the_mint_rotated_to() {
        let expired = make_expired_keyset();
        let mut free = test_keyset_with_fee(0);
        free.active = Some(false);
        let rotated = test_keyset_with_fee(1000);

        let (wallet, _db, mock_client) =
            setup_send_wallet_with_proof(vec![expired.clone(), free.clone()], free.id, 64).await;
        wallet.set_metadata_cache_ttl(None);
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        let mut deactivated = expired;
        deactivated.active = Some(false);
        mock_client.set_mint_keys_response(Ok(vec![deactivated, free, rotated.clone()]));
        mock_client.push_post_swap_response(Err(crate::Error::TokenAlreadySpent));

        let prepared = SendSaga::new(&wallet)
            .prepare(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    include_fee: true,
                    ..Default::default()
                },
            )
            .await
            .expect("the rotated keyset can sign the swap");

        assert!(
            !prepared.state_data.proofs_to_swap.is_empty(),
            "a 32 send from a single 64 proof has to swap"
        );
        assert_eq!(
            prepared.send_fee(),
            Amount::from(2),
            "the allowance has to cover the rotated keyset's 1000 ppk, not the free fallback's 0"
        );

        let err = match prepared.confirm(None).await {
            Ok(_) => panic!("the mocked swap cannot succeed"),
            Err(err) => err,
        };

        assert!(
            matches!(err, crate::Error::TokenAlreadySpent),
            "the swap has to reach the mint, got: {err:?}"
        );

        let requests = mock_client.captured_swap_requests();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .outputs()
                .iter()
                .all(|output| output.keyset_id == rotated.id),
            "outputs have to be built on the keyset the mint rotated to"
        );
    }

    /// `prepare` uses the keyset snapshot returned by `load_keysets_with_active`,
    /// so a refresh triggered by an expired active keyset also supplies fees for
    /// the rotated keyset.
    #[tokio::test]
    async fn test_online_send_prepares_on_a_keyset_the_mint_rotated_to() {
        let expired = make_expired_keyset();
        let rotated = test_keyset();
        let (wallet, _db, mock_client) =
            setup_send_wallet_with_proof(vec![expired.clone()], rotated.id, 64).await;
        wallet.set_metadata_cache_ttl(None);
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        let mut deactivated = expired;
        deactivated.active = Some(false);
        mock_client.set_mint_keys_response(Ok(vec![deactivated, rotated]));

        let prepared = SendSaga::new(&wallet)
            .prepare(
                Amount::from(64),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    ..Default::default()
                },
            )
            .await
            .expect("the refresh that found the rotated keyset also supplies its fees");

        assert_eq!(
            prepared.state_data.proofs_to_swap,
            Vec::new(),
            "an exact send needs no swap"
        );
    }

    /// With no unexpired keyset at all there is nothing to spend.
    #[tokio::test]
    async fn test_offline_send_fails_when_every_keyset_is_expired() {
        let expired = make_expired_keyset();
        let (wallet, _db, _mock) =
            setup_send_wallet_with_proof(vec![expired.clone()], expired.id, 64).await;
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        let err = SendSaga::new(&wallet)
            .with_keyset_policy(KeysetLoadPolicy::CacheOnly)
            .prepare(
                Amount::from(64),
                SendOptions {
                    send_kind: SendKind::OfflineExact,
                    ..Default::default()
                },
            )
            .await
            .expect_err("an expired keyset leaves nothing spendable");

        assert!(
            matches!(err, crate::Error::ExpiredKeyset),
            "expected ExpiredKeyset, got: {err:?}"
        );
    }

    /// The receiver redeems the proofs the token carries, so a cheap keyset
    /// behind the denominations must not hide the fee of the proofs the send
    /// hands over. Here no token for 100 covers its redemption below a fee of
    /// 4, where 104 is the 64, 32 and 8 proofs and costs 3 to redeem.
    #[test]
    fn send_pricing_prices_direct_handover_against_token_keysets() {
        let basis_id = test_keyset_id();
        let expensive_id = make_inactive_keyset().id;
        let fee_and_amounts = fee_and_amounts(0);
        let keyset_fees = HashMap::from([(basis_id, 0), (expensive_id, 1000)]);
        let proofs: Proofs = [64, 32, 8, 4, 2, 1]
            .into_iter()
            .map(|a| test_proof(expensive_id, a))
            .collect();

        let amount = Amount::from(100);
        let opts = include_fee_options();
        let pricing = SendPricing {
            amount,
            swap_output_keyset: basis_id,
            fee_and_amounts: &fee_and_amounts,
            keyset_fees: &keyset_fees,
            opts: &opts,
            force_swap: false,
            swap_allowed: true,
        };

        let (send_fee, split) = pricing.split_covering_redemption_fee(&proofs).unwrap();

        assert!(split.proofs_to_swap.is_empty());
        assert_eq!(send_fee, Amount::from(4));

        let redemption = calculate_fee(&split.proofs_to_send.count_by_keyset(), &keyset_fees)
            .unwrap()
            .total;
        assert_eq!(redemption, Amount::from(3));
        assert_eq!(
            split.proofs_to_send.total_amount().unwrap(),
            amount + send_fee
        );
        assert!(split.proofs_to_send.total_amount().unwrap() - redemption >= amount);
    }

    /// The seed estimate for 15 at 1000 ppk is 3, which would hand over both
    /// proofs as an exact 18. A 16-sat token costs the receiver 1 to redeem and
    /// leaves the full 15, so the send hands over the 16 alone and keeps the 2.
    #[test]
    fn send_pricing_hands_over_the_cheapest_covering_token() {
        let keyset_id = test_keyset_id();
        let fee_and_amounts = fee_and_amounts(1000);
        let keyset_fees = HashMap::from([(keyset_id, 1000)]);
        let proofs: Proofs = [16, 2]
            .into_iter()
            .map(|a| test_proof(keyset_id, a))
            .collect();

        let opts = include_fee_options();
        let pricing = SendPricing {
            amount: Amount::from(15),
            swap_output_keyset: keyset_id,
            fee_and_amounts: &fee_and_amounts,
            keyset_fees: &keyset_fees,
            opts: &opts,
            force_swap: false,
            swap_allowed: true,
        };

        let (send_fee, split) = pricing.split_covering_redemption_fee(&proofs).unwrap();

        assert_eq!(send_fee, Amount::from(1));
        assert_eq!(
            split.proofs_to_send.total_amount().unwrap(),
            Amount::from(16)
        );
        assert!(split.proofs_to_swap.is_empty());
        assert_eq!(split.swap_fee, Amount::ZERO);
    }

    async fn setup_send_wallet_with_keysets(
        entries: &[(crate::nuts::KeySet, &[u64])],
    ) -> (
        crate::Wallet,
        Arc<dyn WalletDatabase<DatabaseError> + Send + Sync>,
    ) {
        let db = create_test_db().await;
        let mut keysets = Vec::with_capacity(entries.len());
        for (keyset, amounts) in entries {
            let infos = amounts
                .iter()
                .map(|amount| test_proof_info(keyset.id, *amount, test_mint_url()))
                .collect::<Vec<_>>();
            if !infos.is_empty() {
                db.update_proofs(infos, vec![]).await.unwrap();
            }
            keysets.push(keyset.clone());
        }

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_mint_keys_response(Ok(keysets));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        (wallet, db)
    }

    async fn setup_send_wallet_with_proofs(
        keyset: crate::nuts::KeySet,
        amounts: &[u64],
    ) -> (
        crate::Wallet,
        Arc<dyn WalletDatabase<DatabaseError> + Send + Sync>,
    ) {
        setup_send_wallet_with_keysets(&[(keyset, amounts)]).await
    }

    fn include_fee_options() -> SendOptions {
        SendOptions {
            include_fee: true,
            ..Default::default()
        }
    }

    /// Swapping [8, 8, 2] into a single 16 costs the sender 17 for a send of
    /// 15, one less than handing all three proofs over, so the send swaps.
    #[tokio::test]
    async fn prepare_include_fee_swaps_when_that_costs_the_sender_less() {
        let (wallet, _db) =
            setup_send_wallet_with_proofs(test_keyset_with_fee(100), &[8, 8, 2]).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(Amount::from(15), include_fee_options())
            .await
            .unwrap();

        assert_eq!(prepared.send_fee(), Amount::from(1));
        assert_eq!(prepared.swap_fee(), Amount::from(1));
        assert_eq!(prepared.proofs_to_send(), &Proofs::new());
        assert_eq!(
            prepared.proofs_to_swap().total_amount().unwrap(),
            Amount::from(18)
        );
    }

    /// The same wallet with no keyset to sign a swap on still holds a token
    /// that covers the send: all three proofs, worth 18, cost the receiver 1.
    /// The cheaper swap must not turn that handover into a keyset error.
    #[tokio::test]
    async fn prepare_include_fee_hands_over_proofs_when_no_keyset_can_sign() {
        let mut inactive = test_keyset_with_fee(100);
        inactive.active = Some(false);
        let (wallet, _db) = setup_send_wallet_with_proofs(inactive, &[8, 8, 2]).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(Amount::from(15), include_fee_options())
            .await
            .expect("a handover needs no signable keyset");

        assert_eq!(prepared.send_fee(), Amount::from(3));
        assert_eq!(prepared.proofs_to_swap(), &Proofs::new());
        assert_eq!(
            prepared.proofs_to_send().total_amount().unwrap(),
            Amount::from(18)
        );
    }

    /// With no keyset to sign on, the only token for 17 is both proofs, worth
    /// 20. Its fee of 3 lies past any fee the token costs to redeem, and the
    /// send must still find it before it reports that it cannot swap.
    #[tokio::test]
    async fn prepare_include_fee_hands_over_every_proof_when_no_keyset_can_sign() {
        let mut holding = test_keyset_with_fee(100);
        holding.active = Some(false);
        let mut free = test_keyset_with_fee(0);
        free.active = Some(false);

        let (wallet, _db) =
            setup_send_wallet_with_keysets(&[(holding, &[16, 4]), (free, &[])]).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(Amount::from(17), include_fee_options())
            .await
            .expect("handing over both proofs needs no signable keyset");

        assert_eq!(prepared.send_fee(), Amount::from(3));
        assert_eq!(prepared.proofs_to_swap(), &Proofs::new());
        assert_eq!(
            prepared.proofs_to_send().total_amount().unwrap(),
            Amount::from(20)
        );
    }

    /// A handover limited to one proof cannot take all three, and the swap it
    /// would need has no keyset to sign on. The send reports that keyset
    /// error, not a shortage of funds.
    #[tokio::test]
    async fn prepare_include_fee_reports_the_keyset_error_when_max_proofs_forces_a_swap() {
        let mut inactive = test_keyset_with_fee(100);
        inactive.active = Some(false);
        let (wallet, _db) = setup_send_wallet_with_proofs(inactive, &[8, 8, 2]).await;

        let result = SendSaga::new(&wallet)
            .prepare(
                Amount::from(15),
                SendOptions {
                    include_fee: true,
                    max_proofs: Some(1),
                    ..Default::default()
                },
            )
            .await;

        match result {
            Ok(_) => panic!("a single proof cannot carry this send without a swap"),
            Err(err) => assert!(
                !matches!(err, crate::Error::InsufficientFunds),
                "expected the keyset error, got: {err:?}"
            ),
        }
    }

    /// The estimate for 29 at 1000 ppk is 2, but a 31-sat token has five
    /// proofs and costs 5 to redeem. A 32-sat token is one proof the wallet
    /// already holds, so the send costs 3 and needs no swap, whichever proofs
    /// the first selection picked.
    #[tokio::test]
    async fn prepare_include_fee_finds_the_token_the_estimate_missed() {
        let (wallet, _db) =
            setup_send_wallet_with_proofs(test_keyset_with_fee(1000), &[32, 2, 1]).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(Amount::from(29), include_fee_options())
            .await
            .expect("the wallet holds a 32-sat proof that covers 29 plus its redemption");

        assert_eq!(prepared.send_fee(), Amount::from(3));
        assert_eq!(prepared.proofs_to_swap(), &Proofs::new());
        assert_eq!(
            prepared.proofs_to_send().total_amount().unwrap(),
            Amount::from(32)
        );
    }

    fn keyset_with_denominations<F>(fee_ppk: u64, keep: F) -> crate::nuts::KeySet
    where
        F: Fn(u64) -> bool,
    {
        let mut rotated = test_keyset_with_fee(fee_ppk);
        rotated.keys = crate::nuts::Keys::new(
            rotated
                .keys
                .iter()
                .filter(|(amount, _)| keep(amount.to_u64()))
                .map(|(amount, key)| (*amount, *key))
                .collect(),
        );
        rotated.id = Id::v2_from_data(
            &rotated.keys,
            &rotated.unit,
            rotated.input_fee_ppk,
            rotated.final_expiry,
        );

        rotated
    }

    #[tokio::test]
    async fn prepare_include_fee_sparse_keyset_repeats_smaller_denominations() {
        let mut old = test_keyset_with_fee(0);
        old.active = Some(false);
        let active = keyset_with_denominations(100, |a| matches!(a, 1 | 16));
        let (wallet, _db) = setup_send_wallet_with_keysets(&[(old, &[16]), (active, &[])]).await;

        let prepared = wallet
            .prepare_send(Amount::from(10), include_fee_options())
            .await
            .unwrap();

        // Twelve 1-sat outputs cost 2 sats to redeem.
        assert_eq!(prepared.send_fee(), Amount::from(2));
        assert_eq!(prepared.swap_fee(), Amount::ZERO);
    }

    #[tokio::test]
    async fn prepare_include_fee_skips_unrepresentable_targets() {
        let active = keyset_with_denominations(2000, |a| a >= 2);
        let (wallet, _db) = setup_send_wallet_with_proofs(active, &[32]).await;

        let prepared = wallet
            .prepare_send(Amount::from(6), include_fee_options())
            .await
            .unwrap();

        // Seven cannot be split. One 8-sat proof redeems for 6 sats.
        assert_eq!(prepared.send_fee(), Amount::from(2));
    }

    #[tokio::test]
    async fn prepare_include_fee_limits_direct_proofs_and_swap_outputs_together() {
        // The 256-sat proof can be handed over directly in the second case.
        for inputs in [&[512][..], &[256, 256]] {
            let (wallet, _db) =
                setup_send_wallet_with_proofs(test_keyset_with_fee(1750), inputs).await;
            let prepared = wallet
                .prepare_send(
                    Amount::from(383),
                    SendOptions {
                        max_proofs: Some(3),
                        ..include_fee_options()
                    },
                )
                .await
                .unwrap();

            // The cheaper [256, 128, 4, 2] exceeds the cap. [256, 128, 8] fits.
            assert_eq!(prepared.send_fee(), Amount::from(9));
        }
    }

    /// A keyset the mint rotated to can have a smaller top denomination than
    /// the proofs the wallet holds, so a swap output repeats that denomination.
    /// 1000 at 1000 ppk needs at least ten outputs on a keyset that stops at
    /// 128, and the search has to reach a fee that pays for them.
    #[tokio::test]
    async fn prepare_include_fee_covers_outputs_that_repeat_the_top_denomination() {
        let mut old = test_keyset_with_fee(0);
        old.active = Some(false);
        let rotated = keyset_with_denominations(1000, |a| a <= 128);

        let (wallet, _db) =
            setup_send_wallet_with_keysets(&[(old, &[1024]), (rotated.clone(), &[])]).await;

        let amount = Amount::from(1000);
        let prepared = SendSaga::new(&wallet)
            .prepare(amount, include_fee_options())
            .await
            .expect("the 1024 proof pays for 1012 in eleven outputs");

        let token_value = amount + prepared.send_fee();
        let fees =
            crate::wallet::keysets::fee_and_amounts_from_keys(rotated.input_fee_ppk, &rotated.keys);
        let outputs = token_value.split(&fees).unwrap();
        assert!(prepared.send_fee() >= Amount::from(outputs.len() as u64));
        assert_eq!(prepared.proofs_to_send(), &Proofs::new());
        let swap_net = prepared.proofs_to_swap().total_amount().unwrap() - prepared.swap_fee();
        assert!(swap_net >= token_value);
    }

    /// Two proofs of one denomination can sit on keysets with different fees,
    /// and selection returns them in no fixed order. The send hands over the
    /// one that is free to redeem, so the fee does not change between runs.
    #[tokio::test]
    async fn prepare_include_fee_hands_over_the_cheaper_of_two_equal_proofs() {
        let active = test_keyset_with_fee(0);
        let mut inactive = test_keyset_with_fee(1000);
        inactive.active = Some(false);

        let (wallet, _db) =
            setup_send_wallet_with_keysets(&[(active.clone(), &[4, 8, 16]), (inactive, &[4])])
                .await;

        let prepared = SendSaga::new(&wallet)
            .prepare(Amount::from(12), include_fee_options())
            .await
            .unwrap();

        assert_eq!(prepared.send_fee(), Amount::ZERO);
        assert_eq!(prepared.proofs_to_swap(), &Proofs::new());
        assert!(prepared
            .proofs_to_send()
            .iter()
            .all(|proof| proof.keyset_id == active.id));
    }

    /// The first selection for 108 cannot pay for a covering token, so
    /// `prepare` has to ask selection for more before it can price the send.
    #[tokio::test]
    async fn prepare_include_fee_widens_a_selection_that_cannot_cover() {
        let active = test_keyset_with_fee(0);
        let mut inactive = test_keyset_with_fee(1000);
        inactive.active = Some(false);

        let (wallet, _db) = setup_send_wallet_with_keysets(&[
            (active.clone(), &[64, 16, 16, 4, 1, 1]),
            (inactive.clone(), &[64, 32, 8, 4, 2, 1]),
        ])
        .await;

        let amount = Amount::from(108);
        let prepared = SendSaga::new(&wallet)
            .prepare(amount, include_fee_options())
            .await
            .unwrap();

        let fees = HashMap::from([(active.id, 0), (inactive.id, 1000)]);
        let direct = prepared.proofs_to_send();
        let direct_total = direct.total_amount().unwrap();
        let swap_output = (amount + prepared.send_fee())
            .checked_sub(direct_total)
            .unwrap_or(Amount::ZERO);
        let swap_net = prepared.proofs_to_swap().total_amount().unwrap() - prepared.swap_fee();
        assert!(swap_net >= swap_output);

        // Swap outputs land on the free active keyset and cost nothing.
        let redemption = calculate_fee(&direct.count_by_keyset(), &fees)
            .unwrap()
            .total;
        assert!(redemption <= prepared.send_fee());
    }

    /// Selection wants 27 net of the fee on every proof it picks, which this
    /// wallet of 31 cannot give. Handing over [16, 8, 4] pays no such fee and
    /// leaves the receiver 25, so the send prices the whole wallet instead of
    /// reporting it short.
    #[tokio::test]
    async fn prepare_include_fee_prices_every_proof_when_selection_falls_short() {
        let (wallet, _db) =
            setup_send_wallet_with_proofs(test_keyset_with_fee(1000), &[16, 8, 4, 2, 1]).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(Amount::from(24), include_fee_options())
            .await
            .expect("[16, 8, 4] covers 24 plus its 3-sat redemption");

        assert_eq!(prepared.send_fee(), Amount::from(4));
        assert_eq!(prepared.proofs_to_swap(), &Proofs::new());
        assert_eq!(
            prepared.proofs_to_send().total_amount().unwrap(),
            Amount::from(28)
        );
    }

    /// A send that has to swap every proof to apply its conditions must leave
    /// `prepare` with a swap that pays for its own outputs.
    #[tokio::test]
    async fn prepare_include_fee_forced_swap_funds_its_outputs() {
        let (wallet, _db) = setup_send_wallet_with_proofs(test_keyset_with_fee(1000), &[64]).await;
        let conditions = SpendingConditions::new_p2pk(SecretKey::generate().public_key(), None);

        let amount = Amount::from(29);
        let prepared = SendSaga::new(&wallet)
            .prepare(
                amount,
                SendOptions {
                    include_fee: true,
                    conditions: Some(conditions),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(prepared.proofs_to_send(), &Proofs::new());
        assert_eq!(
            prepared.send_fee(),
            Amount::from(3),
            "a 32-sat token is one output and covers its 1-sat redemption"
        );
        let swap_net = prepared.proofs_to_swap().total_amount().unwrap() - prepared.swap_fee();
        assert!(swap_net >= amount + prepared.send_fee());
    }

    /// When no fee lets the forced swap pay for a covering token, the send
    /// fails in `prepare` and reserves nothing, instead of failing in `confirm`.
    #[tokio::test]
    async fn prepare_include_fee_rejects_a_forced_swap_it_cannot_fund() {
        let (wallet, db) = setup_send_wallet_with_proofs(test_keyset_with_fee(1000), &[32]).await;
        let conditions = SpendingConditions::new_p2pk(SecretKey::generate().public_key(), None);

        let result = SendSaga::new(&wallet)
            .prepare(
                Amount::from(29),
                SendOptions {
                    include_fee: true,
                    conditions: Some(conditions),
                    ..Default::default()
                },
            )
            .await;

        assert!(matches!(result, Err(crate::Error::InsufficientFunds)));
        let reserved = db
            .get_proofs(None, None, Some(vec![State::Reserved]), None)
            .await
            .unwrap();
        assert!(reserved.is_empty());
    }

    /// The one failure the send cannot clean up after is the swap call itself:
    /// the mint may or may not have spent the inputs. Releasing them on a
    /// guess would double-spend, so they stay reserved for recovery.
    #[tokio::test]
    async fn test_confirm_keeps_the_reservation_when_the_swap_outcome_is_unknown() {
        let keyset = mint_signing_keyset(0);

        let db = create_test_db().await;
        let proof_info = test_proof_info(keyset.id, 64, test_mint_url());
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![keyset]));
        let wallet = create_test_wallet_with_mock(db, mock_client.clone()).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    include_fee: true,
                    ..Default::default()
                },
            )
            .await
            .expect("64 covers a 32 send on a free keyset");
        let operation_id = prepared.operation_id();

        mock_client.set_post_swap_response(Err(crate::Error::Timeout));

        let err = prepared
            .confirm(None)
            .await
            .map(|(token, _)| token)
            .expect_err("the swap times out, so the mint may or may not have spent the inputs");
        assert!(
            matches!(err, crate::Error::Timeout),
            "expected Timeout, got: {err:?}"
        );

        assert_eq!(
            wallet.total_reserved_balance().await.unwrap(),
            Amount::from(64),
            "an unknown swap outcome must leave the inputs reserved, not released"
        );
        assert!(
            wallet
                .localstore
                .get_saga(&operation_id)
                .await
                .unwrap()
                .is_some(),
            "the saga has to survive for recovery to settle it"
        );
    }

    /// A confirm that cannot read the row it has to claim has asked the mint
    /// for nothing, so the operation stays prepared and its caller can still
    /// cancel it. The FFI hands a prepared handle back on this failure, and it
    /// reads that state to tell this case from one the mint has seen.
    #[tokio::test]
    async fn test_a_confirm_that_cannot_read_its_saga_leaves_the_operation_prepared() {
        let keyset = mint_signing_keyset(0);

        let db = create_test_db().await;
        let proof_info = test_proof_info(keyset.id, 64, test_mint_url());
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let faulty = Arc::new(FaultyDatabase::new(db));
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![keyset]));
        let wallet = create_test_wallet_with_mock(faulty.clone(), mock_client.clone()).await;

        let prepared = wallet
            .prepare_send(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    include_fee: true,
                    ..Default::default()
                },
            )
            .await
            .expect("64 covers a 32 send on a free keyset");
        let operation_id = prepared.operation_id();
        let proofs_to_swap = prepared.proofs_to_swap().clone();
        let proofs_to_send = prepared.proofs_to_send().clone();

        faulty.fail_next_get_saga();

        let err = wallet
            .confirm_send(
                operation_id,
                prepared.amount(),
                prepared.options().clone(),
                proofs_to_swap,
                proofs_to_send,
                prepared.swap_fee(),
                prepared.send_fee(),
                None,
            )
            .await
            .expect_err("the confirm cannot read the saga row it has to claim");
        assert!(
            matches!(err, Error::Database(_)),
            "expected the injected read failure, got: {err:?}"
        );

        assert!(
            mock_client.captured_swap_requests().is_empty(),
            "the confirm has to fail before it can reach the mint"
        );
        assert!(
            wallet.operation_is_prepared(&operation_id).await.unwrap(),
            "a confirm that never claimed the operation has to leave it cancellable"
        );

        wallet
            .cancel_send(operation_id)
            .await
            .expect("the caller can still cancel what the failed confirm never claimed");
        assert_eq!(
            wallet.total_reserved_balance().await.unwrap(),
            Amount::ZERO,
            "the cancel releases the inputs the confirm never spent"
        );
        assert_eq!(
            wallet.total_balance().await.unwrap(),
            Amount::from(64),
            "the whole input is spendable again"
        );
    }

    /// Most of what can fail inside the nested swap is local: its keyset
    /// reads, its counter increments, its own saga row. No request has gone
    /// out then, so the parent releases its inputs instead of leaving them
    /// reserved for recovery.
    #[tokio::test]
    async fn test_confirm_releases_the_reservation_when_the_swap_fails_before_submitting() {
        let keyset = mint_signing_keyset(0);

        let db = create_test_db().await;
        let proof_info = test_proof_info(keyset.id, 64, test_mint_url());
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let faulty = Arc::new(FaultyDatabase::new(db));
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![keyset]));
        let wallet = create_test_wallet_with_mock(faulty.clone(), mock_client.clone()).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    include_fee: true,
                    ..Default::default()
                },
            )
            .await
            .expect("64 covers a 32 send on a free keyset");
        let operation_id = prepared.operation_id();

        faulty.fail_swap_saga_insert();

        let err = prepared
            .confirm(None)
            .await
            .map(|(token, _)| token)
            .expect_err("the swap cannot write its own saga row");
        assert!(
            matches!(err, Error::Database(_)),
            "expected the injected write failure, got: {err:?}"
        );

        assert!(
            mock_client.captured_swap_requests().is_empty(),
            "the failure has to land before the request for the inputs to be releasable"
        );
        assert_eq!(
            wallet.total_reserved_balance().await.unwrap(),
            Amount::ZERO,
            "a failure the mint never saw releases the inputs rather than waiting for recovery"
        );
        assert_eq!(
            wallet.total_balance().await.unwrap(),
            Amount::from(64),
            "the whole input is spendable again"
        );
        assert!(
            wallet
                .localstore
                .get_saga(&operation_id)
                .await
                .unwrap()
                .is_none(),
            "the released saga is gone, so recovery has nothing to settle"
        );
    }

    /// The swap hands its send outputs to the parent, so storing them and
    /// marking its inputs Spent has to be one write. Were it two, a crash
    /// between them would leave the parent reserving inputs the mint had taken
    /// and hand them back as spendable on recovery.
    #[tokio::test]
    async fn test_crash_after_the_swap_write_returns_only_the_outputs_to_the_balance() {
        let keyset = mint_signing_keyset(0);

        let db = create_test_db().await;
        let input = test_proof_info(keyset.id, 64, test_mint_url());
        let input_y = input.y;
        db.update_proofs(vec![input], vec![]).await.unwrap();

        let faulty = Arc::new(FaultyDatabase::new(db));
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![keyset]));
        let wallet = create_test_wallet_with_mock(faulty.clone(), mock_client.clone()).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    include_fee: true,
                    ..Default::default()
                },
            )
            .await
            .expect("64 covers a 32 send on a free keyset");

        faulty.fail_after_update_proofs();

        let err = prepared
            .confirm(None)
            .await
            .map(|(token, _)| token)
            .expect_err("the write that stores the swap outputs fails once it has landed");
        assert!(
            matches!(err, Error::Database(_)),
            "expected the injected write failure, got: {err:?}"
        );

        let stored_input = wallet
            .localstore
            .get_proofs_by_ys(vec![input_y])
            .await
            .unwrap();
        assert_eq!(stored_input.len(), 1);
        assert_eq!(
            stored_input[0].state,
            State::Spent,
            "the mint took the input, so the crash cannot leave it reserved"
        );
        assert_eq!(
            stored_input[0].used_by_operation, None,
            "a spent input must not answer the parent's release"
        );

        mock_client.set_proof_state(input_y, State::Spent);
        wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(
            wallet.total_balance().await.unwrap(),
            Amount::from(64),
            "only the swap outputs come back, not the input the mint spent"
        );
        assert_eq!(
            wallet.total_reserved_balance().await.unwrap(),
            Amount::ZERO,
            "recovery leaves nothing reserved under the send"
        );
        assert!(
            !wallet
                .get_unspent_proofs()
                .await
                .unwrap()
                .iter()
                .any(|proof| proof.y().unwrap() == input_y),
            "the spent input must never be selectable again"
        );
    }

    /// A swap under spending conditions hands the mint outputs only the
    /// recipient can spend, so a refusal once they exist marks proofs Unspent
    /// that the sender holds no key for. The swap can retry onto a keyset the
    /// send never priced, which is where that refusal came from, so the retry
    /// has to reach the token instead. The token stays sized on the fee quoted
    /// at prepare, which the recipient pays out of the amount.
    #[tokio::test]
    async fn test_conditional_send_survives_a_swap_retry_onto_a_dearer_keyset() {
        let free = mint_signing_keyset(0);
        let rotated = mint_signing_keyset(1000);
        let rotated_id = rotated.id;
        let recipient = SecretKey::generate();

        let db = create_test_db().await;
        db.update_proofs(vec![test_proof_info(free.id, 64, test_mint_url())], vec![])
            .await
            .unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![free.clone()]));
        let wallet = create_test_wallet_with_mock(db, mock_client.clone()).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    include_fee: true,
                    conditions: Some(SpendingConditions::new_p2pk(recipient.public_key(), None)),
                    ..Default::default()
                },
            )
            .await
            .expect("64 covers a 32 conditional send on a free keyset");

        // Only the mint knows the keyset it still lists as active was
        // deactivated, so the first attempt prices on the cached free keyset
        // and the retry lands on the dearer one.
        let mut deactivated = free.clone();
        deactivated.active = Some(false);
        mock_client.set_mint_keys_response(Ok(vec![deactivated, rotated]));
        mock_client.push_post_swap_response(Err(Error::InactiveKeyset));

        let (_token, created) = prepared
            .confirm(None)
            .await
            .expect("the retry's outputs are the recipient's, so the send cannot be refused");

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
            "the retry has to sign on the keyset the send never priced"
        );

        let sent = created.state_data.proofs;
        assert!(
            sent.iter().all(|proof| {
                crate::nuts::nut10::Secret::try_from(proof.secret.clone()).is_ok()
            }),
            "the token carries the proofs locked to the recipient"
        );
        assert_eq!(
            sent.total_amount().unwrap(),
            Amount::from(32),
            "the token holds the amount the quoted fee sized it for"
        );

        let stored = wallet
            .localstore
            .get_proofs_by_ys(sent.ys().unwrap())
            .await
            .unwrap();
        assert!(
            stored.iter().all(|info| info.state == State::PendingSpent),
            "the recipient's proofs go out pending, not back to the sender"
        );
        assert!(
            wallet
                .get_unspent_proofs()
                .await
                .unwrap()
                .iter()
                .all(|proof| {
                    crate::nuts::nut10::Secret::try_from(proof.secret.clone()).is_err()
                }),
            "nothing the sender can see is locked to a key only the recipient holds"
        );
    }

    /// Two FFI calls can confirm one prepared send, since PreparedSend::confirm
    /// clones its fields off an Arc instead of consuming them. The loser used to
    /// reach cleanup on the winner's operation and release proofs the winner had
    /// already handed to a recipient, leaving a live token with no local trace.
    #[tokio::test]
    async fn test_a_lost_concurrent_confirm_leaves_the_winning_token_pending() {
        let keyset = mint_signing_keyset(0);
        let db = create_test_db().await;
        let proof_info = test_proof_info(keyset.id, 32, test_mint_url());
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![keyset.clone()]));
        let wallet = create_test_wallet_with_mock(db, mock_client.clone()).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    ..Default::default()
                },
            )
            .await
            .expect("an exact proof covers the send on its own");

        assert!(
            prepared.proofs_to_swap().is_empty(),
            "a direct send is the case where both confirms get all the way to the saga write"
        );

        let operation_id = prepared.operation_id();
        let stale = wallet
            .localstore
            .get_saga(&operation_id)
            .await
            .unwrap()
            .expect("the prepared send persisted its saga");
        let amount = prepared.amount();
        let options = prepared.options().clone();
        let proofs_to_swap = prepared.proofs_to_swap().clone();
        let proofs_to_send = prepared.proofs_to_send().clone();
        let swap_fee = prepared.swap_fee();
        let send_fee = prepared.send_fee();

        prepared
            .confirm(None)
            .await
            .expect("the first confirm wins");

        let loser = SendSaga::from_prepared(
            &wallet,
            operation_id,
            amount,
            options,
            proofs_to_swap,
            proofs_to_send,
            swap_fee,
            send_fee,
            stale,
        )
        .expect("the second FFI call reads the same prepared send");

        let err = loser
            .confirm(None)
            .await
            .map(|(token, _)| token)
            .expect_err("the second confirm lost the race for the saga");
        assert!(
            matches!(err, Error::ConcurrentUpdate),
            "expected ConcurrentUpdate, got: {err:?}"
        );

        assert_eq!(
            wallet
                .get_pending_spent_proofs()
                .await
                .unwrap()
                .total_amount()
                .unwrap(),
            Amount::from(32),
            "the whole winning token is still awaiting the recipient"
        );
        assert_eq!(
            wallet.total_balance().await.unwrap(),
            Amount::ZERO,
            "the loser must not hand the sender back what the token already promises"
        );

        let saga = wallet
            .localstore
            .get_saga(&operation_id)
            .await
            .unwrap()
            .expect("the winner's saga has to survive for revoke and recovery to find it");
        assert_eq!(
            saga.state,
            WalletSagaState::Send(SendSagaState::TokenCreated),
            "the loser must not roll the winner back to a prepared send"
        );

        let transaction = wallet
            .list_transactions(None)
            .await
            .unwrap()
            .into_iter()
            .find(|transaction| transaction.saga_id == Some(operation_id))
            .expect("the winner recorded a transaction");
        assert_eq!(
            transaction.status,
            TransactionStatus::Pending,
            "a live token's transaction stays pending, not failed"
        );
    }

    /// Recovery reads a batch of sagas and then acts on each, so a confirm can
    /// win in between. The stale ProofsReserved read must not release the token
    /// the confirm just created.
    #[tokio::test]
    async fn test_recovery_on_a_stale_read_leaves_a_confirmed_send_alone() {
        let keyset = mint_signing_keyset(0);
        let db = create_test_db().await;
        let proof_info = test_proof_info(keyset.id, 32, test_mint_url());
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![keyset.clone()]));
        let wallet = create_test_wallet_with_mock(db, mock_client.clone()).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    ..Default::default()
                },
            )
            .await
            .expect("an exact proof covers the send on its own");

        let operation_id = prepared.operation_id();
        let stale = wallet
            .localstore
            .get_saga(&operation_id)
            .await
            .unwrap()
            .expect("the prepared send persisted its saga");

        prepared.confirm(None).await.expect("the confirm wins");

        let action = wallet
            .resume_send_saga(&stale)
            .await
            .expect("a lost claim is not a recovery failure");
        assert!(
            matches!(action, RecoveryAction::Skipped),
            "recovery that claimed nothing must not report a rollback, got: {action:?}"
        );

        assert_eq!(
            wallet
                .get_pending_spent_proofs()
                .await
                .unwrap()
                .total_amount()
                .unwrap(),
            Amount::from(32),
            "the token's proofs are untouched"
        );
        assert_eq!(
            wallet.total_balance().await.unwrap(),
            Amount::ZERO,
            "recovery must not make a sent amount spendable again"
        );
        assert_eq!(
            wallet
                .localstore
                .get_saga(&operation_id)
                .await
                .unwrap()
                .expect("the saga survives")
                .state,
            WalletSagaState::Send(SendSagaState::TokenCreated),
            "the saga stays where the confirm left it"
        );
    }
    /// A confirm claims the operation before its nested swap, so a second
    /// confirm that fails locally has nothing to release. Without the claim it
    /// deleted the saga under the swap in flight, and the outputs the mint
    /// then signed were left reserved with nothing to recover them.
    #[tokio::test]
    async fn test_a_failing_confirm_leaves_a_swap_in_flight_alone() {
        let keyset = mint_signing_keyset(0);

        let db = create_test_db().await;
        let proof_info = test_proof_info(keyset.id, 64, test_mint_url());
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let faulty = Arc::new(FaultyDatabase::new(db));
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![keyset]));
        let wallet = create_test_wallet_with_mock(faulty.clone(), mock_client.clone()).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    include_fee: true,
                    ..Default::default()
                },
            )
            .await
            .expect("64 covers a 32 send on a free keyset");
        assert!(
            !prepared.proofs_to_swap().is_empty(),
            "the window to protect is the one a nested swap is in"
        );

        let operation_id = prepared.operation_id();
        let stale = wallet
            .localstore
            .get_saga(&operation_id)
            .await
            .unwrap()
            .expect("the prepared send persisted its saga");
        let second = SendSaga::from_prepared(
            &wallet,
            operation_id,
            prepared.amount(),
            prepared.options().clone(),
            prepared.proofs_to_swap().clone(),
            prepared.proofs_to_send().clone(),
            prepared.swap_fee(),
            prepared.send_fee(),
            stale,
        )
        .expect("the second FFI call read the same prepared send");

        mock_client.hold_swap();

        let first = prepared.confirm(None);
        let loser = async {
            mock_client.swap_entered().await;
            faulty.fail_swap_saga_insert();
            let result = second.confirm(None).await.map(|(token, _)| token);
            mock_client.release_swap();
            result
        };
        let (first, loser) = tokio::join!(first, loser);

        let (token, _) = first.expect("the confirm that claimed the operation still finishes");

        let err = loser.expect_err("the second confirm does not hold the operation");
        assert!(
            matches!(err, Error::ConcurrentUpdate),
            "expected ConcurrentUpdate, got: {err:?}"
        );

        assert_eq!(
            token.value().unwrap(),
            Amount::from(32),
            "the recipient gets the whole send"
        );
        assert_eq!(
            wallet
                .get_pending_spent_proofs()
                .await
                .unwrap()
                .total_amount()
                .unwrap(),
            Amount::from(32),
            "the token's proofs are awaiting the recipient, not released"
        );
        assert_eq!(
            wallet.total_reserved_balance().await.unwrap(),
            Amount::ZERO,
            "the swap's change is spendable and nothing is left reserved"
        );
        assert_eq!(
            wallet
                .localstore
                .get_saga(&operation_id)
                .await
                .unwrap()
                .expect("the saga survives for revoke and recovery to find it")
                .state,
            WalletSagaState::Send(SendSagaState::TokenCreated),
            "the loser must not roll the winner back or delete it"
        );
    }

    /// Cancel reads the operation's proofs rather than the caller's copy, so a
    /// cancel racing a confirm has to lose the saga first or it hands back
    /// proofs the mint is being asked to spend.
    #[tokio::test]
    async fn test_a_cancel_cannot_release_a_confirm_in_flight() {
        let keyset = mint_signing_keyset(0);

        let db = create_test_db().await;
        let proof_info = test_proof_info(keyset.id, 64, test_mint_url());
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![keyset]));
        let wallet = create_test_wallet_with_mock(db, mock_client.clone()).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    include_fee: true,
                    ..Default::default()
                },
            )
            .await
            .expect("64 covers a 32 send on a free keyset");

        let operation_id = prepared.operation_id();
        let stale = wallet
            .localstore
            .get_saga(&operation_id)
            .await
            .unwrap()
            .expect("the prepared send persisted its saga");
        let canceller = SendSaga::from_prepared(
            &wallet,
            operation_id,
            prepared.amount(),
            prepared.options().clone(),
            prepared.proofs_to_swap().clone(),
            prepared.proofs_to_send().clone(),
            prepared.swap_fee(),
            prepared.send_fee(),
            stale,
        )
        .expect("the cancel call read the same prepared send");

        mock_client.hold_swap();

        let confirm = prepared.confirm(None);
        let cancel = async {
            mock_client.swap_entered().await;
            let result = canceller.cancel().await;
            mock_client.release_swap();
            result
        };
        let (confirm, cancel) = tokio::join!(confirm, cancel);

        let err = cancel.expect_err("the cancel does not hold the operation");
        assert!(
            matches!(err, Error::ConcurrentUpdate),
            "expected ConcurrentUpdate, got: {err:?}"
        );

        let (token, _) = confirm.expect("the confirm that claimed the operation still finishes");
        assert_eq!(
            token.value().unwrap(),
            Amount::from(32),
            "the cancel must not strip the token the mint has already signed"
        );
    }

    /// A confirm that died leaves the saga claimed. Its inputs may be anywhere,
    /// so recovery releases them only on the mint's word that they are unspent.
    #[tokio::test]
    async fn test_recovery_releases_a_claimed_send_the_mint_never_took() {
        let keyset = mint_signing_keyset(0);

        let db = create_test_db().await;
        let proof_info = test_proof_info(keyset.id, 64, test_mint_url());
        let input_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![keyset]));
        let wallet = create_test_wallet_with_mock(db, mock_client.clone()).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    include_fee: true,
                    ..Default::default()
                },
            )
            .await
            .expect("64 covers a 32 send on a free keyset");
        let operation_id = prepared.operation_id();
        let claimed = claim_for_recovery(&wallet, &operation_id).await;

        mock_client.set_proof_state(input_y, State::Unspent);

        let action = wallet
            .resume_send_saga(&claimed)
            .await
            .expect("recovery settles a claimed send");
        assert!(
            matches!(action, RecoveryAction::Compensated),
            "expected the operation to be rolled back, got: {action:?}"
        );

        assert_eq!(
            wallet.total_balance().await.unwrap(),
            Amount::from(64),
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
    }

    /// The nested swap can settle at the mint without its write landing. The
    /// inputs are still reserved to the send then, and recovery that released
    /// them would show the sender a balance the mint has already taken.
    #[tokio::test]
    async fn test_recovery_keeps_what_the_mint_took_from_a_claimed_send() {
        let keyset = mint_signing_keyset(0);

        let db = create_test_db().await;
        let proof_info = test_proof_info(keyset.id, 64, test_mint_url());
        let input_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        mock_client.set_mint_keys_response(Ok(vec![keyset]));
        let wallet = create_test_wallet_with_mock(db, mock_client.clone()).await;

        let prepared = SendSaga::new(&wallet)
            .prepare(
                Amount::from(32),
                SendOptions {
                    send_kind: SendKind::OnlineExact,
                    include_fee: true,
                    ..Default::default()
                },
            )
            .await
            .expect("64 covers a 32 send on a free keyset");
        let operation_id = prepared.operation_id();
        let claimed = claim_for_recovery(&wallet, &operation_id).await;

        mock_client.set_proof_state(input_y, State::Spent);

        let action = wallet
            .resume_send_saga(&claimed)
            .await
            .expect("recovery settles a claimed send");
        assert!(
            matches!(action, RecoveryAction::Compensated),
            "expected the operation to be rolled back, got: {action:?}"
        );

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
