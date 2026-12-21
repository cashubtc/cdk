//! Mint (Issue) Saga - Type State Pattern Implementation
//!
//! This module implements the saga pattern for mint operations using the typestate
//! pattern to enforce valid state transitions at compile-time.
//!
//! # State Flow
//!
//! ```text
//! [saga created] ──► SecretsPrepared ──► MintRequested ──► [completed]
//!                         │                    │
//!                         │                    ├─ replay succeeds ────► [completed]
//!                         │                    ├─ restore succeeds ────► [completed]
//!                         │                    └─ restore fails ──────► [compensated] (proofs may be lost*)
//!                         │
//!                         └─ recovery ────────────────────────────────► [compensated]
//! ```
//!
//! *Note: If restore fails after MintRequested, proofs may have been issued but not recovered.
//! Run `wallet.restore()` to attempt full recovery.
//!
//! # States
//!
//! | State | Description |
//! |-------|-------------|
//! | `SecretsPrepared` | Pre-mint secrets created and counter incremented, ready to request signatures |
//! | `MintRequested` | Mint request sent to mint, awaiting signatures for new proofs |
//!
//! # Recovery Outcomes
//!
//! | Outcome | Description |
//! |---------|-------------|
//! | `[completed]` | Minting succeeded, new proofs saved to wallet |
//! | `[compensated]` | Minting failed or rolled back, quote released |

use std::collections::HashMap;

use cdk_common::nut00::transaction::MintQuoteState as QuoteInputState;
use cdk_common::nut00::KnownMethod;
use cdk_common::nuts::nut10::nutroot::sign_input_key_path;
use cdk_common::wallet::{
    IssueSagaState, MintOperationData, OperationData, ProofInfo, Transaction, TransactionDirection,
    TransactionStatus, WalletSaga, WalletSagaState,
};
use cdk_common::{PaymentMethod, SecretKey};
use tracing::instrument;

use self::compensation::{MintCompensation, ReleaseMintQuote};
use self::state::{Finalized, Initial, Prepared, PreparedMintRequest};
use crate::amount::SplitTarget;
use crate::dhke::{construct_proofs, hash_secret_to_curve};
use crate::nuts::nut00::ProofsMethods;
use crate::nuts::nut02::{Id, KeySetVersion};
use crate::nuts::{MintRequest, PreMintSecrets, Proofs, SpendingConditions, State};
use crate::util::unix_time;
use crate::wallet::blind_signature::{
    validate_mint_response_signatures, SignatureAmountValidation,
};
use crate::wallet::saga::{
    add_compensation, clear_compensations, execute_compensations, new_compensations, Compensations,
};
use crate::wallet::MintQuote;
use crate::{Amount, Error, Wallet};

pub(crate) mod compensation;
pub(crate) mod resume;
pub(crate) mod state;

/// Reject spending conditions on a v3 keyset
///
/// A v3 secret is a curve point, so it cannot encode spending conditions.
fn ensure_conditions_supported(
    keyset_id: Id,
    spending_conditions: Option<&SpendingConditions>,
) -> Result<(), Error> {
    if spending_conditions.is_some() && keyset_id.get_version() == KeySetVersion::Version02 {
        return Err(Error::InvalidSpendConditions(
            "spending conditions are not supported on v3 keysets".to_string(),
        ));
    }

    Ok(())
}

fn should_retry_with_legacy_quote_signature(error: &Error) -> bool {
    matches!(
        error,
        Error::SignatureMissingOrInvalid
            | Error::NUT20(crate::nuts::nut20::Error::InvalidSignature)
            | Error::NUT20(crate::nuts::nut20::Error::SignatureMissing)
    )
}

/// npub.cash quotes may be unlocked at the mint even while the wallet carries
/// a signing-key provenance marker (stale marker from an earlier sync, or a
/// server whose lock state changed). Mints that reject signatures on unlocked
/// quotes answer unsigned requests, so retry without the signature as a last
/// resort. Locked quotes reject the same way, so this never mints a locked
/// quote without authorization.
#[cfg(feature = "npubcash")]
async fn post_unsigned_mint_fallback(
    wallet: &Wallet,
    payment_method: &PaymentMethod,
    quote_info: &MintQuote,
    request: &crate::nuts::MintRequest<String>,
) -> Option<crate::nuts::MintResponse> {
    match wallet.npubcash_quote_key(&quote_info.id).await {
        Ok(Some(_)) => (),
        _ => return None,
    }

    let mut unsigned_request = request.clone();
    unsigned_request.signature = None;

    match wallet
        .client
        .post_mint(payment_method, unsigned_request)
        .await
    {
        Ok(response) => {
            tracing::info!(
                "Mint request succeeded unsigned after signature rejection; npub.cash quote {} is not locked",
                quote_info.id
            );
            Some(response)
        }
        Err(error) => {
            tracing::debug!(
                "Unsigned npub.cash mint retry for quote {} also failed: {}",
                quote_info.id,
                error
            );
            None
        }
    }
}

/// v3 mint requests sign a transcript; the legacy NUT-20 retry never applies
fn v3_outputs(outputs: &[crate::nuts::BlindedMessage]) -> bool {
    outputs
        .iter()
        .any(|output| output.keyset_id.get_version() == KeySetVersion::Version02)
}

async fn post_mint_request_with_legacy_fallback(
    wallet: &Wallet,
    payment_method: &PaymentMethod,
    mint_request: &PreparedMintRequest,
) -> Result<crate::nuts::MintResponse, Error> {
    match mint_request {
        PreparedMintRequest::Single {
            request,
            quote_info,
            ..
        } => match wallet
            .client
            .post_mint(payment_method, request.clone())
            .await
        {
            Ok(response) => Ok(response),
            Err(error)
                if should_retry_with_legacy_quote_signature(&error)
                    && !v3_outputs(&request.outputs) =>
            {
                let secret_key = match wallet.mint_quote_signing_key(quote_info).await {
                    Ok(Some(secret_key)) => secret_key,
                    Ok(None) => return Err(error),
                    Err(fallback_error) => {
                        tracing::warn!(
                            original_error = %error,
                            fallback_error = %fallback_error,
                            "Could not prepare legacy mint quote signature retry; returning original mint error"
                        );
                        return Err(error);
                    }
                };

                tracing::info!(
                    "Mint request rejected with new NUT-20 signature format; retrying legacy format"
                );

                let mut retry_request = request.clone();
                if let Err(fallback_error) = retry_request.sign_legacy(secret_key) {
                    tracing::warn!(
                        original_error = %error,
                        fallback_error = %fallback_error,
                        "Could not sign legacy mint quote retry; returning original mint error"
                    );
                    return Err(error);
                }

                match wallet.client.post_mint(payment_method, retry_request).await {
                    Ok(response) => Ok(response),
                    Err(fallback_error) => {
                        tracing::warn!(
                            original_error = %error,
                            fallback_error = %fallback_error,
                            "Legacy mint quote signature retry failed; returning original mint error"
                        );
                        #[cfg(feature = "npubcash")]
                        if let Some(response) =
                            post_unsigned_mint_fallback(wallet, payment_method, quote_info, request)
                                .await
                        {
                            return Ok(response);
                        }
                        Err(error)
                    }
                }
            }
            Err(error) => Err(error),
        },
        PreparedMintRequest::Batch {
            request,
            quote_infos,
            ..
        } => {
            match wallet
                .client
                .post_batch_mint(payment_method, request.clone())
                .await
            {
                Ok(response) => Ok(response),
                Err(error)
                    if should_retry_with_legacy_quote_signature(&error)
                        && !v3_outputs(&request.outputs) =>
                {
                    let legacy_signatures = match legacy_batch_signatures(
                        wallet,
                        request,
                        quote_infos,
                    )
                    .await
                    {
                        Ok(Some(legacy_signatures)) => legacy_signatures,
                        Ok(None) => return Err(error),
                        Err(fallback_error) => {
                            tracing::warn!(
                                original_error = %error,
                                fallback_error = %fallback_error,
                                "Could not prepare legacy batch mint quote signature retry; returning original mint error"
                            );
                            return Err(error);
                        }
                    };

                    tracing::info!(
                        "Batch mint request rejected with new NUT-20 signature format; retrying legacy format"
                    );

                    let mut retry_request = request.clone();
                    retry_request.signatures = Some(legacy_signatures);

                    wallet
                        .client
                        .post_batch_mint(payment_method, retry_request)
                        .await
                        .map_err(|fallback_error| {
                            tracing::warn!(
                                original_error = %error,
                                fallback_error = %fallback_error,
                                "Legacy batch mint quote signature retry failed; returning original mint error"
                            );
                            error
                        })
                }
                Err(error) => Err(error),
            }
        }
    }
}

async fn legacy_batch_signatures(
    wallet: &Wallet,
    request: &crate::nuts::BatchMintRequest<String>,
    quote_infos: &[MintQuote],
) -> Result<Option<Vec<Option<String>>>, Error> {
    let Some(signatures) = &request.signatures else {
        return Ok(None);
    };

    if signatures.len() != request.quotes.len() || signatures.len() != quote_infos.len() {
        return Ok(None);
    }

    let mut legacy_signatures = Vec::with_capacity(signatures.len());
    for ((quote_id, quote_info), signature) in
        request.quotes.iter().zip(quote_infos).zip(signatures)
    {
        if quote_info.id.as_str() != quote_id.as_str() {
            return Ok(None);
        }

        if signature.is_some() {
            let Some(secret_key) = wallet.mint_quote_signing_key(quote_info).await? else {
                return Ok(None);
            };
            let legacy_signature = request
                .sign_quote_legacy(quote_id, &secret_key)
                .map_err(|e| Error::Custom(format!("NUT-20 legacy signing failed: {}", e)))?;
            legacy_signatures.push(Some(legacy_signature));
        } else {
            legacy_signatures.push(None);
        }
    }

    Ok(Some(legacy_signatures))
}

/// Saga pattern implementation for mint (issue) operations.
///
/// Uses the typestate pattern to enforce valid state transitions at compile-time.
/// Each state (Initial, Prepared, Finalized) is a distinct type, and operations
/// are only available on the appropriate type.
pub(crate) struct MintSaga<'a, S> {
    /// Wallet reference
    wallet: &'a Wallet,
    /// Compensating actions in LIFO order (most recent first)
    compensations: Compensations,
    /// State-specific data
    state_data: S,
}

impl<'a> MintSaga<'a, Initial> {
    /// Create a new mint saga in the Initial state.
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

    /// Prepare common logic for all mint types
    #[allow(clippy::too_many_arguments)]
    async fn prepare_common(
        mut self,
        quote_id: &str,
        amount_split_target: SplitTarget,
        spending_conditions: Option<SpendingConditions>,
        fee_and_amounts: cdk_common::amount::FeeAndAmounts,
        active_keyset_id: cdk_common::nut02::Id,
    ) -> Result<MintSaga<'a, Prepared>, Error> {
        ensure_conditions_supported(active_keyset_id, spending_conditions.as_ref())?;

        // Reserve the quote to prevent concurrent operations from using it
        self.wallet
            .localstore
            .reserve_mint_quote(quote_id, &self.state_data.operation_id)
            .await?;

        // Register compensation to release quote on failure
        add_compensation(
            &mut self.compensations,
            Box::new(ReleaseMintQuote {
                localstore: self.wallet.localstore.clone(),
                operation_id: self.state_data.operation_id,
            }),
        )
        .await;

        // All work after this point has registered compensations.
        // If any step fails, we must run compensations to release the quote
        // rather than leaving it reserved.
        let prepare_result = self
            .prepare_after_reserve(
                quote_id,
                amount_split_target,
                spending_conditions,
                &fee_and_amounts,
                active_keyset_id,
            )
            .await;

        match prepare_result {
            Ok(prepared) => {
                // Transition to Prepared state
                Ok(MintSaga {
                    wallet: self.wallet,
                    compensations: self.compensations,
                    state_data: prepared,
                })
            }
            Err(e) => {
                // No mint request has been dispatched yet, so release the
                // reserved quote on any preparation error (including transient
                // quote-status lookup timeouts) so a direct retry can proceed.
                tracing::warn!("Mint saga prepare failed: {}. Running compensations.", e);
                if let Err(comp_err) = execute_compensations(&mut self.compensations).await {
                    tracing::error!("Compensation failed during prepare: {}", comp_err);
                }
                Err(e)
            }
        }
    }

    /// Fallible prepare logic that runs after the quote has been reserved.
    ///
    /// Separated from `prepare_common` so that the caller can execute
    /// compensations (releasing the reserved quote) if this method fails.
    async fn prepare_after_reserve(
        &mut self,
        quote_id: &str,
        amount_split_target: SplitTarget,
        spending_conditions: Option<SpendingConditions>,
        fee_and_amounts: &cdk_common::amount::FeeAndAmounts,
        active_keyset_id: cdk_common::nut02::Id,
    ) -> Result<Prepared, Error> {
        // Reload after reserving so we sign against the latest local accounting
        // and carry the current optimistic-lock version without doing any
        // network await while holding an unbacked quote reservation.
        let quote_info = self
            .wallet
            .localstore
            .get_mint_quote(quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;
        let amount = quote_info.amount_mintable();

        if amount == Amount::ZERO {
            tracing::debug!("Amount mintable 0.");
            return Err(Error::AmountUndefined);
        }

        let unix_time = unix_time();
        if quote_info.expiry < unix_time && quote_info.expiry != 0 {
            tracing::warn!("Attempting to mint with expired quote.");
        }

        let split_target = match amount_split_target {
            SplitTarget::None => {
                self.wallet
                    .determine_split_target_values(amount, fee_and_amounts)
                    .await?
            }
            s => s,
        };

        let premint_secrets = match &spending_conditions {
            Some(spending_conditions) => PreMintSecrets::with_conditions(
                active_keyset_id,
                amount,
                &split_target,
                spending_conditions,
                fee_and_amounts,
            )?,
            None => {
                let amount_split = amount.split_targeted(&split_target, fee_and_amounts)?;
                let num_secrets = amount_split.len() as u32;

                tracing::debug!(
                    "Incrementing keyset {} counter by {}",
                    active_keyset_id,
                    num_secrets
                );

                let new_counter = self
                    .wallet
                    .localstore
                    .increment_keyset_counter(&active_keyset_id, num_secrets)
                    .await?;

                let count = new_counter - num_secrets;

                PreMintSecrets::from_seed(
                    active_keyset_id,
                    count,
                    &self.wallet.seed,
                    amount,
                    &split_target,
                    fee_and_amounts,
                )?
            }
        };

        let mut request = MintRequest {
            quote: quote_id.to_string(),
            outputs: premint_secrets.blinded_messages(),
            signature: None,
        };

        if active_keyset_id.get_version() == KeySetVersion::Version02 {
            // Minting onto v3 is a transaction: the locked quote signs its
            // input digest, which binds the quote's current amount_issued.
            // Accounting was refreshed before reserving the quote so no network
            // await runs while an unbacked reservation is held.
            let secret_key = self
                .wallet
                .mint_quote_signing_key(&quote_info)
                .await?
                .ok_or(Error::PubkeyRequired)?;
            let transaction = request.transaction(&QuoteInputState {
                lock_key: secret_key.public_key(),
                issued: quote_info.amount_issued,
            })?;
            request.signature =
                Some(sign_input_key_path(&transaction, 0, &secret_key)?.to_string());
        } else if let Some(secret_key) = self.wallet.mint_quote_signing_key(&quote_info).await? {
            request.sign(&secret_key)?;
        } else if quote_info.payment_method.is_bolt12() {
            // Bolt12 requires signature
            tracing::error!("Signature is required for bolt12.");
            return Err(Error::SignatureMissingOrInvalid);
        }

        // Reload the quote after signing-key resolution so the prepared saga
        // carries the latest optimistic-lock version into the post-mint
        // persistence step.
        let quote_info = self
            .wallet
            .localstore
            .get_mint_quote(quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;

        let operation_id = self.state_data.operation_id;

        // Record the exact counter range allocated for these outputs
        let (counter_start, counter_end) =
            match crate::wallet::recovery::counter_range_from_premints(&premint_secrets) {
                Some(range) => range,
                None => {
                    let end = self
                        .wallet
                        .localstore
                        .increment_keyset_counter(&active_keyset_id, 0)
                        .await?;
                    (
                        end.saturating_sub(premint_secrets.secrets.len() as u32),
                        end,
                    )
                }
            };

        // Persist saga state for crash recovery (including signed authorization
        // so recovery replays the exact request for NUT-19 cache hits).
        let saga = WalletSaga::new(
            operation_id,
            WalletSagaState::Issue(IssueSagaState::SecretsPrepared),
            amount,
            self.wallet.mint_url.clone(),
            self.wallet.unit.clone(),
            OperationData::Mint(
                MintOperationData::new_single(
                    quote_id.to_string(),
                    amount,
                    Some(counter_start),
                    Some(counter_end),
                    Some(request.outputs.clone()),
                )
                .with_signature(request.signature.clone()),
            ),
        );

        self.wallet.localstore.add_saga(saga.clone()).await?;

        // Register compensation (deletes saga on failure)
        add_compensation(
            &mut self.compensations,
            Box::new(MintCompensation {
                localstore: self.wallet.localstore.clone(),
                quote_id: quote_id.to_string(),
                saga_id: operation_id,
            }),
        )
        .await;

        Ok(Prepared {
            operation_id: self.state_data.operation_id,
            active_keyset_id,
            premint_secrets,
            mint_request: PreparedMintRequest::Single {
                quote_id: quote_id.to_string(),
                quote_info: Box::new(quote_info.clone()),
                request,
            },
            payment_method: quote_info.payment_method.clone(),
            keyset_policy: self.state_data.keyset_policy,
            saga,
        })
    }

    /// Prepare the mint operation (single quote).
    ///
    /// This is the first step in the saga. It:
    /// 1. Validates the quote
    /// 2. Creates premint secrets (increments counter if needed)
    /// 3. Prepares the mint request
    #[instrument(skip_all)]
    pub async fn prepare(
        self,
        quote_id: &str,
        amount_split_target: SplitTarget,
        spending_conditions: Option<SpendingConditions>,
    ) -> Result<MintSaga<'a, Prepared>, Error> {
        let mut quote_info = self
            .wallet
            .localstore
            .get_mint_quote(quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;

        tracing::info!(
            "Preparing mint for quote {} with operation {} method {}",
            quote_id,
            self.state_data.operation_id,
            quote_info.payment_method
        );

        let mut refreshed = false;
        if quote_info.amount_mintable() == Amount::ZERO {
            quote_info = self
                .wallet
                .inner_check_mint_quote_status(quote_info)
                .await?;
            refreshed = true;
        }

        let keyset_policy = self.state_data.keyset_policy;
        let active_keyset_id = self
            .select_active_keyset_for_quotes(&[&quote_info], None, keyset_policy)
            .await?;
        ensure_conditions_supported(active_keyset_id, spending_conditions.as_ref())?;
        let fee_and_amounts = self
            .wallet
            .get_keyset_fees_and_amounts_by_id_with_policy(active_keyset_id, keyset_policy)
            .await?;

        // v3 minting signs over the quote's current amount_issued. Refresh
        // quote accounting before reserving the quote so no network await runs
        // while an unbacked reservation is held (preventing concurrent status
        // polling from releasing the reservation as orphaned).
        if active_keyset_id.get_version() == KeySetVersion::Version02 && !refreshed {
            self.wallet
                .inner_check_mint_quote_status(quote_info)
                .await?;
        }

        self.prepare_common(
            quote_id,
            amount_split_target,
            spending_conditions,
            fee_and_amounts,
            active_keyset_id,
        )
        .await
    }

    /// Select the cheapest active keyset compatible with the quotes' lock state.
    ///
    /// NUT-04 requires a lock key for v3 (`Version02`) issuance and recommends
    /// keeping an active pre-v3 keyset during rollout for outstanding unlocked
    /// quotes. When any quote is unlocked, prefer active pre-v3 keysets before
    /// ranking by fee, falling back to the cheapest active keyset only if no
    /// active pre-v3 keyset exists.
    async fn select_active_keyset_for_quotes(
        &self,
        quotes: &[&MintQuote],
        external_keys: Option<&std::collections::HashMap<String, SecretKey>>,
        keyset_policy: cdk_common::wallet::KeysetLoadPolicy,
    ) -> Result<cdk_common::nut02::Id, Error> {
        let mut all_locked = true;
        for quote in quotes {
            let has_key = self.wallet.mint_quote_signing_key(quote).await?.is_some()
                || external_keys.is_some_and(|keys| keys.contains_key(&quote.id));
            if !has_key {
                all_locked = false;
                break;
            }
        }
        if all_locked {
            return Ok(self
                .wallet
                .active_keyset_with_policy(keyset_policy)
                .await?
                .id);
        }
        let keysets = self.wallet.keysets(keyset_policy).await?;
        if let Some(pre_v3) = keysets
            .iter()
            .filter(|ks| {
                ks.active.unwrap_or(false) && ks.id.get_version() != KeySetVersion::Version02
            })
            .min_by_key(|ks| ks.input_fee_ppk)
        {
            return Ok(pre_v3.id);
        }
        Ok(self
            .wallet
            .active_keyset_with_policy(keyset_policy)
            .await?
            .id)
    }

    /// Prepare a batch mint operation for multiple quotes.
    ///
    /// Validates all quotes, reserves them, creates premint secrets for the total amount,
    /// builds a BatchMintRequest with NUT-20 signatures, and persists the saga.
    #[instrument(skip_all)]
    pub async fn prepare_batch(
        mut self,
        quote_ids: &[&str],
        amount_split_target: SplitTarget,
        spending_conditions: Option<SpendingConditions>,
        external_keys: Option<&std::collections::HashMap<String, SecretKey>>,
    ) -> Result<MintSaga<'a, Prepared>, Error> {
        if quote_ids.is_empty() {
            return Err(Error::UnknownQuote);
        }

        // Check for duplicates
        let unique: std::collections::HashSet<_> = quote_ids.iter().collect();
        if unique.len() != quote_ids.len() {
            return Err(Error::DuplicateInputs);
        }

        // Load all quotes
        let mut quote_infos: Vec<MintQuote> = Vec::new();
        for quote_id in quote_ids {
            let quote = self
                .wallet
                .localstore
                .get_mint_quote(quote_id)
                .await?
                .ok_or(Error::UnknownQuote)?;
            quote_infos.push(quote);
        }

        // Validate all quotes share the same payment method and unit
        let payment_method = quote_infos[0].payment_method.clone();
        let unit = quote_infos[0].unit.clone();

        for quote in &quote_infos {
            if quote.payment_method != payment_method {
                return Err(Error::InvalidPaymentMethod);
            }
            if quote.unit != unit {
                return Err(Error::UnsupportedUnit);
            }
        }

        // Select active keyset compatible with the batch's lock state (NUT-04)
        // and fetch its fee table before reserving any quotes, so no network
        // awaits run while unbacked quote reservations are held.
        let keyset_policy = self.state_data.keyset_policy;
        let quote_refs: Vec<&MintQuote> = quote_infos.iter().collect();
        let active_keyset_id = self
            .select_active_keyset_for_quotes(&quote_refs, external_keys, keyset_policy)
            .await?;
        ensure_conditions_supported(active_keyset_id, spending_conditions.as_ref())?;
        let fee_and_amounts = self
            .wallet
            .get_keyset_fees_and_amounts_by_id_with_policy(active_keyset_id, keyset_policy)
            .await?;
        let is_v3 = active_keyset_id.get_version() == KeySetVersion::Version02;

        // Calculate total mintable amount and canonical per-quote amounts.
        // For v3 batches, also refresh each quote's accounting before reserving
        // so the signature commits to current `amount_issued` without holding
        // an unbacked reservation across a network await.
        let mut total_amount = Amount::ZERO;
        for quote in &mut quote_infos {
            let mut mintable = quote.amount_mintable();
            if mintable == Amount::ZERO || is_v3 {
                let refreshed = self
                    .wallet
                    .inner_check_mint_quote_status(quote.clone())
                    .await?;
                mintable = refreshed.amount_mintable();
                *quote = refreshed;
            }

            total_amount += mintable;
        }

        if total_amount == Amount::ZERO {
            return Err(Error::AmountUndefined);
        }

        // Register the compensation before reserving so that a batch that is
        // only partially reserved is rolled back too: `release_mint_quote`
        // frees every quote held by this operation.
        add_compensation(
            &mut self.compensations,
            Box::new(ReleaseMintQuote {
                localstore: self.wallet.localstore.clone(),
                operation_id: self.state_data.operation_id,
            }),
        )
        .await;

        // Nothing has been sent to the mint or persisted as a saga yet, so a
        // failed reservation always releases the quotes reserved so far.
        for quote_id in quote_ids {
            if let Err(e) = self
                .wallet
                .localstore
                .reserve_mint_quote(quote_id, &self.state_data.operation_id)
                .await
            {
                if let Err(comp_err) = execute_compensations(&mut self.compensations).await {
                    tracing::error!("Compensation failed during batch prepare: {}", comp_err);
                }
                return Err(e.into());
            }
        }

        // All work after this point has registered compensations.
        // If any step fails, we must run compensations to release the quotes
        // rather than leaving them reserved.
        let prepare_result = self
            .prepare_batch_after_reserve(
                quote_ids,
                active_keyset_id,
                &fee_and_amounts,
                payment_method,
                amount_split_target,
                spending_conditions,
                external_keys,
            )
            .await;

        match prepare_result {
            Ok(prepared) => Ok(MintSaga {
                wallet: self.wallet,
                compensations: self.compensations,
                state_data: prepared,
            }),
            Err(e) => {
                // No mint request is sent while preparing, so even a network
                // error here leaves nothing to recover and the quotes can be
                // released for a retry.
                tracing::warn!(
                    "Batch mint saga prepare failed: {}. Running compensations.",
                    e
                );
                if let Err(comp_err) = execute_compensations(&mut self.compensations).await {
                    tracing::error!("Compensation failed during batch prepare: {}", comp_err);
                }
                Err(e)
            }
        }
    }

    /// Fallible batch prepare logic that runs after the quotes have been
    /// reserved.
    ///
    /// Separated from `prepare_batch` so that the caller can execute
    /// compensations (releasing the reserved quotes) if this method fails.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_batch_after_reserve(
        &mut self,
        quote_ids: &[&str],
        active_keyset_id: cdk_common::nut02::Id,
        fee_and_amounts: &cdk_common::amount::FeeAndAmounts,
        payment_method: PaymentMethod,
        amount_split_target: SplitTarget,
        spending_conditions: Option<SpendingConditions>,
        external_keys: Option<&std::collections::HashMap<String, SecretKey>>,
    ) -> Result<Prepared, Error> {
        use crate::nuts::BatchMintRequest;

        // Reload each reserved quote from localstore so amounts, `amount_issued`,
        // and optimistic-lock versions reflect the latest committed state.
        let mut quote_infos: Vec<MintQuote> = Vec::with_capacity(quote_ids.len());
        let mut quote_amounts: Vec<Amount> = Vec::with_capacity(quote_ids.len());
        let mut total_amount = Amount::ZERO;
        for quote_id in quote_ids {
            let quote = self
                .wallet
                .localstore
                .get_mint_quote(quote_id)
                .await?
                .ok_or(Error::UnknownQuote)?;
            let mintable = quote.amount_mintable();
            total_amount += mintable;
            quote_amounts.push(mintable);
            quote_infos.push(quote);
        }
        if total_amount == Amount::ZERO {
            return Err(Error::AmountUndefined);
        }

        // Generate a consecutive output segment for each quote. NUT-29 sends
        // one shared output list, so retaining these boundaries is what lets
        // transaction history and crash recovery attribute proofs correctly.
        let mut premint_secrets = PreMintSecrets::new(active_keyset_id);
        let mut output_counts = Vec::with_capacity(quote_amounts.len());
        for quote_amount in &quote_amounts {
            let split_target = match &amount_split_target {
                SplitTarget::None => {
                    self.wallet
                        .determine_split_target_values(*quote_amount, fee_and_amounts)
                        .await?
                }
                split_target => split_target.clone(),
            };

            let quote_secrets = match &spending_conditions {
                Some(sc) => PreMintSecrets::with_conditions(
                    active_keyset_id,
                    *quote_amount,
                    &split_target,
                    sc,
                    fee_and_amounts,
                )?,
                None => {
                    let amount_split =
                        quote_amount.split_targeted(&split_target, fee_and_amounts)?;
                    let num_secrets =
                        u32::try_from(amount_split.len()).map_err(|_| Error::AmountOverflow)?;
                    let new_counter = self
                        .wallet
                        .localstore
                        .increment_keyset_counter(&active_keyset_id, num_secrets)
                        .await?;
                    let count = new_counter - num_secrets;

                    PreMintSecrets::from_seed(
                        active_keyset_id,
                        count,
                        &self.wallet.seed,
                        *quote_amount,
                        &split_target,
                        fee_and_amounts,
                    )?
                }
            };

            output_counts.push(quote_secrets.len());
            premint_secrets.secrets.extend(quote_secrets.secrets);
        }

        let outputs = premint_secrets.blinded_messages();

        // Create batch mint request
        let mut batch_request = BatchMintRequest {
            quotes: quote_ids.iter().map(|s| s.to_string()).collect(),
            quote_amounts: Some(quote_amounts.clone()),
            outputs: outputs.clone(),
            signatures: None,
        };

        // Build signatures for each quote (NUT-20)
        let mut signatures: Vec<Option<String>> = Vec::new();

        if active_keyset_id.get_version() == KeySetVersion::Version02 {
            // A v3 batch is one transaction: every quote is locked and signs
            // its own input digest over the batch transcript. Accounting was
            // refreshed before reserving so no network await runs here.
            let mut keys = Vec::with_capacity(quote_infos.len());
            let mut states = Vec::with_capacity(quote_infos.len());
            for quote in &quote_infos {
                let secret_key = match self.wallet.mint_quote_signing_key(quote).await? {
                    Some(secret_key) => secret_key,
                    None => external_keys
                        .and_then(|keys| keys.get(&quote.id))
                        .cloned()
                        .ok_or(Error::PubkeyRequired)?,
                };
                states.push(QuoteInputState {
                    lock_key: secret_key.public_key(),
                    issued: quote.amount_issued,
                });
                keys.push(secret_key);
            }
            let transaction = batch_request.transaction(&states)?;
            for (index, key) in keys.iter().enumerate() {
                signatures.push(Some(
                    sign_input_key_path(&transaction, index, key)?.to_string(),
                ));
            }
        }

        for quote in quote_infos
            .iter()
            .filter(|_| active_keyset_id.get_version() != KeySetVersion::Version02)
        {
            let secret_key = match self.wallet.mint_quote_signing_key(quote).await? {
                Some(secret_key) => Some(secret_key),
                None => external_keys.and_then(|keys| keys.get(&quote.id)).cloned(),
            };

            let requires_signature = secret_key.is_some() || quote.payment_method.is_bolt12();

            if requires_signature {
                let sk = secret_key.ok_or(Error::SignatureMissingOrInvalid)?;
                let sig = batch_request
                    .sign_quote(&quote.id, &sk)
                    .map_err(|e| Error::Custom(format!("NUT-20 signing failed: {}", e)))?;
                signatures.push(Some(sig));
            } else {
                // Quote is unlocked
                signatures.push(None);
            }
        }

        // Refresh every snapshot after signing-key resolution so later
        // versioned writes use the latest persisted versions.
        for quote in &mut quote_infos {
            *quote = self
                .wallet
                .localstore
                .get_mint_quote(&quote.id)
                .await?
                .ok_or(Error::UnknownQuote)?;
        }

        // Check if any quote requires a signature.
        let has_locked = signatures.iter().any(Option::is_some);
        let signatures_to_send = if has_locked { Some(signatures) } else { None };
        batch_request.signatures = signatures_to_send;

        // Record the exact counter range allocated for these outputs
        let (counter_start, counter_end) =
            match crate::wallet::recovery::counter_range_from_premints(&premint_secrets) {
                Some(range) => range,
                None => {
                    let end = self
                        .wallet
                        .localstore
                        .increment_keyset_counter(&active_keyset_id, 0)
                        .await?;
                    (
                        end.saturating_sub(premint_secrets.secrets.len() as u32),
                        end,
                    )
                }
            };

        // Persist saga state (including signed batch authorizations for NUT-19 replay)
        let saga = WalletSaga::new(
            self.state_data.operation_id,
            WalletSagaState::Issue(IssueSagaState::SecretsPrepared),
            total_amount,
            self.wallet.mint_url.clone(),
            self.wallet.unit.clone(),
            OperationData::Mint(
                MintOperationData::new_partitioned_batch(
                    quote_ids.iter().map(|s| s.to_string()).collect(),
                    total_amount,
                    Some(counter_start),
                    Some(counter_end),
                    Some(outputs),
                    output_counts.clone(),
                    quote_amounts,
                )
                .with_batch_signatures(batch_request.signatures.clone()),
            ),
        );

        self.wallet.localstore.add_saga(saga.clone()).await?;

        // Register compensation
        add_compensation(
            &mut self.compensations,
            Box::new(MintCompensation {
                localstore: self.wallet.localstore.clone(),
                quote_id: quote_ids.first().cloned().unwrap_or_default().to_string(),
                saga_id: self.state_data.operation_id,
            }),
        )
        .await;

        Ok(Prepared {
            operation_id: self.state_data.operation_id,
            active_keyset_id,
            premint_secrets,
            mint_request: PreparedMintRequest::Batch {
                quote_ids: quote_ids.iter().map(|s| s.to_string()).collect(),
                quote_infos,
                output_counts,
                request: batch_request,
            },
            payment_method,
            keyset_policy: self.state_data.keyset_policy,
            saga,
        })
    }
}

impl<'a> MintSaga<'a, Prepared> {
    /// Execute the mint operation.
    ///
    /// Posts mint request, verifies mint signatures, constructs and stores proofs,
    /// updates quote state, and records transaction. On success, compensations
    /// are cleared.
    #[instrument(skip_all)]
    pub async fn execute(self) -> Result<MintSaga<'a, Finalized>, Error> {
        let MintSaga {
            wallet,
            mut compensations,
            state_data,
        } = self;

        let Prepared {
            operation_id,
            active_keyset_id,
            premint_secrets,
            mint_request,
            payment_method,
            keyset_policy,
            saga,
        } = state_data;

        let (quote_ids, quote_infos, batch_quote_amounts, output_counts) = match &mint_request {
            PreparedMintRequest::Single {
                quote_id,
                quote_info,
                ..
            } => (
                vec![quote_id.clone()],
                vec![quote_info.as_ref().clone()],
                None,
                vec![premint_secrets.len()],
            ),
            PreparedMintRequest::Batch {
                quote_ids,
                quote_infos,
                output_counts,
                request,
            } => (
                quote_ids.clone(),
                quote_infos.clone(),
                request.quote_amounts.clone(),
                output_counts.clone(),
            ),
        };

        tracing::info!(
            "Executing mint for quotes {:?} with operation {}",
            quote_ids,
            operation_id
        );

        let logic_res = async {
            // Preserve the exact counter range recorded when these outputs were
            // allocated during preparation; rereading the shared counter here
            // would shift the range if another operation advanced it meanwhile.
            let prepared_range = match &saga.data {
                OperationData::Mint(data) => match (data.counter_start, data.counter_end) {
                    (Some(start), Some(end)) => Some((start, end)),
                    _ => None,
                },
                _ => None,
            }
            .or_else(|| crate::wallet::recovery::counter_range_from_premints(&premint_secrets));

            let (counter_start, counter_end) = match prepared_range {
                Some(range) => range,
                None => {
                    let end = wallet
                        .localstore
                        .increment_keyset_counter(&active_keyset_id, 0)
                        .await?;
                    (
                        end.saturating_sub(premint_secrets.secrets.len() as u32),
                        end,
                    )
                }
            };

            // Get outputs for saga update and for mint call
            let outputs = premint_secrets.blinded_messages();

            // Update saga state to MintRequested BEFORE making the mint call
            // This is write-ahead logging - if we crash after this, recovery knows
            // the mint request may have been sent
            let mut updated_saga = saga.clone();
            updated_saga.update_state(WalletSagaState::Issue(IssueSagaState::MintRequested));
            if let OperationData::Mint(ref mut data) = updated_saga.data {
                data.counter_start = Some(counter_start);
                data.counter_end = Some(counter_end);
                data.blinded_messages = Some(outputs.clone());
            }

            if !wallet.localstore.update_saga(updated_saga).await? {
                return Err(Error::ConcurrentUpdate);
            }

            let transaction_ys = premint_secrets
                .secrets
                .iter()
                .map(|pre_mint| {
                    hash_secret_to_curve(
                        &pre_mint.secret,
                        pre_mint.blinded_message.keyset_id.get_version(),
                    )
                    .map(Into::into)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let is_batch = quote_ids.len() > 1;
            let mut output_offset: usize = 0;
            for (index, (quote_id, quote_info)) in quote_ids.iter().zip(&quote_infos).enumerate() {
                let output_count = output_counts
                    .get(index)
                    .copied()
                    .ok_or(Error::AmountUndefined)?;
                let output_end = output_offset
                    .checked_add(output_count)
                    .ok_or(Error::AmountOverflow)?;
                let ys = transaction_ys
                    .get(output_offset..output_end)
                    .ok_or(Error::AmountUndefined)?
                    .to_vec();
                output_offset = output_end;
                let amount = batch_quote_amounts
                    .as_ref()
                    .and_then(|amounts| amounts.get(index))
                    .copied()
                    .unwrap_or(saga.amount);
                let mut metadata = HashMap::new();
                if is_batch {
                    metadata.insert("batch_quote_id".to_string(), quote_id.clone());
                }

                wallet.upsert_transaction(Transaction {
                    mint_url: wallet.mint_url.clone(),
                    direction: TransactionDirection::Incoming,
                    amount,
                    fee: Amount::ZERO,
                    unit: wallet.unit.clone(),
                    ys,
                    timestamp: unix_time(),
                    memo: None,
                    metadata,
                    quote_id: Some(quote_id.clone()),
                    payment_request: Some(quote_info.request.clone()),
                    payment_proof: None,
                    payment_method: Some(payment_method.clone()),
                    saga_id: Some(operation_id),
                    status: TransactionStatus::Pending,
                })
                .await?;
            }

            let mint_res =
                post_mint_request_with_legacy_fallback(wallet, &payment_method, &mint_request)
                    .await?;

            let keys = wallet
                .keyset_with_policy(active_keyset_id, keyset_policy)
                .await?
                .keys;

            validate_mint_response_signatures(
                wallet,
                &mint_res.signatures,
                premint_secrets.secrets.iter().map(|p| &p.blinded_message),
                SignatureAmountValidation::Exact,
            )
            .await?;

            let proofs = construct_proofs(
                mint_res.signatures,
                premint_secrets.rs(),
                premint_secrets.secrets(),
                &keys,
            )?;

            let minted_amount = proofs.total_amount()?;

            // Extract first quote info before consuming quote_infos
            // Update quote states - for batch, update each quote with its own amount.
            for (index, mut quote_info) in quote_infos.iter().cloned().enumerate() {
                if payment_method == PaymentMethod::Known(KnownMethod::Bolt11) {
                    quote_info.state = cdk_common::MintQuoteState::Issued;
                }

                let amount_issued = if let Some(ref quote_amounts) = batch_quote_amounts {
                    quote_amounts
                        .get(index)
                        .cloned()
                        .ok_or(Error::AmountUndefined)?
                } else {
                    minted_amount
                };

                quote_info.amount_issued += amount_issued;
                wallet.localstore.add_mint_quote(quote_info.clone()).await?;
            }

            let proof_infos = proofs
                .iter()
                .zip(&premint_secrets.secrets)
                .map(|(proof, premint)| {
                    let proof_info = ProofInfo::new(
                        proof.clone(),
                        wallet.mint_url.clone(),
                        State::Unspent,
                        wallet.unit.clone(),
                    )?;
                    Ok::<_, Error>(match premint.derivation_index {
                        Some(index) => proof_info.with_derivation_index(index),
                        None => proof_info,
                    })
                })
                .collect::<Result<Vec<ProofInfo>, _>>()?;

            wallet.localstore.update_proofs(proof_infos, vec![]).await?;

            let proof_ys = proofs.ys()?;
            let mut output_offset: usize = 0;
            for (index, (quote_id, quote_info)) in quote_ids.iter().zip(&quote_infos).enumerate() {
                let output_count = output_counts
                    .get(index)
                    .copied()
                    .ok_or(Error::AmountUndefined)?;
                let output_end = output_offset
                    .checked_add(output_count)
                    .ok_or(Error::AmountOverflow)?;
                let ys = proof_ys
                    .get(output_offset..output_end)
                    .ok_or(Error::AmountUndefined)?
                    .to_vec();
                output_offset = output_end;
                let amount = batch_quote_amounts
                    .as_ref()
                    .and_then(|amounts| amounts.get(index))
                    .copied()
                    .unwrap_or(minted_amount);
                let mut metadata = HashMap::new();
                if is_batch {
                    metadata.insert("batch_quote_id".to_string(), quote_id.clone());
                }

                wallet.upsert_transaction(Transaction {
                    mint_url: wallet.mint_url.clone(),
                    direction: TransactionDirection::Incoming,
                    amount,
                    fee: Amount::ZERO,
                    unit: wallet.unit.clone(),
                    ys,
                    timestamp: unix_time(),
                    memo: None,
                    metadata,
                    quote_id: Some(quote_id.clone()),
                    payment_request: Some(quote_info.request.clone()),
                    payment_proof: None,
                    payment_method: Some(payment_method.clone()),
                    saga_id: Some(operation_id),
                    status: TransactionStatus::Completed,
                })
                .await?;
            }

            // Release all mint quote reservations - operation completed successfully
            if let Err(e) = wallet.localstore.release_mint_quote(&operation_id).await {
                tracing::warn!(
                    "Failed to release mint quotes for operation {}: {}. Quotes may remain marked as reserved.",
                    operation_id,
                    e
                );
            }

            Ok(Finalized { proofs })
        }
        .await;

        match logic_res {
            Ok(finalized_data) => {
                clear_compensations(&mut compensations).await;

                if let Err(e) = wallet.localstore.delete_saga(&operation_id).await {
                    tracing::warn!(
                        "Failed to delete mint saga {}: {}. Will be cleaned up on recovery.",
                        operation_id,
                        e
                    );
                }

                Ok(MintSaga {
                    wallet,
                    compensations,
                    state_data: finalized_data,
                })
            }
            Err(e) => {
                if e.is_definitive_failure() {
                    tracing::warn!(
                        "Mint saga execution failed (definitive): {}. Running compensations.",
                        e
                    );
                    wallet.mark_transaction_failed(operation_id).await?;
                    if let Err(comp_err) = execute_compensations(&mut compensations).await {
                        tracing::error!("Compensation failed: {}", comp_err);
                    }
                } else {
                    tracing::warn!("Mint saga execution failed (ambiguous): {}.", e,);
                }
                Err(e)
            }
        }
    }
}

impl<'a> MintSaga<'a, Finalized> {
    /// Consume the saga and return the minted proofs
    pub fn into_proofs(self) -> Proofs {
        self.state_data.proofs
    }
}

impl<S: std::fmt::Debug> std::fmt::Debug for MintSaga<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MintSaga")
            .field("state_data", &self.state_data)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Arc;

    use bitcoin::secp256k1::schnorr::Signature;
    use cdk_common::nuts::MintQuoteState;
    use cdk_common::MintQuoteResponse;

    use super::*;

    use crate::nuts::{
        BatchMintRequest, BlindSignature, BlindedMessage, CurrencyUnit, Keys, MintResponse,
    };
    use crate::wallet::test_utils::{
        create_test_db, create_test_wallet_with_mock, test_mint_quote, test_mint_url,
        MockMintConnector,
    };

    fn legacy_mint_quote_msg_to_sign(quote_id: &str, outputs: &[BlindedMessage]) -> Vec<u8> {
        let capacity = quote_id.len() + (outputs.len() * 66);
        let mut msg = Vec::with_capacity(capacity);

        msg.extend_from_slice(quote_id.as_bytes());
        for output in outputs {
            msg.extend_from_slice(output.blinded_secret.to_hex().as_bytes());
        }

        msg
    }

    fn parse_signature(signature: &Option<String>) -> Signature {
        Signature::from_str(signature.as_ref().expect("signature is present"))
            .expect("valid schnorr signature")
    }

    fn paid_signed_mint_quote(
        mint_url: cdk_common::mint_url::MintUrl,
        amount: Amount,
        signing_key: SecretKey,
    ) -> MintQuote {
        let mut mint_quote = test_mint_quote(mint_url);
        mint_quote.state = MintQuoteState::Paid;
        mint_quote.amount = Some(amount);
        mint_quote.amount_paid = amount;
        mint_quote.secret_key = Some(signing_key);
        mint_quote
    }

    #[cfg(feature = "npubcash")]
    fn seed_prefix_signing_key(wallet: &Wallet) -> SecretKey {
        SecretKey::from_slice(&wallet.seed[..32]).expect("wallet seed prefix is a valid key")
    }

    #[cfg(feature = "npubcash")]
    #[tokio::test]
    async fn seed_prefix_quote_preparation_refreshes_persisted_version() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let mint_quote =
            paid_signed_mint_quote(mint_url, Amount::from(64), seed_prefix_signing_key(&wallet));
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.expect("add mint quote");

        let prepared = MintSaga::new(&wallet)
            .prepare(&quote_id, SplitTarget::Values(vec![Amount::from(64)]), None)
            .await
            .expect("prepare mint saga");

        let mut prepared_quote = match prepared.state_data.mint_request {
            PreparedMintRequest::Single { quote_info, .. } => *quote_info,
            PreparedMintRequest::Batch { .. } => panic!("expected single mint request"),
        };
        let persisted = db
            .get_mint_quote(&quote_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert_eq!(prepared_quote.version, persisted.version);

        prepared_quote.state = MintQuoteState::Issued;
        prepared_quote.amount_issued = Amount::from(64);
        db.add_mint_quote(prepared_quote)
            .await
            .expect("post-mint quote update uses the current version");
    }

    #[cfg(feature = "npubcash")]
    #[tokio::test]
    async fn seed_prefix_batch_preparation_refreshes_persisted_version() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let mint_quote =
            paid_signed_mint_quote(mint_url, Amount::from(64), seed_prefix_signing_key(&wallet));
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.expect("add mint quote");

        let prepared = MintSaga::new(&wallet)
            .prepare_batch(
                &[quote_id.as_str()],
                SplitTarget::Values(vec![Amount::from(64)]),
                None,
                None,
            )
            .await
            .expect("prepare batch mint saga");

        let mut prepared_quote = match prepared.state_data.mint_request {
            PreparedMintRequest::Batch { quote_infos, .. } => quote_infos
                .into_iter()
                .next()
                .expect("batch contains the mint quote"),
            PreparedMintRequest::Single { .. } => panic!("expected batch mint request"),
        };
        let persisted = db
            .get_mint_quote(&quote_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert_eq!(prepared_quote.version, persisted.version);

        prepared_quote.state = MintQuoteState::Issued;
        prepared_quote.amount_issued = Amount::from(64);
        db.add_mint_quote(prepared_quote)
            .await
            .expect("post-mint quote update uses the current version");
    }

    #[tokio::test]
    async fn test_execute_retries_single_mint_with_legacy_quote_signature() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let signing_key =
            SecretKey::from_hex("50d7fd7aa2b2fe4607f41f4ce6f8794fc184dd47b8cdfbe4b3d1249aa02d35aa")
                .expect("valid signing key");
        let mint_quote = paid_signed_mint_quote(mint_url, Amount::from(64), signing_key.clone());
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.expect("add mint quote");

        let prepared = MintSaga::new(&wallet)
            .prepare(&quote_id, SplitTarget::Values(vec![Amount::from(64)]), None)
            .await
            .expect("prepare mint saga");

        mock_client.push_post_mint_response(Err(Error::SignatureMissingOrInvalid));
        mock_client.push_post_mint_response(Err(Error::Custom(
            "legacy retry should not replace original error".to_string(),
        )));

        let result = prepared.execute().await;

        assert!(matches!(result, Err(Error::SignatureMissingOrInvalid)));

        let requests = mock_client.post_mint_requests();
        assert_eq!(requests.len(), 2);

        let first_request = &requests[0].1;
        let legacy_request = &requests[1].1;

        let pubkey = signing_key.public_key();
        let new_signature = parse_signature(&first_request.signature);
        let legacy_signature = parse_signature(&legacy_request.signature);
        let legacy_msg =
            legacy_mint_quote_msg_to_sign(&legacy_request.quote, &legacy_request.outputs);

        assert!(pubkey
            .verify(&first_request.msg_to_sign(), &new_signature)
            .is_ok());
        assert!(pubkey.verify(&legacy_msg, &legacy_signature).is_ok());
        assert!(pubkey.verify(&legacy_msg, &new_signature).is_err());
        assert!(pubkey
            .verify(&legacy_request.msg_to_sign(), &legacy_signature)
            .is_err());
        assert_ne!(first_request.signature, legacy_request.signature);
        assert_eq!(first_request.outputs, legacy_request.outputs);
    }

    #[tokio::test]
    async fn test_execute_retries_batch_mint_with_legacy_quote_signature() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let signing_key =
            SecretKey::from_hex("50d7fd7aa2b2fe4607f41f4ce6f8794fc184dd47b8cdfbe4b3d1249aa02d35aa")
                .expect("valid signing key");
        let mint_quote = paid_signed_mint_quote(mint_url, Amount::from(64), signing_key.clone());
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.expect("add mint quote");

        let prepared = MintSaga::new(&wallet)
            .prepare_batch(
                &[quote_id.as_str()],
                SplitTarget::Values(vec![Amount::from(64)]),
                None,
                None,
            )
            .await
            .expect("prepare batch mint saga");

        mock_client.push_post_batch_mint_response(Err(Error::SignatureMissingOrInvalid));
        mock_client.push_post_batch_mint_response(Err(Error::Custom(
            "legacy retry should not replace original error".to_string(),
        )));

        let result = prepared.execute().await;

        assert!(matches!(result, Err(Error::SignatureMissingOrInvalid)));

        let requests = mock_client.post_batch_mint_requests();
        assert_eq!(requests.len(), 2);

        let first_request = &requests[0].1;
        let legacy_request = &requests[1].1;
        let quote = first_request
            .quotes
            .first()
            .expect("batch request has quote");

        let new_signature = first_request
            .signatures
            .as_ref()
            .and_then(|signatures| signatures.first())
            .and_then(Option::as_ref)
            .expect("new signature is present");
        let legacy_signature = legacy_request
            .signatures
            .as_ref()
            .and_then(|signatures| signatures.first())
            .and_then(Option::as_ref)
            .expect("legacy signature is present");
        let new_signature =
            Signature::from_str(new_signature).expect("valid new schnorr signature");
        let legacy_signature =
            Signature::from_str(legacy_signature).expect("valid legacy schnorr signature");
        let legacy_msg = legacy_mint_quote_msg_to_sign(quote, &legacy_request.outputs);
        let pubkey = signing_key.public_key();

        assert!(pubkey
            .verify(&first_request.msg_to_sign(quote), &new_signature)
            .is_ok());
        assert!(pubkey.verify(&legacy_msg, &legacy_signature).is_ok());
        assert!(pubkey.verify(&legacy_msg, &new_signature).is_err());
        assert!(pubkey
            .verify(&legacy_request.msg_to_sign(quote), &legacy_signature)
            .is_err());
        assert_ne!(new_signature, legacy_signature);
        assert_eq!(first_request.outputs, legacy_request.outputs);
    }

    #[tokio::test]
    async fn test_legacy_batch_signatures_rejects_misaligned_quote_infos() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        let request = BatchMintRequest {
            quotes: vec!["request-quote-id".to_string()],
            quote_amounts: None,
            outputs: vec![],
            signatures: Some(vec![Some("signature-placeholder".to_string())]),
        };
        let quote_infos = vec![test_mint_quote(mint_url)];

        let result = legacy_batch_signatures(&wallet, &request, &quote_infos)
            .await
            .expect("alignment check should not fail");

        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_execute_rejects_signature_with_mismatched_amount() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let mut mint_quote = test_mint_quote(mint_url);
        mint_quote.state = MintQuoteState::Paid;
        mint_quote.amount = Some(Amount::from(64));
        mint_quote.amount_paid = Amount::from(64);
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.expect("add mint quote");

        let prepared = MintSaga::new(&wallet)
            .prepare(&quote_id, SplitTarget::Values(vec![Amount::from(64)]), None)
            .await
            .expect("prepare mint saga");

        let outputs = match &prepared.state_data.mint_request {
            PreparedMintRequest::Single { request, .. } => request.outputs.clone(),
            PreparedMintRequest::Batch { .. } => panic!("expected single mint request"),
        };

        let bad_signatures = outputs
            .iter()
            .map(|blinded_message| BlindSignature {
                amount: Amount::from(1),
                keyset_id: blinded_message.keyset_id,
                c: blinded_message.blinded_secret,
                dleq: None,
            })
            .collect();

        mock_client.set_post_mint_response(Ok(MintResponse {
            signatures: bad_signatures,
        }));

        let result = prepared.execute().await;

        assert!(matches!(result, Err(Error::InvalidMintResponse(_))));
    }

    #[cfg(feature = "npubcash")]
    #[tokio::test]
    async fn test_execute_retries_npubcash_marked_quote_unsigned_after_signature_rejection() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let signing_key =
            SecretKey::from_hex("50d7fd7aa2b2fe4607f41f4ce6f8794fc184dd47b8cdfbe4b3d1249aa02d35aa")
                .expect("valid signing key");
        let mint_quote = paid_signed_mint_quote(mint_url, Amount::from(64), signing_key);
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.expect("add mint quote");

        // Mark as an npub.cash quote (NIP-06 provenance marker).
        db.kv_write("npubcash", "quotes", &quote_id, b"nip06")
            .await
            .expect("provenance marker write");

        let prepared = MintSaga::new(&wallet)
            .prepare(&quote_id, SplitTarget::Values(vec![Amount::from(64)]), None)
            .await
            .expect("prepare mint saga");

        mock_client.push_post_mint_response(Err(Error::SignatureMissingOrInvalid));
        mock_client.push_post_mint_response(Err(Error::SignatureMissingOrInvalid));
        mock_client.push_post_mint_response(Err(Error::Custom(
            "unsigned retry exercised; stop here".to_string(),
        )));

        let result = prepared.execute().await;

        // The original signature error is preserved, not the fallback's.
        assert!(matches!(result, Err(Error::SignatureMissingOrInvalid)));

        let requests = mock_client.post_mint_requests();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].1.signature.is_some(), "first attempt is signed");
        assert!(requests[1].1.signature.is_some(), "legacy retry is signed");
        assert!(
            requests[2].1.signature.is_none(),
            "npub.cash fallback goes out unsigned"
        );
        assert_eq!(requests[0].1.outputs, requests[2].1.outputs);
    }

    type TestDb =
        Arc<dyn cdk_common::database::WalletDatabase<cdk_common::database::Error> + Send + Sync>;

    /// A v3 wallet whose mock reports each quote paid with `amount_issued`
    async fn v3_issue_fixture(quotes: &[MintQuote], amount_issued: Amount) -> (Wallet, TestDb) {
        let keys = Keys::new(
            (0..8u32)
                .map(|power| {
                    (
                        Amount::from(1u64 << power),
                        crate::nuts::MintSecretKey::generate_bls()
                            .expect("OS randomness")
                            .public_key(),
                    )
                })
                .collect(),
        );
        let keyset = crate::nuts::KeySet {
            id: cdk_common::nut02::Id::v3_from_data(&keys, &CurrencyUnit::Sat, 0),
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys,
            input_fee_ppk: 0,
            final_expiry: None,
        };

        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_active_keyset(keyset);
        for quote in quotes {
            mock_client.set_mint_quote_status_response(
                &quote.id,
                MintQuoteResponse::Bolt11(cdk_common::nut23::MintQuoteBolt11Response {
                    quote: quote.id.clone(),
                    request: quote.request.clone(),
                    amount: quote.amount,
                    unit: Some(CurrencyUnit::Sat),
                    method: quote.payment_method.clone(),
                    amount_paid: quote.amount_paid,
                    amount_issued,
                    updated_at: 1,
                    state: cdk_common::nut23::QuoteState::Paid,
                    expiry: Some(quote.expiry),
                    pubkey: quote.secret_key.as_ref().map(SecretKey::public_key),
                }),
            );
            db.add_mint_quote(quote.clone())
                .await
                .expect("add mint quote");
        }
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        (wallet, db)
    }

    async fn assert_quote_owned_by(db: &TestDb, quote_id: &str, operation_id: uuid::Uuid) {
        let quote = db
            .get_mint_quote(quote_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert_eq!(
            quote.used_by_operation,
            Some(operation_id.to_string()),
            "quote {quote_id} lost its reservation"
        );
    }

    #[tokio::test]
    async fn v3_prepare_keeps_quote_reservation_while_refreshing_accounting() {
        let quote =
            paid_signed_mint_quote(test_mint_url(), Amount::from(64), SecretKey::generate());
        let (wallet, db) = v3_issue_fixture(std::slice::from_ref(&quote), Amount::from(8)).await;

        let prepared = MintSaga::new(&wallet)
            .prepare(&quote.id, SplitTarget::Values(vec![Amount::from(64)]), None)
            .await
            .expect("prepare v3 mint saga");
        let operation_id = prepared.state_data.operation_id;

        assert_quote_owned_by(&db, &quote.id, operation_id).await;
        assert!(db
            .get_saga(&operation_id)
            .await
            .expect("get saga")
            .is_some());
        match &prepared.state_data.mint_request {
            PreparedMintRequest::Single { quote_info, .. } => {
                assert_eq!(quote_info.amount_issued, Amount::from(8));
                assert_eq!(quote_info.used_by_operation, Some(operation_id.to_string()));
            }
            PreparedMintRequest::Batch { .. } => panic!("expected single mint request"),
        }
    }

    #[tokio::test]
    async fn v3_prepare_batch_keeps_quote_reservations_while_refreshing_accounting() {
        let quotes = [
            paid_signed_mint_quote(test_mint_url(), Amount::from(64), SecretKey::generate()),
            paid_signed_mint_quote(test_mint_url(), Amount::from(32), SecretKey::generate()),
        ];
        let (wallet, db) = v3_issue_fixture(&quotes, Amount::from(4)).await;

        let prepared = MintSaga::new(&wallet)
            .prepare_batch(
                &[quotes[0].id.as_str(), quotes[1].id.as_str()],
                SplitTarget::None,
                None,
                None,
            )
            .await
            .expect("prepare v3 batch mint saga");
        let operation_id = prepared.state_data.operation_id;

        for quote in &quotes {
            assert_quote_owned_by(&db, &quote.id, operation_id).await;
        }
        assert!(db
            .get_saga(&operation_id)
            .await
            .expect("get saga")
            .is_some());
        match &prepared.state_data.mint_request {
            PreparedMintRequest::Batch { quote_infos, .. } => {
                for quote_info in quote_infos {
                    assert_eq!(quote_info.amount_issued, Amount::from(4));
                    assert_eq!(quote_info.used_by_operation, Some(operation_id.to_string()));
                }
            }
            PreparedMintRequest::Single { .. } => panic!("expected batch mint request"),
        }
    }

    #[tokio::test]
    async fn prepare_batch_failure_releases_reserved_quotes() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        // A batch of two BOLT12 quotes where the second has no signing key,
        // so NUT-20 signing fails after both quotes were reserved.
        let signing_key =
            SecretKey::from_hex("50d7fd7aa2b2fe4607f41f4ce6f8794fc184dd47b8cdfbe4b3d1249aa02d35aa")
                .expect("valid signing key");
        let mut signed = paid_signed_mint_quote(mint_url.clone(), Amount::from(64), signing_key);
        signed.payment_method = PaymentMethod::Known(KnownMethod::Bolt12);
        let mut unsigned =
            paid_signed_mint_quote(mint_url, Amount::from(32), SecretKey::generate());
        unsigned.payment_method = PaymentMethod::Known(KnownMethod::Bolt12);
        unsigned.secret_key = None;

        let quote_ids = [signed.id.clone(), unsigned.id.clone()];
        db.add_mint_quote(signed).await.expect("add mint quote");
        db.add_mint_quote(unsigned).await.expect("add mint quote");

        let result = MintSaga::new(&wallet)
            .prepare_batch(
                &[quote_ids[0].as_str(), quote_ids[1].as_str()],
                SplitTarget::None,
                None,
                None,
            )
            .await;
        assert!(
            matches!(result, Err(Error::SignatureMissingOrInvalid)),
            "{:?}",
            result.err()
        );

        for quote_id in &quote_ids {
            let quote = db
                .get_mint_quote(quote_id)
                .await
                .expect("get mint quote")
                .expect("mint quote exists");
            assert!(
                quote.used_by_operation.is_none(),
                "failed batch prepare left {quote_id} reserved by {:?}",
                quote.used_by_operation
            );
        }
    }

    /// A v3 keyset cannot carry spending conditions. Both mint paths must
    /// reject them with a clear error and leave the quotes free for a retry.
    #[tokio::test]
    async fn prepare_with_conditions_on_v3_keyset_leaves_quotes_unreserved() {
        use cdk_common::wallet::KeysetLoadPolicy;
        use cdk_common::CurrencyUnit;

        use crate::nuts::{KeySet, Keys, MintSecretKey};
        use crate::wallet::test_utils::test_keyset;

        let keys = Keys::new(
            [1u64, 2, 4, 8, 16, 32, 64]
                .into_iter()
                .map(|amount| {
                    let key = MintSecretKey::generate_bls().expect("OS randomness");
                    (Amount::from(amount), key.public_key())
                })
                .collect(),
        );
        let v3_keyset = KeySet {
            id: Id::v3_from_data(&keys, &CurrencyUnit::Sat, 0),
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        let mut legacy_keyset = test_keyset();
        legacy_keyset.active = Some(false);

        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_mint_keys_response(Ok(vec![legacy_keyset, v3_keyset]));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        wallet
            .keysets(KeysetLoadPolicy::Refresh)
            .await
            .expect("refresh keysets");

        let first =
            paid_signed_mint_quote(mint_url.clone(), Amount::from(64), SecretKey::generate());
        let second = paid_signed_mint_quote(mint_url, Amount::from(32), SecretKey::generate());
        let quote_ids = [first.id.clone(), second.id.clone()];
        db.add_mint_quote(first).await.expect("add mint quote");
        db.add_mint_quote(second).await.expect("add mint quote");

        let conditions = SpendingConditions::new_p2pk(SecretKey::generate().public_key(), None);

        let single = MintSaga::new(&wallet)
            .prepare(&quote_ids[0], SplitTarget::None, Some(conditions.clone()))
            .await;
        assert!(
            matches!(single, Err(Error::InvalidSpendConditions(_))),
            "{:?}",
            single.err()
        );

        let batch = MintSaga::new(&wallet)
            .prepare_batch(
                &[quote_ids[0].as_str(), quote_ids[1].as_str()],
                SplitTarget::None,
                Some(conditions),
                None,
            )
            .await;
        assert!(
            matches!(batch, Err(Error::InvalidSpendConditions(_))),
            "{:?}",
            batch.err()
        );

        assert!(mock_client.post_mint_requests().is_empty());
        assert!(mock_client.post_batch_mint_requests().is_empty());
        for quote_id in &quote_ids {
            let quote = db
                .get_mint_quote(quote_id)
                .await
                .expect("get mint quote")
                .expect("mint quote exists");
            assert!(
                quote.used_by_operation.is_none(),
                "failed prepare left {quote_id} reserved by {:?}",
                quote.used_by_operation
            );
        }
    }

    #[tokio::test]
    async fn prepare_batch_partial_reservation_is_rolled_back() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let free =
            paid_signed_mint_quote(mint_url.clone(), Amount::from(64), SecretKey::generate());
        let busy = paid_signed_mint_quote(mint_url, Amount::from(32), SecretKey::generate());
        let free_id = free.id.clone();
        let busy_id = busy.id.clone();
        db.add_mint_quote(free).await.expect("add mint quote");
        db.add_mint_quote(busy).await.expect("add mint quote");

        // Another operation already holds the second quote.
        let other_operation = uuid::Uuid::now_v7();
        db.reserve_mint_quote(&busy_id, &other_operation)
            .await
            .expect("reserve mint quote");

        let result = MintSaga::new(&wallet)
            .prepare_batch(
                &[free_id.as_str(), busy_id.as_str()],
                SplitTarget::None,
                None,
                None,
            )
            .await;
        assert!(result.is_err());

        let free = db
            .get_mint_quote(&free_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert!(
            free.used_by_operation.is_none(),
            "partially reserved batch left the first quote reserved by {:?}",
            free.used_by_operation
        );

        // The rollback must not touch the other operation's reservation.
        let busy = db
            .get_mint_quote(&busy_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert_eq!(busy.used_by_operation, Some(other_operation.to_string()));
    }

    #[tokio::test]
    async fn prepare_batch_keyset_fetch_failure_releases_reserved_quotes() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let first =
            paid_signed_mint_quote(mint_url.clone(), Amount::from(64), SecretKey::generate());
        let second = paid_signed_mint_quote(mint_url, Amount::from(32), SecretKey::generate());
        let quote_ids = [first.id.clone(), second.id.clone()];
        db.add_mint_quote(first).await.expect("add mint quote");
        db.add_mint_quote(second).await.expect("add mint quote");
        let batch = [quote_ids[0].as_str(), quote_ids[1].as_str()];

        // The keysets cannot be fetched after the quotes were reserved
        mock_client.set_keysets_unavailable(true);
        let result = MintSaga::new(&wallet)
            .prepare_batch(&batch, SplitTarget::None, None, None)
            .await;
        assert!(
            matches!(result, Err(Error::HttpError(Some(503), _))),
            "{:?}",
            result.err()
        );

        for quote_id in &quote_ids {
            let quote = db
                .get_mint_quote(quote_id)
                .await
                .expect("get mint quote")
                .expect("mint quote exists");
            assert!(
                quote.used_by_operation.is_none(),
                "failed batch prepare left {quote_id} reserved by {:?}",
                quote.used_by_operation
            );
        }

        // A retry can reserve the same quotes again
        mock_client.set_keysets_unavailable(false);
        MintSaga::new(&wallet)
            .prepare_batch(&batch, SplitTarget::None, None, None)
            .await
            .expect("retry prepares the batch");
    }

    /// When both a cheaper active v3 keyset and a more expensive active pre-v3
    /// keyset are present (NUT-04 rollout), unlocked paid quotes select the
    /// active pre-v3 keyset in both single and batch preparation instead of
    /// failing with `PubkeyRequired`.
    #[tokio::test]
    async fn prepare_and_prepare_batch_prefer_pre_v3_keyset_for_unlocked_quotes() {
        use std::collections::BTreeMap;

        use cdk_common::nuts::nut01::BlsSecretKey;
        use cdk_common::nuts::{CurrencyUnit, KeySet, Keys, MintPublicKey};

        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let mock_client = Arc::new(MockMintConnector::new());

        // Set up an active pre-v3 keyset (fee 100 ppk) alongside a cheaper
        // active v3 keyset (fee 0 ppk).
        let pre_v3_id = mock_client.keysets.lock().unwrap()[0].id;
        mock_client.keysets.lock().unwrap()[0].input_fee_ppk = 100;

        let mut v3_keys_map = BTreeMap::new();
        for exp in 0..8 {
            let amt = Amount::from(1u64 << exp);
            let pk = BlsSecretKey::generate().unwrap().public_key_g2();
            v3_keys_map.insert(amt, MintPublicKey::Bls(pk));
        }
        let v3_keys = Keys::new(v3_keys_map);
        let v3_id = cdk_common::nuts::Id::v3_from_data(&v3_keys, &CurrencyUnit::Sat, 0);
        mock_client.keysets.lock().unwrap().push(KeySet {
            id: v3_id,
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys: v3_keys,
            input_fee_ppk: 0,
            final_expiry: None,
        });

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        // 1. Single unlocked paid quote selects the pre-v3 keyset.
        let mut unlocked_single = test_mint_quote(mint_url.clone());
        unlocked_single.state = MintQuoteState::Paid;
        unlocked_single.amount = Some(Amount::from(16));
        unlocked_single.amount_paid = Amount::from(16);
        unlocked_single.secret_key = None;
        let single_id = unlocked_single.id.clone();
        db.add_mint_quote(unlocked_single).await.unwrap();

        let prepared_single = MintSaga::new(&wallet)
            .prepare(&single_id, SplitTarget::None, None)
            .await
            .expect("unlocked quote must prepare on active pre-v3 keyset");
        assert_eq!(prepared_single.state_data.active_keyset_id, pre_v3_id);

        // 2. Batch containing an unlocked paid quote also selects the pre-v3 keyset.
        let mut unlocked_b1 = test_mint_quote(mint_url.clone());
        unlocked_b1.state = MintQuoteState::Paid;
        unlocked_b1.amount = Some(Amount::from(8));
        unlocked_b1.amount_paid = Amount::from(8);
        unlocked_b1.secret_key = None;
        let locked_b2 = paid_signed_mint_quote(mint_url, Amount::from(8), SecretKey::generate());
        let b1_id = unlocked_b1.id.clone();
        let b2_id = locked_b2.id.clone();
        db.add_mint_quote(unlocked_b1).await.unwrap();
        db.add_mint_quote(locked_b2).await.unwrap();

        let prepared_batch = MintSaga::new(&wallet)
            .prepare_batch(
                &[b1_id.as_str(), b2_id.as_str()],
                SplitTarget::None,
                None,
                None,
            )
            .await
            .expect("mixed batch with unlocked quote must prepare on active pre-v3 keyset");
        assert_eq!(prepared_batch.state_data.active_keyset_id, pre_v3_id);
    }
}
