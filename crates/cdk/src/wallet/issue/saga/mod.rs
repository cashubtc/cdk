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

use cdk_common::nut00::KnownMethod;
use cdk_common::wallet::{
    IssueRefusal, IssueSagaState, MintOperationData, OperationData, ProofInfo, Transaction,
    TransactionDirection, TransactionStatus, WalletSaga, WalletSagaState,
};
use cdk_common::{PaymentMethod, SecretKey};
use tracing::instrument;

use self::compensation::{MintCompensation, ReleaseMintQuote};
use self::resume::RefusedIssue;
use self::state::{Finalized, Initial, Prepared, PreparedMintRequest};
use crate::amount::SplitTarget;
use crate::dhke::{construct_proofs, hash_to_curve};
use crate::nuts::nut00::ProofsMethods;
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

/// Classify a mint rejection that leaves open whether the mint issued outputs.
///
/// A request that reaches the mint twice is answered the second time either
/// because its blinded messages are already signed or because the quote is
/// already issued.
fn issue_refusal(error: &Error) -> Option<IssueRefusal> {
    match error {
        Error::IssuedQuote => Some(IssueRefusal::IssuedQuote),
        Error::BlindedMessageAlreadySigned => Some(IssueRefusal::BlindedMessageAlreadySigned),
        _ => None,
    }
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
            Err(error) if should_retry_with_legacy_quote_signature(&error) => {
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
                Err(error) if should_retry_with_legacy_quote_signature(&error) => {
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
        quote_info: cdk_common::wallet::MintQuote,
        amount: Amount,
        amount_split_target: SplitTarget,
        spending_conditions: Option<SpendingConditions>,
        fee_and_amounts: cdk_common::amount::FeeAndAmounts,
        active_keyset_id: cdk_common::nut02::Id,
    ) -> Result<MintSaga<'a, Prepared>, Error> {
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
                &quote_info,
                amount,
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
                if e.is_definitive_failure() {
                    tracing::warn!(
                        "Mint saga prepare failed (definitive): {}. Running compensations.",
                        e
                    );
                    if let Err(comp_err) = execute_compensations(&mut self.compensations).await {
                        tracing::error!("Compensation failed during prepare: {}", comp_err);
                    }
                } else {
                    tracing::warn!("Mint saga prepare failed (ambiguous): {}.", e);
                }
                Err(e)
            }
        }
    }

    /// Fallible prepare logic that runs after the quote has been reserved.
    ///
    /// Separated from `prepare_common` so that the caller can execute
    /// compensations (releasing the reserved quote) if this method fails.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_after_reserve(
        &mut self,
        quote_id: &str,
        quote_info: &cdk_common::wallet::MintQuote,
        amount: Amount,
        amount_split_target: SplitTarget,
        spending_conditions: Option<SpendingConditions>,
        fee_and_amounts: &cdk_common::amount::FeeAndAmounts,
        active_keyset_id: cdk_common::nut02::Id,
    ) -> Result<Prepared, Error> {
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

        if let Some(secret_key) = self.wallet.mint_quote_signing_key(quote_info).await? {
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

        // Get counter range for recovery
        let counter_end = self
            .wallet
            .localstore
            .increment_keyset_counter(&active_keyset_id, 0)
            .await?;
        let counter_start = counter_end.saturating_sub(premint_secrets.secrets.len() as u32);

        // Persist saga state for crash recovery
        let saga = WalletSaga::new(
            operation_id,
            WalletSagaState::Issue(IssueSagaState::SecretsPrepared),
            amount,
            self.wallet.mint_url.clone(),
            self.wallet.unit.clone(),
            OperationData::Mint(MintOperationData::new_single(
                quote_id.to_string(),
                amount,
                Some(counter_start),
                Some(counter_end),
                Some(request.outputs.clone()),
            )),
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
                quote_info: quote_info.clone(),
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

        let mut amount = quote_info.amount_mintable();

        if amount == Amount::ZERO {
            self.wallet
                .inner_check_mint_quote_status(quote_info.clone())
                .await?;

            quote_info = self
                .wallet
                .localstore
                .get_mint_quote(quote_id)
                .await?
                .ok_or(Error::UnknownQuote)?;

            amount = quote_info.amount_mintable();
        }

        let keyset_policy = self.state_data.keyset_policy;
        let active_keyset_id = self
            .wallet
            .active_keyset_with_policy(keyset_policy)
            .await?
            .id;
        let fee_and_amounts = self
            .wallet
            .get_keyset_fees_and_amounts_by_id_with_policy(active_keyset_id, keyset_policy)
            .await?;

        self.prepare_common(
            quote_id,
            quote_info,
            amount,
            amount_split_target,
            spending_conditions,
            fee_and_amounts,
            active_keyset_id,
        )
        .await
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

        // Calculate total mintable amount and canonical per-quote amounts.
        // If we refresh a quote state, keep quote_infos and quote_amounts in sync.
        let mut total_amount = Amount::ZERO;
        let mut quote_amounts: Vec<Amount> = Vec::with_capacity(quote_infos.len());
        for quote in &mut quote_infos {
            let mut mintable = quote.amount_mintable();
            if mintable == Amount::ZERO {
                // Refresh quote status
                self.wallet
                    .inner_check_mint_quote_status(quote.clone())
                    .await?;

                let refreshed = self
                    .wallet
                    .localstore
                    .get_mint_quote(&quote.id)
                    .await?
                    .ok_or(Error::UnknownQuote)?;

                mintable = refreshed.amount_mintable();
                *quote = refreshed;
            }

            total_amount += mintable;
            quote_amounts.push(mintable);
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
                quote_infos,
                quote_amounts,
                total_amount,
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
        mut quote_infos: Vec<MintQuote>,
        quote_amounts: Vec<Amount>,
        total_amount: Amount,
        payment_method: PaymentMethod,
        amount_split_target: SplitTarget,
        spending_conditions: Option<SpendingConditions>,
        external_keys: Option<&std::collections::HashMap<String, SecretKey>>,
    ) -> Result<Prepared, Error> {
        use crate::nuts::BatchMintRequest;

        // Get active keyset
        let keyset_policy = self.state_data.keyset_policy;
        let active_keyset_id = self
            .wallet
            .active_keyset_with_policy(keyset_policy)
            .await?
            .id;
        let fee_and_amounts = self
            .wallet
            .get_keyset_fees_and_amounts_by_id_with_policy(active_keyset_id, keyset_policy)
            .await?;

        // Generate a consecutive output segment for each quote. NUT-29 sends
        // one shared output list, so retaining these boundaries is what lets
        // transaction history and crash recovery attribute proofs correctly.
        let mut premint_secrets = PreMintSecrets::new(active_keyset_id);
        let mut output_counts = Vec::with_capacity(quote_amounts.len());
        for quote_amount in &quote_amounts {
            let split_target = match &amount_split_target {
                SplitTarget::None => {
                    self.wallet
                        .determine_split_target_values(*quote_amount, &fee_and_amounts)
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
                    &fee_and_amounts,
                )?,
                None => {
                    let amount_split =
                        quote_amount.split_targeted(&split_target, &fee_and_amounts)?;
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
                        &fee_and_amounts,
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

        for quote in &quote_infos {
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

        // Get counter range for recovery
        let counter_end = self
            .wallet
            .localstore
            .increment_keyset_counter(&active_keyset_id, 0)
            .await?;
        let counter_start = counter_end.saturating_sub(premint_secrets.secrets.len() as u32);

        // Persist saga state
        let saga = WalletSaga::new(
            self.state_data.operation_id,
            WalletSagaState::Issue(IssueSagaState::SecretsPrepared),
            total_amount,
            self.wallet.mint_url.clone(),
            self.wallet.unit.clone(),
            OperationData::Mint(MintOperationData::new_partitioned_batch(
                quote_ids.iter().map(|s| s.to_string()).collect(),
                total_amount,
                Some(counter_start),
                Some(counter_end),
                Some(outputs),
                output_counts.clone(),
                quote_amounts,
            )),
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
            keyset_policy,
            saga,
        })
    }
}

impl<'a> MintSaga<'a, Prepared> {
    /// Execute the mint operation.
    ///
    /// Posts mint request, verifies DLEQ proofs, constructs and stores proofs,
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
                vec![quote_info.clone()],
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
            // Get counter range for recovery
            let counter_end = wallet
                .localstore
                .increment_keyset_counter(&active_keyset_id, 0)
                .await?;
            let counter_start =
                counter_end.saturating_sub(premint_secrets.secrets.len() as u32);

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
                .map(|pre_mint| hash_to_curve(pre_mint.secret.as_bytes()))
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
            Err(e) => match issue_refusal(&e) {
                // The mint answers a request it already issued with one of these
                // errors, so they do not show that nothing was issued. Recover
                // the outputs before giving them up.
                Some(refusal) => {
                    tracing::warn!(
                        "Mint saga execution failed ({}) after the request was sent. Checking for issued outputs.",
                        e
                    );
                    let settled = match wallet.localstore.get_saga(&operation_id).await {
                        Ok(Some(saga)) => {
                            wallet
                                .settle_refused_issue(&saga, &premint_secrets, refusal)
                                .await
                        }
                        Ok(None) => Ok(RefusedIssue::Pending),
                        Err(db_err) => Err(db_err.into()),
                    };
                    match settled {
                        Ok(RefusedIssue::Recovered(proofs)) => {
                            clear_compensations(&mut compensations).await;
                            Ok(MintSaga {
                                wallet,
                                compensations,
                                state_data: Finalized {
                                    proofs: proofs
                                        .into_iter()
                                        .map(|proof_info| proof_info.proof)
                                        .collect(),
                                },
                            })
                        }
                        Ok(RefusedIssue::PartiallyRecovered | RefusedIssue::NothingIssued) => {
                            // Settling released the quote and deleted the saga.
                            clear_compensations(&mut compensations).await;
                            Err(e)
                        }
                        Ok(RefusedIssue::Pending) => Err(e),
                        Err(settle_err) => {
                            tracing::warn!(
                                "Mint saga {} could not be settled: {}. Keeping it for recovery.",
                                operation_id,
                                settle_err
                            );
                            Err(e)
                        }
                    }
                }
                None => {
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
            },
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

    use super::*;
    use crate::nuts::{BatchMintRequest, BlindSignature, BlindedMessage, MintResponse};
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
            PreparedMintRequest::Single { quote_info, .. } => quote_info,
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

    /// A paid, unlocked quote and the saga prepared to mint it in one output
    async fn prepared_unlocked_mint<'a>(
        wallet: &'a Wallet,
        db: &TestDb,
        spending_conditions: Option<SpendingConditions>,
    ) -> (String, MintSaga<'a, Prepared>) {
        let mut mint_quote = test_mint_quote(test_mint_url());
        mint_quote.state = MintQuoteState::Paid;
        mint_quote.amount = Some(Amount::from(8));
        mint_quote.amount_paid = Amount::from(8);
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.expect("add mint quote");

        let prepared = MintSaga::new(wallet)
            .prepare(
                &quote_id,
                SplitTarget::Values(vec![Amount::from(8)]),
                spending_conditions,
            )
            .await
            .expect("prepare mint saga");
        (quote_id, prepared)
    }

    /// A mint that already issued a request refuses its repeat because the
    /// quote is issued. The saga recovers the outputs rather than giving
    /// them up.
    #[tokio::test]
    async fn test_execute_recovers_outputs_when_mint_reports_quote_issued() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let (quote_id, prepared) = prepared_unlocked_mint(&wallet, &db, None).await;
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();

        // The request is refused, yet restore has its signature.
        mock_client.push_post_mint_response(Err(Error::IssuedQuote));
        // The mock mint signs amount 2^n with the key [n + 1; 32]
        let key = SecretKey::from_slice(&[4; 32]).expect("valid key");
        let signature = BlindSignature {
            amount: Amount::from(8),
            keyset_id: outputs[0].keyset_id,
            c: crate::dhke::sign_message(&key, &outputs[0].blinded_secret).expect("sign output"),
            dleq: None,
        };
        mock_client._set_restore_response(Ok(crate::nuts::RestoreResponse {
            outputs,
            signatures: vec![signature],
        }));

        let proofs = prepared
            .execute()
            .await
            .expect("issued outputs are recovered")
            .into_proofs();

        assert_eq!(proofs.total_amount().expect("total"), Amount::from(8));
        let stored = db
            .get_proofs(None, None, None, None)
            .await
            .expect("get proofs");
        assert_eq!(stored.len(), 1);
        assert!(db
            .get_saga(&operation_id)
            .await
            .expect("get saga")
            .is_none());
        let quote = db
            .get_mint_quote(&quote_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert!(quote.used_by_operation.is_none());
    }

    /// Outputs minted with spending conditions use random secrets rather than
    /// seed-derived counters. Execute still holds those secrets in memory and
    /// must recover them when the mint reports the quote issued.
    #[tokio::test]
    async fn test_execute_recovers_spending_condition_outputs_when_mint_reports_quote_issued() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let p2pk_pubkey = SecretKey::generate().public_key();
        let conditions = SpendingConditions::new_p2pk(p2pk_pubkey, None);
        let (quote_id, prepared) = prepared_unlocked_mint(&wallet, &db, Some(conditions)).await;
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();

        mock_client.push_post_mint_response(Err(Error::IssuedQuote));
        let key = SecretKey::from_slice(&[4; 32]).expect("valid key");
        let signature = BlindSignature {
            amount: Amount::from(8),
            keyset_id: outputs[0].keyset_id,
            c: crate::dhke::sign_message(&key, &outputs[0].blinded_secret).expect("sign output"),
            dleq: None,
        };
        mock_client._set_restore_response(Ok(crate::nuts::RestoreResponse {
            outputs,
            signatures: vec![signature],
        }));

        let proofs = prepared
            .execute()
            .await
            .expect("issued spending-condition outputs are recovered")
            .into_proofs();

        assert_eq!(proofs.total_amount().expect("total"), Amount::from(8));
        let stored = db
            .get_proofs(None, None, None, None)
            .await
            .expect("get proofs");
        assert_eq!(stored.len(), 1);
        assert!(db
            .get_saga(&operation_id)
            .await
            .expect("get saga")
            .is_none());
        let quote = db
            .get_mint_quote(&quote_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert!(quote.used_by_operation.is_none());
    }

    /// When the mint has no signatures for the refused request, nothing was
    /// issued and the saga is compensated as before.
    #[tokio::test]
    async fn test_execute_compensates_when_issued_quote_has_no_restorable_outputs() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let (quote_id, prepared) = prepared_unlocked_mint(&wallet, &db, None).await;
        let operation_id = prepared.state_data.operation_id;

        mock_client.push_post_mint_response(Err(Error::IssuedQuote));
        mock_client._set_restore_response(Ok(crate::nuts::RestoreResponse {
            outputs: vec![],
            signatures: vec![],
        }));

        let result = prepared.execute().await;

        assert!(matches!(result, Err(Error::IssuedQuote)));
        assert!(db
            .get_saga(&operation_id)
            .await
            .expect("get saga")
            .is_none());
        let quote = db
            .get_mint_quote(&quote_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert!(quote.used_by_operation.is_none());
        let stored = db
            .get_proofs(None, None, None, None)
            .await
            .expect("get proofs");
        assert!(stored.is_empty());
    }

    /// An updated mint refuses a repeated mint request with
    /// `BlindedMessageAlreadySigned`. Execute must immediately recover the
    /// outputs rather than dropping the in-memory secrets.
    #[tokio::test]
    async fn test_execute_recovers_outputs_when_mint_reports_already_signed() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let (quote_id, prepared) = prepared_unlocked_mint(&wallet, &db, None).await;
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();

        mock_client.push_post_mint_response(Err(Error::BlindedMessageAlreadySigned));
        let key = SecretKey::from_slice(&[4; 32]).expect("valid key");
        let signature = BlindSignature {
            amount: Amount::from(8),
            keyset_id: outputs[0].keyset_id,
            c: crate::dhke::sign_message(&key, &outputs[0].blinded_secret).expect("sign output"),
            dleq: None,
        };
        mock_client._set_restore_response(Ok(crate::nuts::RestoreResponse {
            outputs,
            signatures: vec![signature],
        }));

        let proofs = prepared
            .execute()
            .await
            .expect("already-signed outputs are recovered")
            .into_proofs();

        assert_eq!(proofs.total_amount().expect("total"), Amount::from(8));
        let stored = db
            .get_proofs(None, None, None, None)
            .await
            .expect("get proofs");
        assert_eq!(stored.len(), 1);
        assert!(db
            .get_saga(&operation_id)
            .await
            .expect("get saga")
            .is_none());
        let quote = db
            .get_mint_quote(&quote_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert!(quote.used_by_operation.is_none());
    }

    /// Spending-condition outputs use random secrets that only live in
    /// `premint_secrets`. Execute must recover them immediately when the mint
    /// reports `BlindedMessageAlreadySigned`.
    #[tokio::test]
    async fn test_execute_recovers_spending_condition_outputs_when_mint_reports_already_signed() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let p2pk_pubkey = SecretKey::generate().public_key();
        let conditions = SpendingConditions::new_p2pk(p2pk_pubkey, None);
        let (quote_id, prepared) = prepared_unlocked_mint(&wallet, &db, Some(conditions)).await;
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();

        mock_client.push_post_mint_response(Err(Error::BlindedMessageAlreadySigned));
        let key = SecretKey::from_slice(&[4; 32]).expect("valid key");
        let signature = BlindSignature {
            amount: Amount::from(8),
            keyset_id: outputs[0].keyset_id,
            c: crate::dhke::sign_message(&key, &outputs[0].blinded_secret).expect("sign output"),
            dleq: None,
        };
        mock_client._set_restore_response(Ok(crate::nuts::RestoreResponse {
            outputs,
            signatures: vec![signature],
        }));

        let proofs = prepared
            .execute()
            .await
            .expect("already-signed spending-condition outputs are recovered")
            .into_proofs();

        assert_eq!(proofs.total_amount().expect("total"), Amount::from(8));
        let stored = db
            .get_proofs(None, None, None, None)
            .await
            .expect("get proofs");
        assert_eq!(stored.len(), 1);
        assert!(db
            .get_saga(&operation_id)
            .await
            .expect("get saga")
            .is_none());
        let quote = db
            .get_mint_quote(&quote_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert!(quote.used_by_operation.is_none());
    }

    /// When the mint explicitly reports `BlindedMessageAlreadySigned` yet
    /// `/restore` returns empty, the saga must remain pending (recording the
    /// refusal) while releasing the quote reservation so reusable quotes are
    /// not blocked.
    #[tokio::test]
    async fn test_execute_keeps_saga_pending_when_already_signed_has_no_restorable_outputs() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        let (quote_id, prepared) = prepared_unlocked_mint(&wallet, &db, None).await;
        let operation_id = prepared.state_data.operation_id;

        mock_client.push_post_mint_response(Err(Error::BlindedMessageAlreadySigned));
        mock_client._set_restore_response(Ok(crate::nuts::RestoreResponse {
            outputs: vec![],
            signatures: vec![],
        }));

        let result = prepared.execute().await;

        assert!(matches!(result, Err(Error::BlindedMessageAlreadySigned)));
        let saga = db
            .get_saga(&operation_id)
            .await
            .expect("get saga")
            .expect("saga remains pending");
        assert!(matches!(
            saga.data,
            OperationData::Mint(MintOperationData {
                refusal: Some(IssueRefusal::BlindedMessageAlreadySigned),
                ..
            })
        ));
        let quote = db
            .get_mint_quote(&quote_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert!(quote.used_by_operation.is_none());
        let stored = db
            .get_proofs(None, None, None, None)
            .await
            .expect("get proofs");
        assert!(stored.is_empty());
    }

    /// When `IssuedQuote` is followed by a failing or unavailable `/restore`,
    /// the saga stays pending for later `/restore` recovery while its quote
    /// reservation is released so a reusable quote (e.g. BOLT12/onchain) can
    /// mint a subsequent payment without hitting `QuoteAlreadyInUse`.
    #[tokio::test]
    async fn test_execute_releases_reusable_quote_when_restore_fails_after_issued_quote() {
        for restore_err in [
            Error::HttpError(Some(503), "Service Unavailable".to_string()),
            Error::HttpError(Some(404), "Not Found".to_string()),
        ] {
            let db = create_test_db().await;
            let mock_client = Arc::new(MockMintConnector::new());
            mock_client.enable_mint_signing();
            let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

            let mut mint_quote = test_mint_quote(test_mint_url());
            mint_quote.payment_method = PaymentMethod::Known(KnownMethod::Bolt12);
            mint_quote.secret_key = Some(SecretKey::generate());
            mint_quote.state = MintQuoteState::Paid;
            mint_quote.amount = Some(Amount::from(8));
            mint_quote.amount_paid = Amount::from(8);
            let quote_id = mint_quote.id.clone();
            db.add_mint_quote(mint_quote).await.expect("add mint quote");

            let prepared = MintSaga::new(&wallet)
                .prepare(&quote_id, SplitTarget::Values(vec![Amount::from(8)]), None)
                .await
                .expect("prepare mint saga");
            let operation_id = prepared.state_data.operation_id;

            mock_client.push_post_mint_response(Err(Error::IssuedQuote));
            mock_client._set_restore_response(Err(restore_err));

            let result = prepared.execute().await;
            assert!(matches!(result, Err(Error::IssuedQuote)));

            let saga = db
                .get_saga(&operation_id)
                .await
                .expect("get saga")
                .expect("saga remains pending for restore recovery");
            assert!(matches!(
                saga.data,
                OperationData::Mint(MintOperationData {
                    refusal: Some(IssueRefusal::IssuedQuote),
                    ..
                })
            ));

            let mut quote = db
                .get_mint_quote(&quote_id)
                .await
                .expect("get mint quote")
                .expect("mint quote exists");
            assert!(quote.used_by_operation.is_none());

            // Simulate a second payment arriving on the same reusable quote.
            quote.amount_paid = Amount::from(16);
            quote.amount_issued = Amount::from(8);
            quote.state = MintQuoteState::Paid;
            db.add_mint_quote(quote).await.expect("update quote");

            // Minting the new payment must succeed instead of failing with QuoteAlreadyInUse.
            let proofs = wallet
                .mint(&quote_id, SplitTarget::Values(vec![Amount::from(8)]), None)
                .await
                .expect("subsequent payment on reusable quote can be minted");
            assert_eq!(proofs.total_amount().expect("total"), Amount::from(8));

            let post_mint_count_before_recovery = mock_client.post_mint_requests().len();

            // Once `/restore` comes back with no signatures for the old refused request,
            // recovery settles it without replaying `post_mint`.
            mock_client._set_restore_response(Ok(crate::nuts::RestoreResponse {
                outputs: vec![],
                signatures: vec![],
            }));
            let report = wallet
                .recover_incomplete_sagas()
                .await
                .expect("recover incomplete sagas");
            assert_eq!(report.compensated, 1);
            assert_eq!(report.failed, 0);
            assert_eq!(
                mock_client.post_mint_requests().len(),
                post_mint_count_before_recovery
            );
            assert!(db
                .get_saga(&operation_id)
                .await
                .expect("get saga")
                .is_none());
            let old_tx = db
                .get_transaction(cdk_common::wallet::TransactionId::from_saga_id(
                    operation_id,
                ))
                .await
                .expect("get transaction")
                .expect("old transaction exists");
            assert_eq!(old_tx.status, TransactionStatus::Failed);
        }
    }

    /// When a refused mint request gets only a strict subset back from
    /// `/restore`, the mint will not sign the remaining outputs. Execute must
    /// persist the recovered proofs, finalize the transaction with the
    /// recovered amount, release the quote, and delete the saga.
    #[tokio::test]
    async fn test_execute_persists_partial_restore_and_releases_saga_on_issued_quote() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let mut mint_quote = test_mint_quote(test_mint_url());
        mint_quote.state = MintQuoteState::Paid;
        mint_quote.amount = Some(Amount::from(8));
        mint_quote.amount_paid = Amount::from(8);
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.expect("add mint quote");

        let prepared = MintSaga::new(&wallet)
            .prepare(
                &quote_id,
                SplitTarget::Values(vec![Amount::from(4), Amount::from(4)]),
                None,
            )
            .await
            .expect("prepare mint saga");
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();
        assert_eq!(outputs.len(), 2);

        mock_client.push_post_mint_response(Err(Error::IssuedQuote));
        // The mock mint signs amount 2^n with the key [n + 1; 32] (4 = 2^2 -> [3; 32])
        let key = SecretKey::from_slice(&[3; 32]).expect("valid key");
        let signature = BlindSignature {
            amount: Amount::from(4),
            keyset_id: outputs[0].keyset_id,
            c: crate::dhke::sign_message(&key, &outputs[0].blinded_secret).expect("sign output"),
            dleq: None,
        };
        mock_client._set_restore_response(Ok(crate::nuts::RestoreResponse {
            outputs: vec![outputs[0].clone()],
            signatures: vec![signature],
        }));

        let result = prepared.execute().await;

        assert!(matches!(result, Err(Error::IssuedQuote)));
        let stored = db
            .get_proofs(None, None, None, None)
            .await
            .expect("get proofs");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].proof.amount, Amount::from(4));
        assert!(db
            .get_saga(&operation_id)
            .await
            .expect("get saga")
            .is_none());
        let quote = db
            .get_mint_quote(&quote_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert!(quote.used_by_operation.is_none());
        let tx = db
            .get_transaction(cdk_common::wallet::TransactionId::from_saga_id(
                operation_id,
            ))
            .await
            .expect("get transaction")
            .expect("transaction exists");
        assert_eq!(tx.status, TransactionStatus::Completed);
        assert_eq!(tx.amount, Amount::from(4));
        assert_eq!(tx.ys, vec![stored[0].y]);
    }

    /// Partial restore on `BlindedMessageAlreadySigned` is also terminal:
    /// persist the restored subset and release the saga/quote.
    #[tokio::test]
    async fn test_execute_persists_partial_restore_and_releases_saga_on_already_signed() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let mut mint_quote = test_mint_quote(test_mint_url());
        mint_quote.state = MintQuoteState::Paid;
        mint_quote.amount = Some(Amount::from(8));
        mint_quote.amount_paid = Amount::from(8);
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.expect("add mint quote");

        let prepared = MintSaga::new(&wallet)
            .prepare(
                &quote_id,
                SplitTarget::Values(vec![Amount::from(4), Amount::from(4)]),
                None,
            )
            .await
            .expect("prepare mint saga");
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();
        assert_eq!(outputs.len(), 2);

        mock_client.push_post_mint_response(Err(Error::BlindedMessageAlreadySigned));
        let key = SecretKey::from_slice(&[3; 32]).expect("valid key");
        let signature = BlindSignature {
            amount: Amount::from(4),
            keyset_id: outputs[0].keyset_id,
            c: crate::dhke::sign_message(&key, &outputs[0].blinded_secret).expect("sign output"),
            dleq: None,
        };
        mock_client._set_restore_response(Ok(crate::nuts::RestoreResponse {
            outputs: vec![outputs[0].clone()],
            signatures: vec![signature],
        }));

        let result = prepared.execute().await;

        assert!(matches!(result, Err(Error::BlindedMessageAlreadySigned)));
        let stored = db
            .get_proofs(None, None, None, None)
            .await
            .expect("get proofs");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].proof.amount, Amount::from(4));
        assert!(db
            .get_saga(&operation_id)
            .await
            .expect("get saga")
            .is_none());
        let quote = db
            .get_mint_quote(&quote_id)
            .await
            .expect("get mint quote")
            .expect("mint quote exists");
        assert!(quote.used_by_operation.is_none());
        let tx = db
            .get_transaction(cdk_common::wallet::TransactionId::from_saga_id(
                operation_id,
            ))
            .await
            .expect("get transaction")
            .expect("transaction exists");
        assert_eq!(tx.status, TransactionStatus::Completed);
        assert_eq!(tx.amount, Amount::from(4));
        assert_eq!(tx.ys, vec![stored[0].y]);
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
}
