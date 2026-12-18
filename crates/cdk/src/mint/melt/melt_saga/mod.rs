use std::collections::VecDeque;
use std::sync::Arc;

use cdk_common::database::DynMintDatabase;
use cdk_common::mint::{
    MeltFinalizationData, MeltQuote, MeltSagaState, Operation, Saga, SagaStateEnum,
};
use cdk_common::nut00::transaction::Digest;
use cdk_common::nut00::KnownMethod;
use cdk_common::nut02::KeySetVersion;
use cdk_common::nuts::{MeltQuoteState, ProofId};
use cdk_common::payment::OutgoingPaymentOptions;
use cdk_common::{
    Amount, CurrencyUnit, DhkePoint, Error, QuoteId, SpendingConditionVerification, State,
};
#[cfg(feature = "prometheus")]
use cdk_prometheus::MintMetricGuard;
use tokio::sync::Mutex;
use tracing::instrument;

use self::compensation::{CompensatingAction, RemoveMeltSetup};
use self::state::{Initial, PaymentConfirmed, SettlementDecision, SetupComplete};
use crate::cdk_payment::MakePaymentResponse;
use crate::mint::melt::lease::{check_melt_lease, MELT_LEASE_SECONDS};
use crate::mint::melt::shared;
use crate::mint::nutroot::has_v3_inputs;
use crate::mint::subscription::PubSubManager;
use crate::mint::verification::Verification;
use crate::mint::MeltRequest;
use crate::{MeltQuoteResponse, Mint};

mod compensation;
mod state;

#[cfg(test)]
mod tests;

/// Saga pattern implementation for atomic melt operations.
///
/// # Why Use the Saga Pattern for Melt?
///
/// The melt operation is more complex than swap because it involves:
/// 1. Database transactions (setup and finalize)
/// 2. External payment operations (payment backend calls)
/// 3. Uncertain payment states (pending/unknown)
/// 4. Change calculation based on actual payment amount
///
/// Traditional ACID transactions cannot span:
/// 1. Multiple database transactions (TX1: setup, TX2: finalize)
/// 2. External payment operations (payment backend calls)
/// 3. Asynchronous payment confirmation
///
/// The saga pattern solves this by:
/// - Breaking the operation into discrete steps with clear state transitions
/// - Recording compensating actions for each forward step
/// - Automatically rolling back via compensations if any step fails
/// - Handling payment state uncertainty explicitly
///
/// # Transaction Boundaries
///
/// - **TX1 (setup_melt)**: Atomically verifies quote, adds input proofs (pending),
///   adds change output blinded messages, creates melt request tracking record
/// - **Payment (make_payment)**: Non-transactional external payment operation
/// - **TX2 (finalize)**: Atomically updates quote state, marks inputs spent,
///   signs change outputs, deletes tracking record
///
/// # Expected Flow
///
/// 1. **setup_melt**: Verifies and reserves inputs, prepares change outputs
///    - Compensation: Removes inputs, outputs, resets quote state if later steps fail
/// 2. **make_payment**: Calls the payment backend to make payment
///    - Triggers compensation if payment fails
///    - Special handling for pending/unknown states
/// 3. **finalize**: Commits the melt, issues change, marks complete
///    - Does NOT compensate if finalization fails (payment already confirmed)
///    - Startup check will retry finalization on recovery
///    - Clears compensations on success (melt complete)
///
/// # Failure Handling
///
/// Failure handling depends on whether payment was attempted:
///
/// **Before payment attempt (SetupComplete state):**
/// - All compensating actions are executed in reverse order
/// - Database is restored to pre-melt state
/// - User can retry with same proofs
///
/// **After payment attempt (PaymentAttempted state):**
/// - Compensation is NOT executed directly (would cause fund loss)
/// - Startup check will verify payment status with the payment backend
/// - If payment succeeded: finalize is retried
/// - An authoritative `Unpaid`/`Failed` status records `PaymentFailed`;
///   `Pending`/`Unknown` leave the payment pending
///
/// **After authoritative failure (PaymentFailed state):**
/// - The backend completed the payment operation without paying
/// - Compensation may run without another backend status check
///
/// This two-phase approach prevents fund loss where the mint pays the invoice
/// but returns the proofs to the user.
///
/// # Payment State Complexity
///
/// Unlike swap, melt must handle uncertain payment states:
/// - **Paid**: Proceed to finalize
/// - **Failed/Unpaid**: Authoritative terminal outcome by backend contract
///   (see [`MintPayment::check_outgoing_payment`]) — record the terminal
///   failure, then compensate
/// - **Pending/Unknown**: Proofs remain pending, saga cannot complete
///   (leave proofs pending for startup check to resolve)
///
/// # Crash Recovery
///
/// The saga persists its state for crash recovery:
/// - **SetupComplete**: Payment was never attempted → safe to compensate
/// - **PaymentAttempted/PaymentPending**: Polling finalizes a paid result and
///   compensates an authoritative negative one; `Pending`/`Unknown` stay pending
/// - **PaymentFailed**: An authoritative terminal result was recorded → compensate
///
/// On startup, the recovery process checks the persisted saga state and takes
/// appropriate action to either finalize (if payment succeeded) or compensate
/// (if payment was never sent or confirmed failed).
///
/// # Typestate Pattern
///
/// This saga uses the **typestate pattern** to enforce state transitions at compile-time.
/// Each state (Initial, SetupComplete, PaymentConfirmed) is a distinct type, and operations
/// are only available on the appropriate type:
///
/// ```text
/// MeltSaga<Initial>
///   └─> setup_melt() -> MeltSaga<SetupComplete>
///         ├─> attempt_internal_settlement() -> SettlementDecision (conditional)
///         └─> make_payment(SettlementDecision) -> MeltSaga<PaymentConfirmed>
///               └─> finalize() -> MeltQuoteBolt11Response
/// ```
///
/// **Benefits:**
/// - Invalid state transitions (e.g., `finalize()` before `make_payment()`) won't compile
/// - State-specific data (e.g., payment_result) only exists in the appropriate state type
/// - No runtime state checks or `Option<T>` unwrapping needed
/// - IDE autocomplete only shows valid operations for each state
pub struct MeltSaga<S> {
    mint: Arc<super::Mint>,
    db: DynMintDatabase,
    pubsub: Arc<PubSubManager>,
    /// Compensating actions in LIFO order (most recent first)
    compensations: Arc<Mutex<VecDeque<Box<dyn CompensatingAction>>>>,
    /// Operation ID (used for saga tracking, generated upfront)
    operation_id: uuid::Uuid,
    /// Tracks melt metrics through the saga lifecycle.
    #[cfg(feature = "prometheus")]
    metrics: Option<MintMetricGuard>,
    /// State-specific data
    state_data: S,
}

/// What the v3 inputs' witnesses were verified against, and their digests
///
/// The melt quote output of the transcript binds the quote's amount plus fee
/// reserve and its selected fee index.
struct VerifiedV3Inputs {
    amount: Amount<CurrencyUnit>,
    fee_index: Option<u32>,
    digests: Vec<(ProofId, Digest)>,
}

/// The amount and fee index `quote` binds in a v3 melt transcript
fn v3_quote_binding(quote: &MeltQuote) -> Result<(Amount<CurrencyUnit>, Option<u32>), Error> {
    Ok((
        quote.amount().checked_add(&quote.fee_reserve())?,
        quote.selected_fee_index,
    ))
}

impl MeltSaga<Initial> {
    pub fn new(mint: Arc<super::Mint>, db: DynMintDatabase, pubsub: Arc<PubSubManager>) -> Self {
        #[cfg(feature = "prometheus")]
        let metrics = Some(MintMetricGuard::new("melt_bolt11"));

        let operation_id = uuid::Uuid::now_v7();

        Self {
            mint,
            db,
            pubsub,
            compensations: Arc::new(Mutex::new(VecDeque::new())),
            operation_id,
            #[cfg(feature = "prometheus")]
            metrics,
            state_data: Initial { operation_id },
        }
    }

    /// Verify the v3 inputs' witnesses against an unlocked read of the quote
    ///
    /// The fee option the request selects is applied to that read as
    /// `setup_melt` applies it under the lock, so both bind the same
    /// transcript unless the quote changes in between.
    async fn verify_v3_inputs(
        &self,
        melt_request: &MeltRequest<QuoteId>,
        input_ys: &[ProofId],
        payment_method: &cdk_common::PaymentMethod,
    ) -> Result<VerifiedV3Inputs, Error> {
        let mut quote = self
            .db
            .get_melt_quote(melt_request.quote())
            .await?
            .ok_or(Error::UnknownQuote)?;

        if *payment_method == cdk_common::PaymentMethod::Known(KnownMethod::Onchain) {
            let fee_index = melt_request
                .selected_fee_index()
                .ok_or(Error::InvalidPaymentRequest)?;
            quote.select_onchain_fee_option(fee_index)?;
        }

        let (amount, fee_index) = v3_quote_binding(&quote)?;
        let transaction = melt_request.transaction_with_fee_index_and_ys(
            amount.clone().into(),
            fee_index,
            input_ys,
        )?;
        let digests = self
            .mint
            .verify_v3_proof_inputs(transaction, melt_request.inputs().clone())
            .await?;

        Ok(VerifiedV3Inputs {
            amount,
            fee_index,
            digests,
        })
    }

    /// Sets up the melt by atomically verifying and reserving inputs/outputs.
    ///
    /// This is the first transaction (TX1) in the saga and must complete before payment.
    ///
    /// # What This Does
    ///
    /// Within a single database transaction:
    /// 1. Verifies the melt request (inputs, quote state, balance)
    /// 2. Adds input proofs to the database with Pending state
    /// 3. Updates quote state from Unpaid/Failed to Pending
    /// 4. Adds change output blinded messages to the database
    /// 5. Creates melt request tracking record
    /// 6. Publishes proof state changes via pubsub
    ///
    /// # Compensation
    ///
    /// Registers a compensation action that will:
    /// - Remove input proofs
    /// - Remove blinded messages
    /// - Reset quote state from Pending to Unpaid
    /// - Delete melt request tracking record
    ///
    /// This compensation runs if payment or finalization fails.
    ///
    /// # Errors
    ///
    /// - `PendingQuote`: Quote is already in Pending state
    /// - `PaidQuote`: Quote has already been paid
    /// - `TokenAlreadySpent`: Input proofs have already been spent
    /// - `UnitMismatch`: Input unit doesn't match quote unit
    #[cfg(test)]
    pub async fn setup_melt(
        self,
        melt_request: &MeltRequest<QuoteId>,
        input_verification: Verification,
        payment_method: cdk_common::PaymentMethod,
    ) -> Result<MeltSaga<SetupComplete>, Error> {
        self.setup_with_lease(melt_request, input_verification, payment_method, |_| ())
            .await
            .map(|(saga, ())| saga)
    }

    #[instrument(skip_all)]
    pub(super) async fn setup_with_lease<F, T>(
        self,
        melt_request: &MeltRequest<QuoteId>,
        input_verification: Verification,
        payment_method: cdk_common::PaymentMethod,
        own_lease: F,
    ) -> Result<(MeltSaga<SetupComplete>, T), Error>
    where
        F: FnOnce(&cdk_common::mint::MeltQuote) -> T,
    {
        let fee_breakdown = input_verification.fees(&self.mint, melt_request.inputs())?;
        let foreign = input_verification.foreign.clone();
        let (input_amount, input_ys) = input_verification.into_parts();
        let redemption = self
            .mint
            .recovery_admission(
                melt_request.inputs(),
                &input_ys,
                input_amount.unit(),
                &foreign,
            )
            .await?;
        let input_unit = Some(input_amount.unit().clone());

        if let Some(outputs) = melt_request.outputs() {
            if !outputs.is_empty() {
                let output_verification = self.mint.verify_outputs(outputs)?;
                if input_unit.as_ref() != Some(output_verification.amount.unit()) {
                    return Err(Error::UnitMismatch);
                }
                // NUT-08: a blank output on a v3 keyset carries amount 0.
                // Pre-v3 keysets ignore the amount (legacy NUT-08).
                if outputs.iter().any(|output| {
                    output.keyset_id.get_version() == KeySetVersion::Version02
                        && output.amount != Amount::ZERO
                }) {
                    return Err(Error::BlankOutputAmount);
                }
            }
        }

        // Verify spending conditions (NUT-10/NUT-11/NUT-14), i.e. P2PK
        // and HTLC (including SIGALL)
        melt_request.verify_spending_conditions()?;

        // Verify the v3 inputs' witnesses (NUT-00 signing rule) before any
        // lock is taken: the work is expensive and runs on the work pool.
        let verified_v3 = match has_v3_inputs(melt_request.inputs()) {
            true => Some(
                self.verify_v3_inputs(melt_request, &input_ys, &payment_method)
                    .await?,
            ),
            false => None,
        };

        #[cfg(not(target_arch = "wasm32"))]
        let authority = self
            .mint
            .check_reserve_authority(input_amount.unit())
            .await?;
        let mut tx = self.db.begin_transaction().await?;

        let mut quote =
            match shared::load_melt_quotes_exclusively(&mut tx, melt_request.quote()).await {
                Ok(quote) => quote,
                Err(err) => {
                    tx.rollback().await?;
                    return Err(err);
                }
            };

        #[cfg(not(target_arch = "wasm32"))]
        authority.lock(&mut tx).await?;

        if let Err(err) = redemption.reserve(&mut tx, &self.operation_id).await {
            tx.rollback().await?;
            return Err(err);
        }
        let issuers = redemption.issuers();
        let input_ys = redemption.native_ys;

        // Create Operation with actual amounts now that we know them
        // total_redeemed = input_amount (proofs being burnt)
        // fee_collected = fee
        let operation = Operation::new(
            self.state_data.operation_id,
            cdk_common::mint::OperationKind::Melt,
            Amount::ZERO, // total_issued (change will be calculated later)
            input_amount.clone().into(), // total_redeemed (convert to untyped)
            fee_breakdown.total, // fee_collected
            None,         // complete_at
            Some(payment_method.clone()), // payment_method
        );

        // Add proofs to the database; the returned proofs are locked for this transaction
        if !input_ys.is_empty() {
            let mut proofs = match tx
                .add_proofs(
                    redemption.native,
                    &input_ys,
                    Some(melt_request.quote_id().to_owned()),
                    &operation,
                )
                .await
            {
                Ok(proofs) => proofs,
                Err(err) => {
                    tx.rollback().await?;
                    return Err(match err {
                        cdk_common::database::Error::Duplicate => Error::TokenPending,
                        cdk_common::database::Error::AttemptUpdateSpentProof => {
                            Error::TokenAlreadySpent
                        }
                        err => Error::Database(err),
                    });
                }
            };

            if let Err(err) = Mint::update_proofs_state(&mut tx, &mut proofs, State::Pending).await
            {
                tx.rollback().await?;
                return Err(err);
            }
        }

        let previous_state = quote.state;

        if input_unit != Some(quote.unit.clone()) {
            tx.rollback().await?;
            return Err(Error::UnitMismatch);
        }

        if payment_method == cdk_common::PaymentMethod::Known(KnownMethod::Onchain) {
            let Some(fee_index) = melt_request.selected_fee_index() else {
                tracing::warn!(
                    quote_id = %quote.id,
                    "onchain melt rejected: request is missing selected fee_index",
                );
                tx.rollback().await?;
                return Err(Error::InvalidPaymentRequest);
            };

            if let Err(err) = quote.select_onchain_fee_option(fee_index) {
                let available: Vec<u32> = quote
                    .fee_options()
                    .iter()
                    .map(|option| option.fee_index)
                    .collect();
                tracing::warn!(
                    quote_id = %quote.id,
                    requested_fee_index = fee_index,
                    available_fee_indices = ?available,
                    "onchain melt rejected: selected fee_index is not valid for this quote: {err}",
                );
                tx.rollback().await?;
                return Err(err);
            }
        }

        match previous_state {
            MeltQuoteState::Unpaid | MeltQuoteState::Failed => {}
            MeltQuoteState::Pending => {
                tx.rollback().await?;
                return Err(Error::PendingQuote);
            }
            MeltQuoteState::Paid => {
                tx.rollback().await?;
                return Err(Error::PaidQuote);
            }
            MeltQuoteState::Unknown => {
                tx.rollback().await?;
                return Err(Error::UnknownPaymentState);
            }
        }

        // The v3 witnesses were verified against an unlocked read of the
        // quote. Record their digests only if the locked quote still binds
        // the same amount and fee index.
        if let Some(verified) = verified_v3 {
            let unchanged = v3_quote_binding(&quote)
                .map(|(amount, fee_index)| {
                    amount == verified.amount && fee_index == verified.fee_index
                })
                .unwrap_or(false);
            if !unchanged {
                tracing::warn!(
                    quote_id = %quote.id,
                    "v3 melt rejected: quote changed after its witnesses were verified",
                );
                tx.rollback().await?;
                return Err(Error::SignatureMissingOrInvalid);
            }
            let native_digests = melt_request
                .inputs()
                .iter()
                .filter(|proof| proof.keyset_id.get_version() == KeySetVersion::Version02)
                .zip(&verified.digests)
                .filter(|(proof, _)| !foreign.contains_key(&proof.keyset_id))
                .map(|(_, digest)| *digest)
                .collect::<Vec<_>>();
            if let Err(err) = tx.add_input_digests(&native_digests).await {
                tx.rollback().await?;
                return Err(Error::Database(err));
            }
        }

        // Arm the melt execution lock in the same transaction that moves the
        // quote to Pending, so any consistent read of a Pending quote also
        // shows the executor that owns its outcome.
        quote.melt_lock = self.operation_id.to_string();
        quote.melt_lock_expires_at = tx.melt_lease_time().await? + MELT_LEASE_SECONDS;

        // Update quote state to Pending
        match tx
            .update_melt_quote_state(&mut quote, MeltQuoteState::Pending, None)
            .await
        {
            Ok(_) => {}
            Err(err) => {
                tx.rollback().await?;
                return Err(err.into());
            }
        };

        let inputs_fee = fee_breakdown.total.with_unit(quote.unit.clone());
        let fee_reserve = quote.fee_reserve();

        let required_total = quote
            .amount()
            .checked_add(&fee_reserve)?
            .checked_add(&inputs_fee)?;

        let amount_mismatch = input_amount < required_total.clone();

        if amount_mismatch {
            tracing::info!(
                "Melt request unbalanced: inputs {}, amount {}, fee_reserve {}, input_fee {}, required {}",
                input_amount,
                quote.amount(),
                fee_reserve,
                inputs_fee,
                required_total
            );
            tx.rollback().await?;
            return Err(Error::TransactionUnbalanced(
                input_amount.to_u64(),
                quote.amount().value(),
                inputs_fee.checked_add(&fee_reserve)?.value(),
            ));
        }

        // Add melt request tracking record
        tx.add_melt_request(
            melt_request.quote_id(),
            melt_request.inputs_amount()?.with_unit(quote.unit.clone()),
            inputs_fee.clone(),
        )
        .await?;

        // Add change output blinded messages
        tx.add_blinded_messages(
            Some(melt_request.quote_id()),
            melt_request.outputs().as_ref().unwrap_or(&Vec::new()),
            &operation,
        )
        .await
        .map_err(Mint::map_add_blinded_messages_error)?;

        // Get blinded secrets for compensation
        let blinded_secrets: Vec<DhkePoint> = melt_request
            .outputs()
            .as_ref()
            .unwrap_or(&Vec::new())
            .iter()
            .map(|bm| bm.blinded_secret)
            .collect();

        // Persist saga state for crash recovery (atomic with TX1)
        let saga = Saga::new_melt(
            self.operation_id,
            MeltSagaState::SetupComplete,
            quote.id.to_string(),
        );

        if let Err(err) = tx.add_saga(&saga).await {
            tx.rollback().await?;
            return Err(err.into());
        }

        // Arm cleanup before submitting the commit. Cancellation can race
        // the database acknowledging a lease it has already persisted.
        let lease = own_lease(&quote);
        tx.commit().await?;

        tracing::info!(
            quote_id = %quote.id,
            saga_id = %self.operation_id,
            previous_state = %previous_state,
            new_state = %MeltQuoteState::Pending,
            proof_count = input_ys.len(),
            change_output_count = blinded_secrets.len(),
            request_lookup_id = ?quote.request_lookup_id,
            "melt setup committed; quote and proofs are reserved pending payment",
        );

        // Publish proof state changes
        self.pubsub
            .proof_states_with_witnesses(&input_ys, State::Pending)
            .await;

        // Publish melt quote status change AFTER transaction commits
        self.pubsub
            .melt_quote_status(&quote, None, None, MeltQuoteState::Pending);

        // Register compensation (uses LIFO via push_front)
        let compensations = Arc::clone(&self.compensations);
        compensations
            .lock()
            .await
            .push_front(Box::new(RemoveMeltSetup {
                input_ys: input_ys.clone(),
                blinded_secrets,
                quote_id: quote.id.clone(),
                operation_id: self.operation_id,
            }));

        // Transition to SetupComplete state
        // Extract inner MeltQuote from Acquired wrapper - the lock was only meaningful
        // within the transaction that just committed
        Ok((
            MeltSaga {
                mint: self.mint,
                db: self.db,
                pubsub: self.pubsub,
                compensations: self.compensations,
                operation_id: self.operation_id,
                #[cfg(feature = "prometheus")]
                metrics: self.metrics,
                state_data: SetupComplete {
                    quote: quote.inner(),
                    issuers,
                },
            },
            lease,
        ))
    }
}

impl MeltSaga<SetupComplete> {
    #[cfg(test)]
    pub(crate) fn lease_quote(&self) -> &cdk_common::mint::MeltQuote {
        &self.state_data.quote
    }

    /// Attempts to settle the melt internally (melt-to-mint on same mint).
    ///
    /// This checks if the payment request corresponds to an existing mint quote
    /// on the same mint, and if so, settles it atomically within a transaction.
    ///
    /// # What This Does
    ///
    /// Within a single database transaction:
    /// 1. Locks the melt quote row and verifies it is still `Pending`
    /// 2. Checks if payment request matches a mint quote on this mint
    /// 3. If not a match or different unit: returns (self, RequiresExternalPayment)
    /// 4. If match found: validates quote state and amount
    /// 5. Increments the mint quote's paid amount
    /// 6. Marks the melt quote `Paid` in the same transaction
    /// 7. Publishes mint quote payment notification
    /// 8. Returns (self, Internal{amount})
    ///
    /// # Compensation
    ///
    /// If internal settlement fails, this method automatically calls compensate_all()
    /// to roll back the setup_melt changes before returning the error. The saga is
    /// consumed on error, so the caller cannot continue.
    ///
    /// # Returns
    ///
    /// - `Ok((self, Internal{amount}))`: Internal settlement succeeded, saga can continue
    /// - `Ok((self, RequiresExternalPayment))`: Not an internal payment, saga can continue
    /// - `Err(_)`: Internal settlement attempted but failed (compensations executed, saga consumed)
    ///
    /// # Errors
    ///
    /// - `RequestAlreadyPaid`: Mint quote already settled
    /// - `InsufficientFunds`: Not enough input proofs for mint quote amount
    /// - `UnpaidQuote`: Melt quote is no longer pending (rolled back or already settled)
    /// - `UnknownQuote`: Melt quote not found
    /// - `Internal`: Database error during settlement
    #[instrument(skip_all)]
    pub async fn attempt_internal_settlement(
        self,
        melt_request: &MeltRequest<QuoteId>,
    ) -> Result<(Self, SettlementDecision), Error> {
        if let Err(error) = self
            .mint
            .recheck_redemption(&self.state_data.quote.unit, &self.state_data.issuers)
            .await
        {
            self.compensate_all().await?;
            return Err(error);
        }
        let mut tx = self.db.begin_transaction().await?;

        // Serialize the internal-settlement commit with other transactional
        // updates for this melt quote.
        tx.lock_quotes(std::slice::from_ref(&self.state_data.quote.id))
            .await?;

        // Re-read the melt quote state under a row lock in this transaction.
        let mut melt_quote = match tx.get_melt_quote(&self.state_data.quote.id).await? {
            Some(quote) if quote.state == MeltQuoteState::Pending => quote,
            Some(quote) => {
                tracing::warn!(
                    "Melt quote {} is {}, not Pending; aborting internal settlement",
                    quote.id,
                    quote.state
                );
                tx.rollback().await?;
                self.compensate_all().await?;
                return Err(Error::UnpaidQuote);
            }
            None => {
                tx.rollback().await?;
                self.compensate_all().await?;
                return Err(Error::UnknownQuote);
            }
        };

        check_melt_lease(&mut tx, &melt_quote, &self.state_data.quote.melt_lock).await?;

        let mut mint_quote = match tx
            .get_mint_quote_by_request(&self.state_data.quote.request.to_string())
            .await
        {
            Ok(Some(mint_quote)) if mint_quote.unit == self.state_data.quote.unit => mint_quote,
            Ok(_) => {
                tx.rollback().await?;
                tracing::debug!("Not an internal payment or unit mismatch");
                return Ok((self, SettlementDecision::RequiresExternalPayment));
            }
            Err(err) => {
                tx.rollback().await?;
                tracing::debug!("Error checking for mint quote: {}", err);
                self.compensate_all().await?;
                return Err(Error::Internal);
            }
        };

        // Mint quote has already been settled
        if (mint_quote.state() == cdk_common::nuts::MintQuoteState::Issued
            || mint_quote.state() == cdk_common::nuts::MintQuoteState::Paid)
            && mint_quote.payment_method == crate::mint::PaymentMethod::Known(KnownMethod::Bolt11)
        {
            tx.rollback().await?;
            self.compensate_all().await?;
            return Err(Error::RequestAlreadyPaid);
        }

        let inputs_amount_quote_unit = melt_request
            .inputs_amount()
            .map_err(|_| {
                tracing::error!("Proof inputs in melt quote overflowed");
                Error::AmountOverflow
            })?
            .with_unit(mint_quote.unit.clone());

        if let Some(ref amount) = mint_quote.amount {
            if amount > &inputs_amount_quote_unit {
                tracing::debug!(
                    "Not enough inputs provided: {} needed {}",
                    inputs_amount_quote_unit,
                    amount
                );
                tx.rollback().await?;
                self.compensate_all().await?;
                return Err(Error::InsufficientFunds);
            }
        }

        let amount = self.state_data.quote.amount();

        tracing::info!(
            "Mint quote {} paid {} from internal payment.",
            mint_quote.id,
            amount
        );

        // Update saga state to PaymentAttempted BEFORE internal settlement commits
        // This ensures crash recovery knows payment may have occurred
        let mut saga = tx
            .get_saga_for_update(&self.operation_id)
            .await?
            .ok_or(Error::Internal)?;
        tx.update_acquired_saga(
            &mut saga,
            SagaStateEnum::Melt(MeltSagaState::PaymentAttempted),
        )
        .await?;

        mint_quote.add_payment(amount.clone(), self.state_data.quote.id.to_string(), None)?;
        tx.update_mint_quote(&mut mint_quote).await?;

        // Mark the melt quote Paid in the same transaction as the mint quote
        // credit. Keep ownership until finalization spends the input proofs.
        tx.update_melt_quote_state(&mut melt_quote, MeltQuoteState::Paid, None)
            .await?;

        // Internally-settled melts never reach a payment backend, so persist
        // the synthetic lookup id the settlement response will use.
        if melt_quote.request_lookup_id.is_none() {
            tx.update_melt_quote_request_lookup_id(
                &mut melt_quote,
                &cdk_common::payment::PaymentIdentifier::CustomId(
                    self.state_data.quote.id.to_string(),
                ),
            )
            .await?;
        }

        tx.commit().await?;
        self.pubsub
            .mint_quote_payment(&mint_quote, mint_quote.amount_paid());

        tracing::info!(
            "Melt quote {} paid Mint quote {}",
            self.state_data.quote.id,
            mint_quote.id
        );

        Ok((self, SettlementDecision::Internal { amount }))
    }

    /// Makes payment via the payment backend or internal settlement.
    ///
    /// This is an external operation that happens after `setup_melt` and before `finalize`.
    /// Durable dispatch and terminal-result markers make it crash recoverable.
    ///
    /// # What This Does
    ///
    /// 1. Takes a SettlementDecision from attempt_internal_settlement
    /// 2. If Internal: creates payment result directly
    /// 3. If RequiresExternalPayment:
    ///    - Updates saga state to `PaymentAttempted` (for crash recovery)
    ///    - Calls the payment backend to make payment
    /// 4. Handles payment result states with idempotent verification
    /// 5. Transitions to PaymentConfirmed state on success
    ///
    /// # Crash Tolerance
    ///
    /// For external payments, the saga state is updated to `PaymentAttempted` BEFORE
    /// calling the payment backend. This write-ahead logging ensures that if the process
    /// crashes after payment but before finalize, the startup recovery will:
    /// - See `PaymentAttempted` state
    /// - Check with the payment backend to determine if payment succeeded
    /// - Finalize if paid, compensate an authoritative negative result, and
    ///   leave `Pending`/`Unknown` polling results pending
    ///
    /// # Idempotent Payment Verification
    ///
    /// External payments are asynchronous, and the payment backend may return different
    /// states for the same payment query due to:
    /// - Network latency between payment initiation and confirmation
    /// - Backend database replication lag
    /// - Settlement timing of the underlying payment rail
    ///
    /// **Critical Principle**: If `check_payment_state()` confirms the payment as Paid,
    /// we MUST proceed to finalize, regardless of what `make_payment()` initially returned.
    /// This ensures the saga is idempotent with respect to payment confirmation.
    ///
    /// # Failure Handling
    ///
    /// If `make_payment` authoritatively returns failed/unpaid, `PaymentFailed`
    /// is persisted before all registered compensations roll back the setup.
    ///
    /// # Errors
    ///
    /// - `PaymentFailed`: Payment confirmed as failed/unpaid
    /// - `PendingQuote`: Payment is pending (will be resolved by startup check)
    #[instrument(skip_all)]
    pub async fn make_payment(
        self,
        settlement: SettlementDecision,
    ) -> Result<PaymentOutcome, Error> {
        let (payment_result, finalization_persisted) = match settlement {
            SettlementDecision::Internal { amount } => {
                (self.handle_internal_payment(amount), false)
            }
            SettlementDecision::RequiresExternalPayment => {
                if let Err(error) = self
                    .mint
                    .recheck_redemption(&self.state_data.quote.unit, &self.state_data.issuers)
                    .await
                {
                    self.compensate_all().await?;
                    return Err(error);
                }
                let response = self.attempt_external_payment().await?;

                match response.status {
                    MeltQuoteState::Paid => (response, true),
                    MeltQuoteState::Unpaid | MeltQuoteState::Failed => {
                        tracing::warn!(
                            quote_id = %self.state_data.quote.id,
                            saga_id = %self.operation_id,
                            payment_lookup_id = %response.payment_lookup_id,
                            payment_status = %response.status,
                            "payment failed authoritatively; rolling back the melt and releasing reserved proofs",
                        );
                        self.compensate_all().await?;
                        return Err(Error::PaymentFailed);
                    }
                    MeltQuoteState::Unknown => {
                        return Ok(PaymentOutcome::Pending {
                            #[cfg(feature = "prometheus")]
                            metrics: self.metrics,
                        });
                    }
                    MeltQuoteState::Pending => {
                        return Ok(PaymentOutcome::Pending {
                            #[cfg(feature = "prometheus")]
                            metrics: self.metrics,
                        });
                    }
                }
            }
        };

        // Transition to PaymentConfirmed state
        Ok(PaymentOutcome::Confirmed(Box::new(MeltSaga {
            mint: self.mint,
            db: self.db,
            pubsub: self.pubsub,
            compensations: self.compensations,
            operation_id: self.operation_id,
            #[cfg(feature = "prometheus")]
            metrics: self.metrics,
            state_data: PaymentConfirmed {
                quote: self.state_data.quote,
                payment_result,
                finalization_persisted,
            },
        })))
    }

    fn handle_internal_payment(&self, amount: Amount<CurrencyUnit>) -> MakePaymentResponse {
        tracing::info!(
            "Payment settled internally for {} {}",
            amount,
            self.state_data.quote.unit
        );
        MakePaymentResponse {
            status: MeltQuoteState::Paid,
            total_spent: amount,
            payment_proof: None,
            payment_lookup_id: self
                .state_data
                .quote
                .request_lookup_id
                .clone()
                .unwrap_or_else(|| {
                    cdk_common::payment::PaymentIdentifier::CustomId(
                        self.state_data.quote.id.to_string(),
                    )
                }),
        }
    }

    async fn attempt_external_payment(&self) -> Result<MakePaymentResponse, Error> {
        // Get the payment processor for the quote's unit and method
        let payment_backend = self
            .mint
            .payment_processors
            .get(&crate::types::PaymentProcessorKey::new(
                self.state_data.quote.unit.clone(),
                self.state_data.quote.payment_method.clone(),
            ))
            .ok_or_else(|| {
                tracing::info!(
                    "Could not get payment backend for {}, {}",
                    self.state_data.quote.unit,
                    self.state_data.quote.payment_method
                );
                Error::UnsupportedUnit
            })?;

        // Commit the write-ahead marker before calling the payment backend so
        // recovery treats a crash during dispatch as ambiguous and fails closed.
        {
            let mut tx = self.db.begin_transaction().await?;
            let current = tx
                .get_melt_quote(&self.state_data.quote.id)
                .await?
                .ok_or(Error::UnknownQuote)?;
            check_melt_lease(&mut tx, &current, &self.state_data.quote.melt_lock).await?;
            let mut saga = tx
                .get_saga_for_update(&self.operation_id)
                .await?
                .ok_or(Error::Internal)?;
            tx.update_acquired_saga(
                &mut saga,
                SagaStateEnum::Melt(MeltSagaState::PaymentAttempted),
            )
            .await?;
            tx.commit().await?;
        }

        tracing::info!(
            quote_id = %self.state_data.quote.id,
            saga_id = %self.operation_id,
            request_lookup_id = ?self.state_data.quote.request_lookup_id,
            saga_state = %MeltSagaState::PaymentAttempted,
            "payment attempt recorded before backend dispatch",
        );

        // The process-local quote guard owned by `Mint::melt` serializes live
        // dispatch, payment events, and reconciliation for this quote. Do not
        // hold a database connection across payment-backend network I/O: a few
        // slow payments would otherwise exhaust PostgreSQL dispatch capacity.
        let (response, acknowledged) = self
            .execute_payment_and_verify(Arc::clone(payment_backend))
            .await?;
        if response.status == MeltQuoteState::Paid {
            self.persist_paid_payment(&response).await?;
        } else {
            self.persist_external_payment_state(&response, acknowledged)
                .await?;
        }

        Ok(response)
    }

    async fn execute_payment_and_verify(
        &self,
        payment_backend: Arc<
            dyn cdk_common::payment::MintPayment<Err = cdk_common::payment::Error> + Send + Sync,
        >,
    ) -> Result<(MakePaymentResponse, bool), Error> {
        // Make payment with idempotent verification
        let quote = &self.state_data.quote;
        let payment_options = OutgoingPaymentOptions::from_melt_quote_with_fee(quote.clone())?;

        tracing::info!(
            quote_id = %quote.id,
            saga_id = %self.operation_id,
            method = %quote.payment_method,
            unit = %quote.unit,
            amount = %quote.amount(),
            fee_reserve = %quote.fee_reserve(),
            request_lookup_id = ?quote.request_lookup_id,
            "dispatching outgoing payment to backend",
        );

        match payment_backend
            .make_payment(&quote.unit, payment_options)
            .await
        {
            Ok(pay) if pay.status == MeltQuoteState::Paid => {
                if pay.total_spent.unit() != &quote.unit {
                    // Payment already succeeded. Preserve the paid handoff so
                    // rejecting the response cannot release the input proofs.
                    self.persist_paid_payment(&pay).await?;
                    tracing::error!(
                        quote_id = %quote.id,
                        expected_unit = %quote.unit,
                        actual_unit = %pay.total_spent.unit(),
                        "successful payment response uses the wrong quote unit",
                    );
                    return Err(Error::UnitMismatch);
                }
                tracing::info!(
                    quote_id = %quote.id,
                    saga_id = %self.operation_id,
                    status = %pay.status,
                    total_spent = %pay.total_spent,
                    payment_lookup_id = %pay.payment_lookup_id,
                    "payment backend returned an authoritative result",
                );
                Ok((pay, true))
            }
            Ok(pay) => {
                let response = self.verify_ambiguous_payment(payment_backend, pay).await?;
                let acknowledged = response.status != MeltQuoteState::Unknown;
                Ok((response, acknowledged))
            }
            Err(err) => {
                let response = self.handle_payment_error(payment_backend, err).await?;
                let acknowledged = response.status != MeltQuoteState::Unknown;
                Ok((response, acknowledged))
            }
        }
    }

    async fn verify_ambiguous_payment(
        &self,
        payment_backend: Arc<
            dyn cdk_common::payment::MintPayment<Err = cdk_common::payment::Error> + Send + Sync,
        >,
        pay: MakePaymentResponse,
    ) -> Result<MakePaymentResponse, Error> {
        tracing::debug!(
            quote_id = %self.state_data.quote.id,
            saga_id = %self.operation_id,
            payment_lookup_id = %pay.payment_lookup_id,
            payment_status = %pay.status,
            "verifying non-paid payment result with backend",
        );

        let check_response = self
            .check_payment_state(payment_backend, &pay.payment_lookup_id)
            .await?;

        if check_response.status == MeltQuoteState::Paid {
            // Race condition: Payment succeeded during verification
            tracing::info!(
                quote_id = %self.state_data.quote.id,
                saga_id = %self.operation_id,
                payment_lookup_id = %check_response.payment_lookup_id,
                initial_status = %pay.status,
                verified_status = %check_response.status,
                "payment verified as paid; proceeding to finalization",
            );
            return Ok(check_response);
        }

        // An indeterminate recheck cannot erase a definite initial result: an
        // `Ok` terminal status from make_payment is the backend's authoritative
        // outcome, and an initial Pending proves an in-flight attempt. Keep the
        // initial response when the follow-up cannot identify the payment.
        if check_response.status == MeltQuoteState::Unknown && pay.status != MeltQuoteState::Unknown
        {
            tracing::warn!(
                quote_id = %self.state_data.quote.id,
                saga_id = %self.operation_id,
                payment_lookup_id = %pay.payment_lookup_id,
                initial_status = %pay.status,
                verified_status = %check_response.status,
                "verification was inconclusive; preserving the initial authoritative status",
            );
            return Ok(pay);
        }

        // Every other follow-up is taken at face value: by backend contract
        // `Unpaid`/`Failed` are authoritative terminal outcomes and `Pending`
        // proves an in-flight attempt (see MintPayment::check_outgoing_payment).
        Ok(check_response)
    }

    async fn handle_payment_error(
        &self,
        payment_backend: Arc<
            dyn cdk_common::payment::MintPayment<Err = cdk_common::payment::Error> + Send + Sync,
        >,
        err: cdk_common::payment::Error,
    ) -> Result<MakePaymentResponse, Error> {
        if matches!(err, crate::cdk_payment::Error::InvoiceAlreadyPaid) {
            tracing::info!(
                quote_id = %self.state_data.quote.id,
                saga_id = %self.operation_id,
                error = %err,
                "payment backend reports invoice already paid; verifying payment status",
            );
        } else {
            // Other error - check if payment actually succeeded
            tracing::error!(
                quote_id = %self.state_data.quote.id,
                saga_id = %self.operation_id,
                request_lookup_id = ?self.state_data.quote.request_lookup_id,
                error = %err,
                "payment backend returned an error after dispatch; verifying before changing reserved proof state",
            );
        }

        let lookup_id = self
            .state_data
            .quote
            .request_lookup_id
            .as_ref()
            .ok_or_else(|| {
                tracing::error!(
                    quote_id = %self.state_data.quote.id,
                    saga_id = %self.operation_id,
                    "payment errored without a lookup id; status cannot be verified and proofs remain pending",
                );
                Error::Internal
            })?;

        let check_response = self.check_payment_state(payment_backend, lookup_id).await?;

        tracing::info!(
            quote_id = %self.state_data.quote.id,
            saga_id = %self.operation_id,
            payment_lookup_id = %check_response.payment_lookup_id,
            verified_status = %check_response.status,
            "payment status checked after backend error",
        );

        // make_payment returned no result of its own. The follow-up status
        // check is taken at face value: by backend contract `Unpaid`/`Failed`
        // are authoritative terminal outcomes, `Pending` proves the backend
        // can identify an in-flight attempt, and `Unknown` leaves dispatch
        // ambiguous (see MintPayment::check_outgoing_payment).
        Ok(check_response)
    }

    /// Persists the backend's payment lookup id and, when the backend returned
    /// an authoritative result, a durable pending or failed marker.
    ///
    /// For bolt12 melts the quote is created with `request_lookup_id: None`
    /// (no invoice exists until `make_payment`), so the id returned by the
    /// backend is the only durable handle to the in-flight payment. The
    /// pending waiter and startup recovery reload the quote from the database
    /// and poll the backend via `quote.request_lookup_id`; without this write,
    /// a payment that settles after the in-process recheck can never be
    /// resolved, and startup recovery would treat the quote as never sent and
    /// compensate while the payment may still settle.
    async fn persist_external_payment_state(
        &self,
        payment_response: &MakePaymentResponse,
        acknowledged: bool,
    ) -> Result<(), Error> {
        let quote_id = &self.state_data.quote.id;
        let payment_lookup_id = &payment_response.payment_lookup_id;

        let mut tx = self.db.begin_transaction().await?;
        let mut quote = tx
            .get_melt_quote(quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;

        check_melt_lease(&mut tx, &quote, &self.state_data.quote.melt_lock).await?;
        let previous_payment_lookup_id = quote.request_lookup_id.clone();
        if quote.request_lookup_id.as_ref() != Some(payment_lookup_id) {
            tx.update_melt_quote_request_lookup_id(&mut quote, payment_lookup_id)
                .await?;
        }

        let mut saga = tx
            .get_saga_for_update(&self.operation_id)
            .await?
            .ok_or(Error::Internal)?;
        if saga.state != SagaStateEnum::Melt(MeltSagaState::PaymentAttempted) {
            tx.rollback().await?;
            return Err(Error::UnknownPaymentState);
        }

        let next_state = match (acknowledged, payment_response.status) {
            (true, MeltQuoteState::Unpaid | MeltQuoteState::Failed) => {
                Some(MeltSagaState::PaymentFailed)
            }
            (true, MeltQuoteState::Pending) => Some(MeltSagaState::PaymentPending),
            _ => None,
        };

        if let Some(next_state) = next_state.as_ref() {
            tx.update_acquired_saga(&mut saga, SagaStateEnum::Melt(next_state.clone()))
                .await?;
        }

        tx.commit().await?;

        match next_state {
            Some(MeltSagaState::PaymentFailed) => tracing::warn!(
                quote_id = %quote_id,
                saga_id = %self.operation_id,
                payment_lookup_id = %payment_lookup_id,
                previous_payment_lookup_id = ?previous_payment_lookup_id,
                payment_status = %payment_response.status,
                saga_state = %MeltSagaState::PaymentFailed,
                "authoritative payment failure persisted; compensation may safely release proofs",
            ),
            Some(MeltSagaState::PaymentPending) => tracing::info!(
                quote_id = %quote_id,
                saga_id = %self.operation_id,
                payment_lookup_id = %payment_lookup_id,
                previous_payment_lookup_id = ?previous_payment_lookup_id,
                payment_status = %payment_response.status,
                saga_state = %MeltSagaState::PaymentPending,
                "in-flight payment persisted; quote and proofs remain pending",
            ),
            _ => tracing::warn!(
                quote_id = %quote_id,
                saga_id = %self.operation_id,
                payment_lookup_id = %payment_lookup_id,
                previous_payment_lookup_id = ?previous_payment_lookup_id,
                payment_status = %payment_response.status,
                saga_state = %MeltSagaState::PaymentAttempted,
                "payment outcome remains ambiguous; quote and proofs remain pending",
            ),
        }

        Ok(())
    }

    /// Persists a confirmed payment before releasing the process-local quote
    /// guard.
    async fn persist_paid_payment(
        &self,
        payment_response: &MakePaymentResponse,
    ) -> Result<(), Error> {
        let mut tx = self.db.begin_transaction().await?;
        let current = tx
            .get_melt_quote(&self.state_data.quote.id)
            .await?
            .ok_or(Error::UnknownQuote)?;
        check_melt_lease(&mut tx, &current, &self.state_data.quote.melt_lock).await?;
        let Some(mut saga) = tx.get_saga_for_update(&self.operation_id).await? else {
            tx.rollback().await?;
            return Err(Error::UnknownPaymentState);
        };

        if let Err(err) =
            shared::persist_melt_finalization_handoff(&mut tx, &mut saga, payment_response).await
        {
            tx.rollback().await?;
            return Err(err);
        }
        tx.commit().await?;

        tracing::info!(
            quote_id = %self.state_data.quote.id,
            saga_id = %self.operation_id,
            payment_lookup_id = %payment_response.payment_lookup_id,
            payment_status = %payment_response.status,
            saga_state = %MeltSagaState::Finalizing,
            "paid payment persisted; melt is ready for finalization",
        );

        Ok(())
    }

    /// Helper to check payment state with the payment backend
    async fn check_payment_state(
        &self,
        payment_backend: Arc<
            dyn cdk_common::payment::MintPayment<Err = cdk_common::payment::Error> + Send + Sync,
        >,
        lookup_id: &cdk_common::payment::PaymentIdentifier,
    ) -> Result<MakePaymentResponse, Error> {
        match payment_backend.check_outgoing_payment(lookup_id).await {
            Ok(response) => Ok(response),
            Err(check_err) => {
                tracing::error!(
                    quote_id = %self.state_data.quote.id,
                    saga_id = %self.operation_id,
                    payment_lookup_id = %lookup_id,
                    error = %check_err,
                    "payment status check failed; quote and proofs remain pending",
                );
                Err(Error::Internal)
            }
        }
    }
}

impl MeltSaga<PaymentConfirmed> {
    /// Finalizes the melt by committing signatures and marking inputs as spent.
    ///
    /// This is the second and final transaction (TX2) in the saga and completes the melt.
    ///
    /// # What This Does
    ///
    /// Within a single database transaction:
    /// 1. Updates quote state to Paid
    /// 2. Updates payment lookup ID if changed
    /// 3. Marks input proofs as Spent
    /// 4. Calculates and signs change outputs (if applicable)
    /// 5. Deletes melt request tracking record
    /// 6. Publishes quote status changes via pubsub
    /// 7. Clears all registered compensations (melt successfully completed)
    ///
    /// # Change Handling
    ///
    /// If inputs > total_spent:
    /// - If change outputs were provided: sign them and return
    /// - If no change outputs: change is burnt (logged as info)
    ///
    /// # Success
    ///
    /// On success, compensations are cleared and the melt is complete.
    ///
    /// # Failure Handling
    ///
    /// **Critical**: If finalization fails, compensation is NOT executed because
    /// payment was already confirmed as Paid. Compensating would return proofs to
    /// the user while the mint has already paid the invoice, causing fund loss.
    ///
    /// Instead, the error is returned and the saga remains in the database with
    /// `Finalizing` state. On startup, the recovery process will:
    /// 1. Find the incomplete saga
    /// 2. Check the payment backend (which will confirm payment as Paid)
    /// 3. Retry finalization
    ///
    /// # Errors
    ///
    /// - `TokenAlreadySpent`: Input proofs were already spent
    /// - `BlindedMessageAlreadySigned`: Change outputs already signed
    /// - `UnitMismatch`: Failed to convert payment amount to quote unit
    #[instrument(skip_all)]
    pub async fn finalize(mut self) -> Result<MeltQuoteResponse<QuoteId>, Error> {
        tracing::debug!(
            quote_id = %self.state_data.quote.id,
            saga_id = %self.operation_id,
            payment_lookup_id = %self.state_data.payment_result.payment_lookup_id,
            "finalizing paid melt; marking proofs spent and issuing change",
        );

        let original_total_spent: Amount<CurrencyUnit> = self.state_data.payment_result.total_spent;
        let total_spent =
            shared::total_spent_for_quote_unit(&original_total_spent, &self.state_data.quote.unit)
                .map_err(|e| {
                    tracing::error!("Failed to convert total_spent to quote unit: {:?}", e);
                    Error::UnitMismatch
                })?;

        let payment_proof = self.state_data.payment_result.payment_proof.clone();
        let payment_lookup_id = &self.state_data.payment_result.payment_lookup_id;

        // Persist Finalizing state so crash recovery knows TX1 may have completed.
        // External payments persist this handoff in `persist_paid_payment`, so only
        // write here for internal settlement or when unit conversion changes `total_spent`.
        if !self.state_data.finalization_persisted || total_spent != original_total_spent {
            let mut tx = self.db.begin_transaction().await?;
            let current = tx
                .get_melt_quote(&self.state_data.quote.id)
                .await?
                .ok_or(Error::UnknownQuote)?;
            check_melt_lease(&mut tx, &current, &self.state_data.quote.melt_lock).await?;
            let finalization_data = MeltFinalizationData {
                total_spent: total_spent.clone(),
                payment_lookup_id: payment_lookup_id.clone(),
                payment_proof: payment_proof.clone(),
            };
            let mut saga = tx
                .get_saga_for_update(&self.operation_id)
                .await?
                .ok_or(Error::Internal)?;
            tx.update_acquired_saga_with_finalization_data(
                &mut saga,
                SagaStateEnum::Melt(MeltSagaState::Finalizing),
                Some(&finalization_data),
            )
            .await?;
            tx.commit().await?;

            tracing::debug!(
                quote_id = %self.state_data.quote.id,
                saga_id = %self.operation_id,
                payment_lookup_id = %payment_lookup_id,
                saga_state = %MeltSagaState::Finalizing,
                "melt finalization handoff persisted",
            );
        }

        // Delegate to the single shared finalization path which handles:
        // - Core finalization (mark proofs spent, update quote to Paid)
        // - Change signing
        // - Operation recording (add_completed_operation)
        // - Saga deletion
        // - Melt request cleanup
        let change = shared::finalize_melt_quote(
            &self.mint,
            &self.db,
            &self.pubsub,
            &self.state_data.quote,
            total_spent,
            payment_proof.clone(),
            payment_lookup_id,
            Some(self.operation_id),
        )
        .await
        .map_err(|err| {
            // Do NOT compensate here - payment was already confirmed as Paid
            // Startup check will retry finalization on next recovery cycle
            tracing::error!(
                quote_id = %self.state_data.quote.id,
                saga_id = %self.operation_id,
                payment_lookup_id = %payment_lookup_id,
                error = %err,
                "paid melt finalization failed; recovery will retry remaining finalization work",
            );
            err
        })?;

        self.compensations.lock().await.clear();

        #[cfg(feature = "prometheus")]
        if let Some(metrics) = self.metrics.take() {
            metrics.record(true);
        }

        self.state_data.quote.payment_proof = payment_proof;
        self.state_data.quote.state = MeltQuoteState::Paid;
        let response = self.state_data.quote.into_response(change);

        Ok(response)
    }
}

/// Outcome of attempting to make a melt payment.
///
/// Returned from [`MeltSaga::make_payment`] to distinguish between a payment
/// that completed (and is ready to finalize) and one that the backend reports
/// as still in flight (and must be resolved asynchronously via the pending
/// melt wait loop or a payment event).
pub enum PaymentOutcome {
    /// Payment was confirmed by the backend; the saga is ready to be finalized.
    Confirmed(Box<MeltSaga<PaymentConfirmed>>),
    /// Payment is still pending at the backend. Inputs and outputs remain
    /// reserved and the quote is left in `Pending`; polling may finalize a
    /// successful payment, while rollback requires an authoritative permanent
    /// failure event.
    Pending {
        /// Metrics guard carried into the pending waiter so the operation is
        /// recorded when the waiter reaches a terminal result.
        #[cfg(feature = "prometheus")]
        metrics: Option<MintMetricGuard>,
    },
}

impl<S> MeltSaga<S> {
    /// Execute all compensating actions and consume the saga.
    ///
    /// This method takes ownership of self to ensure the saga cannot be used
    /// after compensation has been triggered.
    ///
    /// This is called internally by saga methods when they need to compensate.
    #[instrument(skip_all)]
    async fn compensate_all(self) -> Result<(), Error> {
        #[cfg(feature = "prometheus")]
        let metrics = self.metrics;

        let mut compensations = self.compensations.lock().await;

        if compensations.is_empty() {
            return Ok(());
        }

        #[cfg(feature = "prometheus")]
        if let Some(metrics) = metrics {
            metrics.record(false);
        }

        tracing::warn!("Running {} compensating actions", compensations.len());

        while let Some(compensation) = compensations.pop_front() {
            tracing::debug!("Running compensation: {}", compensation.name());
            if let Err(e) = compensation.execute(&self.db, &self.pubsub).await {
                tracing::error!(
                    "Compensation {} failed: {}. Continuing...",
                    compensation.name(),
                    e
                );
            }
        }

        Ok(())
    }
}
