//! Federated melt preparation, execution, change signing, finalization, and saga recovery.

use std::collections::HashSet;
use std::sync::Arc;

use cdk_common::database::mint::{Acquired, FederationJournalEntryKey};
use cdk_common::database::{self, DynMintDatabase, DynMintTransaction};
use cdk_common::federation::{
    FederationError, FederationJournalEntry, FederationMeltQuoteMetadata, FederationOperationId,
    FederationSignatureShareRecord,
};
use cdk_common::melt::MeltQuoteRequest;
use cdk_common::mint::{self as mint_types, MeltQuote, MeltSagaState, Saga, SagaStateEnum};
use cdk_common::nut00::KnownMethod;
use cdk_common::nuts::{
    BlindSignature, BlindedMessage, MeltQuoteState, MeltRequest, MintQuoteState, PaymentMethod,
    State,
};
use cdk_common::payment::MakePaymentResponse;
use cdk_common::{
    Amount, CurrencyUnit, Error, MeltQuoteCreateResponse, MeltQuoteResponse, ProofsMethods,
    PublicKey, QuoteId,
};
use tracing::instrument;

use super::FederationRuntimeConfig;
use crate::mint::melt::shared::{
    self as melt_shared, total_spent_for_quote_unit, MeltNotifications,
};
use crate::mint::subscription::PubSubManager;
use crate::mint::verification;
use crate::Mint;

pub(crate) fn ensure_melt_quote_matches_request(
    existing: &MeltQuote,
    request: &MeltQuoteRequest,
) -> Result<(), Error> {
    let matches = match request {
        MeltQuoteRequest::Bolt11(request) => {
            existing.unit == request.unit
                && existing.options == request.options
                && existing.payment_method == PaymentMethod::Known(KnownMethod::Bolt11)
                && existing.request
                    == cdk_common::mint::MeltPaymentRequest::Bolt11 {
                        bolt11: request.request.clone(),
                    }
        }
        MeltQuoteRequest::Bolt12(request) => {
            existing.unit == request.unit
                && existing.options == request.options
                && existing.payment_method == PaymentMethod::Known(KnownMethod::Bolt12)
                && existing.request.to_string() == request.request
        }
        MeltQuoteRequest::Onchain(request) => {
            existing.unit == request.unit
                && existing.amount() == request.amount.with_unit(request.unit.clone())
                && existing.payment_method == PaymentMethod::Known(KnownMethod::Onchain)
                && existing.request
                    == cdk_common::mint::MeltPaymentRequest::Onchain {
                        address: request.request.clone(),
                    }
        }
        MeltQuoteRequest::Custom(request) => {
            existing.unit == request.unit
                && existing.payment_method == request.method.as_str()
                && existing.request
                    == cdk_common::mint::MeltPaymentRequest::Custom {
                        method: request.method.clone(),
                        request: request.request.clone(),
                    }
        }
    };

    if matches {
        Ok(())
    } else {
        Err(
            cdk_common::federation::FederationError::OperationStateInvalid {
                reason: "federation melt quote replay found mismatched local quote",
            }
            .into(),
        )
    }
}

fn federation_melt_quote_preparation(
    quote: &MeltQuote,
) -> (
    MeltQuoteCreateResponse<QuoteId>,
    FederationMeltQuoteMetadata,
) {
    let mut canonical = quote.clone();
    canonical.state = MeltQuoteState::Unpaid;
    canonical.payment_proof = None;
    canonical.paid_time = None;
    canonical.selected_fee_index = None;

    let mut metadata = FederationMeltQuoteMetadata::from_melt_quote(quote);
    if quote.payment_method == PaymentMethod::Known(KnownMethod::Onchain) {
        metadata.estimated_blocks = quote
            .fee_options()
            .iter()
            .min_by_key(|option| u64::from(option.fee_reserve))
            .map(|option| option.estimated_blocks);
    }

    (
        crate::mint::melt::melt_quote_create_response(canonical),
        metadata,
    )
}

struct PreparedFederationMeltChange {
    change_sigs: Option<Vec<BlindSignature>>,
    signature_share_records: Vec<FederationSignatureShareRecord>,
    blinded_secrets: Vec<PublicKey>,
}

#[derive(Debug, Clone)]
pub(crate) struct FederationSignatureShareProvenance {
    entry: FederationJournalEntry,
}

impl FederationSignatureShareProvenance {
    pub(crate) fn new(entry: FederationJournalEntry) -> Self {
        Self { entry }
    }
}

async fn federation_signature_share_provenance_in_transaction(
    tx: &mut DynMintTransaction,
    federation_operation_id: FederationOperationId,
) -> Result<FederationSignatureShareProvenance, Error> {
    let entry = tx
        .get_federation_journal_entry(
            FederationJournalEntryKey::Operation(federation_operation_id),
            None,
        )
        .await?
        .ok_or_else(|| {
            Error::Custom(
                "federation operation must be accepted in the journal before signing change"
                    .to_string(),
            )
        })?;

    Ok(FederationSignatureShareProvenance::new(entry))
}

impl PreparedFederationMeltChange {
    fn empty() -> Self {
        Self {
            change_sigs: None,
            signature_share_records: Vec::new(),
            blinded_secrets: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct FederationMeltExecutionOutcome {
    pub(crate) response: cdk_common::MeltQuoteResponse<QuoteId>,
    pub(crate) notifications: MeltNotifications,
    pub(crate) signature_share_records: Vec<FederationSignatureShareRecord>,
}

#[derive(Debug)]
pub(crate) struct FederationMeltChange {
    pub(crate) inputs_amount: Amount<CurrencyUnit>,
    pub(crate) total_spent: Amount<CurrencyUnit>,
    pub(crate) inputs_fee: Amount<CurrencyUnit>,
    pub(crate) outputs: Vec<BlindedMessage>,
}

fn prepare_federation_melt_change(
    config: &FederationRuntimeConfig,
    quote_id: &QuoteId,
    federation_operation_id: FederationOperationId,
    signature_share_provenance: FederationSignatureShareProvenance,
    change: FederationMeltChange,
) -> Result<PreparedFederationMeltChange, Error> {
    let FederationMeltChange {
        inputs_amount,
        total_spent,
        inputs_fee,
        outputs: change_outputs,
    } = change;
    if signature_share_provenance.entry.operation_id != federation_operation_id {
        return Err(
            cdk_common::federation::FederationError::SignatureShareOperationMismatch {
                expected: federation_operation_id,
                found: signature_share_provenance.entry.operation_id,
            }
            .into(),
        );
    }

    let change_target: Amount = match inputs_amount
        .checked_sub(&total_spent)
        .ok()
        .and_then(|rem| rem.checked_sub(&inputs_fee).ok())
    {
        Some(amt) if amt.value() > 0 => amt.into(),
        Some(_) => return Ok(PreparedFederationMeltChange::empty()),
        None => {
            tracing::warn!(
                "Fee was too high for quote {}. inputs_amount: {}, total_spent: {}, inputs_fee: {}",
                quote_id,
                inputs_amount,
                total_spent,
                inputs_fee
            );
            return Ok(PreparedFederationMeltChange::empty());
        }
    };

    if change_outputs.is_empty() {
        return Ok(PreparedFederationMeltChange::empty());
    }

    let fee_and_amounts =
        melt_shared::get_keyset_fee_and_amounts(&config.keysets(), &change_outputs);
    let mut amounts: Vec<Amount> = change_target.split(&fee_and_amounts)?;

    if change_outputs.len() < amounts.len() {
        tracing::debug!(
            "Providing federated change requires {} blinded messages, but only {} provided",
            amounts.len(),
            change_outputs.len()
        );
        amounts.sort_by(|a, b| b.cmp(a));
    }

    let mut blinded_messages_to_sign = Vec::with_capacity(amounts.len());
    for (amount, mut blinded_message) in amounts.iter().zip(change_outputs.iter().cloned()) {
        blinded_message.amount = *amount;
        blinded_messages_to_sign.push(blinded_message);
    }

    let share_set = config.sign_accepted_outputs(
        &signature_share_provenance.entry,
        &blinded_messages_to_sign,
        "melt",
    )?;
    let signature_share_records = FederationSignatureShareRecord::from_accepted_journal_entry(
        &share_set,
        &signature_share_provenance.entry,
    )?;
    let change_sigs = super::federation_share_signatures(share_set);
    let blinded_secrets = blinded_messages_to_sign
        .iter()
        .map(|bm| bm.blinded_secret)
        .collect();

    Ok(PreparedFederationMeltChange {
        change_sigs: Some(change_sigs),
        signature_share_records,
        blinded_secrets,
    })
}

/// Signs federated melt change and stores the shares and signatures in `tx`.
///
/// Federated change shares are computed locally from the accepted journal
/// entry, so no external call is made while the transaction is open.
pub(crate) async fn add_federation_melt_change(
    tx: &mut DynMintTransaction,
    config: &FederationRuntimeConfig,
    quote_id: &QuoteId,
    federation_operation_id: FederationOperationId,
    signature_share_provenance: FederationSignatureShareProvenance,
    change: FederationMeltChange,
) -> Result<Option<Vec<BlindSignature>>, Error> {
    let prepared_change = prepare_federation_melt_change(
        config,
        quote_id,
        federation_operation_id,
        signature_share_provenance,
        change,
    )?;

    if !prepared_change.signature_share_records.is_empty() {
        tx.add_federation_signature_shares(&prepared_change.signature_share_records)
            .await?;
    }

    if let Some(change_sigs) = prepared_change.change_sigs.as_ref() {
        tx.add_blind_signatures(
            &prepared_change.blinded_secrets,
            change_sigs,
            Some(quote_id.clone()),
        )
        .await?;
    }

    Ok(prepared_change.change_sigs)
}

/// Finalizes a paid federated melt in one database transaction.
///
/// Begins a transaction, runs [`finalize_federation_melt_in_transaction`],
/// commits, and only then publishes. Every federated finalization caller uses
/// this function or the in-transaction function directly, so the quote, the
/// inputs, the change shares, the completed operation and the saga cleanup
/// either all commit or none do.
///
/// # Returns
///
/// The change signatures, if any. When an earlier run already finalized the
/// melt, the stored change signatures are returned.
#[allow(clippy::too_many_arguments)]
pub async fn finalize_federation_melt_quote(
    mint: &Mint,
    db: &DynMintDatabase,
    pubsub: &PubSubManager,
    quote: &MeltQuote,
    total_spent: Amount<CurrencyUnit>,
    payment_proof: Option<String>,
    payment_lookup_id: &cdk_common::payment::PaymentIdentifier,
    operation_id: Option<uuid::Uuid>,
    federation_operation_id: FederationOperationId,
) -> Result<Option<Vec<BlindSignature>>, Error> {
    // Load the config before the transaction opens: rebuilding it reads the
    // database, which must not happen while this transaction holds the
    // connection.
    let config = mint
        .effective_federation_config()
        .await?
        .ok_or(Error::Internal)?;

    let mut tx = db.begin_transaction().await?;
    let outcome = finalize_federation_melt_in_transaction(
        &mut tx,
        &config,
        quote,
        total_spent,
        payment_proof,
        payment_lookup_id,
        operation_id,
        federation_operation_id,
    )
    .await;
    let finalization = match outcome {
        Ok(finalization) => finalization,
        Err(err) => {
            tx.rollback().await?;
            return Err(err);
        }
    };
    tx.commit().await?;

    if finalization.is_already_completed() {
        let sigs = db.get_blind_signatures_for_quote(&quote.id).await?;
        return Ok(if sigs.is_empty() { None } else { Some(sigs) });
    }

    let change_sigs = finalization.change_signatures().map(<[_]>::to_vec);
    finalization.publish(pubsub);
    Ok(change_sigs)
}

/// What a federated melt finalization publishes after its transaction commits.
///
/// Returned by [`finalize_federation_melt_in_transaction`]. It carries the
/// proof Ys this finalization moved to `Spent`, the paid quote, its payment
/// proof and the change signatures.
#[derive(Debug)]
#[must_use = "a federated melt finalization must be published after the transaction commits"]
pub(crate) struct FederationMeltFinalization {
    spent_ys: Vec<PublicKey>,
    /// `None` when an earlier run already completed the finalization.
    finalized: Option<FinalizedFederationMelt>,
}

#[derive(Debug)]
struct FinalizedFederationMelt {
    quote: MeltQuote,
    payment_proof: Option<String>,
    change_sigs: Option<Vec<BlindSignature>>,
    #[cfg(feature = "prometheus")]
    confirmed_total_spent: Option<Amount<CurrencyUnit>>,
}

impl FederationMeltFinalization {
    fn already_completed() -> Self {
        Self {
            spent_ys: Vec::new(),
            finalized: None,
        }
    }

    /// Whether an earlier run had already finalized the melt.
    pub(crate) fn is_already_completed(&self) -> bool {
        self.finalized.is_none()
    }

    /// Change signatures created by this finalization.
    pub(crate) fn change_signatures(&self) -> Option<&[BlindSignature]> {
        self.finalized
            .as_ref()
            .and_then(|finalized| finalized.change_sigs.as_deref())
    }

    /// Convert into notifications that can be merged with other melt changes.
    pub(crate) fn into_notifications(self) -> MeltNotifications {
        let mut notifications = MeltNotifications::default();
        notifications
            .proof_states
            .extend(self.spent_ys.into_iter().map(|y| (y, State::Spent)));
        if let Some(finalized) = self.finalized {
            #[cfg(feature = "prometheus")]
            if let Some(total_spent) = finalized.confirmed_total_spent {
                notifications
                    .confirmed_payments
                    .push((finalized.quote.clone(), total_spent));
            }
            notifications
                .quote_statuses
                .push(melt_shared::MeltQuoteStatusNotification {
                    quote: finalized.quote,
                    payment_proof: finalized.payment_proof,
                    change: finalized.change_sigs,
                    state: MeltQuoteState::Paid,
                });
        }
        notifications
    }

    /// Publish the spent proofs and the paid quote. Call only after commit.
    pub(crate) fn publish(self, pubsub: &PubSubManager) {
        self.into_notifications().publish(pubsub);
    }
}

/// Finalizes a paid federated melt inside a caller-supplied transaction.
///
/// This is the single federated finalization implementation. Within `tx` it:
/// 1. Locks the quote and loads the melt request
/// 2. Validates amounts like [`finalize_melt_core`]
/// 3. Sets the quote `Paid` and spends the inputs
/// 4. Computes the local change shares and stores shares and signatures
/// 5. Records the completed operation with its fee breakdown
/// 6. Deletes the melt request and the saga
///
/// It never commits, rolls back or publishes. The caller commits and then
/// publishes the returned [`FederationMeltFinalization`]. If the caller rolls
/// back, nothing of the finalization remains.
///
/// Idempotent branches: a quote already `Paid` with the same settlement
/// continues with change and cleanup, and a missing melt request or missing
/// inputs mean an earlier run completed, which only deletes the saga.
///
/// `config` must be loaded before `tx` was opened.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn finalize_federation_melt_in_transaction(
    tx: &mut DynMintTransaction,
    config: &FederationRuntimeConfig,
    quote: &MeltQuote,
    total_spent: Amount<CurrencyUnit>,
    payment_proof: Option<String>,
    payment_lookup_id: &cdk_common::payment::PaymentIdentifier,
    operation_id: Option<uuid::Uuid>,
    federation_operation_id: FederationOperationId,
) -> Result<FederationMeltFinalization, Error> {
    tracing::debug!("Finalizing federated melt quote {}", quote.id);

    let total_spent = total_spent_for_quote_unit(&total_spent, &quote.unit)?;

    let settlement_matches = |stored_quote: &MeltQuote| {
        stored_quote.request_lookup_id.as_ref() == Some(payment_lookup_id)
            && stored_quote.payment_proof == payment_proof
    };

    let locked_quote = melt_shared::load_melt_quotes_exclusively(tx, &quote.id).await?;

    let Some(melt_request_info) = tx.get_melt_request_and_blinded_messages(&quote.id).await? else {
        if locked_quote.state == MeltQuoteState::Paid && !settlement_matches(&locked_quote) {
            return Err(Error::PaidQuote);
        }

        tracing::warn!(
            "No melt request found for quote {} - may have been completed already",
            quote.id
        );
        // Melt request already cleaned up (completed in a prior run). Delete
        // the saga if present so recovery doesn't retry.
        if let Some(op_id) = operation_id {
            tx.delete_saga(&op_id).await?;
            tx.delete_federation_saga_link(&op_id).await?;
        }
        return Ok(FederationMeltFinalization::already_completed());
    };

    let input_ys = tx.get_proof_ys_by_quote_id(&quote.id).await?;
    if input_ys.is_empty() {
        tracing::warn!(
            "No input proofs found for quote {} - may have been completed already",
            quote.id
        );
        if let Some(op_id) = operation_id {
            tx.delete_saga(&op_id).await?;
            tx.delete_federation_saga_link(&op_id).await?;
        }
        return Ok(FederationMeltFinalization::already_completed());
    }

    #[cfg(feature = "prometheus")]
    let should_record_payment_metrics = locked_quote.state != MeltQuoteState::Paid;

    // A quote already Paid with the same settlement only needs its remaining
    // Pending inputs spent before change and cleanup.
    let (proofs, finalized_quote, spent_ys) = if locked_quote.state == MeltQuoteState::Paid {
        let locked_quote = locked_quote.inner();
        if !settlement_matches(&locked_quote) {
            return Err(Error::PaidQuote);
        }

        tracing::info!(
            "Melt quote {} already Paid, skipping to change/cleanup",
            quote.id
        );
        let mut proofs_with_state = tx.get_proofs(&input_ys).await?;
        let spend_pending = proofs_with_state.state == State::Pending;
        if spend_pending {
            Mint::update_proofs_state(tx, &mut proofs_with_state, State::Spent).await?;
        }
        let spent_ys = if spend_pending {
            input_ys.clone()
        } else {
            Vec::new()
        };
        (proofs_with_state.to_vec(), locked_quote, spent_ys)
    } else {
        let (proofs, finalized_quote) = melt_shared::finalize_melt_core_in_transaction(
            tx,
            locked_quote,
            &input_ys,
            melt_request_info.inputs_amount.clone(),
            melt_request_info.inputs_fee.clone(),
            total_spent.clone(),
            payment_proof.clone(),
            payment_lookup_id,
        )
        .await?;
        (proofs, finalized_quote, input_ys.clone())
    };

    let fee_breakdown = match operation_id {
        Some(_) => Some(crate::mint::verification::calculate_proofs_fee(
            &config.keysets(),
            &proofs,
        )?),
        None => None,
    };

    let signature_share_provenance =
        federation_signature_share_provenance_in_transaction(tx, federation_operation_id).await?;
    let change_sigs = add_federation_melt_change(
        tx,
        config,
        &finalized_quote.id,
        federation_operation_id,
        signature_share_provenance,
        FederationMeltChange {
            inputs_amount: melt_request_info.inputs_amount.clone(),
            total_spent: total_spent.clone(),
            inputs_fee: melt_request_info.inputs_fee.clone(),
            outputs: melt_request_info.change_outputs.clone(),
        },
    )
    .await?;

    tx.delete_melt_request(&finalized_quote.id).await?;

    if let (Some(op_id), Some(fee_breakdown)) = (operation_id, fee_breakdown.as_ref()) {
        let change_amount = match change_sigs.as_ref() {
            Some(sigs) => Amount::try_sum(sigs.iter().map(|sig| sig.amount))?,
            None => Amount::ZERO,
        };

        // An accepted federation operation provides order but no wall-clock
        // time, so completion time is recorded as unknown (zero).
        let mut operation = mint_types::Operation::new(
            op_id,
            mint_types::OperationKind::Melt,
            Amount::ZERO,
            melt_request_info.inputs_amount.clone().into(),
            fee_breakdown.total,
            Some(0),
            Some(finalized_quote.payment_method.clone()),
        );
        operation.add_change(change_amount);

        let payment_fee = total_spent.checked_sub(&finalized_quote.amount())?;
        operation.set_payment_details(finalized_quote.amount().into(), payment_fee.into());

        tx.add_completed_operation(&operation, &fee_breakdown.per_keyset)
            .await?;
    }

    if let Some(op_id) = operation_id {
        tx.delete_saga(&op_id).await?;
        tx.delete_federation_saga_link(&op_id).await?;
    }

    #[cfg(test)]
    if crate::test_helpers::mint::should_fail_for("FEDERATION_MELT_FINALIZE_BEFORE_COMMIT") {
        return Err(Error::Internal);
    }

    tracing::debug!(
        quote_id = %finalized_quote.id,
        saga_id = ?operation_id,
        payment_lookup_id = %payment_lookup_id,
        quote_amount = %finalized_quote.amount(),
        fee_reserve = %finalized_quote.fee_reserve(),
        input_fee = %melt_request_info.inputs_fee,
        inputs_amount = %melt_request_info.inputs_amount,
        total_spent = %total_spent,
        proof_count = input_ys.len(),
        requested_change_output_count = melt_request_info.change_outputs.len(),
        change_signature_count = change_sigs.as_ref().map_or(0, Vec::len),
        "federated melt finalization staged; it takes effect when the transaction commits",
    );

    Ok(FederationMeltFinalization {
        spent_ys,
        finalized: Some(FinalizedFederationMelt {
            quote: finalized_quote,
            payment_proof,
            change_sigs,
            #[cfg(feature = "prometheus")]
            confirmed_total_spent: should_record_payment_metrics.then_some(total_spent),
        }),
    })
}

#[allow(clippy::too_many_arguments)]
async fn settle_federation_internal_melt_in_transaction(
    tx: &mut DynMintTransaction,
    config: &FederationRuntimeConfig,
    mut locked_quote: Acquired<MeltQuote>,
    mut mint_quote: Acquired<crate::mint::MintQuote>,
    mut proofs: Acquired<mint_types::ProofsWithState>,
    input_ys: Vec<PublicKey>,
    inputs_amount: Amount<CurrencyUnit>,
    inputs_fee: Amount<CurrencyUnit>,
    change_outputs: Vec<BlindedMessage>,
    operation_id: uuid::Uuid,
    federation_operation_id: FederationOperationId,
    entry: Option<&FederationJournalEntry>,
    delete_saga: bool,
) -> Result<FederationMeltExecutionOutcome, Error> {
    if (mint_quote.state() == MintQuoteState::Issued || mint_quote.state() == MintQuoteState::Paid)
        && mint_quote.payment_method
            == crate::mint::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Bolt11)
    {
        return Err(Error::RequestAlreadyPaid);
    }

    if matches!(
        locked_quote.options,
        Some(cdk_common::MeltOptions::Mpp { .. })
    ) {
        return Err(Error::InternalMultiPartMeltQuote);
    }

    if let Some(ref amount) = mint_quote.amount {
        if amount > &inputs_amount {
            return Err(Error::InsufficientFunds);
        }
    }

    if locked_quote.state == MeltQuoteState::Paid {
        return Err(Error::PaidQuote);
    }

    let net_inputs = inputs_amount.checked_sub(&inputs_fee)?;
    let total_spent = locked_quote.amount().convert_to(net_inputs.unit())?;
    if mint_quote.payment_method
        == crate::mint::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Bolt11)
    {
        if let Some(ref expected_amount) = mint_quote.amount {
            let expected_amount = expected_amount.convert_to(net_inputs.unit())?;
            if total_spent != expected_amount {
                return Err(Error::IncorrectQuoteAmount);
            }
        }
    }
    if net_inputs < total_spent {
        tracing::error!(
            "Over paid internal melt quote {}: net_inputs ({}) < total_spent ({}).",
            locked_quote.id,
            net_inputs.display_with_unit(),
            total_spent.display_with_unit(),
        );
    }

    let signature_share_provenance = match entry {
        Some(entry) => FederationSignatureShareProvenance::new(entry.clone()),
        None => {
            federation_signature_share_provenance_in_transaction(tx, federation_operation_id)
                .await?
        }
    };
    let prepared_change = prepare_federation_melt_change(
        config,
        &locked_quote.id,
        federation_operation_id,
        signature_share_provenance,
        FederationMeltChange {
            inputs_amount: inputs_amount.clone(),
            total_spent: locked_quote.amount(),
            inputs_fee,
            outputs: change_outputs,
        },
    )?;

    let payment_lookup_id = locked_quote.request_lookup_id.clone().unwrap_or_else(|| {
        cdk_common::payment::PaymentIdentifier::CustomId(locked_quote.id.to_string())
    });

    // The accepted operation orders this payment but carries no wall-clock
    // evidence. Zero records an unknown time without confusing journal order
    // with a Unix timestamp.
    mint_quote.add_payment(total_spent.clone(), locked_quote.id.to_string(), Some(0))?;
    tx.update_mint_quote(&mut mint_quote)
        .await
        .map_err(|err| match err {
            database::Error::Duplicate => Error::DuplicatePaymentId,
            other => Error::from(other),
        })?;

    tx.update_melt_quote_state(&mut locked_quote, MeltQuoteState::Paid, None)
        .await?;
    locked_quote.state = MeltQuoteState::Paid;

    if locked_quote.request_lookup_id.as_ref() != Some(&payment_lookup_id) {
        tx.update_melt_quote_request_lookup_id(&mut locked_quote, &payment_lookup_id)
            .await?;
    }

    Mint::update_proofs_state(tx, &mut proofs, State::Spent).await?;

    if !prepared_change.signature_share_records.is_empty() {
        tx.add_federation_signature_shares(&prepared_change.signature_share_records)
            .await?;
    }

    if let Some(change_sigs) = prepared_change.change_sigs.as_ref() {
        tx.add_blind_signatures(
            &prepared_change.blinded_secrets,
            change_sigs,
            Some(locked_quote.id.clone()),
        )
        .await?;
    }

    let fee_breakdown =
        crate::mint::verification::calculate_proofs_fee(&config.keysets(), &proofs)?;
    let change_amount = match prepared_change.change_sigs.as_ref() {
        Some(sigs) => Amount::try_sum(sigs.iter().map(|sig| sig.amount))?,
        None => Amount::default(),
    };

    tx.delete_melt_request(&locked_quote.id).await?;

    // Consensus orders completion but does not attest its wall-clock time.
    let mut operation = mint_types::Operation::new(
        operation_id,
        mint_types::OperationKind::Melt,
        Amount::ZERO,
        inputs_amount.into(),
        fee_breakdown.total,
        Some(0),
        Some(locked_quote.payment_method.clone()),
    );
    operation.add_change(change_amount);
    operation.set_payment_details(locked_quote.amount().into(), Amount::ZERO);
    tx.add_completed_operation(&operation, &fee_breakdown.per_keyset)
        .await?;

    if delete_saga {
        tx.delete_saga(&operation_id).await?;
        tx.delete_federation_saga_link(&operation_id).await?;
    }

    let paid_mint_quote = mint_quote.inner();
    let paid_melt_quote = locked_quote.inner();

    let mut notifications = MeltNotifications::default();
    for pk in input_ys {
        notifications.proof_states.push((pk, State::Spent));
    }
    let mint_amount_paid = paid_mint_quote.amount_paid();
    notifications
        .mint_quote_payments
        .push((paid_mint_quote, mint_amount_paid));
    notifications
        .quote_statuses
        .push(melt_shared::MeltQuoteStatusNotification {
            quote: paid_melt_quote.clone(),
            payment_proof: None,
            change: prepared_change.change_sigs.clone(),
            state: MeltQuoteState::Paid,
        });
    #[cfg(feature = "prometheus")]
    notifications
        .confirmed_payments
        .push((paid_melt_quote.clone(), total_spent));

    Ok(FederationMeltExecutionOutcome {
        response: paid_melt_quote.into_response(prepared_change.change_sigs),
        notifications,
        signature_share_records: prepared_change.signature_share_records,
    })
}

/// Execute a consensus-accepted federated melt inside a single database transaction.
///
/// Setup (quote transition to `Pending`, proof/output insertion) and either
/// internal settlement (`Paid` + mint quote credit + change signatures) or
/// external-payment setup (`melt_request` + `Saga`) happen atomically in `tx`
/// with no intermediate commit boundary.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_federation_melt_in_transaction(
    tx: &mut DynMintTransaction,
    config: &FederationRuntimeConfig,
    melt_request: &cdk_common::nuts::MeltRequest<QuoteId>,
    verification: crate::mint::verification::Verification,
    federation_operation_id: FederationOperationId,
    completed_melt_owned: bool,
    entry: Option<&FederationJournalEntry>,
) -> Result<FederationMeltExecutionOutcome, Error> {
    use cdk_common::nut00::ProofsMethods;

    let crate::mint::verification::Verification {
        amount: input_amount,
    } = verification;
    let input_unit = Some(input_amount.unit().clone());
    let operation_id = super::federation_operation_uuid(federation_operation_id);
    let input_ys = melt_request.inputs().ys()?;

    let mut quote = melt_shared::load_melt_quotes_exclusively(tx, melt_request.quote()).await?;

    match quote.state {
        MeltQuoteState::Unknown => {
            tracing::warn!(
                "Federated melt quote {} has unexpected durable Unknown state",
                quote.id
            );
            return Err(Error::UnknownPaymentState);
        }
        MeltQuoteState::Paid => {
            let stored_input_ys = tx.get_proof_ys_by_quote_id(&quote.id).await?;
            let stored_input_set = stored_input_ys
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>();
            let request_input_set = input_ys
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>();
            if stored_input_ys.len() != input_ys.len() || stored_input_set != request_input_set {
                return Err(Error::RequestAlreadyPaid);
            }

            let mut notifications = MeltNotifications::default();
            if let Some(saga) = tx.get_melt_saga_by_quote_id(&quote.id).await? {
                if tx
                    .get_federation_saga_operation_id(&saga.operation_id)
                    .await?
                    != Some(federation_operation_id)
                {
                    return Err(Error::RequestAlreadyPaid);
                }
                notifications.extend(
                    Mint::resume_paid_federation_melt_finalization_in_transaction(
                        tx,
                        config,
                        &mut quote,
                        &saga,
                        federation_operation_id,
                    )
                    .await?,
                );
            } else if !completed_melt_owned {
                return Err(Error::RequestAlreadyPaid);
            }
            return Ok(FederationMeltExecutionOutcome {
                response: quote.inner().into_response(None),
                notifications,
                signature_share_records: Vec::new(),
            });
        }
        MeltQuoteState::Pending => {
            let saga = tx.get_melt_saga_by_quote_id(&quote.id).await?;
            let linked_op_id = match saga.as_ref() {
                Some(saga) => {
                    tx.get_federation_saga_operation_id(&saga.operation_id)
                        .await?
                }
                None => None,
            };
            if linked_op_id != Some(federation_operation_id) {
                return Err(Error::PendingQuote);
            }

            // If a pre-existing Pending saga targets a local mint quote of the
            // same unit (e.g. recovery from an earlier multi-tx crash), finish
            // internal settlement atomically inside this transaction rather
            // than silently leaving the quote Pending.
            let request_str = quote.request.to_string();
            if let Some(mint_quote) = tx
                .get_mint_quote_by_request(&request_str)
                .await?
                .filter(|mq| mq.unit == quote.unit)
            {
                let melt_request_info = tx
                    .get_melt_request_and_blinded_messages(&quote.id)
                    .await?
                    .ok_or(Error::Internal)?;
                let stored_input_ys = tx.get_proof_ys_by_quote_id(&quote.id).await?;
                if stored_input_ys.is_empty() {
                    return Err(Error::Internal);
                }
                let proofs = tx.get_proofs(&stored_input_ys).await?;
                return settle_federation_internal_melt_in_transaction(
                    tx,
                    config,
                    quote,
                    mint_quote,
                    proofs,
                    stored_input_ys,
                    melt_request_info.inputs_amount,
                    melt_request_info.inputs_fee,
                    melt_request_info.change_outputs,
                    operation_id,
                    federation_operation_id,
                    entry,
                    true,
                )
                .await;
            }

            return Ok(FederationMeltExecutionOutcome {
                response: quote.inner().into_response(None),
                notifications: MeltNotifications::default(),
                signature_share_records: Vec::new(),
            });
        }
        MeltQuoteState::Unpaid | MeltQuoteState::Failed => {}
    }

    let fee_breakdown =
        crate::mint::verification::calculate_proofs_fee(&config.keysets(), melt_request.inputs())?;
    let setup_operation = mint_types::Operation::new(
        operation_id,
        mint_types::OperationKind::Melt,
        Amount::ZERO,
        input_amount.clone().into(),
        fee_breakdown.total,
        None,
        Some(quote.payment_method.clone()),
    );

    let mut proofs = tx
        .add_proofs(
            melt_request.inputs().clone(),
            Some(melt_request.quote_id().to_owned()),
            &setup_operation,
        )
        .await
        .map_err(|err| match err {
            database::Error::Duplicate => Error::TokenPending,
            database::Error::AttemptUpdateSpentProof => Error::TokenAlreadySpent,
            other => Error::Database(other),
        })?;

    if input_unit != Some(quote.unit.clone()) {
        return Err(Error::UnitMismatch);
    }

    if quote.payment_method
        == crate::mint::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Onchain)
    {
        let Some(fee_index) = melt_request.selected_fee_index() else {
            tracing::warn!(
                quote_id = %quote.id,
                "onchain melt rejected: request is missing selected fee_index",
            );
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
            return Err(err);
        }
    }

    let inputs_fee = fee_breakdown.total.with_unit(quote.unit.clone());
    let fee_reserve = quote.fee_reserve();
    let required_total = quote
        .amount()
        .checked_add(&fee_reserve)?
        .checked_add(&inputs_fee)?;
    if input_amount < required_total {
        tracing::info!(
            "Melt request unbalanced: inputs {}, amount {}, fee_reserve {}, input_fee {}, required {}",
            input_amount,
            quote.amount(),
            fee_reserve,
            inputs_fee,
            required_total
        );
        return Err(Error::TransactionUnbalanced(
            input_amount.to_u64(),
            quote.amount().value(),
            inputs_fee.checked_add(&fee_reserve)?.value(),
        ));
    }

    tx.update_melt_quote_state(&mut quote, MeltQuoteState::Pending, None)
        .await?;

    let change_outputs = melt_request.outputs().clone().unwrap_or_default();
    tx.add_blinded_messages(
        Some(melt_request.quote_id()),
        &change_outputs,
        &setup_operation,
    )
    .await
    .map_err(|err| match err {
        database::Error::Duplicate => Error::BlindedMessageAlreadySigned,
        other => Error::Database(other),
    })?;

    let inputs_amount = melt_request.inputs_amount()?.with_unit(quote.unit.clone());
    let request_str = quote.request.to_string();
    if let Some(mint_quote) = tx
        .get_mint_quote_by_request(&request_str)
        .await?
        .filter(|mq| mq.unit == quote.unit)
    {
        return settle_federation_internal_melt_in_transaction(
            tx,
            config,
            quote,
            mint_quote,
            proofs,
            input_ys,
            inputs_amount,
            inputs_fee,
            change_outputs,
            operation_id,
            federation_operation_id,
            entry,
            false,
        )
        .await;
    }

    Mint::update_proofs_state(tx, &mut proofs, State::Pending).await?;
    tx.add_melt_request(melt_request.quote_id(), inputs_amount, inputs_fee)
        .await?;

    let saga = mint_types::Saga::new_melt(
        operation_id,
        mint_types::MeltSagaState::SetupComplete,
        quote.id.to_string(),
    );
    tx.add_saga(&saga).await?;
    tx.set_federation_saga_link(&saga.operation_id, &federation_operation_id)
        .await?;

    let pending_quote = quote.inner();
    let mut notifications = MeltNotifications::default();
    for pk in input_ys {
        notifications.proof_states.push((pk, State::Pending));
    }
    notifications
        .quote_statuses
        .push(melt_shared::MeltQuoteStatusNotification {
            quote: pending_quote.clone(),
            payment_proof: None,
            change: None,
            state: MeltQuoteState::Pending,
        });

    Ok(FederationMeltExecutionOutcome {
        response: pending_quote.into_response(None),
        notifications,
        signature_share_records: Vec::new(),
    })
}

/// Apply an authoritative observation already finalized by federation quorum
/// inside the caller's transaction.
///
/// Non-actor members may still have `SetupComplete` because they never
/// dispatch. Every branch takes the same decision as the standalone outcome
/// processor, but writes only through `tx` and never commits. The caller
/// commits and then publishes the returned notifications.
///
/// Unlike the standalone processor, an error while checking for internal
/// settlement is returned: the shared transaction cannot continue after a
/// failed statement, so the caller rolls back and replay retries.
pub(crate) async fn process_federation_melt_saga_outcome_in_transaction(
    tx: &mut DynMintTransaction,
    config: &FederationRuntimeConfig,
    saga: &Saga,
    quote: &mut MeltQuote,
    payment_response: &MakePaymentResponse,
) -> Result<MeltNotifications, Error> {
    match payment_response.status {
        MeltQuoteState::Paid => {
            finalize_paid_federation_melt_outcome_in_transaction(
                tx,
                config,
                saga,
                quote,
                payment_response,
            )
            .await
        }
        MeltQuoteState::Unpaid | MeltQuoteState::Failed => {
            if let Some(internal_response) =
                Mint::internal_melt_settlement_response_tx(tx, quote).await?
            {
                return finalize_paid_federation_melt_outcome_in_transaction(
                    tx,
                    config,
                    saga,
                    quote,
                    &internal_response,
                )
                .await;
            }

            crate::mint::saga_recovery::persist_permanent_payment_failure_in_transaction(
                tx,
                saga,
                quote,
                payment_response,
                true,
            )
            .await?;

            recover_recorded_payment_failure_in_transaction(tx, saga, quote).await
        }
        MeltQuoteState::Pending => {
            crate::mint::saga_recovery::persist_payment_lookup_id_in_transaction(
                tx,
                saga,
                quote,
                payment_response,
            )
            .await?;
            tracing::trace!(
                "Melt quote {} (saga {}) payment remains Pending",
                quote.id,
                saga.operation_id
            );
            Ok(MeltNotifications::default())
        }
        MeltQuoteState::Unknown => {
            tracing::trace!(
                quote_id = %quote.id,
                saga_id = %saga.operation_id,
                payment_lookup_id = %payment_response.payment_lookup_id,
                "payment status is unknown; quote and proofs remain pending because payment failure is not authoritative",
            );
            Ok(MeltNotifications::default())
        }
    }
}

/// Compensate a melt inside `tx` only when a durable authoritative failure
/// was recorded.
///
/// Returns the rollback notifications to publish after the caller commits.
async fn recover_recorded_payment_failure_in_transaction(
    tx: &mut DynMintTransaction,
    stale_saga: &Saga,
    quote: &mut MeltQuote,
) -> Result<MeltNotifications, Error> {
    let Some(saga) = tx.get_melt_saga_by_quote_id(&quote.id).await? else {
        *quote = tx
            .get_melt_quote(&quote.id)
            .await?
            .ok_or(Error::UnknownQuote)?
            .inner();
        return Ok(MeltNotifications::default());
    };

    if saga.operation_id != stale_saga.operation_id
        || saga.state != SagaStateEnum::Melt(MeltSagaState::PaymentFailed)
    {
        tracing::warn!(
            "Ignoring negative payment observation for melt quote {} because saga {} is {}",
            quote.id,
            saga.operation_id,
            saga.state.state()
        );
        return Ok(MeltNotifications::default());
    }

    let input_ys = tx.get_proof_ys_by_operation_id(&saga.operation_id).await?;
    let blinded_secrets = tx
        .get_blinded_secrets_by_operation_id(&saga.operation_id)
        .await?;
    let rollback = melt_shared::rollback_melt_quote_in_transaction(
        tx,
        &quote.id,
        &input_ys,
        &blinded_secrets,
        &saga.operation_id,
        Some(MeltSagaState::PaymentFailed),
    )
    .await;

    match rollback {
        Ok(notifications) => {
            tx.delete_federation_saga_link(&saga.operation_id).await?;
            *quote = tx
                .get_melt_quote(&quote.id)
                .await?
                .ok_or(Error::UnknownQuote)?
                .inner();
            Ok(notifications.unwrap_or_default())
        }
        Err(Error::UnknownPaymentState) => {
            // The refusal happens before any write, so the transaction
            // remains usable.
            tracing::info!(
                "Rollback refused for melt quote {}; finalization owns terminality (saga {})",
                quote.id,
                saga.operation_id
            );
            Ok(MeltNotifications::default())
        }
        Err(err) => Err(err),
    }
}

/// Finalize a paid federated melt outcome inside `tx`.
///
/// The standalone path persists a `Finalizing` handoff in its own transaction
/// before finalizing. Here the handoff and the finalization would commit
/// together, and the finalization deletes the saga, so no handoff is written.
pub(crate) async fn finalize_paid_federation_melt_outcome_in_transaction(
    tx: &mut DynMintTransaction,
    config: &FederationRuntimeConfig,
    saga: &Saga,
    quote: &mut MeltQuote,
    payment_response: &MakePaymentResponse,
) -> Result<MeltNotifications, Error> {
    tracing::info!(
        "Finalizing paid melt quote {} (saga {})",
        quote.id,
        saga.operation_id
    );

    let total_spent =
        melt_shared::total_spent_for_quote_unit(&payment_response.total_spent, &quote.unit)
            .map_err(|e| {
                tracing::error!(
                    "Failed to convert recovered total_spent for quote {}: {:?}",
                    quote.id,
                    e
                );
                Error::UnitMismatch
            })?;

    // The saga row is the recovery record for this melt. If it is already
    // gone, either finalization completed earlier (idempotent re-delivery of a
    // paid outcome) or a concurrent path removed the record; only the former
    // may succeed silently.
    if tx.get_saga_for_update(&saga.operation_id).await?.is_none() {
        return match tx.get_melt_quote(&quote.id).await? {
            Some(current) if current.state == MeltQuoteState::Paid => {
                tracing::info!(
                    "Melt quote {} already finalized; ignoring paid outcome for missing saga {}",
                    quote.id,
                    saga.operation_id
                );
                *quote = current.inner();
                Ok(MeltNotifications::default())
            }
            _ => {
                tracing::error!(
                    "Paid outcome for melt quote {} but saga {} is missing and quote is not Paid",
                    quote.id,
                    saga.operation_id
                );
                Err(Error::Internal)
            }
        };
    }

    let federation_operation_id = tx
        .get_federation_saga_operation_id(&saga.operation_id)
        .await?
        .ok_or(FederationError::OperationStateInvalid {
            reason:
                "federation melt payment evidence found a melt saga without a federation operation",
        })?;

    let finalization = finalize_federation_melt_in_transaction(
        tx,
        config,
        quote,
        total_spent,
        payment_response.payment_proof.clone(),
        &payment_response.payment_lookup_id,
        Some(saga.operation_id),
        federation_operation_id,
    )
    .await?;

    // Reflect the finalized state in the caller's in-memory copy so responses
    // built from it are accurate.
    quote.state = MeltQuoteState::Paid;
    quote.payment_proof = payment_response.payment_proof.clone();
    quote.request_lookup_id = Some(payment_response.payment_lookup_id.clone());

    Ok(finalization.into_notifications())
}

impl Mint {
    pub(crate) async fn attempt_federation_external_melt_payment(
        &self,
        quote: MeltQuote,
        saga: Saga,
    ) -> Result<Option<cdk_common::payment::MakePaymentResponse>, Error> {
        let federation_operation_id = self
            .localstore
            .get_federation_saga_operation_id(&saga.operation_id)
            .await?
            .ok_or(Error::Internal)?;
        crate::mint::melt::melt_saga::MeltSaga::resume_federation_external_payment(
            Arc::new(self.clone()),
            self.localstore.clone(),
            Arc::clone(&self.pubsub_manager),
            quote,
            saga,
            federation_operation_id,
        )?
        .attempt_external_payment_for_federation_observation()
        .await
    }

    /// Prepare a canonical melt quote without persisting proposer-local state.
    #[instrument(skip_all)]
    pub async fn prepare_melt_quote(
        &self,
        melt_quote_request: MeltQuoteRequest,
    ) -> Result<
        (
            MeltQuoteCreateResponse<QuoteId>,
            FederationMeltQuoteMetadata,
        ),
        Error,
    > {
        let quote = self.build_melt_quote(&melt_quote_request, false).await?;
        Ok(federation_melt_quote_preparation(&quote))
    }

    async fn ensure_terminal_federation_melt_matches_request(
        localstore: &DynMintDatabase,
        quote_id: &QuoteId,
        melt_request: &MeltRequest<QuoteId>,
    ) -> Result<(), Error> {
        let stored_input_ys = localstore.get_proof_ys_by_quote_id(quote_id).await?;
        let request_input_ys = melt_request.inputs().ys()?;
        let stored_input_set = stored_input_ys.iter().copied().collect::<HashSet<_>>();
        let request_input_set = request_input_ys.iter().copied().collect::<HashSet<_>>();
        if stored_input_ys.len() != request_input_ys.len() || stored_input_set != request_input_set
        {
            return Err(Error::RequestAlreadyPaid);
        }

        let stored_change_blinded_secrets =
            localstore.get_blinded_secrets_for_quote(quote_id).await?;
        let request_change_outputs = melt_request.outputs().as_deref().unwrap_or(&[]);
        if request_change_outputs.len() < stored_change_blinded_secrets.len() {
            return Err(Error::RequestAlreadyPaid);
        }
        let request_change_blinded_secrets = request_change_outputs
            .iter()
            .take(stored_change_blinded_secrets.len())
            .map(|output| output.blinded_secret)
            .collect::<Vec<_>>();
        if stored_change_blinded_secrets != request_change_blinded_secrets {
            return Err(Error::RequestAlreadyPaid);
        }

        Ok(())
    }

    /// Finish a federated melt whose saga is `Finalizing`, inside `tx`.
    ///
    /// Validates that the saga belongs to `federation_operation_id` and
    /// finalizes from its recorded payment result. The caller commits and then
    /// publishes the returned notifications.
    pub(crate) async fn resume_paid_federation_melt_finalization_in_transaction(
        tx: &mut DynMintTransaction,
        config: &super::FederationRuntimeConfig,
        quote: &mut MeltQuote,
        saga: &cdk_common::mint::Saga,
        federation_operation_id: FederationOperationId,
    ) -> Result<MeltNotifications, Error> {
        if tx
            .get_federation_saga_operation_id(&saga.operation_id)
            .await?
            != Some(federation_operation_id)
        {
            return Err(Error::Internal);
        }
        if saga.operation_id != super::federation_operation_uuid(federation_operation_id) {
            return Err(Error::Internal);
        }
        if saga.state
            != cdk_common::mint::SagaStateEnum::Melt(cdk_common::mint::MeltSagaState::Finalizing)
        {
            return Err(Error::Internal);
        }
        let finalization_data = saga.finalization_data.clone().ok_or(Error::Internal)?;
        let payment_response = cdk_common::payment::MakePaymentResponse {
            payment_lookup_id: finalization_data.payment_lookup_id,
            payment_proof: finalization_data.payment_proof,
            status: MeltQuoteState::Paid,
            total_spent: finalization_data.total_spent,
        };

        finalize_paid_federation_melt_outcome_in_transaction(
            tx,
            config,
            saga,
            quote,
            &payment_response,
        )
        .await
    }

    pub(crate) async fn validate_federation_melt_request(
        &self,
        federation_config: &super::FederationRuntimeConfig,
        melt_request: &MeltRequest<QuoteId>,
        federation_operation_id: FederationOperationId,
        evaluation_time: u64,
    ) -> Result<verification::Verification, Error> {
        federation_config.validate_melt_change_outputs(melt_request)?;
        if let Some(outputs) = melt_request.outputs() {
            let outputs_count = outputs.len();
            if outputs_count > cdk_common::federation::FEDERATION_MAX_OUTPUTS {
                tracing::warn!(
                    "Federation melt request exceeds max outputs limit: {} > {}",
                    outputs_count,
                    cdk_common::federation::FEDERATION_MAX_OUTPUTS
                );
                return Err(Error::MaxOutputsExceeded {
                    actual: outputs_count,
                    max: cdk_common::federation::FEDERATION_MAX_OUTPUTS,
                });
            }
        }

        let verification = self
            .verify_federation_inputs_with_context(
                federation_operation_id,
                melt_request.inputs(),
                super::FederationProofVerificationContext::MeltApply,
            )
            .await?;

        if let Some(outputs) = melt_request.outputs() {
            if !outputs.is_empty() {
                let output_verification = crate::mint::verification::verify_outputs(
                    &federation_config.change_keysets(),
                    cdk_common::federation::FEDERATION_MAX_OUTPUTS,
                    outputs,
                )?;
                if verification.amount.unit() != output_verification.amount.unit() {
                    return Err(Error::UnitMismatch);
                }
            }
        }

        cdk_common::SpendingConditionVerification::verify_spending_conditions_at(
            melt_request,
            evaluation_time,
        )?;

        Ok(verification)
    }

    pub(crate) async fn check_terminal_paid_federation_melt_replay(
        &self,
        quote_id: &QuoteId,
        melt_request: &MeltRequest<QuoteId>,
    ) -> Result<bool, Error> {
        let Some(existing) = self.localstore.get_melt_quote(quote_id).await? else {
            return Ok(false);
        };
        if existing.state == MeltQuoteState::Paid {
            Self::ensure_terminal_federation_melt_matches_request(
                &self.localstore,
                quote_id,
                melt_request,
            )
            .await?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) async fn is_completed_federation_melt_operation(
        &self,
        federation_operation_id: FederationOperationId,
    ) -> Result<bool, Error> {
        let completed_operation_id = super::federation_operation_uuid(federation_operation_id);
        Ok(self
            .localstore
            .get_completed_operation(&completed_operation_id)
            .await?
            .is_some_and(|op| op.kind() == cdk_common::mint::OperationKind::Melt))
    }

    pub(crate) async fn verify_completed_federation_melt_operation(
        &self,
        federation_operation_id: FederationOperationId,
    ) -> Result<(), Error> {
        if !self
            .is_completed_federation_melt_operation(federation_operation_id)
            .await?
        {
            return Err(Error::Internal);
        }
        Ok(())
    }

    /// Process a federation melt after the exact request has been accepted by consensus.
    #[instrument(skip_all)]
    pub async fn melt_federation(
        &self,
        melt_request: &MeltRequest<QuoteId>,
        federation_operation_id: FederationOperationId,
    ) -> Result<MeltQuoteResponse<QuoteId>, Error> {
        let federation_config = self
            .effective_federation_config()
            .await?
            .ok_or(Error::Internal)?;
        let evaluation_time = match self
            .localstore
            .get_federation_journal_entry(
                cdk_common::database::mint::FederationJournalEntryKey::Operation(
                    federation_operation_id,
                ),
                None,
            )
            .await?
        {
            Some(entry) => match &entry.envelope.operation {
                cdk_common::federation::FederationOperation::Melt(operation) => {
                    operation.evaluation_time()
                }
                _ => 0,
            },
            None => 0,
        };
        let verification = self
            .validate_federation_melt_request(
                &federation_config,
                melt_request,
                federation_operation_id,
                evaluation_time,
            )
            .await?;
        let quote_id = melt_request.quote().clone();
        let was_already_paid = self
            .check_terminal_paid_federation_melt_replay(&quote_id, melt_request)
            .await?;
        let completed_melt_owned = self
            .is_completed_federation_melt_operation(federation_operation_id)
            .await?;

        let mut tx = self.localstore.begin_transaction().await?;
        let outcome = execute_federation_melt_in_transaction(
            &mut tx,
            &federation_config,
            melt_request,
            verification,
            federation_operation_id,
            completed_melt_owned,
            None,
        )
        .await;
        let execution = match outcome {
            Ok(execution) => {
                tx.commit().await?;
                execution
            }
            Err(err) => {
                tx.rollback().await?;
                return Err(err);
            }
        };

        execution.notifications.publish(&self.pubsub_manager);

        if was_already_paid {
            self.verify_completed_federation_melt_operation(federation_operation_id)
                .await?;
            let quote = self
                .localstore
                .get_melt_quote(&quote_id)
                .await?
                .ok_or(Error::UnknownQuote)?;
            let change = self
                .localstore
                .get_blind_signatures_for_quote(&quote_id)
                .await?;
            let change_opt = if change.is_empty() {
                None
            } else {
                Some(change)
            };
            return Ok(quote.into_response(change_opt));
        }

        if execution.response.state() == MeltQuoteState::Pending {
            let change = self
                .localstore
                .get_blind_signatures_for_quote(&quote_id)
                .await?;
            if !change.is_empty() {
                let quote = self
                    .localstore
                    .get_melt_quote(&quote_id)
                    .await?
                    .ok_or(Error::UnknownQuote)?;
                return Ok(quote.into_response(Some(change)));
            }
        }

        Ok(execution.response)
    }
}
