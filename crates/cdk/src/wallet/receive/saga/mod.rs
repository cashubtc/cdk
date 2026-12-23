//! Receive Saga - Type State Pattern Implementation
//!
//! This module implements the saga pattern for receive operations using the typestate
//! pattern to enforce valid state transitions at compile-time.
//!
//! # State Flow
//!
//! ```text
//! [saga created] ──► ProofsPending ──► SwapRequested ──► [completed]
//!                         │                  │
//!                         │                  ├─ replay succeeds ───► [completed]
//!                         │                  ├─ proofs spent ──────► [completed] (via /restore)
//!                         │                  ├─ proofs not spent ──► [compensated]
//!                         │                  └─ mint unreachable ──► [skipped]
//!                         │
//!                         └─ recovery ─────────────────────────────► [compensated]
//! ```
//!
//! # States
//!
//! | State | Description |
//! |-------|-------------|
//! | `ProofsPending` | Input proofs validated and stored as pending, ready to swap for new proofs |
//! | `SwapRequested` | Swap request sent to mint, awaiting signatures for new proofs |
//!
//! # Recovery Outcomes
//!
//! | Outcome | Description |
//! |---------|-------------|
//! | `[completed]` | Receive succeeded, new proofs saved to wallet |
//! | `[compensated]` | Receive failed, pending input proofs removed |
//! | `[skipped]` | Recovery deferred (mint unreachable), will retry on next recovery |

use std::collections::HashMap;

use bitcoin::hashes::sha256::Hash as Sha256Hash;
use bitcoin::hashes::Hash;
use bitcoin::XOnlyPublicKey;
use cdk_common::amount::FeeAndAmounts;
use cdk_common::util::unix_time;
use cdk_common::wallet::{
    OperationData, ProofInfo, ReceiveOperationData, ReceiveSagaState, Transaction,
    TransactionDirection, TransactionStatus, WalletSaga, WalletSagaState,
};
use tracing::instrument;

use self::compensation::RemovePendingProofs;
use self::state::{Finalized, Initial, Prepared};
use super::ReceiveOptions;
use crate::dhke::construct_proofs;
use crate::fees::ProofsFeeBreakdown;
use crate::nuts::nut00::ProofsMethods;
use crate::nuts::nut10::Kind;
use crate::nuts::{
    Conditions, LegacyDleq, PreSwap, ProofId, Proofs, PublicKey, SecretKey, SigFlag, State,
};
use crate::util::hex;
use crate::wallet::blind_signature::{
    validate_mint_response_signatures, SignatureAmountValidation,
};
use crate::wallet::saga::{
    add_compensation, clear_compensations, execute_compensations, new_compensations, Compensations,
};
use crate::wallet::util::{escape_log_value, p2bk_slot};
use crate::{Amount, Error, Wallet};

pub(crate) mod compensation;
pub(crate) mod resume;
pub(crate) mod state;

/// Saga pattern implementation for receive operations.
///
/// Uses the typestate pattern to enforce valid state transitions at compile-time.
/// Each state (Initial, Prepared, Finalized) is a distinct type, and operations
/// are only available on the appropriate type.
pub(crate) struct ReceiveSaga<'a, S> {
    /// Wallet reference
    wallet: &'a Wallet,
    /// Compensating actions in LIFO order (most recent first)
    compensations: Compensations,
    /// State-specific data
    state_data: S,
}

impl<'a> ReceiveSaga<'a, Initial> {
    /// Create a new receive saga in the Initial state.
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

    /// Prepare proofs for receiving.
    ///
    /// Verifies proof signatures, signs P2PK proofs if keys provided, and adds HTLC preimages.
    /// No database changes are made in this step.
    #[instrument(skip_all)]
    pub async fn prepare(
        self,
        proofs: Proofs,
        opts: ReceiveOptions,
        memo: Option<String>,
        token: Option<String>,
    ) -> Result<ReceiveSaga<'a, Prepared>, Error> {
        tracing::info!(
            "Preparing receive for {} proofs with operation {}",
            proofs.len(),
            self.state_data.operation_id
        );

        let mint_info = self.wallet.load_mint_info().await?;
        if let Some(max) = mint_info.max_array_length {
            super::check_proof_count(proofs.len(), usize::try_from(max).unwrap_or(usize::MAX))?;
        }

        let keyset_policy = self.state_data.keyset_policy;
        let active_keyset_id = self
            .wallet
            .active_keyset_with_policy(keyset_policy)
            .await?
            .id;

        let proofs_amount = proofs.total_amount()?;

        let mut _sig_flag = SigFlag::SigInputs;

        // Verify the mint's signatures: DLEQ proofs where present on legacy
        // proofs, and one batched pairing check for all v3 proofs.
        let proofs = self
            .wallet
            .verify_received_signatures(proofs, keyset_policy, LegacyDleq::Optional)
            .await?;

        // Merge wallet-stored signing keys with caller-supplied keys so
        // wallet-generated keys (e.g. `generate_public_key`) work seamlessly
        // for Nutroot and P2BK payment-request lock verification and receiving.
        let all_signing_keys = self
            .wallet
            .wallet_and_caller_signing_keys(&opts.signing_keys)
            .await?;
        let nut10_settings = mint_info.nuts.nut10.clone();

        let (mut proofs, opts, v3_keys) = super::proof_work(move || {
            // A proof paying a locked request follows the option for its
            // keyset (NUT-18); a request carrying neither option is unlocked.
            let lock = opts
                .payment_request_lock
                .as_ref()
                .filter(|lock| !lock.is_unlocked());
            // Reconstruct each v3 secret and select a spend path for the swap.
            let mut v3_keys = crate::wallet::nutroot::V3Spends::new();
            for proof in proofs.iter() {
                let v3 = proof.keyset_id.get_version()
                    == cdk_common::nuts::nut02::KeySetVersion::Version02;
                let key = match (v3, lock) {
                    (false, None) => continue,
                    (false, Some(lock)) => {
                        check_requested_legacy_proof(proof, lock, &all_signing_keys)?;
                        continue;
                    }
                    (true, Some(lock)) => crate::wallet::nutroot::check_requested_v3_proof(
                        proof,
                        lock.nutroot
                            .as_ref()
                            .ok_or(Error::PaymentRequestLockMismatch)?,
                        &all_signing_keys,
                        &opts.shrincs_signing_keys,
                        &opts.preimages,
                        &nut10_settings,
                    )?,
                    (true, None) => crate::wallet::nutroot::check_received_v3_proof(
                        proof,
                        &all_signing_keys,
                        &opts.shrincs_signing_keys,
                        opts.v3_min_refund_horizon,
                        opts.v3_script_path.then_some(opts.preimages.as_slice()),
                        &nut10_settings,
                    )?,
                };
                v3_keys.insert(proof.secret.v3_point()?, key);
            }
            Ok((proofs, opts, v3_keys))
        })
        .await?;

        // Map hash of preimage to preimage
        let hashed_to_preimage: HashMap<String, &String> = opts
            .preimages
            .iter()
            .map(|p| {
                let hex_bytes = hex::decode(p)?;
                Ok::<(String, &String), Error>((Sha256Hash::hash(&hex_bytes).to_string(), p))
            })
            .collect::<Result<HashMap<String, &String>, _>>()?;

        let mut p2pk_signing_keys: HashMap<XOnlyPublicKey, SecretKey> = opts
            .signing_keys
            .iter()
            .map(|s| (s.x_only_public_key().0, s.clone()))
            .collect();

        // Handle P2PK/HTLC
        for proof in &mut proofs {
            if let Ok(secret) = crate::nuts::nut10::Secret::try_from(&proof.secret) {
                let conditions: Result<Conditions, _> = secret
                    .secret_data()
                    .tags()
                    .cloned()
                    .unwrap_or_default()
                    .try_into();
                if let Ok(conditions) = conditions {
                    let mut pubkeys = Vec::new();

                    match secret.kind() {
                        Kind::P2PK => {
                            let data_key = PublicKey::from_str(secret.secret_data().data())?;
                            pubkeys.push(data_key);
                        }
                        Kind::HTLC => {
                            // HTLC data is a hash, not a pubkey.
                            // Add the pre-image and skip slot 0 pubkey.
                            let hashed_preimage = secret.secret_data().data();
                            match hashed_to_preimage.get(hashed_preimage) {
                                Some(preimage) => proof.add_preimage(preimage.to_string()),
                                // Without the preimage only the refund path can
                                // spend it, which opens once the locktime passed
                                None if conditions
                                    .locktime
                                    .is_some_and(|locktime| locktime < unix_time()) => {}
                                None => return Err(Error::PreimageNotProvided),
                            }

                            // For HTLC, there is no slot 0 pubkey. But slot index for the tags still starts at 1!
                        }
                    }
                    if let Some(mut cond_pubkeys) = conditions.pubkeys {
                        pubkeys.append(&mut cond_pubkeys);
                    }
                    if let Some(mut refund_keys) = conditions.refund_keys {
                        pubkeys.append(&mut refund_keys);
                    }

                    if proof.p2pk_e.is_some() {
                        if let Some(last_index) = pubkeys.len().checked_sub(1) {
                            p2bk_slot(secret.kind(), last_index)?;
                        }
                    }

                    for (i, pubkey) in pubkeys.iter().enumerate() {
                        let x_only_pubkey = pubkey.x_only_public_key();

                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            p2pk_signing_keys.entry(x_only_pubkey)
                        {
                            if let Some(secret_key) = self.wallet.get_signing_key(pubkey).await? {
                                entry.insert(secret_key.clone());
                            }
                        }

                        if let Some(ephemeral_key) = proof.p2pk_e {
                            let slot = p2bk_slot(secret.kind(), i)?;
                            for signing_key in p2pk_signing_keys.values() {
                                if let Ok(r) =
                                    crate::nuts::nut28::ecdh_kdf(signing_key, &ephemeral_key, slot)
                                {
                                    if let Ok(derived_key) =
                                        crate::nuts::nut28::derive_signing_key_bip340(
                                            signing_key,
                                            &r,
                                            pubkey,
                                        )
                                    {
                                        proof.sign_p2pk(derived_key)?;
                                        break;
                                    }
                                }
                            }
                        } else if let Some(signing) = p2pk_signing_keys.get(&x_only_pubkey) {
                            proof.sign_p2pk(signing.to_owned().clone())?;
                        }
                    }

                    match secret.kind() {
                        Kind::P2PK => proof.verify_p2pk()?,
                        Kind::HTLC => proof.verify_htlc()?,
                    }

                    if conditions.sig_flag.eq(&SigFlag::SigAll) {
                        _sig_flag = SigFlag::SigAll;
                    }
                }
            }
        }

        Ok(ReceiveSaga {
            wallet: self.wallet,
            compensations: self.compensations,
            state_data: Prepared {
                operation_id: self.state_data.operation_id,
                options: opts,
                memo,
                token,
                proofs,
                proofs_amount,
                active_keyset_id,
                p2pk_signing_keys,
                v3_keys,
            },
        })
    }
}

impl<'a> ReceiveSaga<'a, Prepared> {
    /// Execute the receive operation.
    ///
    /// Stores proofs in Pending state, executes the swap, stores new proofs,
    /// and records the transaction. On failure, removes pending proofs.
    #[instrument(skip_all)]
    pub async fn execute(mut self) -> Result<ReceiveSaga<'a, Finalized>, Error> {
        tracing::info!(
            "Executing receive for operation {}",
            self.state_data.operation_id
        );

        let fee_and_amounts = self
            .wallet
            .get_keyset_fees_and_amounts_by_id(self.state_data.active_keyset_id)
            .await?;

        let keys = self
            .wallet
            .keyset_keys_with_policy(self.state_data.active_keyset_id, Default::default())
            .await?;

        let proofs = self.state_data.proofs.clone();

        let fee_breakdown = self.wallet.get_proofs_fee(&proofs).await?;

        let operation_id = self.state_data.operation_id;

        let inputs = proofs.clone();
        let mint_url = self.wallet.mint_url.clone();
        let unit = self.wallet.unit.clone();
        let mut proofs_info = super::proof_work(move || {
            inputs
                .into_iter()
                .map(|proof| {
                    ProofInfo::new_with_operations(
                        proof,
                        mint_url.clone(),
                        State::Pending,
                        unit.clone(),
                        Some(operation_id),
                        None,
                    )
                })
                .collect::<Result<Vec<_>, Error>>()
        })
        .await?;
        let proofs_ys: Vec<_> = proofs_info.iter().map(|info| info.y).collect();

        self.wallet
            .localstore
            .update_proofs(proofs_info.clone(), vec![])
            .await?;

        let mut saga = WalletSaga::new(
            operation_id,
            WalletSagaState::Receive(ReceiveSagaState::ProofsPending),
            self.state_data.proofs_amount,
            self.wallet.mint_url.clone(),
            self.wallet.unit.clone(),
            OperationData::Receive(ReceiveOperationData {
                token: self.state_data.token.clone(),
                counter_start: None,
                counter_end: None,
                amount: Some(self.state_data.proofs_amount),
                blinded_messages: None,
                input_ys: proofs_ys.clone(),
            }),
        );

        self.wallet.localstore.add_saga(saga.clone()).await?;

        add_compensation(
            &mut self.compensations,
            Box::new(RemovePendingProofs {
                localstore: self.wallet.localstore.clone(),
                proof_ys: proofs_ys.clone(),
                saga_id: operation_id,
            }),
        )
        .await;

        // Nothing has been sent to the mint yet, so a failure here is
        // definitive: release the pending inputs.
        let (pre_swap, counter_start, counter_end) = match self
            .build_swap_request(
                &fee_and_amounts,
                proofs,
                &fee_breakdown,
                &proofs_ys,
                &mut proofs_info,
            )
            .await
        {
            Ok(result) => result,
            Err(err) => {
                tracing::error!("Failed to build receive swap request: {}", err);
                execute_compensations(&mut self.compensations).await?;
                return Err(err);
            }
        };
        let swap_request = pre_swap.swap_request;

        // Record the exact counter range allocated for these outputs so
        // concurrent counter advances cannot shift the recovery window.
        let (counter_start, counter_end) =
            crate::wallet::recovery::counter_range_from_premints(&pre_swap.pre_mint_secrets)
                .unwrap_or((counter_start, counter_end));
        // Update saga state to SwapRequested BEFORE making the mint call.
        // This is write-ahead logging - if a crash occurs after this, recovery knows
        // the swap may have been attempted.
        saga.update_state(WalletSagaState::Receive(ReceiveSagaState::SwapRequested));
        if let OperationData::Receive(ref mut data) = saga.data {
            data.counter_start = Some(counter_start);
            data.counter_end = Some(counter_end);
            data.blinded_messages = Some(swap_request.outputs().clone());
            data.input_ys = swap_request.inputs().ys()?;
        }

        // Update saga state - if this fails due to version conflict, another instance
        // is processing this saga, which should not happen during normal operation.
        if !self.wallet.localstore.update_saga(saga).await? {
            return Err(Error::ConcurrentUpdate);
        }

        let total_amount = self
            .state_data
            .proofs_amount
            .checked_sub(fee_breakdown.total)
            .unwrap_or(Amount::ZERO);
        self.wallet
            .upsert_transaction(Transaction {
                mint_url: self.wallet.mint_url.clone(),
                direction: TransactionDirection::Incoming,
                amount: total_amount,
                fee: fee_breakdown.total,
                unit: self.wallet.unit.clone(),
                ys: proofs_ys.clone(),
                timestamp: unix_time(),
                memo: self.state_data.memo.clone(),
                metadata: self.state_data.options.metadata.clone(),
                quote_id: None,
                payment_request: None,
                payment_proof: None,
                payment_method: None,
                saga_id: Some(operation_id),
                status: TransactionStatus::Pending,
            })
            .await?;

        let swap_response = match self.wallet.client.post_swap(swap_request).await {
            Ok(response) => response,
            Err(err) => {
                if err.is_definitive_failure() {
                    tracing::error!("Failed to post swap request (definitive): {}", err);
                    self.wallet.mark_transaction_failed(operation_id).await?;
                    execute_compensations(&mut self.compensations).await?;
                } else {
                    tracing::warn!("Failed to post swap request (ambiguous): {}.", err,);
                }
                return Err(err);
            }
        };

        // Preserve the pending saga on an invalid response: the mint may have
        // already spent the inputs, so recovery must still be able to retry.
        validate_mint_response_signatures(
            self.wallet,
            &swap_response.signatures,
            pre_swap
                .pre_mint_secrets
                .secrets
                .iter()
                .map(|premint| &premint.blinded_message),
            SignatureAmountValidation::Exact,
        )
        .await
        .inspect_err(|err| {
            tracing::warn!(
                mint_url = %escape_log_value(&self.wallet.mint_url),
                operation = "receive",
                error = %escape_log_value(err),
                "Mint response signature validation failed"
            );
        })?;

        let mint_url = self.wallet.mint_url.clone();
        let unit = self.wallet.unit.clone();
        let premints = pre_swap.pre_mint_secrets;
        let (recv_proof_infos, total_amount) = super::proof_work(move || {
            let proofs = construct_proofs(
                swap_response.signatures,
                premints.rs(),
                premints.secrets(),
                &keys,
            )?;
            let amount = proofs.total_amount()?;
            let infos = proofs
                .into_iter()
                .zip(premints.secrets)
                .map(|(proof, premint)| {
                    let info =
                        ProofInfo::new(proof, mint_url.clone(), State::Unspent, unit.clone())?;
                    Ok::<_, Error>(match premint.derivation_index {
                        Some(index) => info.with_derivation_index(index),
                        None => info,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((infos, amount))
        })
        .await?;

        self.wallet
            .localstore
            .increment_keyset_counter(
                &self.state_data.active_keyset_id,
                recv_proof_infos.len() as u32,
            )
            .await?;

        let fee = self.state_data.proofs_amount - total_amount;

        self.wallet
            .localstore
            .update_proofs(recv_proof_infos, proofs_ys.clone())
            .await?;

        self.wallet
            .upsert_transaction(Transaction {
                mint_url: self.wallet.mint_url.clone(),
                direction: TransactionDirection::Incoming,
                amount: total_amount,
                fee,
                unit: self.wallet.unit.clone(),
                ys: proofs_ys,
                timestamp: unix_time(),
                memo: self.state_data.memo.clone(),
                metadata: self.state_data.options.metadata.clone(),
                quote_id: None,
                payment_request: None,
                payment_proof: None,
                payment_method: None,
                saga_id: Some(operation_id),
                status: TransactionStatus::Completed,
            })
            .await?;

        clear_compensations(&mut self.compensations).await;

        if let Err(e) = self.wallet.localstore.delete_saga(&operation_id).await {
            tracing::warn!(
                "Failed to delete receive saga {}: {}. Will be cleaned up on recovery.",
                operation_id,
                e
            );
            // Don't fail the receive if saga deletion fails - orphaned saga is harmless.
        }

        Ok(ReceiveSaga {
            wallet: self.wallet,
            compensations: self.compensations,
            state_data: Finalized {
                amount: total_amount,
            },
        })
    }

    /// Build the swap request and sign its inputs
    ///
    /// Persists the signed v3 witnesses so restart recovery can replay the
    /// same request.
    async fn build_swap_request(
        &mut self,
        fee_and_amounts: &FeeAndAmounts,
        proofs: Proofs,
        fee_breakdown: &ProofsFeeBreakdown,
        proofs_ys: &[ProofId],
        proofs_info: &mut [ProofInfo],
    ) -> Result<(PreSwap, u32, u32), Error> {
        let plan = self
            .wallet
            .plan_swap(
                self.state_data.active_keyset_id,
                fee_and_amounts,
                None,
                self.state_data.options.amount_split_target.clone(),
                &proofs,
                None,
                false,
                false,
                fee_breakdown,
                None,
            )
            .await?;

        let (mut pre_swap, counter_start, counter_end) = self
            .wallet
            .create_swap(
                self.state_data.active_keyset_id,
                fee_and_amounts,
                proofs,
                plan,
                fee_breakdown,
            )
            .await?;

        // Determine if SigAll signing is needed
        let sig_flag = self.determine_sig_flag()?;
        if sig_flag == SigFlag::SigAll {
            for blinded_message in pre_swap.swap_request.outputs_mut() {
                for signing_key in self.state_data.p2pk_signing_keys.values() {
                    // Sign the outputs of the swap using standard P2PK since output
                    // P2BK requires ephemeral keys which is handled at creation.
                    blinded_message.sign_p2pk(signing_key.to_owned().clone())?
                }
            }
        }

        let mut swap_request = pre_swap.swap_request;
        if !self.state_data.v3_keys.is_empty() {
            let ys = proofs_ys.to_vec();
            let received = std::mem::take(&mut self.state_data.v3_keys);
            swap_request = super::proof_work(move || {
                use cdk_common::nut00::transaction::{
                    blinded_outputs, proof_inputs_with_ys, Transaction,
                };

                let tx = Transaction::new(
                    proof_inputs_with_ys(swap_request.inputs(), &ys)?,
                    blinded_outputs(swap_request.outputs()),
                )?;
                Wallet::sign_v3_swap_inputs(
                    &tx,
                    swap_request.inputs_mut(),
                    Default::default(),
                    &received,
                )?;
                Ok(swap_request)
            })
            .await?;
            // Keep the authorization before dispatch so restart recovery can
            // replay the same transaction without the receiver's private keys.
            for (info, signed) in proofs_info.iter_mut().zip(swap_request.inputs()) {
                info.proof.witness = signed.witness.clone();
            }
            self.wallet
                .localstore
                .update_proofs(proofs_info.to_vec(), vec![])
                .await?;
        }

        pre_swap.swap_request = swap_request;
        Ok((pre_swap, counter_start, counter_end))
    }

    /// Determine the signature flag based on the proofs
    fn determine_sig_flag(&self) -> Result<SigFlag, Error> {
        for proof in &self.state_data.proofs {
            if let Ok(secret) =
                <crate::secret::Secret as TryInto<crate::nuts::nut10::Secret>>::try_into(
                    proof.secret.clone(),
                )
            {
                let conditions: Result<Conditions, _> = secret
                    .secret_data()
                    .tags()
                    .cloned()
                    .unwrap_or_default()
                    .try_into();
                if let Ok(conditions) = conditions {
                    if conditions.sig_flag == SigFlag::SigAll {
                        return Ok(SigFlag::SigAll);
                    }
                }
            }
        }
        Ok(SigFlag::SigInputs)
    }
}

impl<'a> ReceiveSaga<'a, Finalized> {
    /// Consume the saga and return the received amount
    pub fn into_amount(self) -> Amount {
        self.state_data.amount
    }
}

// Required import for PublicKey::from_str
use std::str::FromStr;

impl<S: std::fmt::Debug> std::fmt::Debug for ReceiveSaga<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReceiveSaga")
            .field("state_data", &self.state_data)
            .finish_non_exhaustive()
    }
}

/// The NUT-18 payee check for a pre-v3 proof paying a locked request
///
/// The proof must carry the spending conditions of the request's `nut10`
/// option. A request without that option cannot be paid from a pre-v3 keyset.
///
/// A proof carrying a NUT-28 ephemeral key locks to blinded keys, so its
/// keys are unblinded with `signing_keys` before the comparison.
fn check_requested_legacy_proof(
    proof: &crate::nuts::Proof,
    lock: &crate::nuts::nut18::PaymentRequestLock,
    signing_keys: &[SecretKey],
) -> Result<(), Error> {
    let request = lock.nut10.as_ref().ok_or(Error::NutrootRequiresV3Keyset)?;
    let requested = crate::nuts::SpendingConditions::try_from(crate::nuts::nut10::Secret::from(
        request.clone(),
    ))?;
    let paid = crate::nuts::SpendingConditions::try_from(&proof.secret)
        .map_err(|_| Error::PaymentRequestLockMismatch)?;
    let paid = match proof.p2pk_e {
        Some(ephemeral_key) => {
            unblind_requested_keys(paid, &requested, &ephemeral_key, signing_keys)
                .ok_or(Error::PaymentRequestLockMismatch)?
        }
        None => paid,
    };
    match paid == requested {
        true => Ok(()),
        false => Err(Error::PaymentRequestLockMismatch),
    }
}

/// Replace the NUT-28 blinded keys of `paid` with the keys `requested` names
///
/// Each slot must hold the requested key blinded for `ephemeral_key`. Only
/// the holder of a key can derive its blinding factor, so a slot whose key is
/// not among `signing_keys` cannot be verified and fails the check, as does a
/// different number of slots.
fn unblind_requested_keys(
    mut paid: crate::nuts::SpendingConditions,
    requested: &crate::nuts::SpendingConditions,
    ephemeral_key: &PublicKey,
    signing_keys: &[SecretKey],
) -> Option<crate::nuts::SpendingConditions> {
    let kind = paid.kind();
    if kind != requested.kind() {
        return None;
    }
    let mut requested = requested.clone();
    let requested_keys = locking_slots(&mut requested);
    let paid_keys = locking_slots(&mut paid);
    if paid_keys.len() != requested_keys.len() {
        return None;
    }
    for (index, (paid_key, requested_key)) in paid_keys.into_iter().zip(requested_keys).enumerate()
    {
        let slot = p2bk_slot(kind, index).ok()?;
        let x_only = requested_key.x_only_public_key();
        let blinded_as_requested = signing_keys
            .iter()
            .filter(|key| key.x_only_public_key().0 == x_only)
            .any(|key| {
                crate::nuts::nut28::ecdh_kdf(key, ephemeral_key, slot)
                    .and_then(|r| crate::nuts::nut28::blind_public_key(requested_key, &r))
                    .is_ok_and(|blinded| blinded == *paid_key)
            });
        if !blinded_as_requested {
            return None;
        }
        *paid_key = *requested_key;
    }
    Some(paid)
}

/// The keys of spending conditions in NUT-28 slot order
///
/// HTLC conditions have no key in their data, see [`p2bk_slot`].
fn locking_slots(conditions: &mut crate::nuts::SpendingConditions) -> Vec<&mut PublicKey> {
    let (data, conditions) = match conditions {
        crate::nuts::SpendingConditions::P2PKConditions { data, conditions } => {
            (Some(data), conditions)
        }
        crate::nuts::SpendingConditions::HTLCConditions { conditions, .. } => (None, conditions),
    };
    data.into_iter()
        .chain(conditions.iter_mut().flat_map(|conditions| {
            conditions
                .pubkeys
                .iter_mut()
                .flatten()
                .chain(conditions.refund_keys.iter_mut().flatten())
        }))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cdk_common::wallet::{ReceiveSagaState, TransactionId, TransactionStatus, WalletSagaState};

    use crate::amount::SplitTarget;
    use crate::dhke::{hash_to_curve, sign_message};
    use crate::nuts::{
        nut00, BlindSignature, PreMintSecrets, Proof, SecretKey, State, SwapResponse,
    };
    use crate::wallet::test_utils::{
        create_test_db, create_test_wallet_with_mock_seed, test_keyset_id, test_mint_info,
        test_proof, MockMintConnector,
    };
    use crate::wallet::ReceiveOptions;
    use crate::{Amount, Error, Wallet};

    async fn receive_fixture() -> (Wallet, Arc<MockMintConnector>, Proof, BlindSignature) {
        let db = create_test_db().await;
        let mock = Arc::new(MockMintConnector::new());
        mock.enable_mint_signing();
        let keyset_id = mock.keysets.lock().unwrap()[0].id;
        let seed = [42; 64];
        let wallet = create_test_wallet_with_mock_seed(db, mock.clone(), seed).await;
        let amount = Amount::from(2);
        let mint_key = mock.mint_signing_keys.lock().unwrap().as_ref().unwrap()[&amount].clone();

        let mut input = test_proof(keyset_id, 2);
        let message_point = hash_to_curve(input.secret.as_bytes()).unwrap().into();
        input.c = sign_message(&mint_key, &message_point).unwrap();

        let premints = PreMintSecrets::restore_batch(keyset_id, &seed, 0, 1).unwrap();
        let blinded_message = premints.blinded_messages()[0].blinded_secret;
        let signature = BlindSignature::new(
            amount,
            sign_message(&mint_key, &blinded_message).unwrap(),
            keyset_id,
            &blinded_message,
            &mint_key,
        )
        .unwrap();

        (wallet, mock, input, signature)
    }

    async fn receive_response(
        wallet: &Wallet,
        mock: &MockMintConnector,
        input: &Proof,
        signatures: Vec<BlindSignature>,
    ) -> Result<Amount, Error> {
        mock.set_post_swap_response(Ok(SwapResponse { signatures }));
        wallet
            .receive_proofs(
                vec![input.clone()],
                ReceiveOptions {
                    amount_split_target: SplitTarget::Values(vec![Amount::from(2)]),
                    ..Default::default()
                },
                None,
                None,
            )
            .await
    }

    async fn assert_receive_pending(wallet: &Wallet, input: &Proof) {
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);
        let sagas = wallet.localstore.get_incomplete_sagas().await.unwrap();
        assert_eq!(sagas.len(), 1);
        assert_eq!(
            sagas[0].state,
            WalletSagaState::Receive(ReceiveSagaState::SwapRequested)
        );
        let proofs = wallet
            .localstore
            .get_reserved_proofs(&sagas[0].id)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].proof, *input);
        assert_eq!(proofs[0].state, State::Pending);
        let transaction = wallet
            .localstore
            .get_transaction(TransactionId::from_saga_id(sagas[0].id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(transaction.status, TransactionStatus::Pending);
    }

    /// A pre-v3 proof paying a locked request carries the spending
    /// conditions of the request's `nut10` option; a request without that
    /// option cannot be paid from a pre-v3 keyset (NUT-18).
    #[tokio::test]
    async fn test_requested_payment_checks_pre_v3_proofs_against_the_lock() {
        use crate::nuts::nut18::{Nut10SecretRequest, NutrootOption, PaymentRequestLock};
        use crate::nuts::SpendingConditions;

        let (wallet, mock, bearer, signature) = receive_fixture().await;
        let mint_key =
            mock.mint_signing_keys.lock().unwrap().as_ref().unwrap()[&Amount::from(2)].clone();
        let locked_to = |key: &SecretKey| {
            let conditions = SpendingConditions::new_p2pk(key.public_key(), None);
            let mut proof = bearer.clone();
            proof.secret = conditions.clone().try_into().unwrap();
            let message_point = hash_to_curve(proof.secret.as_bytes()).unwrap().into();
            proof.c = sign_message(&mint_key, &message_point).unwrap();
            (proof, Nut10SecretRequest::try_from(conditions).unwrap())
        };
        let receiver = SecretKey::generate();
        let (paid, nut10) = locked_to(&receiver);
        let (paid_to_another, _) = locked_to(&SecretKey::generate());
        let nutroot = NutrootOption {
            k: receiver.public_key(),
            l: None,
            b: None,
        };
        let options = |lock: PaymentRequestLock| ReceiveOptions {
            amount_split_target: SplitTarget::Values(vec![Amount::from(2)]),
            signing_keys: vec![receiver.clone()],
            payment_request_lock: Some(lock),
            ..Default::default()
        };
        let both = PaymentRequestLock {
            nut10: Some(nut10.clone()),
            nutroot: Some(nutroot.clone()),
        };

        let refused = [
            (bearer.clone(), nutroot.clone().into()),
            (paid.clone(), nutroot.into()),
            (bearer.clone(), nut10.clone().into()),
            (paid_to_another.clone(), nut10.clone().into()),
            (bearer.clone(), both.clone()),
            (paid_to_another, both.clone()),
        ];
        for (index, (proof, lock)) in refused.into_iter().enumerate() {
            let expects_v3 = lock.nut10.is_none();
            let result = wallet
                .receive_proofs(vec![proof], options(lock), None, None)
                .await;
            match expects_v3 {
                true => assert!(
                    matches!(result, Err(Error::NutrootRequiresV3Keyset)),
                    "{index}: {result:?}"
                ),
                false => assert!(
                    matches!(result, Err(Error::PaymentRequestLockMismatch)),
                    "{index}: {result:?}"
                ),
            }
        }
        assert!(mock.captured_swap_requests().is_empty());
        assert!(wallet
            .localstore
            .get_incomplete_sagas()
            .await
            .unwrap()
            .is_empty());

        // The requested lock is accepted, and an unlocked request checks
        // nothing.
        mock.set_post_swap_response(Ok(SwapResponse {
            signatures: vec![signature.clone()],
        }));
        let amount = wallet
            .receive_proofs(vec![paid], options(both), None, None)
            .await
            .unwrap();
        assert_eq!(amount, Amount::from(2));
        assert_eq!(mock.captured_swap_requests().len(), 1);
    }

    /// The spending conditions with every key blinded for `ephemeral_key`,
    /// as a NUT-28 sender locks them.
    fn p2bk_blinded(
        conditions: &crate::nuts::SpendingConditions,
        ephemeral_key: &SecretKey,
    ) -> crate::nuts::SpendingConditions {
        use crate::nuts::nut28::{blind_public_key, ecdh_kdf};

        let kind = conditions.kind();
        let mut blinded = conditions.clone();
        for (index, key) in super::locking_slots(&mut blinded).into_iter().enumerate() {
            let slot = crate::wallet::util::p2bk_slot(kind, index).unwrap();
            let r = ecdh_kdf(ephemeral_key, key, slot).unwrap();
            *key = blind_public_key(key, &r).unwrap();
        }
        blinded
    }

    #[tokio::test]
    async fn test_requested_payment_accepts_p2bk_blinded_lock() {
        use crate::nuts::nut18::{Nut10SecretRequest, PaymentRequestLock};
        use crate::nuts::SpendingConditions;

        let (wallet, mock, bearer, signature) = receive_fixture().await;
        let mint_key =
            mock.mint_signing_keys.lock().unwrap().as_ref().unwrap()[&Amount::from(2)].clone();
        let receiver = SecretKey::generate();
        let requested = SpendingConditions::new_p2pk(receiver.public_key(), None);
        let lock: PaymentRequestLock = Nut10SecretRequest::try_from(requested.clone())
            .unwrap()
            .into();
        let paid_to = |key: &SecretKey| {
            let ephemeral_key = SecretKey::generate();
            let conditions = SpendingConditions::new_p2pk(key.public_key(), None);
            let mut proof = bearer.clone();
            proof.secret = p2bk_blinded(&conditions, &ephemeral_key)
                .try_into()
                .unwrap();
            proof.p2pk_e = Some(ephemeral_key.public_key());
            let message_point = hash_to_curve(proof.secret.as_bytes()).unwrap().into();
            proof.c = sign_message(&mint_key, &message_point).unwrap();
            proof
        };
        let options = |signing_keys: Vec<SecretKey>| ReceiveOptions {
            amount_split_target: SplitTarget::Values(vec![Amount::from(2)]),
            signing_keys,
            payment_request_lock: Some(lock.clone()),
            ..Default::default()
        };
        let paid = paid_to(&receiver);

        // Blinded to another key, stripped of its ephemeral key, or without
        // the key that unblinds it, the proof does not show the requested lock.
        let other = SecretKey::generate();
        let mut stripped = paid.clone();
        stripped.p2pk_e = None;
        let refused = [
            (paid_to(&other), vec![receiver.clone(), other.clone()]),
            (stripped, vec![receiver.clone()]),
            (paid.clone(), vec![other]),
        ];
        for (index, (proof, signing_keys)) in refused.into_iter().enumerate() {
            let result = wallet
                .receive_proofs(vec![proof], options(signing_keys), None, None)
                .await;
            assert!(
                matches!(result, Err(Error::PaymentRequestLockMismatch)),
                "{index}: {result:?}"
            );
        }
        assert!(mock.captured_swap_requests().is_empty());

        mock.set_post_swap_response(Ok(SwapResponse {
            signatures: vec![signature],
        }));
        let amount = wallet
            .receive_proofs(vec![paid], options(vec![receiver]), None, None)
            .await
            .unwrap();
        assert_eq!(amount, Amount::from(2));
        assert_eq!(mock.captured_swap_requests().len(), 1);
    }

    #[test]
    fn test_requested_p2bk_lock_is_checked_slot_by_slot() {
        use crate::nuts::nut18::{Nut10SecretRequest, PaymentRequestLock};
        use crate::nuts::{Conditions, SpendingConditions};

        let keys: Vec<SecretKey> = (0..3).map(|_| SecretKey::generate()).collect();
        let locktime = cdk_common::util::unix_time() + 3600;
        let conditions = |locktime: u64, pubkey: &SecretKey, refund: &SecretKey| {
            Conditions::new(
                Some(locktime),
                Some(vec![pubkey.public_key()]),
                Some(vec![refund.public_key()]),
                None,
                None,
                None,
            )
            .unwrap()
        };
        let preimage = "00".repeat(32);
        let p2pk = |locktime: u64, pubkey: &SecretKey, refund: &SecretKey| {
            SpendingConditions::new_p2pk(
                keys[0].public_key(),
                Some(conditions(locktime, pubkey, refund)),
            )
        };
        let htlc = |locktime: u64, pubkey: &SecretKey, refund: &SecretKey| {
            SpendingConditions::new_htlc(
                preimage.clone(),
                Some(conditions(locktime, pubkey, refund)),
            )
            .unwrap()
        };
        let ephemeral_key = SecretKey::generate();
        let check = |paid: &SpendingConditions,
                     requested: &SpendingConditions,
                     signing_keys: &[SecretKey]| {
            let mut proof = test_proof(test_keyset_id(), 2);
            proof.secret = p2bk_blinded(paid, &ephemeral_key).try_into().unwrap();
            proof.p2pk_e = Some(ephemeral_key.public_key());
            let lock: PaymentRequestLock = Nut10SecretRequest::try_from(requested.clone())
                .unwrap()
                .into();
            super::check_requested_legacy_proof(&proof, &lock, signing_keys)
        };

        for build in [&p2pk as &dyn Fn(u64, &SecretKey, &SecretKey) -> _, &htlc] {
            let requested = build(locktime, &keys[1], &keys[2]);
            assert!(check(&requested, &requested, &keys).is_ok());

            let refused = [
                // A slot the receiver cannot unblind.
                (requested.clone(), &keys[..2]),
                // The requested keys in other slots.
                (build(locktime, &keys[2], &keys[1]), &keys[..]),
                // Requested keys, other conditions.
                (build(locktime + 1, &keys[1], &keys[2]), &keys[..]),
            ];
            for (index, (paid, signing_keys)) in refused.into_iter().enumerate() {
                let result = check(&paid, &requested, signing_keys);
                assert!(
                    matches!(result, Err(Error::PaymentRequestLockMismatch)),
                    "{index}: {result:?}"
                );
            }
        }
        // The lock kind is part of the request.
        let result = check(
            &htlc(locktime, &keys[1], &keys[2]),
            &p2pk(locktime, &keys[1], &keys[2]),
            &keys,
        );
        assert!(matches!(result, Err(Error::PaymentRequestLockMismatch)));
    }

    #[tokio::test]
    async fn test_receive_compensates_failure_before_dispatch() {
        let (wallet, mock, input, signature) = receive_fixture().await;
        // The split target exceeds the input, so building the swap request
        // fails after the inputs were stored as pending.
        let result = wallet
            .receive_proofs(
                vec![input.clone()],
                ReceiveOptions {
                    amount_split_target: SplitTarget::Values(vec![Amount::from(4)]),
                    ..Default::default()
                },
                None,
                None,
            )
            .await;
        assert!(result.is_err(), "{result:?}");
        assert!(mock.captured_swap_requests().is_empty());
        assert!(wallet
            .localstore
            .get_incomplete_sagas()
            .await
            .unwrap()
            .is_empty());
        assert!(wallet
            .localstore
            .get_proofs(None, None, None, None)
            .await
            .unwrap()
            .is_empty());

        // The proof stays receivable.
        let amount = receive_response(&wallet, &mock, &input, vec![signature])
            .await
            .unwrap();
        assert_eq!(amount, Amount::from(2));
    }

    #[tokio::test]
    async fn test_receive_rejects_excess_proofs_before_hashing_or_storage() {
        let (wallet, mock, proof, _) = receive_fixture().await;
        let max = crate::wallet::MAX_RECEIVE_PROOFS;
        let result = wallet
            .receive_proofs(vec![proof; max + 1], ReceiveOptions::default(), None, None)
            .await;
        assert!(
            matches!(result, Err(Error::MaxInputsExceeded { actual, max: limit }) if actual == max + 1 && limit == max)
        );
        assert!(wallet
            .localstore
            .get_incomplete_sagas()
            .await
            .unwrap()
            .is_empty());
        assert!(mock.captured_swap_requests().is_empty());
    }

    #[tokio::test]
    async fn test_receive_respects_lower_mint_input_limit() {
        let (wallet, mock, input, signature) = receive_fixture().await;
        mock.set_mint_info_response(Ok(test_mint_info().max_array_length(0)));
        let result = receive_response(&wallet, &mock, &input, vec![signature]).await;
        assert!(matches!(
            result,
            Err(Error::MaxInputsExceeded { actual: 1, max: 0 })
        ));
        assert!(mock.captured_swap_requests().is_empty());
        assert!(wallet
            .localstore
            .get_incomplete_sagas()
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn test_receive_rejects_duplicate_inputs_without_side_effects() {
        for different_amount in [false, true] {
            let (wallet, mock, input, signature) = receive_fixture().await;
            let mut duplicate = input.clone();
            if different_amount {
                // Uniqueness depends on Y, not equality of the entire proof.
                duplicate.amount = Amount::from(1);
            }
            mock.set_post_swap_response(Err(Error::DuplicateInputs));
            let result = wallet
                .receive_proofs(
                    vec![input.clone(), duplicate],
                    ReceiveOptions::default(),
                    None,
                    None,
                )
                .await;
            assert!(
                matches!(result, Err(Error::NUT00(nut00::Error::DuplicateProofs))),
                "{result:?}"
            );
            assert!(mock.captured_swap_requests().is_empty());
            assert!(wallet
                .localstore
                .get_incomplete_sagas()
                .await
                .unwrap()
                .is_empty());
            assert!(wallet
                .localstore
                .list_transactions(None, None, None)
                .await
                .unwrap()
                .is_empty());
            assert!(wallet
                .localstore
                .get_proofs(None, None, None, None)
                .await
                .unwrap()
                .is_empty());

            // Rejection must leave the original proof usable for a valid receive.
            let amount = receive_response(&wallet, &mock, &input, vec![signature])
                .await
                .unwrap();
            assert_eq!(amount, Amount::from(2));
            assert_eq!(wallet.total_balance().await.unwrap(), amount);
        }
    }

    #[tokio::test]
    async fn test_receive_rejects_invalid_dleq_and_preserves_recovery() {
        let (wallet, mock, input, valid_signature) = receive_fixture().await;
        let mut invalid_signature = valid_signature.clone();
        invalid_signature.dleq.as_mut().unwrap().e = SecretKey::from_slice(&[3; 32]).unwrap();

        let result = receive_response(&wallet, &mock, &input, vec![invalid_signature]).await;
        assert!(
            matches!(result, Err(Error::CouldNotVerifyDleq)),
            "{result:?}"
        );
        assert_receive_pending(&wallet, &input).await;

        // The mint may have spent the inputs even though its response was invalid.
        // Keep the request so recovery can obtain valid signatures later.
        mock.set_post_swap_response(Ok(SwapResponse {
            signatures: vec![valid_signature],
        }));
        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(2));
        assert!(wallet
            .localstore
            .get_incomplete_sagas()
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn test_receive_rejects_signature_with_mismatched_amount() {
        let (wallet, mock, input, mut signature) = receive_fixture().await;
        signature.amount = Amount::from(1);
        signature.dleq = None;

        let result = receive_response(&wallet, &mock, &input, vec![signature]).await;
        assert!(
            matches!(result, Err(Error::InvalidMintResponse(_))),
            "{result:?}"
        );
        assert_receive_pending(&wallet, &input).await;
    }

    #[tokio::test]
    async fn test_receive_rejects_signature_with_mismatched_keyset() {
        let (wallet, mock, input, mut signature) = receive_fixture().await;
        signature.keyset_id = test_keyset_id();
        signature.dleq = None;

        let result = receive_response(&wallet, &mock, &input, vec![signature]).await;
        assert!(
            matches!(result, Err(Error::InvalidMintResponse(_))),
            "{result:?}"
        );
        assert_receive_pending(&wallet, &input).await;
    }

    #[tokio::test]
    async fn test_receive_rejects_signature_count_mismatch() {
        for extra_signature in [false, true] {
            let (wallet, mock, input, signature) = receive_fixture().await;
            let signatures = match extra_signature {
                true => vec![signature.clone(), signature],
                false => vec![],
            };
            let result = receive_response(&wallet, &mock, &input, signatures).await;
            assert!(
                matches!(result, Err(Error::InvalidMintResponse(_))),
                "{result:?}"
            );
            assert_receive_pending(&wallet, &input).await;
        }
    }

    #[tokio::test]
    async fn test_receive_accepts_valid_signatures_with_optional_dleq() {
        for include_dleq in [true, false] {
            let (wallet, mock, input, mut signature) = receive_fixture().await;
            if !include_dleq {
                signature.dleq = None;
            }

            let amount = receive_response(&wallet, &mock, &input, vec![signature])
                .await
                .unwrap();
            assert_eq!(amount, Amount::from(2));
            assert_eq!(wallet.total_balance().await.unwrap(), amount);
            assert!(wallet
                .localstore
                .get_incomplete_sagas()
                .await
                .unwrap()
                .is_empty());
            let proofs = wallet.get_unspent_proofs().await.unwrap();
            assert_eq!(proofs.len(), 1);
            let mint_key =
                mock.mint_signing_keys.lock().unwrap().as_ref().unwrap()[&amount].clone();
            crate::dhke::verify_message(&mint_key, proofs[0].c, proofs[0].secret.as_bytes())
                .unwrap();
        }
    }

    #[tokio::test]
    async fn test_receive_p2bk_strips_p2pk_e_before_post_swap() {
        let (wallet, mock, mut input, signature) = receive_fixture().await;

        let receiver_sk = SecretKey::from_slice(&[7; 32]).unwrap();
        let receiver_pk = receiver_sk.public_key();
        let ephemeral_sk = SecretKey::from_slice(&[9; 32]).unwrap();
        let ephemeral_pk = ephemeral_sk.public_key();

        let r = crate::nuts::nut28::ecdh_kdf(&ephemeral_sk, &receiver_pk, 0).unwrap();
        let blinded_pk = crate::nuts::nut28::blind_public_key(&receiver_pk, &r).unwrap();
        let conditions = crate::nuts::SpendingConditions::new_p2pk(blinded_pk, None);

        let nut10_secret: crate::nuts::nut10::Secret = conditions.try_into().unwrap();
        input.secret = nut10_secret.try_into().unwrap();
        input.p2pk_e = Some(ephemeral_pk);

        mock.set_post_swap_response(Ok(SwapResponse {
            signatures: vec![signature],
        }));

        let amount = wallet
            .receive_proofs(
                vec![input],
                ReceiveOptions {
                    amount_split_target: SplitTarget::Values(vec![Amount::from(2)]),
                    signing_keys: vec![receiver_sk],
                    ..Default::default()
                },
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(amount, Amount::from(2));

        let swap_requests = mock.captured_swap_requests();
        assert_eq!(swap_requests.len(), 1);
        let sent_inputs = swap_requests[0].inputs();
        assert_eq!(sent_inputs.len(), 1);
        assert!(sent_inputs[0].p2pk_e.is_none());
        assert!(sent_inputs[0].verify_p2pk().is_ok());
    }
}
