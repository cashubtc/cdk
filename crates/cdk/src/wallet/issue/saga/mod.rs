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
    IssueRecoverySecret, IssueRefusalState, IssueSagaState, MintOperationData, OperationData,
    ProofInfo, Transaction, TransactionDirection, TransactionStatus, WalletSaga, WalletSagaState,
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
    operation_id: &uuid::Uuid,
    payment_method: &PaymentMethod,
    quote_info: &MintQuote,
    request: &crate::nuts::MintRequest<String>,
) -> Option<Result<crate::nuts::MintResponse, Error>> {
    match wallet.npubcash_quote_key(&quote_info.id).await {
        Ok(Some(_)) => (),
        _ => return None,
    }

    // Record the unsigned retry shape before sending so crash recovery replays
    // the exact unsigned payload first and hits a warm NUT-19 cache instead of
    // re-sending a rejected signed payload.
    wallet
        .persist_legacy_request_signatures(operation_id, vec![None])
        .await;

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
            Some(Ok(response))
        }
        Err(error) => {
            tracing::debug!(
                "Unsigned npub.cash mint retry for quote {} also failed: {}",
                quote_info.id,
                error
            );
            Some(Err(error))
        }
    }
}

pub(super) fn recovery_secrets_from_premints(
    premint_secrets: &PreMintSecrets,
) -> Vec<IssueRecoverySecret> {
    premint_secrets
        .secrets
        .iter()
        .map(|premint| IssueRecoverySecret {
            blinded_message: premint.blinded_message.clone(),
            secret: premint.secret.clone(),
            r: premint.r.clone(),
            amount: premint.amount,
        })
        .collect()
}

/// Classifies a mint rejection that leaves open whether the mint issued outputs.
///
/// A request that reaches the mint twice is answered the second time because
/// its blinded messages are already signed, because the quote is already
/// issued, or (for a multi-payment quote whose mintable amount moved on)
/// because the transaction is unbalanced.
pub(super) fn issue_refusal_state(error: &Error) -> Option<IssueRefusalState> {
    match error {
        Error::BlindedMessageAlreadySigned => Some(IssueRefusalState::OutputsAlreadySigned),
        Error::IssuedQuote | Error::TransactionUnbalanced(_, _, _) => {
            Some(IssueRefusalState::Refused)
        }
        _ => None,
    }
}

/// A signature rejection only describes the initial attempt. A later request
/// may have issued funds even if its response was lost.
fn retry_requires_recovery(error: &Error) -> bool {
    issue_refusal_state(error).is_some() || !error.is_definitive_failure()
}

async fn post_mint_request_with_legacy_fallback(
    wallet: &Wallet,
    operation_id: &uuid::Uuid,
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
                let mut retry_request = request.clone();
                if let Some(stored_sig) = wallet
                    .stored_legacy_request_signatures(operation_id)
                    .await
                    .and_then(|sigs| sigs.into_iter().next())
                    .flatten()
                {
                    retry_request.signature = Some(stored_sig);
                } else {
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

                    if let Err(fallback_error) = retry_request.sign_legacy(secret_key) {
                        tracing::warn!(
                            original_error = %error,
                            fallback_error = %fallback_error,
                            "Could not sign legacy mint quote retry; returning original mint error"
                        );
                        return Err(error);
                    }

                    wallet
                        .persist_legacy_request_signatures(
                            operation_id,
                            vec![retry_request.signature.clone()],
                        )
                        .await;
                }

                tracing::info!(
                    "Mint request rejected with new NUT-20 signature format; retrying legacy format"
                );

                match wallet.client.post_mint(payment_method, retry_request).await {
                    Ok(response) => Ok(response),
                    Err(fallback_error) if retry_requires_recovery(&fallback_error) => {
                        Err(fallback_error)
                    }
                    Err(fallback_error) => {
                        tracing::warn!(
                            original_error = %error,
                            fallback_error = %fallback_error,
                            "Legacy mint quote signature retry rejected"
                        );
                        #[cfg(feature = "npubcash")]
                        if let Some(response) = post_unsigned_mint_fallback(
                            wallet,
                            operation_id,
                            payment_method,
                            quote_info,
                            request,
                        )
                        .await
                        {
                            return response.map_err(|retry| {
                                match retry_requires_recovery(&retry) {
                                    true => retry,
                                    false => error,
                                }
                            });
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
                    let legacy_signatures = if let Some(stored) = wallet
                        .stored_legacy_request_signatures(operation_id)
                        .await
                        .filter(|sigs| sigs.len() == quote_infos.len())
                    {
                        stored
                    } else {
                        let computed = match legacy_batch_signatures(wallet, request, quote_infos)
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
                        wallet
                            .persist_legacy_request_signatures(operation_id, computed.clone())
                            .await;
                        computed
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
                            if retry_requires_recovery(&fallback_error) {
                                return fallback_error;
                            }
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

        let (premint_secrets, counter_range, recovery_secrets) = match &spending_conditions {
            Some(spending_conditions) => {
                let secrets = PreMintSecrets::with_conditions(
                    active_keyset_id,
                    amount,
                    &split_target,
                    spending_conditions,
                    fee_and_amounts,
                )?;
                let stored = recovery_secrets_from_premints(&secrets);
                (secrets, None, Some(stored))
            }
            None => {
                let amount_split = amount.split_targeted(&split_target, fee_and_amounts)?;
                let num_secrets =
                    u32::try_from(amount_split.len()).map_err(|_| Error::AmountOverflow)?;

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

                let secrets = PreMintSecrets::from_seed(
                    active_keyset_id,
                    count,
                    &self.wallet.seed,
                    amount,
                    &split_target,
                    fee_and_amounts,
                )?;
                (secrets, Some((count, new_counter)), None)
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

        let mut operation_data = MintOperationData::new_single(
            quote_id.to_string(),
            amount,
            counter_range.map(|(start, _)| start),
            counter_range.map(|(_, end)| end),
            Some(request.outputs.clone()),
        );
        operation_data.recovery_secrets = recovery_secrets;
        operation_data.request_signatures = request
            .signature
            .as_ref()
            .map(|sig| vec![Some(sig.clone())]);
        operation_data.quote_amount_issued_before = Some(vec![quote_info.amount_issued]);

        // Persist saga state for crash recovery
        let saga = WalletSaga::new(
            operation_id,
            WalletSagaState::Issue(IssueSagaState::SecretsPrepared),
            amount,
            self.wallet.mint_url.clone(),
            self.wallet.unit.clone(),
            OperationData::Mint(operation_data),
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
        let mut planned_splits = Vec::with_capacity(quote_amounts.len());
        for quote_amount in &quote_amounts {
            let split_target = match &amount_split_target {
                SplitTarget::None => {
                    self.wallet
                        .determine_split_target_values(*quote_amount, &fee_and_amounts)
                        .await?
                }
                split_target => split_target.clone(),
            };
            planned_splits.push((*quote_amount, split_target));
        }

        let (counter_range, recovery_secrets) = match &spending_conditions {
            Some(sc) => {
                for (quote_amount, split_target) in &planned_splits {
                    let quote_secrets = PreMintSecrets::with_conditions(
                        active_keyset_id,
                        *quote_amount,
                        split_target,
                        sc,
                        &fee_and_amounts,
                    )?;
                    output_counts.push(quote_secrets.len());
                    premint_secrets.secrets.extend(quote_secrets.secrets);
                }
                let stored = recovery_secrets_from_premints(&premint_secrets);
                (None, Some(stored))
            }
            None => {
                // Allocate the entire batch's counter range in one atomic increment
                // so concurrent prepares on the same keyset cannot interleave indices.
                let mut total_secrets: u32 = 0;
                let mut per_quote_counts = Vec::with_capacity(planned_splits.len());
                for (quote_amount, split_target) in &planned_splits {
                    let amount_split =
                        quote_amount.split_targeted(split_target, &fee_and_amounts)?;
                    let num_secrets =
                        u32::try_from(amount_split.len()).map_err(|_| Error::AmountOverflow)?;
                    total_secrets = total_secrets
                        .checked_add(num_secrets)
                        .ok_or(Error::AmountOverflow)?;
                    per_quote_counts.push(num_secrets);
                }

                let new_counter = self
                    .wallet
                    .localstore
                    .increment_keyset_counter(&active_keyset_id, total_secrets)
                    .await?;
                let counter_start = new_counter - total_secrets;
                let mut cursor = counter_start;

                for ((quote_amount, split_target), num_secrets) in
                    planned_splits.iter().zip(per_quote_counts)
                {
                    let quote_secrets = PreMintSecrets::from_seed(
                        active_keyset_id,
                        cursor,
                        &self.wallet.seed,
                        *quote_amount,
                        split_target,
                        &fee_and_amounts,
                    )?;
                    cursor += num_secrets;
                    output_counts.push(quote_secrets.len());
                    premint_secrets.secrets.extend(quote_secrets.secrets);
                }

                (Some((counter_start, new_counter)), None)
            }
        };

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

        let mut operation_data = MintOperationData::new_partitioned_batch(
            quote_ids.iter().map(|s| s.to_string()).collect(),
            total_amount,
            counter_range.map(|(start, _)| start),
            counter_range.map(|(_, end)| end),
            Some(outputs),
            output_counts.clone(),
            quote_amounts,
        );
        operation_data.recovery_secrets = recovery_secrets;
        operation_data.request_signatures = batch_request.signatures.clone();
        operation_data.quote_amount_issued_before = Some(
            quote_infos
                .iter()
                .map(|quote| quote.amount_issued)
                .collect(),
        );

        // Persist saga state
        let saga = WalletSaga::new(
            self.state_data.operation_id,
            WalletSagaState::Issue(IssueSagaState::SecretsPrepared),
            total_amount,
            self.wallet.mint_url.clone(),
            self.wallet.unit.clone(),
            OperationData::Mint(operation_data),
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
            // Get outputs for saga update and for mint call
            let outputs = premint_secrets.blinded_messages();

            // Update saga state to MintRequested BEFORE making the mint call.
            // Preserve the exact counter range (or stored recovery secrets) assigned
            // during prepare rather than re-reading the shared keyset counter.
            let mut updated_saga = saga.clone();
            updated_saga.update_state(WalletSagaState::Issue(IssueSagaState::MintRequested));
            if let OperationData::Mint(ref mut data) = updated_saga.data {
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

            let mint_res = post_mint_request_with_legacy_fallback(
                wallet,
                &operation_id,
                &payment_method,
                &mint_request,
            )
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

            wallet
                .stage_issued_proofs(&operation_id, proof_infos)
                .await?;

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

            wallet.localstore.release_proofs(&operation_id).await?;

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
                if let Some(refusal_state) = issue_refusal_state(&e) {
                    // The mint answers a request it already issued with one of these
                    // errors, so they do not show that nothing was issued. Recover
                    // the outputs before giving them up.
                    tracing::warn!(
                        "Mint saga execution failed ({}) after the request was sent. Checking for issued outputs.",
                        e
                    );
                    wallet
                        .mark_saga_issue_refusal(&operation_id, refusal_state)
                        .await;
                    let settled = match wallet.localstore.get_saga(&operation_id).await {
                        Ok(Some(saga)) => match &saga.data {
                            OperationData::Mint(data) => {
                                wallet
                                    .settle_refused_issue(
                                        &operation_id,
                                        data,
                                        &premint_secrets,
                                        refusal_state,
                                    )
                                    .await
                            }
                            _ => Ok(RefusedIssue::Pending),
                        },
                        Ok(None) => Ok(RefusedIssue::Pending),
                        Err(db_err) => Err(db_err.into()),
                    };
                    return match settled {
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
                        Ok(RefusedIssue::NothingIssued) => {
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
                    };
                }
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
                    tracing::warn!("Mint saga execution failed (ambiguous): {}.", e);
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
        mock_client.push_post_mint_response(Err(Error::UnknownQuote));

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
    async fn test_legacy_retry_refusal_recovers_signed_outputs() {
        let (db, client, wallet) = setup_signing_wallet().await;
        let id = add_paid_quote(&db, Amount::from(8), Some(SecretKey::generate())).await;
        let prepared = MintSaga::new(&wallet)
            .prepare(&id, SplitTarget::Values(vec![Amount::from(8)]), None)
            .await
            .unwrap();
        let outputs = prepared.state_data.premint_secrets.blinded_messages();
        client.set_mint_quote_status_response(
            &id,
            bolt11_quote_status_response(&id, Amount::from(8), MintQuoteState::Issued),
        );
        client.push_post_mint_response(Err(Error::SignatureMissingOrInvalid));
        client.push_post_mint_response(Err(Error::IssuedQuote));
        client._set_restore_response(restore_signed(outputs));

        let proofs = prepared.execute().await.unwrap().into_proofs();
        assert_eq!(proofs.total_amount().unwrap(), Amount::from(8));
        assert_eq!(client.post_mint_requests().len(), 2);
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
        mock_client.push_post_batch_mint_response(Err(Error::UnknownQuote));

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
        mock_client.push_post_mint_response(Err(Error::Timeout));

        let id = prepared.state_data.operation_id;
        assert!(matches!(prepared.execute().await, Err(Error::Timeout)));
        assert!(db.get_saga(&id).await.unwrap().is_some());

        let requests = mock_client.post_mint_requests();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].1.signature.is_some(), "first attempt is signed");
        assert!(requests[1].1.signature.is_some(), "legacy retry is signed");
        assert!(
            requests[2].1.signature.is_none(),
            "npub.cash fallback goes out unsigned"
        );
        assert_eq!(requests[0].1.outputs, requests[2].1.outputs);

        // Recovery must replay the exact unsigned payload first so a mint with
        // a payload-keyed NUT-19 cache returns the cached signatures without
        // needing `/restore` (no restore response is configured on the mock).
        let cached_signatures: Vec<_> =
            requests[2].1.outputs.iter().map(mock_sign_output).collect();
        mock_client.set_mint_quote_status_response(
            &quote_id,
            bolt11_quote_status_response(&quote_id, Amount::from(64), MintQuoteState::Issued),
        );
        mock_client.push_post_mint_response(Ok(crate::nuts::MintResponse {
            signatures: cached_signatures,
        }));

        let saga = db.get_saga(&id).await.unwrap().expect("saga persisted");
        let action = wallet.resume_issue_saga(&saga).await.unwrap();
        assert_eq!(action, crate::wallet::recovery::RecoveryAction::Recovered);
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(64));
        assert!(db.get_saga(&id).await.unwrap().is_none());

        let all_requests = mock_client.post_mint_requests();
        assert_eq!(all_requests.len(), 4);
        assert_eq!(
            all_requests[3].1, all_requests[2].1,
            "recovery must replay the exact unsigned payload first for NUT-19 cache hit"
        );
    }

    pub(super) type TestDb =
        Arc<dyn cdk_common::database::WalletDatabase<cdk_common::database::Error> + Send + Sync>;

    pub(super) async fn setup_signing_wallet() -> (TestDb, Arc<MockMintConnector>, Wallet) {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        (db, mock_client, wallet)
    }

    async fn add_paid_quote(db: &TestDb, amount: Amount, signing_key: Option<SecretKey>) -> String {
        let mut mint_quote = test_mint_quote(test_mint_url());
        mint_quote.state = MintQuoteState::Paid;
        mint_quote.amount = Some(amount);
        mint_quote.amount_paid = amount;
        mint_quote.secret_key = signing_key;
        let quote_id = mint_quote.id.clone();
        db.add_mint_quote(mint_quote).await.expect("add mint quote");
        quote_id
    }

    /// A paid, unlocked quote and the saga prepared to mint it with `split`.
    async fn prepared_unlocked_mint<'a>(
        wallet: &'a Wallet,
        db: &TestDb,
        split: Vec<Amount>,
        spending_conditions: Option<SpendingConditions>,
    ) -> (String, MintSaga<'a, Prepared>) {
        let total = split
            .iter()
            .copied()
            .fold(Amount::ZERO, |acc, amt| acc + amt);
        let quote_id = add_paid_quote(db, total, None).await;
        let prepared = MintSaga::new(wallet)
            .prepare(&quote_id, SplitTarget::Values(split), spending_conditions)
            .await
            .expect("prepare mint saga");
        (quote_id, prepared)
    }

    pub(super) fn bolt11_quote_status_response(
        quote_id: &str,
        amount: Amount,
        state: MintQuoteState,
    ) -> cdk_common::mint_quote::MintQuoteResponse<String> {
        let amount_issued = if state == MintQuoteState::Issued {
            amount
        } else {
            Amount::ZERO
        };
        cdk_common::mint_quote::MintQuoteResponse::Bolt11(cdk_common::MintQuoteBolt11Response {
            quote: quote_id.to_string(),
            request: "lnbc100n1test".to_string(),
            amount: Some(amount),
            unit: Some(cdk_common::CurrencyUnit::Sat),
            method: PaymentMethod::Known(KnownMethod::Bolt11),
            state,
            expiry: Some(9_999_999_999),
            pubkey: None,
            amount_paid: amount,
            amount_issued,
            updated_at: 1,
        })
    }

    /// Sign a blinded message using `MockMintConnector`'s key schedule (`2^n` -> `[n + 1; 32]`).
    pub(super) fn mock_sign_output(output: &BlindedMessage) -> BlindSignature {
        let exponent = u64::from(output.amount).trailing_zeros() as u8;
        let key = SecretKey::from_slice(&[exponent + 1; 32]).expect("valid key");
        BlindSignature {
            amount: output.amount,
            keyset_id: output.keyset_id,
            c: crate::dhke::sign_message(&key, &output.blinded_secret).expect("sign output"),
            dleq: None,
        }
    }

    pub(super) fn restore_signed(
        outputs: Vec<BlindedMessage>,
    ) -> Result<crate::nuts::RestoreResponse, Error> {
        Ok(crate::nuts::RestoreResponse {
            signatures: outputs.iter().map(mock_sign_output).collect(),
            outputs,
        })
    }

    pub(super) fn restore_empty() -> Result<crate::nuts::RestoreResponse, Error> {
        Ok(crate::nuts::RestoreResponse {
            outputs: vec![],
            signatures: vec![],
        })
    }

    fn service_unavailable() -> Error {
        Error::HttpError(Some(503), "Service Unavailable".to_string())
    }

    pub(super) async fn assert_quote_unreserved(db: &TestDb, quote_id: &str) {
        assert!(db
            .get_mint_quote(quote_id)
            .await
            .unwrap()
            .unwrap()
            .used_by_operation
            .is_none());
    }

    async fn assert_tx_status(db: &TestDb, saga_id: uuid::Uuid, expected: TransactionStatus) {
        let tx = db
            .get_transaction(cdk_common::wallet::TransactionId::from_saga_id(saga_id))
            .await
            .unwrap()
            .expect("transaction exists");
        assert_eq!(tx.status, expected);
    }

    /// On any issue refusal (`IssuedQuote`, `BlindedMessageAlreadySigned`, or
    /// `TransactionUnbalanced`), execute recovers all outputs via `/restore`—
    /// including spending-condition outputs whose random secrets cannot be
    /// derived from counters.
    #[tokio::test]
    async fn test_execute_recovers_outputs_on_refusal() {
        let cases = [
            (Error::IssuedQuote, false),
            (Error::IssuedQuote, true),
            (Error::BlindedMessageAlreadySigned, false),
            (Error::BlindedMessageAlreadySigned, true),
            (Error::TransactionUnbalanced(4, 8, 0), false),
        ];

        for (refusal_err, with_conditions) in cases {
            let (db, mock_client, wallet) = setup_signing_wallet().await;
            let conditions = with_conditions
                .then(|| SpendingConditions::new_p2pk(SecretKey::generate().public_key(), None));
            let (quote_id, prepared) =
                prepared_unlocked_mint(&wallet, &db, vec![Amount::from(8)], conditions).await;
            let operation_id = prepared.state_data.operation_id;
            let outputs = prepared.state_data.premint_secrets.blinded_messages();

            mock_client.set_mint_quote_status_response(
                &quote_id,
                bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
            );
            mock_client.push_post_mint_response(Err(refusal_err));
            mock_client._set_restore_response(restore_signed(outputs));

            let proofs = prepared
                .execute()
                .await
                .expect("refused outputs with complete restore are recovered")
                .into_proofs();

            assert_eq!(proofs.total_amount().expect("total"), Amount::from(8));
            assert_eq!(
                db.get_proofs(None, None, None, None).await.unwrap().len(),
                1
            );
            assert!(db.get_saga(&operation_id).await.unwrap().is_none());
            assert_quote_unreserved(&db, &quote_id).await;
        }
    }

    /// When `/restore` returns no signatures after `IssuedQuote` or
    /// `TransactionUnbalanced`, nothing was issued and the saga is compensated.
    #[tokio::test]
    async fn test_execute_compensates_when_refusal_has_no_restorable_outputs() {
        for refusal_err in [Error::IssuedQuote, Error::TransactionUnbalanced(4, 8, 0)] {
            let expected_discriminant = std::mem::discriminant(&refusal_err);
            let (db, mock_client, wallet) = setup_signing_wallet().await;
            let (quote_id, prepared) =
                prepared_unlocked_mint(&wallet, &db, vec![Amount::from(8)], None).await;
            let operation_id = prepared.state_data.operation_id;

            mock_client.push_post_mint_response(Err(refusal_err));
            mock_client._set_restore_response(restore_empty());

            let err = prepared.execute().await.expect_err("must return refusal");
            assert_eq!(std::mem::discriminant(&err), expected_discriminant);
            assert!(db.get_saga(&operation_id).await.unwrap().is_none());
            assert_quote_unreserved(&db, &quote_id).await;
            assert!(db
                .get_proofs(None, None, None, None)
                .await
                .unwrap()
                .is_empty());
        }
    }

    /// When the mint explicitly reports `BlindedMessageAlreadySigned` yet
    /// `/restore` returns empty, the saga must remain pending for later recovery.
    #[tokio::test]
    async fn test_execute_keeps_saga_pending_when_already_signed_has_no_restorable_outputs() {
        let (db, mock_client, wallet) = setup_signing_wallet().await;
        let (_quote_id, prepared) =
            prepared_unlocked_mint(&wallet, &db, vec![Amount::from(8)], None).await;
        let operation_id = prepared.state_data.operation_id;

        mock_client.push_post_mint_response(Err(Error::BlindedMessageAlreadySigned));
        mock_client._set_restore_response(restore_empty());

        assert!(matches!(
            prepared.execute().await,
            Err(Error::BlindedMessageAlreadySigned)
        ));
        assert!(db.get_saga(&operation_id).await.unwrap().is_some());
        assert!(db
            .get_proofs(None, None, None, None)
            .await
            .unwrap()
            .is_empty());
    }

    /// When `/restore` fails (503 / 404) or returns only a partial subset after
    /// an issue refusal, execute keeps the saga pending so later recovery can
    /// settle it once `/restore` succeeds.
    #[tokio::test]
    async fn test_execute_keeps_saga_pending_when_restore_is_unavailable_or_partial() {
        for restore_response in [
            Err(service_unavailable()),
            Err(Error::HttpError(Some(404), "Not Found".to_string())),
        ] {
            let (db, mock_client, wallet) = setup_signing_wallet().await;
            let (quote_id, prepared) =
                prepared_unlocked_mint(&wallet, &db, vec![Amount::from(8)], None).await;
            let operation_id = prepared.state_data.operation_id;
            let outputs = prepared.state_data.premint_secrets.blinded_messages();

            mock_client.set_mint_quote_status_response(
                &quote_id,
                bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
            );
            mock_client.push_post_mint_response(Err(Error::IssuedQuote));
            mock_client._set_restore_response(restore_response);

            assert!(matches!(prepared.execute().await, Err(Error::IssuedQuote)));
            assert!(db.get_saga(&operation_id).await.unwrap().is_some());

            // Once `/restore` recovers, crash recovery completes the saga.
            mock_client.push_post_mint_response(Err(Error::IssuedQuote));
            mock_client._set_restore_response(restore_signed(outputs));
            let report = wallet.recover_incomplete_sagas().await.unwrap();
            assert_eq!(report.recovered, 1);
            assert_eq!(report.failed, 0);
            assert!(db.get_saga(&operation_id).await.unwrap().is_none());
            assert_eq!(
                db.get_proofs(None, None, None, None).await.unwrap().len(),
                1
            );
        }

        // Strict subset from `/restore` also keeps the saga pending without
        // discarding outputs or fabricating a partial issuance.
        let (db, mock_client, wallet) = setup_signing_wallet().await;
        let (_quote_id, prepared) =
            prepared_unlocked_mint(&wallet, &db, vec![Amount::from(4), Amount::from(4)], None)
                .await;
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();

        mock_client.push_post_mint_response(Err(Error::IssuedQuote));
        mock_client._set_restore_response(restore_signed(vec![outputs[0].clone()]));

        assert!(matches!(prepared.execute().await, Err(Error::IssuedQuote)));
        assert!(db.get_saga(&operation_id).await.unwrap().is_some());
        assert!(db
            .get_proofs(None, None, None, None)
            .await
            .unwrap()
            .is_empty());
    }

    /// Pending spending-condition outputs survive dropping the wallet (e.g. app
    /// restart) after a temporary `/restore` outage and recover once `/restore`
    /// succeeds.
    #[tokio::test]
    async fn test_pending_spending_condition_outputs_recover_after_wallet_reopen() {
        let (db, mock_client, wallet) = setup_signing_wallet().await;
        let conditions = SpendingConditions::new_p2pk(SecretKey::generate().public_key(), None);
        let (quote_id, prepared) =
            prepared_unlocked_mint(&wallet, &db, vec![Amount::from(8)], Some(conditions)).await;
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();
        let expected_secret = prepared.state_data.premint_secrets.secrets[0]
            .secret
            .clone();

        mock_client.set_mint_quote_status_response(
            &quote_id,
            bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
        );
        mock_client.push_post_mint_response(Err(Error::IssuedQuote));
        mock_client._set_restore_response(Err(service_unavailable()));

        assert!(matches!(prepared.execute().await, Err(Error::IssuedQuote)));
        assert!(db.get_saga(&operation_id).await.unwrap().is_some());
        drop(wallet);

        // Reopen a fresh wallet instance on the same database once `/restore` recovers.
        let reopened = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        mock_client.push_post_mint_response(Err(Error::IssuedQuote));
        mock_client._set_restore_response(restore_signed(outputs));

        let report = reopened.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert_eq!(report.failed, 0);
        assert!(db.get_saga(&operation_id).await.unwrap().is_none());
        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].proof.secret, expected_secret);
        assert_quote_unreserved(&db, &quote_id).await;
    }

    /// Once the mint reports `BlindedMessageAlreadySigned` (11003), a subsequent
    /// replay limit rejection (e.g. mint lowered `max_outputs`) during recovery
    /// must not discard the pending saga before `/restore` can settle it.
    #[tokio::test]
    async fn test_already_signed_pending_saga_survives_later_replay_limit_error() {
        let (db, mock_client, wallet) = setup_signing_wallet().await;
        let (quote_id, prepared) =
            prepared_unlocked_mint(&wallet, &db, vec![Amount::from(8)], None).await;
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();

        mock_client.set_mint_quote_status_response(
            &quote_id,
            bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
        );
        mock_client.push_post_mint_response(Err(Error::BlindedMessageAlreadySigned));
        mock_client._set_restore_response(Err(service_unavailable()));

        assert!(matches!(
            prepared.execute().await,
            Err(Error::BlindedMessageAlreadySigned)
        ));
        assert!(db.get_saga(&operation_id).await.unwrap().is_some());

        // Mint lowers max_outputs while `/restore` is still unavailable.
        mock_client.push_post_mint_response(Err(Error::MaxOutputsExceeded { actual: 1, max: 0 }));
        mock_client._set_restore_response(Err(service_unavailable()));
        let during_outage = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(during_outage.failed, 1);
        assert_eq!(during_outage.compensated, 0);
        assert_eq!(during_outage.recovered, 0);
        assert!(db.get_saga(&operation_id).await.unwrap().is_some());

        // Once `/restore` recovers, recovery completes and saves the proof.
        mock_client._set_restore_response(restore_signed(outputs));
        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert_eq!(report.failed, 0);
        assert!(db.get_saga(&operation_id).await.unwrap().is_none());
        assert_eq!(
            db.get_proofs(None, None, None, None).await.unwrap().len(),
            1
        );
    }

    /// Replaying a locked mint quote reuses the exact NUT-20 signature from the
    /// original request so a NUT-19 response cache can satisfy replay even when
    /// `/restore` is unavailable.
    #[tokio::test]
    async fn test_locked_quote_replay_reuses_exact_request_signature_for_nut19_cache() {
        let (db, mock_client, wallet) = setup_signing_wallet().await;
        let quote_id = add_paid_quote(&db, Amount::from(8), Some(SecretKey::generate())).await;

        let prepared = MintSaga::new(&wallet)
            .prepare(&quote_id, SplitTarget::Values(vec![Amount::from(8)]), None)
            .await
            .unwrap();
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();
        let cached_response = MintResponse {
            signatures: vec![mock_sign_output(&outputs[0])],
        };

        // First attempt times out after reaching the mint; `/restore` is unavailable.
        mock_client.push_post_mint_response(Err(Error::Timeout));
        mock_client._set_restore_response(Err(service_unavailable()));
        assert!(matches!(prepared.execute().await, Err(Error::Timeout)));
        assert!(db.get_saga(&operation_id).await.unwrap().is_some());

        // Recovery replays with the exact cached request signature.
        mock_client.push_post_mint_response(Ok(cached_response));
        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert_eq!(report.failed, 0);

        let requests = mock_client.post_mint_requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].1.signature.is_some());
        assert_eq!(requests[0].1.signature, requests[1].1.signature);
        assert_eq!(requests[0].1.outputs, requests[1].1.outputs);
    }

    /// When a wallet reuses outputs already signed for an earlier quote (e.g.
    /// stale counter), refusal settlement must not credit an unissued quote or
    /// return the earlier quote's proofs.
    #[tokio::test]
    async fn test_refusal_recovery_rejects_outputs_signed_for_earlier_quote() {
        let (db, mock_client, wallet) = setup_signing_wallet().await;
        let (quote_id, prepared) =
            prepared_unlocked_mint(&wallet, &db, vec![Amount::from(8)], None).await;
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();

        // Quote B is still Paid (amount_issued = 0) on the mint, while `/restore`
        // returns signatures belonging to an earlier issuance of the same B_.
        mock_client.set_mint_quote_status_response(
            &quote_id,
            bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Paid),
        );
        mock_client.push_post_mint_response(Err(Error::BlindedMessageAlreadySigned));
        mock_client._set_restore_response(restore_signed(outputs));

        let err = prepared.execute().await.expect_err(
            "must not return proofs from an earlier quote when current quote is unissued",
        );
        assert!(matches!(err, Error::BlindedMessageAlreadySigned));
        assert!(db.get_saga(&operation_id).await.unwrap().is_some());
        assert!(db
            .get_proofs(None, None, None, None)
            .await
            .unwrap()
            .is_empty());
        assert_tx_status(&db, operation_id, TransactionStatus::Pending).await;
    }

    /// Interleaved single and batch preparations on the same keyset must keep
    /// their exact allocated counter ranges rather than overwriting them from
    /// the shared keyset counter during `execute`.
    #[tokio::test]
    async fn test_interleaved_single_and_batch_prepares_preserve_exact_recovery_counters() {
        let (db, mock_client, wallet) = setup_signing_wallet().await;

        let (quote_a, prepared_a) =
            prepared_unlocked_mint(&wallet, &db, vec![Amount::from(4), Amount::from(4)], None)
                .await;
        let quote_b1_id = add_paid_quote(&db, Amount::from(8), None).await;
        let quote_b2_id = add_paid_quote(&db, Amount::from(16), None).await;

        let prepared_b = MintSaga::new(&wallet)
            .prepare_batch(
                &[quote_b1_id.as_str(), quote_b2_id.as_str()],
                SplitTarget::None,
                None,
                None,
            )
            .await
            .unwrap();

        let (_quote_c, prepared_c) =
            prepared_unlocked_mint(&wallet, &db, vec![Amount::from(8)], None).await;

        // Execute A AFTER B and C have already advanced the shared keyset counter.
        let op_a = prepared_a.state_data.operation_id;
        let outputs_a = prepared_a.state_data.premint_secrets.blinded_messages();
        mock_client.set_mint_quote_status_response(
            &quote_a,
            bolt11_quote_status_response(&quote_a, Amount::from(8), MintQuoteState::Issued),
        );
        mock_client.push_post_mint_response(Err(Error::IssuedQuote));
        mock_client._set_restore_response(Err(service_unavailable()));
        assert!(matches!(
            prepared_a.execute().await,
            Err(Error::IssuedQuote)
        ));

        let expected_b_end = 2 + prepared_b.state_data.premint_secrets.len() as u32;
        for (op_id, start, end) in [
            (op_a, 0, 2),
            (prepared_b.state_data.operation_id, 2, expected_b_end),
            (
                prepared_c.state_data.operation_id,
                expected_b_end,
                expected_b_end + 1,
            ),
        ] {
            let saga = db.get_saga(&op_id).await.unwrap().unwrap();
            let OperationData::Mint(data) = &saga.data else {
                panic!("expected mint saga data");
            };
            assert_eq!(data.counter_start, Some(start));
            assert_eq!(data.counter_end, Some(end));
        }

        // Crash recovery of saga A uses its exact counters (0..2) and succeeds.
        let saga_a = db.get_saga(&op_a).await.unwrap().unwrap();
        mock_client.push_post_mint_response(Err(Error::IssuedQuote));
        mock_client._set_restore_response(restore_signed(outputs_a));
        let action = wallet.resume_issue_saga(&saga_a).await.unwrap();
        assert_eq!(action, crate::wallet::recovery::RecoveryAction::Recovered);
        assert_eq!(
            db.get_proofs(None, None, None, None).await.unwrap().len(),
            2
        );
    }

    /// A lost response followed by `IssuedQuote` during a `/restore` outage and
    /// a later lowered `max_outputs` limit must preserve spending-condition
    /// recovery secrets until `/restore` succeeds.
    #[tokio::test]
    async fn test_issued_quote_refusal_with_spending_conditions_survives_later_replay_limit() {
        let (db, mock_client, wallet) = setup_signing_wallet().await;
        let conditions = SpendingConditions::new_p2pk(SecretKey::generate().public_key(), None);
        let (quote_id, prepared) =
            prepared_unlocked_mint(&wallet, &db, vec![Amount::from(8)], Some(conditions)).await;
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();
        let expected_secret = prepared.state_data.premint_secrets.secrets[0]
            .secret
            .clone();

        mock_client.set_mint_quote_status_response(
            &quote_id,
            bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
        );

        // 1. Initial send loses response (Timeout).
        mock_client.push_post_mint_response(Err(Error::Timeout));
        assert!(matches!(prepared.execute().await, Err(Error::Timeout)));
        assert!(db.get_saga(&operation_id).await.unwrap().is_some());

        // 2. First recovery replay gets IssuedQuote from an older mint while `/restore` is 503.
        // 3. Mint lowers max_outputs while `/restore` is still 503; saga must survive both rounds.
        for replay_err in [
            Error::IssuedQuote,
            Error::MaxOutputsExceeded { actual: 1, max: 0 },
        ] {
            mock_client.push_post_mint_response(Err(replay_err));
            mock_client._set_restore_response(Err(service_unavailable()));
            let report = wallet.recover_incomplete_sagas().await.unwrap();
            assert_eq!(report.failed, 1);
            assert_eq!(report.compensated, 0);
            assert!(db.get_saga(&operation_id).await.unwrap().is_some());
        }

        // 4. Once `/restore` recovers, spending-condition proof is reconstructed.
        mock_client._set_restore_response(restore_signed(outputs));
        let final_recovery = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(final_recovery.recovered, 1);
        assert_eq!(final_recovery.failed, 0);
        assert!(db.get_saga(&operation_id).await.unwrap().is_none());
        let proofs = db.get_proofs(None, None, None, None).await.unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].proof.secret, expected_secret);
    }

    /// Even when replay falls back to `/restore` after an ambiguous error
    /// (`Timeout`), the wallet must not credit an unissued quote with signatures
    /// belonging to an earlier issuance.
    #[tokio::test]
    async fn test_timeout_restore_fallback_rejects_outputs_from_earlier_quote() {
        let (db, mock_client, wallet) = setup_signing_wallet().await;
        let (quote_id, prepared) =
            prepared_unlocked_mint(&wallet, &db, vec![Amount::from(8)], None).await;
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();

        // Initial mint times out, then recovery replay also times out so it falls
        // back to `/restore`, which returns signatures from an earlier quote while
        // the current quote is still Paid (unissued).
        mock_client.set_mint_quote_status_response(
            &quote_id,
            bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Paid),
        );
        mock_client.push_post_mint_response(Err(Error::Timeout));
        assert!(matches!(prepared.execute().await, Err(Error::Timeout)));

        mock_client.push_post_mint_response(Err(Error::Timeout));
        mock_client._set_restore_response(restore_signed(outputs));

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 0);
        assert_eq!(report.skipped, 1);
        assert!(db.get_saga(&operation_id).await.unwrap().is_some());
        assert!(db
            .get_proofs(None, None, None, None)
            .await
            .unwrap()
            .is_empty());
        assert_tx_status(&db, operation_id, TransactionStatus::Pending).await;
    }

    /// Single and batch legacy NUT-20 fallback retries persist their legacy
    /// signatures before sending so recovery replays the exact legacy fallback
    /// payload FIRST and hits a warm NUT-19 cache even when `/restore` is
    /// unavailable (without resending the primary signature that a mint might
    /// reject with `IssuedQuote` before verifying the signature).
    #[tokio::test]
    async fn test_legacy_retry_reuses_exact_signatures_for_nut19_cache() {
        for is_batch in [false, true] {
            let (db, client, wallet) = setup_signing_wallet().await;
            let quote_id = add_paid_quote(&db, Amount::from(8), Some(SecretKey::generate())).await;

            let prepared = if is_batch {
                MintSaga::new(&wallet)
                    .prepare_batch(
                        &[quote_id.as_str()],
                        SplitTarget::Values(vec![Amount::from(8)]),
                        None,
                        None,
                    )
                    .await
                    .unwrap()
            } else {
                MintSaga::new(&wallet)
                    .prepare(&quote_id, SplitTarget::Values(vec![Amount::from(8)]), None)
                    .await
                    .unwrap()
            };
            let outputs = prepared.state_data.premint_secrets.blinded_messages();
            let cached_response = MintResponse {
                signatures: vec![mock_sign_output(&outputs[0])],
            };

            let push_resp = |resp| {
                if is_batch {
                    client.push_post_batch_mint_response(resp);
                } else {
                    client.push_post_mint_response(resp);
                }
            };
            push_resp(Err(Error::SignatureMissingOrInvalid));
            push_resp(Err(Error::Timeout));
            client._set_restore_response(Err(service_unavailable()));
            assert!(matches!(prepared.execute().await, Err(Error::Timeout)));

            // Recovery immediately replays the exact cached legacy payload (request #3),
            // hitting the warm NUT-19 cache without sending the primary payload first.
            push_resp(Ok(cached_response));
            let report = wallet.recover_incomplete_sagas().await.unwrap();
            assert_eq!(report.recovered, 1);

            if is_batch {
                let reqs = client.post_batch_mint_requests();
                assert_eq!(reqs.len(), 3);
                assert_eq!(reqs[1].1.signatures, reqs[2].1.signatures);
                assert_ne!(reqs[0].1.signatures, reqs[1].1.signatures);
            } else {
                let reqs = client.post_mint_requests();
                assert_eq!(reqs.len(), 3);
                assert_eq!(reqs[1].1.signature, reqs[2].1.signature);
                assert_ne!(reqs[0].1.signature, reqs[1].1.signature);
            }
        }
    }

    /// When the mint lowers `max_outputs` after issuing a multi-output
    /// spending-condition request, `/restore` chunks requests to stay within
    /// the current limit and still settles the original full output set.
    #[tokio::test]
    async fn test_chunked_restore_recovers_two_output_spending_condition_saga_under_lower_limit() {
        let (db, mock_client, wallet) = setup_signing_wallet().await;
        let conditions = SpendingConditions::new_p2pk(SecretKey::generate().public_key(), None);
        let (quote_id, prepared) = prepared_unlocked_mint(
            &wallet,
            &db,
            vec![Amount::from(4), Amount::from(4)],
            Some(conditions),
        )
        .await;
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();
        assert_eq!(outputs.len(), 2);

        mock_client.set_mint_quote_status_response(
            &quote_id,
            bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
        );
        mock_client.push_post_mint_response(Err(Error::IssuedQuote));
        // Full 2-output `/restore` hits the lowered limit of 1, then each
        // 1-output chunk succeeds and the combined response settles both proofs.
        mock_client.push_restore_response(Err(Error::MaxOutputsExceeded { actual: 2, max: 1 }));
        for output in outputs {
            mock_client.push_restore_response(restore_signed(vec![output]));
        }

        let proofs = prepared
            .execute()
            .await
            .expect("chunked /restore under lowered max_outputs must settle full output set")
            .into_proofs();
        assert_eq!(proofs.len(), 2);
        assert_eq!(proofs.total_amount().unwrap(), Amount::from(8));
        assert!(db.get_saga(&operation_id).await.unwrap().is_none());
    }

    /// Even when a reusable quote's cumulative `amount_issued` covers a new
    /// saga's amount, recovery must refuse to attribute proofs that already
    /// belong to an earlier completed transaction under a different saga ID on
    /// that same quote.
    #[tokio::test]
    async fn test_refusal_recovery_rejects_outputs_owned_by_earlier_saga_on_same_reusable_quote() {
        let (db, mock_client, wallet) = setup_signing_wallet().await;
        let (quote_id, prepared) =
            prepared_unlocked_mint(&wallet, &db, vec![Amount::from(8)], None).await;
        let operation_id = prepared.state_data.operation_id;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();
        let output_y = hash_to_curve(
            prepared.state_data.premint_secrets.secrets[0]
                .secret
                .as_bytes(),
        )
        .unwrap();

        // Record an earlier completed incoming transaction on the SAME quote
        // under a different saga ID that already owns `output_y`.
        let earlier_saga_id = uuid::Uuid::new_v4();
        db.add_transaction(Transaction {
            mint_url: test_mint_url(),
            direction: TransactionDirection::Incoming,
            amount: Amount::from(8),
            fee: Amount::ZERO,
            unit: cdk_common::CurrencyUnit::Sat,
            ys: vec![output_y],
            timestamp: unix_time(),
            memo: None,
            metadata: HashMap::new(),
            quote_id: Some(quote_id.clone()),
            payment_request: Some("lnbc100n1test".to_string()),
            payment_proof: None,
            payment_method: Some(PaymentMethod::Known(KnownMethod::Bolt11)),
            saga_id: Some(earlier_saga_id),
            status: TransactionStatus::Completed,
        })
        .await
        .unwrap();

        mock_client.set_mint_quote_status_response(
            &quote_id,
            bolt11_quote_status_response(&quote_id, Amount::from(8), MintQuoteState::Issued),
        );
        mock_client.push_post_mint_response(Err(Error::IssuedQuote));
        mock_client._set_restore_response(restore_signed(outputs));

        let err = prepared
            .execute()
            .await
            .expect_err("must not re-attribute proofs already owned by earlier saga on same quote");
        assert!(matches!(err, Error::IssuedQuote));
        assert!(db.get_saga(&operation_id).await.unwrap().is_some());
        assert_tx_status(&db, operation_id, TransactionStatus::Pending).await;
    }

    /// Live `execute` completion uses `insert_proofs_if_absent` so a proof that
    /// was already recovered concurrently and transitioned to `Reserved` or
    /// `Spent` is never overwritten back to `Unspent`.
    #[tokio::test]
    async fn test_live_execute_completion_preserves_reserved_and_spent_proofs() {
        let (db, mock_client, wallet) = setup_signing_wallet().await;
        let (_quote_id, prepared) =
            prepared_unlocked_mint(&wallet, &db, vec![Amount::from(4), Amount::from(4)], None)
                .await;
        let outputs = prepared.state_data.premint_secrets.blinded_messages();
        let signatures: Vec<_> = outputs.iter().map(mock_sign_output).collect();
        let keys = wallet.keyset(outputs[0].keyset_id).await.unwrap().keys;
        let constructed = construct_proofs(
            signatures.clone(),
            prepared.state_data.premint_secrets.rs(),
            prepared.state_data.premint_secrets.secrets(),
            &keys,
        )
        .unwrap();

        // Simulate concurrent recovery publishing both proofs and another
        // operation reserving the first and spending the second before live
        // `execute` writes its proofs.
        let spender_op = uuid::Uuid::new_v4();
        let mut reserved_info = ProofInfo::new(
            constructed[0].clone(),
            test_mint_url(),
            State::Reserved,
            cdk_common::CurrencyUnit::Sat,
        )
        .unwrap();
        reserved_info.used_by_operation = Some(spender_op);
        let spent_info = ProofInfo::new(
            constructed[1].clone(),
            test_mint_url(),
            State::Spent,
            cdk_common::CurrencyUnit::Sat,
        )
        .unwrap();
        let reserved_y = reserved_info.y;
        let spent_y = spent_info.y;
        db.update_proofs(vec![reserved_info, spent_info], vec![])
            .await
            .unwrap();

        mock_client.push_post_mint_response(Ok(MintResponse { signatures }));
        let _proofs = prepared.execute().await.unwrap().into_proofs();

        let stored = db
            .get_proofs_by_ys(vec![reserved_y, spent_y])
            .await
            .unwrap();
        assert_eq!(stored.len(), 2);
        let stored_reserved = stored.iter().find(|p| p.y == reserved_y).unwrap();
        assert_eq!(stored_reserved.state, State::Reserved);
        assert_eq!(stored_reserved.used_by_operation, Some(spender_op));
        let stored_spent = stored.iter().find(|p| p.y == spent_y).unwrap();
        assert_eq!(stored_spent.state, State::Spent);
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
