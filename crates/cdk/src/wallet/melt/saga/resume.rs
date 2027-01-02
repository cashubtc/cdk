//! Resume logic for melt sagas after crash recovery.
//!
//! This module handles resuming incomplete melt sagas that were interrupted
//! by a crash. It determines the payment status by querying the mint and
//! either completes the operation or compensates.

use cdk_common::wallet::{
    MeltOperationData, MeltSagaState, OperationData, ProofInfo, Transaction, TransactionDirection,
    TransactionId, TransactionStatus, WalletSaga, WalletSagaState,
};
use cdk_common::{Amount, BlindedMessage, MeltQuoteState};
use tracing::instrument;

use crate::nuts::State;
use crate::types::FinalizedMelt;
use crate::util::unix_time;
use crate::wallet::melt::saga::compensation::ReleaseMeltQuote;
use crate::wallet::melt::MeltQuoteStatusResponse;
use crate::wallet::recovery::{OutputRecoveryMode, OutputRecoveryResult};
use crate::wallet::saga::{CompensatingAction, RevertProofReservation};
use crate::wallet::util::escape_log_value;
use crate::{Error, Wallet};

impl Wallet {
    /// Resume an incomplete melt saga after crash recovery.
    ///
    /// Determines the payment status by querying the mint and either
    /// completes the operation or compensates.
    ///
    /// # Returns
    ///
    /// - `Ok(Some(FinalizedMelt))` - The melt was finalized or compensated
    /// - `Ok(None)` - The melt was skipped (still pending, mint unreachable)
    /// - `Err(e)` - An error occurred during recovery
    #[instrument(skip(self, saga))]
    pub(crate) async fn resume_melt_saga(
        &self,
        saga: &WalletSaga,
    ) -> Result<Option<FinalizedMelt>, Error> {
        // Callers enumerate sagas and then await while processing them. Always
        // reload this operation so a stale snapshot cannot compensate a saga
        // that another task has advanced or completed.
        let saga = match self.localstore.get_saga(&saga.id).await? {
            Some(saga) => saga,
            None => return Ok(None),
        };

        let state = match &saga.state {
            cdk_common::wallet::WalletSagaState::Melt(s) => s,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid saga state type for melt saga {}",
                    saga.id
                )))
            }
        };

        let data = match &saga.data {
            OperationData::Melt(d) => d,
            _ => {
                return Err(Error::Custom(format!(
                    "Invalid operation data type for melt saga {}",
                    saga.id
                )))
            }
        };

        match state {
            MeltSagaState::ProofsReserved => {
                // No melt was executed - safe to compensate
                // Return FinalizedMelt with Unpaid state so caller counts it as compensated
                tracing::info!(
                    "Melt saga {} in ProofsReserved state - compensating",
                    saga.id
                );
                if !self
                    .claim_and_compensate_melt(&saga.id, &[MeltSagaState::ProofsReserved])
                    .await?
                {
                    return Ok(None);
                }
                Ok(Some(FinalizedMelt::new(
                    data.quote_id.clone(),
                    MeltQuoteState::Unpaid,
                    None,
                    data.amount,
                    Amount::ZERO,
                    None,
                )))
            }
            MeltSagaState::Confirming => {
                tracing::info!(
                    "Melt saga {} in Confirming state - checking what the mint took",
                    saga.id
                );
                self.recover_confirming_melt(&saga.id, data).await
            }
            MeltSagaState::MeltRequested | MeltSagaState::PaymentPending => {
                // Melt was requested or payment is pending - check quote state
                tracing::info!(
                    "Melt saga {} in {:?} state - checking quote state",
                    saga.id,
                    state
                );
                self.recover_or_compensate_melt(&saga.id, data).await
            }
        }
    }

    /// Recover a melt saga whose confirm claimed it and never finished.
    ///
    /// A confirm holds `Confirming` across its nested swap, so the mint may
    /// have taken the operation's inputs. Releasing those would hand the wallet
    /// a balance the mint has already spent, so the ones the mint reports spent
    /// are recorded as such and dropped from the reservation before the rest
    /// goes back; the swap's own saga is what restores the outputs they paid
    /// for.
    async fn recover_confirming_melt(
        &self,
        saga_id: &uuid::Uuid,
        data: &MeltOperationData,
    ) -> Result<Option<FinalizedMelt>, Error> {
        let reserved = self.localstore.get_reserved_proofs(saga_id).await?;
        let spent_ys = match self.spent_proof_ys(&reserved).await {
            Ok(spent_ys) => spent_ys,
            Err(e) => {
                tracing::warn!(
                    "Melt saga {} (Confirming) - can't check proof states ({}), skipping",
                    saga_id,
                    escape_log_value(&e)
                );
                return Ok(None);
            }
        };

        if !self
            .claim_melt_saga(saga_id, &[MeltSagaState::Confirming])
            .await?
        {
            return Ok(None);
        }

        let spent: Vec<ProofInfo> = self
            .localstore
            .get_reserved_proofs(saga_id)
            .await?
            .into_iter()
            .filter(|proof| spent_ys.contains(&proof.y))
            .map(|mut proof| {
                proof.state = State::Spent;
                proof.used_by_operation = None;
                proof
            })
            .collect();

        if !spent.is_empty() {
            tracing::warn!(
                "Melt saga {} reserves {} proofs the mint has spent, so they are recorded spent rather than released",
                saga_id,
                spent.len()
            );
            self.localstore.update_proofs(spent, vec![]).await?;
        }

        self.compensate_melt(saga_id).await?;

        Ok(Some(FinalizedMelt::new(
            data.quote_id.clone(),
            MeltQuoteState::Unpaid,
            None,
            data.amount,
            Amount::ZERO,
            None,
        )))
    }

    /// Check quote status and either complete melt or compensate.
    ///
    /// Returns `Some(FinalizedMelt)` for finalized melts (paid or failed),
    /// `None` for still-pending melts that should be retried later.
    async fn recover_or_compensate_melt(
        &self,
        saga_id: &uuid::Uuid,
        data: &MeltOperationData,
    ) -> Result<Option<FinalizedMelt>, Error> {
        if let Some(final_proof_ys) = data
            .final_proof_ys
            .as_ref()
            .filter(|proof_ys| !proof_ys.is_empty())
        {
            let transaction_id = TransactionId::from_saga_id(*saga_id);
            if self
                .localstore
                .get_transaction(transaction_id)
                .await?
                .is_none()
            {
                let quote = self.localstore.get_melt_quote(&data.quote_id).await?;
                self.upsert_transaction(Transaction {
                    mint_url: self.mint_url.clone(),
                    direction: TransactionDirection::Outgoing,
                    amount: data.amount,
                    fee: data.fee_reserve,
                    unit: self.unit.clone(),
                    ys: final_proof_ys.clone(),
                    timestamp: unix_time(),
                    memo: None,
                    metadata: data.metadata.clone(),
                    quote_id: Some(data.quote_id.clone()),
                    payment_request: quote.as_ref().map(|quote| quote.request.clone()),
                    payment_proof: None,
                    payment_method: quote.map(|quote| quote.payment_method),
                    saga_id: Some(*saga_id),
                    status: TransactionStatus::Pending,
                })
                .await?;
            }
        }

        // Check quote state with the mint
        match self.internal_check_melt_status(&data.quote_id).await {
            Ok(quote_status) => match quote_status.state() {
                MeltQuoteState::Paid => {
                    // Payment succeeded - mark proofs as spent and recover change
                    tracing::info!("Melt saga {} - payment succeeded, finalizing", saga_id);
                    self.complete_melt_from_restore(saga_id, data, &quote_status)
                        .await
                }
                MeltQuoteState::Unpaid | MeltQuoteState::Failed => {
                    // Safety: refuse to compensate while the mint still
                    // reports a payment proof (Lightning preimage or
                    // Onchain outpoint). Treat it as pending so the next
                    // recovery pass can re-check. The outpoint is the
                    // onchain equivalent of the preimage for this rule.
                    if quote_status.payment_proof().is_some() {
                        tracing::warn!(
                            "Melt saga {} - payment reported {:?} but mint holds \
                             a payment proof; keeping pending to avoid loss",
                            saga_id,
                            quote_status.state()
                        );
                        return Ok(None);
                    }
                    // Payment failed - compensate and return FinalizedMelt with failed state
                    tracing::info!("Melt saga {} - payment failed, compensating", saga_id);
                    if !self
                        .claim_and_compensate_melt(
                            saga_id,
                            &[MeltSagaState::MeltRequested, MeltSagaState::PaymentPending],
                        )
                        .await?
                    {
                        return Ok(None);
                    }
                    Ok(Some(FinalizedMelt::new(
                        data.quote_id.clone(),
                        quote_status.state(),
                        None,
                        data.amount,
                        Amount::ZERO,
                        None,
                    )))
                }
                MeltQuoteState::Pending | MeltQuoteState::Unknown => {
                    // A status check returns the persisted quote when recovery
                    // has to wait. Keep a confirmed pending state visible there.
                    if quote_status.state() == MeltQuoteState::Pending {
                        let owner = saga_id.to_string();
                        if let Some(mut quote) =
                            self.localstore.get_melt_quote(&data.quote_id).await?
                        {
                            if quote.used_by_operation.as_deref() == Some(owner.as_str())
                                && quote.state == MeltQuoteState::Unpaid
                            {
                                quote.state = MeltQuoteState::Pending;
                                match self.localstore.add_melt_quote(quote).await {
                                    Ok(()) | Err(cdk_common::database::Error::ConcurrentUpdate) => {
                                    }
                                    Err(err) => return Err(err.into()),
                                }
                            }
                        }
                    }
                    // Still pending or unknown - skip and retry later
                    tracing::info!("Melt saga {} - payment pending/unknown, skipping", saga_id);
                    Ok(None)
                }
            },
            Err(e) => {
                tracing::warn!(
                    "Melt saga {} - can't check quote state ({}), skipping",
                    saga_id,
                    escape_log_value(&e)
                );
                Ok(None)
            }
        }
    }

    /// Prefer quote signatures, but try restore if valid change is incomplete.
    async fn recover_melt_change(
        &self,
        saga_id: &uuid::Uuid,
        data: &MeltOperationData,
        quote_status: &MeltQuoteStatusResponse,
        blinded_messages: &[BlindedMessage],
    ) -> Result<OutputRecoveryResult, Error> {
        if let Some(signatures) = quote_status.change() {
            let recovered = self
                .recover_melt_change_signatures(
                    saga_id,
                    blinded_messages,
                    data.counter_start.ok_or(Error::InvalidOperationState)?,
                    data.counter_end.ok_or(Error::InvalidOperationState)?,
                    signatures,
                )
                .await?;
            let recovered_amount = match &recovered {
                OutputRecoveryResult::Restored(proofs) => {
                    Amount::try_sum(proofs.iter().map(|info| info.proof.amount))?
                }
                OutputRecoveryResult::EmptyResponse | OutputRecoveryResult::Unavailable => {
                    Amount::ZERO
                }
            };
            let insufficient_change = data
                .change_amount
                .and_then(|maximum| maximum.checked_sub(recovered_amount))
                .is_some_and(|fee| fee > data.fee_reserve);
            if !insufficient_change {
                // Excessive change is rejected by the caller's fee-bound check.
                return Ok(recovered);
            }
            tracing::warn!(
                "Melt saga {} - quote change is incomplete; trying restore before finalizing",
                saga_id
            );
        }

        self.restore_outputs_with_result(
            saga_id,
            "Melt",
            Some(blinded_messages),
            data.counter_start,
            data.counter_end,
            OutputRecoveryMode::Partial,
        )
        .await
    }

    /// Complete a melt by marking proofs as spent and restoring change.
    async fn complete_melt_from_restore(
        &self,
        saga_id: &uuid::Uuid,
        data: &MeltOperationData,
        quote_status: &MeltQuoteStatusResponse,
    ) -> Result<Option<FinalizedMelt>, Error> {
        let reserved_proofs = self.localstore.get_reserved_proofs(saga_id).await?;
        let melt_input_proofs: Vec<_> = match data.final_proof_ys.as_ref() {
            Some(final_proof_ys) => reserved_proofs
                .into_iter()
                .filter(|proof| {
                    final_proof_ys.contains(&proof.y)
                        && matches!(proof.state, State::Pending | State::Spent)
                })
                .collect(),
            None => {
                let (pending, spent): (Vec<_>, Vec<_>) = reserved_proofs
                    .into_iter()
                    .filter(|proof| matches!(proof.state, State::Pending | State::Spent))
                    .partition(|proof| proof.state == State::Pending);

                if pending.is_empty() {
                    // Legacy sagas did not persist final_proof_ys. If a crash
                    // happened after inputs were marked spent, the reserved
                    // spent proofs are the only remaining recovery candidates.
                    spent
                } else {
                    pending
                }
            }
        };
        if melt_input_proofs.is_empty() {
            tracing::warn!(
                "Melt saga {} - payment succeeded but no melt inputs were found; \
                 skipping final transaction recording.",
                saga_id
            );
            return Ok(None);
        }

        let proof_ys: Vec<_> = melt_input_proofs.iter().map(|p| p.y).collect();
        let transaction_id = TransactionId::from_saga_id(*saga_id);
        let status_payment_proof = quote_status.payment_proof();
        if let Some(existing_transaction) = self.localstore.get_transaction(transaction_id).await? {
            let is_recovered_melt = existing_transaction.direction
                == TransactionDirection::Outgoing
                && existing_transaction.quote_id.as_deref() == Some(data.quote_id.as_str());

            if is_recovered_melt && existing_transaction.status == TransactionStatus::Completed {
                self.localstore
                    .update_proofs_state(proof_ys, State::Spent)
                    .await?;

                let mut payment_proof = status_payment_proof.clone();
                if let Some(mut quote) = self.localstore.get_melt_quote(&data.quote_id).await? {
                    quote.state = MeltQuoteState::Paid;
                    if payment_proof.is_none() {
                        payment_proof = quote.payment_proof.clone();
                    }
                    if payment_proof.is_none() {
                        payment_proof = existing_transaction.payment_proof.clone();
                    }
                    quote.payment_proof = payment_proof.clone();
                    self.localstore.add_melt_quote(quote).await?;
                } else if payment_proof.is_none() {
                    payment_proof = existing_transaction.payment_proof.clone();
                }

                if let Err(e) = self.localstore.release_melt_quote(saga_id).await {
                    tracing::warn!(
                        "Failed to release melt quote for saga {} after recovery finalization: {}",
                        saga_id,
                        escape_log_value(&e)
                    );
                }

                self.localstore.delete_saga(saga_id).await?;

                return Ok(Some(FinalizedMelt::new(
                    data.quote_id.clone(),
                    MeltQuoteState::Paid,
                    payment_proof,
                    data.amount,
                    existing_transaction.fee,
                    None,
                )));
            }
        }

        let input_amount = Amount::try_sum(melt_input_proofs.iter().map(|p| p.proof.amount))
            .unwrap_or(Amount::ZERO);

        // Try to recover change proofs using the persisted saga data. A paid
        // quote status can omit change signatures even when change was expected.
        let expects_change = data
            .change_amount
            .is_some_and(|amount| amount > Amount::ZERO)
            || data
                .change_blinded_messages
                .as_ref()
                .is_some_and(|messages| !messages.is_empty());
        let change_proof_infos = if expects_change {
            match data.change_blinded_messages.as_ref() {
                Some(change_blinded_messages) if !change_blinded_messages.is_empty() => {
                    let restored = self
                        .recover_melt_change(saga_id, data, quote_status, change_blinded_messages)
                        .await;
                    match restored {
                        Ok(OutputRecoveryResult::Restored(change_proof_infos)) => {
                            Some(change_proof_infos)
                        }
                        Ok(OutputRecoveryResult::EmptyResponse) => {
                            tracing::warn!(
                                "Melt saga {} - mint returned no change signatures on restore; \
                                 checking fee bound with no recovered change.",
                                saga_id
                            );
                            None
                        }
                        Ok(OutputRecoveryResult::Unavailable) => {
                            tracing::warn!(
                                "Melt saga {} - couldn't restore change proofs; checking \
                                 fee bound with no recovered change.",
                                saga_id
                            );
                            None
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Melt saga {} - failed to recover change: {}. \
                                 Skipping final transaction recording until change can be recovered.",
                                saga_id,
                                escape_log_value(&e)
                            );
                            return Err(e);
                        }
                    }
                }
                _ => {
                    tracing::warn!(
                        "Melt saga {} - payment succeeded but no change blinded messages stored; \
                         checking fee bound with no recovered change.",
                        saga_id
                    );
                    None
                }
            }
        } else {
            None
        };

        let change_amount = Amount::try_sum(
            change_proof_infos
                .iter()
                .flatten()
                .map(|info| info.proof.amount),
        )?;
        // The saved maximum change excludes input fees. Missing signatures may
        // account for the quoted payment fee, but never a larger fee.
        if let Some(maximum_change) = data.change_amount {
            let payment_fee = maximum_change.checked_sub(change_amount).ok_or_else(|| {
                Error::InvalidMintResponse(
                    "recovered melt change exceeds maximum expected change".to_owned(),
                )
            })?;
            if payment_fee > data.fee_reserve {
                return Err(Error::InvalidMintResponse(
                    "recovered melt change implies a fee above the quoted reserve".to_owned(),
                ));
            }
        }
        let change_proofs = match change_proof_infos {
            Some(infos) => {
                let proofs = infos.iter().map(|info| info.proof.clone()).collect();
                self.localstore.update_proofs(infos, vec![]).await?;
                Some(proofs)
            }
            None => None,
        };

        let pending_proof_ys: Vec<_> = melt_input_proofs
            .iter()
            .filter(|proof| proof.state == State::Pending)
            .map(|proof| proof.y)
            .collect();
        if !pending_proof_ys.is_empty() {
            self.localstore
                .update_proofs_state(pending_proof_ys, State::Spent)
                .await?;
        }

        // Calculate fee paid
        let fee_paid = input_amount
            .checked_sub(data.amount.checked_add(change_amount).unwrap_or_default())
            .unwrap_or(Amount::ZERO);

        let mut payment_request = None;
        let mut payment_proof = status_payment_proof;
        let mut payment_method = None;

        if let Some(mut quote) = self.localstore.get_melt_quote(&data.quote_id).await? {
            quote.state = MeltQuoteState::Paid;
            if payment_proof.is_none() {
                payment_proof = quote.payment_proof.clone();
            }
            quote.payment_proof = payment_proof.clone();
            payment_request = Some(quote.request.clone());
            payment_method = Some(quote.payment_method.clone());
            self.localstore.add_melt_quote(quote).await?;
        }

        self.upsert_transaction(Transaction {
            mint_url: self.mint_url.clone(),
            direction: TransactionDirection::Outgoing,
            amount: data.amount,
            fee: fee_paid,
            unit: self.unit.clone(),
            ys: proof_ys,
            timestamp: unix_time(),
            memo: None,
            metadata: data.metadata.clone(),
            quote_id: Some(data.quote_id.clone()),
            payment_request,
            payment_proof: payment_proof.clone(),
            payment_method,
            saga_id: Some(*saga_id),
            status: TransactionStatus::Completed,
        })
        .await?;

        if let Err(e) = self.localstore.release_melt_quote(saga_id).await {
            tracing::warn!(
                "Failed to release melt quote for saga {} after recovery finalization: {}",
                saga_id,
                escape_log_value(&e)
            );
        }

        self.localstore.delete_saga(saga_id).await?;

        Ok(Some(FinalizedMelt::new(
            data.quote_id.clone(),
            MeltQuoteState::Paid,
            payment_proof,
            data.amount,
            fee_paid,
            change_proofs,
        )))
    }

    /// Compensate a melt saga by releasing proofs and the melt quote.
    pub(crate) async fn compensate_melt(&self, saga_id: &uuid::Uuid) -> Result<(), Error> {
        self.mark_transaction_failed(*saga_id).await?;

        // An earlier recovery pass may have stored the quote as pending. The
        // saga is gone after this, so nothing would correct that later.
        let owner = saga_id.to_string();
        for mut quote in self.localstore.get_melt_quotes().await? {
            if quote.used_by_operation.as_deref() == Some(owner.as_str())
                && quote.state == MeltQuoteState::Pending
            {
                quote.state = MeltQuoteState::Unpaid;
                self.localstore.add_melt_quote(quote).await?;
            }
        }

        // Release melt quote (best-effort, continue on error)
        if let Err(e) = (ReleaseMeltQuote {
            localstore: self.localstore.clone(),
            operation_id: *saga_id,
        }
        .execute()
        .await)
        {
            tracing::warn!(
                "Failed to release melt quote for saga {}: {}. Continuing with saga cleanup.",
                saga_id,
                escape_log_value(&e)
            );
        }

        // Release proofs and delete saga
        let reserved_proofs = self.localstore.get_reserved_proofs(saga_id).await?;
        let proof_ys = reserved_proofs.iter().map(|p| p.y).collect();

        RevertProofReservation {
            localstore: self.localstore.clone(),
            proof_ys,
            saga_id: *saga_id,
        }
        .execute()
        .await?;

        Ok(())
    }

    /// Take a melt saga that is in one of `expected_states`.
    ///
    /// The version bump is the claim: a confirm or recovery pass that read the
    /// row before it fails its own next write, so nobody finishes an operation
    /// whose proofs the claimer is about to release. Returns false without
    /// writing anything when the saga is gone, belongs to another wallet, has
    /// moved out of those states, or lost the version race.
    async fn claim_melt_saga(
        &self,
        saga_id: &uuid::Uuid,
        expected_states: &[MeltSagaState],
    ) -> Result<bool, Error> {
        let Some(mut saga) = self.localstore.get_saga(saga_id).await? else {
            return Ok(false);
        };

        if saga.mint_url != self.mint_url || saga.unit != self.unit {
            return Ok(false);
        }

        let WalletSagaState::Melt(current_state) = saga.state else {
            return Ok(false);
        };
        if !expected_states.contains(&current_state) {
            tracing::info!(
                "Melt saga {} is in {} state, so another confirm or recovery owns it",
                saga_id,
                current_state
            );
            return Ok(false);
        }

        saga.update_state(WalletSagaState::Melt(current_state));
        Ok(self.localstore.update_saga(saga).await?)
    }

    /// Claim a melt saga in one of `expected_states`, then compensate it.
    ///
    /// Compensation starts from the operation's proofs and its quote, so a
    /// confirm that lost the race to another confirm, or a recovery pass
    /// holding a read from before one won, would otherwise release what the
    /// winner is already asking the mint to spend.
    pub(crate) async fn claim_and_compensate_melt(
        &self,
        saga_id: &uuid::Uuid,
        expected_states: &[MeltSagaState],
    ) -> Result<bool, Error> {
        if !self.claim_melt_saga(saga_id, expected_states).await? {
            return Ok(false);
        }

        self.compensate_melt(saga_id).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use bip39::Mnemonic;
    use cdk_common::nuts::{CurrencyUnit, PaymentMethod, State};
    use cdk_common::wallet::{
        MeltOperationData, MeltSagaState, OperationData, Transaction, TransactionDirection,
        TransactionStatus, WalletSaga, WalletSagaState,
    };
    use cdk_common::{Amount, MeltQuoteBolt11Response, MeltQuoteState, RestoreResponse};

    use crate::nuts::{BlindSignature, BlindedMessage, PreMintSecrets};
    use crate::wallet::saga::test_utils::{
        create_test_db, test_keyset_id, test_mint_url, test_proof_info,
    };
    use crate::wallet::test_utils::{
        create_test_wallet_with_mock, test_melt_quote, MockMintConnector,
    };

    fn restore_response_with_amounts(
        blinded_messages: &[BlindedMessage],
        amounts: &[u64],
    ) -> RestoreResponse {
        let outputs = blinded_messages
            .iter()
            .take(amounts.len())
            .cloned()
            .collect();
        let signatures = blinded_messages
            .iter()
            .zip(amounts)
            .map(|(message, amount)| BlindSignature {
                amount: Amount::from(*amount),
                keyset_id: message.keyset_id,
                c: message.blinded_secret,
                dleq: None,
            })
            .collect();

        RestoreResponse {
            outputs,
            signatures,
        }
    }

    #[tokio::test]
    async fn test_recover_melt_proofs_reserved() {
        // Compensate: proofs released, quote released
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        // Create and reserve proofs
        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        // Store melt quote before reserving it
        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        db.add_melt_quote(melt_quote).await.unwrap();
        db.reserve_melt_quote(&quote_id, &saga_id).await.unwrap();

        // Create saga in ProofsReserved state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::ProofsReserved),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id,
                amount: Amount::from(100),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata: HashMap::new(),
                final_proof_ys: None,
                change_blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        // Create wallet and recover
        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        // Verify compensation
        assert!(result.is_some());
        let finalized = result.unwrap();
        assert_eq!(finalized.state(), MeltQuoteState::Unpaid);

        // Proofs should be back to Unspent
        let proofs = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);

        // Saga should be deleted
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_melt_reloads_stale_proofs_reserved_snapshot() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let mut proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Pending);
        proof_info.used_by_operation = Some(saga_id);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let stale_saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::ProofsReserved),
            Amount::from(100),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(100),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata: HashMap::new(),
                final_proof_ys: Some(vec![proof_y]),
                change_blinded_messages: None,
            }),
        );
        db.add_saga(stale_saga.clone()).await.unwrap();

        let mut advanced_saga = stale_saga.clone();
        advanced_saga.update_state(WalletSagaState::Melt(MeltSagaState::MeltRequested));
        assert!(db.update_saga(advanced_saga).await.unwrap());

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id,
            state: MeltQuoteState::Pending,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(100),
            request: Some("lnbc100...".to_string()),
            payment_preimage: None,
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let result = wallet.resume_melt_saga(&stale_saga).await.unwrap();
        assert!(result.is_none());

        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored[0].state, State::Pending);
        assert_eq!(stored[0].used_by_operation, Some(saga_id));
        assert!(matches!(
            db.get_saga(&saga_id).await.unwrap().map(|saga| saga.state),
            Some(WalletSagaState::Melt(MeltSagaState::MeltRequested))
        ));
    }

    #[tokio::test]
    async fn test_recover_melt_proofs_reserved_without_operation_link_leaves_reserved_proof() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.update_proofs_state(vec![proof_y], State::Reserved)
            .await
            .unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        db.add_melt_quote(melt_quote).await.unwrap();
        db.reserve_melt_quote(&quote_id, &saga_id).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::ProofsReserved),
            Amount::from(100),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id,
                amount: Amount::from(100),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata: HashMap::new(),
                final_proof_ys: None,
                change_blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        assert!(result.is_some());
        assert_eq!(result.unwrap().state(), MeltQuoteState::Unpaid);

        let reserved = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(reserved.len(), 1);
        assert_eq!(reserved[0].state, State::Reserved);
        assert_eq!(reserved[0].used_by_operation, None);

        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_melt_melt_requested_quote_paid() {
        // Mock: quote Paid → complete melt, get change
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        // Create pending proofs as they would be after a melt request is sent.
        let mut proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Pending);
        proof_info.used_by_operation = Some(saga_id);
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        // Create saga in MeltRequested state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(100),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata: HashMap::new(),
                final_proof_ys: None,
                change_blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        // Store melt quote
        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        db.add_melt_quote(melt_quote).await.unwrap();

        // Mock: quote is Paid
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id.clone(),
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(100),
            request: Some("lnbc100...".to_string()),
            payment_preimage: Some("preimage123".to_string()),
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        // Verify melt completed
        assert!(result.is_some());
        let finalized = result.unwrap();
        assert_eq!(finalized.state(), MeltQuoteState::Paid);

        // Proofs should be marked spent
        let proofs = db
            .get_proofs(None, None, Some(vec![State::Spent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);

        // Saga should be deleted
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        // Transaction history should contain the recovered paid melt.
        let transactions = wallet
            .list_transactions(Some(TransactionDirection::Outgoing))
            .await
            .unwrap();
        assert_eq!(transactions.len(), 1);

        let transaction = &transactions[0];
        assert_eq!(transaction.quote_id.as_deref(), Some(quote_id.as_str()));
        assert_eq!(transaction.payment_request.as_deref(), Some("lnbc1000..."));
        assert_eq!(transaction.payment_proof.as_deref(), Some("preimage123"));
        assert_eq!(transaction.saga_id, Some(saga_id));
        assert_eq!(transaction.amount, Amount::from(100));
        assert_eq!(transaction.fee, Amount::ZERO);

        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(quote.state, MeltQuoteState::Paid);
        assert_eq!(quote.payment_proof.as_deref(), Some("preimage123"));
        assert_eq!(quote.used_by_operation, None);
    }

    #[tokio::test]
    async fn test_recover_melt_paid_preserves_stored_quote_payment_proof_when_status_has_none() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let mut proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Pending);
        proof_info.used_by_operation = Some(saga_id);
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(100),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(100),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                change_blinded_messages: None,
                metadata: HashMap::new(),
                final_proof_ys: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        melt_quote.payment_proof = Some("stored-preimage".to_string());
        db.add_melt_quote(melt_quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id.clone(),
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(100),
            request: Some("lnbc100...".to_string()),
            payment_preimage: None,
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let finalized = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap()
            .expect("paid melt should finalize");

        assert_eq!(finalized.payment_proof(), Some("stored-preimage"));

        let transactions = wallet
            .list_transactions(Some(TransactionDirection::Outgoing))
            .await
            .unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(
            transactions[0].payment_proof.as_deref(),
            Some("stored-preimage")
        );

        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(quote.state, MeltQuoteState::Paid);
        assert_eq!(quote.payment_proof.as_deref(), Some("stored-preimage"));
        assert_eq!(quote.used_by_operation, None);
    }

    #[tokio::test]
    async fn test_recover_melt_paid_skips_transaction_when_inputs_missing() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(100),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(100),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata: HashMap::new(),
                final_proof_ys: None,
                change_blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        melt_quote.used_by_operation = Some(saga_id.to_string());
        db.add_melt_quote(melt_quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id,
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(100),
            request: Some("lnbc100...".to_string()),
            payment_preimage: Some("preimage123".to_string()),
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        assert!(result.is_none());
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
        assert!(db
            .list_transactions(None, None, None)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn test_recover_melt_paid_preserves_existing_transaction() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let mut pending_input = test_proof_info(keyset_id, 1200, mint_url.clone(), State::Pending);
        pending_input.used_by_operation = Some(saga_id);
        let pending_input_y = pending_input.y;
        db.update_proofs(vec![pending_input], vec![]).await.unwrap();

        let mut metadata = HashMap::new();
        metadata.insert("label".to_string(), "recovery metadata".to_string());

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(1000),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: Some(Amount::from(150)),
                metadata,
                final_proof_ys: Some(vec![pending_input_y]),
                change_blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        melt_quote.used_by_operation = Some(saga_id.to_string());
        let payment_method = melt_quote.payment_method.clone();
        db.add_melt_quote(melt_quote).await.unwrap();

        let mut existing_metadata = HashMap::new();
        existing_metadata.insert("label".to_string(), "original metadata".to_string());
        db.add_transaction(Transaction {
            mint_url: mint_url.clone(),
            direction: TransactionDirection::Outgoing,
            amount: Amount::from(1000),
            fee: Amount::from(50),
            unit: CurrencyUnit::Sat,
            ys: vec![pending_input_y],
            timestamp: 42,
            memo: Some("original memo".to_string()),
            metadata: existing_metadata.clone(),
            quote_id: Some(quote_id.clone()),
            payment_request: Some("original request".to_string()),
            payment_proof: Some("original proof".to_string()),
            payment_method: Some(payment_method),
            saga_id: Some(saga_id),
            status: TransactionStatus::Completed,
        })
        .await
        .unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id.clone(),
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(1000),
            request: Some("lnbc1000...".to_string()),
            payment_preimage: Some("preimage123".to_string()),
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        let finalized = result.expect("existing transaction should finalize cleanup");
        assert_eq!(finalized.state(), MeltQuoteState::Paid);
        assert_eq!(finalized.fee_paid(), Amount::from(50));
        assert!(finalized.change().is_none());

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].timestamp, 42);
        assert_eq!(transactions[0].fee, Amount::from(50));
        assert_eq!(transactions[0].status, TransactionStatus::Completed);
        assert_eq!(transactions[0].memo.as_deref(), Some("original memo"));
        assert_eq!(transactions[0].metadata, existing_metadata);
        assert_eq!(
            transactions[0].payment_request.as_deref(),
            Some("original request")
        );
        assert_eq!(
            transactions[0].payment_proof.as_deref(),
            Some("original proof")
        );

        let stored_input = db.get_proofs_by_ys(vec![pending_input_y]).await.unwrap();
        assert_eq!(stored_input.len(), 1);
        assert_eq!(stored_input[0].state, State::Spent);

        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(quote.state, MeltQuoteState::Paid);
        assert_eq!(quote.payment_proof.as_deref(), Some("preimage123"));
        assert_eq!(quote.used_by_operation, None);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_melt_paid_uses_existing_transaction_payment_proof_fallback() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let mut proof_info = test_proof_info(keyset_id, 1200, mint_url.clone(), State::Pending);
        proof_info.used_by_operation = Some(saga_id);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(1000),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata: HashMap::new(),
                final_proof_ys: None,
                change_blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        melt_quote.used_by_operation = Some(saga_id.to_string());
        let payment_method = melt_quote.payment_method.clone();
        db.add_melt_quote(melt_quote).await.unwrap();

        db.add_transaction(Transaction {
            mint_url,
            direction: TransactionDirection::Outgoing,
            amount: Amount::from(1000),
            fee: Amount::from(50),
            unit: CurrencyUnit::Sat,
            ys: vec![proof_y],
            timestamp: 42,
            memo: Some("original memo".to_string()),
            metadata: HashMap::new(),
            quote_id: Some(quote_id.clone()),
            payment_request: Some("original request".to_string()),
            payment_proof: Some("transaction proof".to_string()),
            payment_method: Some(payment_method),
            saga_id: Some(saga_id),
            status: TransactionStatus::Completed,
        })
        .await
        .unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id.clone(),
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(1000),
            request: Some("lnbc1000...".to_string()),
            payment_preimage: None,
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let finalized = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap()
            .expect("existing transaction should finalize cleanup");

        assert_eq!(finalized.state(), MeltQuoteState::Paid);
        assert_eq!(finalized.payment_proof(), Some("transaction proof"));
        assert_eq!(finalized.fee_paid(), Amount::from(50));

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(
            transactions[0].payment_proof.as_deref(),
            Some("transaction proof")
        );

        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(quote.state, MeltQuoteState::Paid);
        assert_eq!(quote.payment_proof.as_deref(), Some("transaction proof"));
        assert_eq!(quote.used_by_operation, None);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_melt_paid_preserves_existing_incoming_transaction() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let mut proof_info = test_proof_info(keyset_id, 1200, mint_url.clone(), State::Pending);
        proof_info.used_by_operation = Some(saga_id);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(1000),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                change_blinded_messages: None,
                metadata: HashMap::new(),
                final_proof_ys: Some(vec![proof_y]),
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        melt_quote.used_by_operation = Some(saga_id.to_string());
        let payment_method = melt_quote.payment_method.clone();
        db.add_melt_quote(melt_quote).await.unwrap();

        db.add_transaction(Transaction {
            mint_url,
            direction: TransactionDirection::Incoming,
            amount: Amount::from(1200),
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![proof_y],
            timestamp: 42,
            memo: Some("original incoming".to_string()),
            metadata: HashMap::new(),
            quote_id: Some("mint_quote".to_string()),
            payment_request: Some("mint request".to_string()),
            payment_proof: None,
            payment_method: None,
            saga_id: Some(uuid::Uuid::new_v4()),
            status: TransactionStatus::Completed,
        })
        .await
        .unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id.clone(),
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(1000),
            request: Some("lnbc1000...".to_string()),
            payment_preimage: Some("preimage123".to_string()),
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        let finalized = result.expect("paid melt should finalize");
        assert_eq!(finalized.state(), MeltQuoteState::Paid);
        assert_eq!(finalized.fee_paid(), Amount::from(200));

        let incoming_transactions = wallet
            .list_transactions(Some(TransactionDirection::Incoming))
            .await
            .unwrap();
        assert_eq!(incoming_transactions.len(), 1);
        assert_eq!(
            incoming_transactions[0].memo.as_deref(),
            Some("original incoming")
        );

        let outgoing_transactions = wallet
            .list_transactions(Some(TransactionDirection::Outgoing))
            .await
            .unwrap();
        assert_eq!(outgoing_transactions.len(), 1);

        let transaction = &outgoing_transactions[0];
        assert_eq!(transaction.direction, TransactionDirection::Outgoing);
        assert_eq!(transaction.amount, Amount::from(1000));
        assert_eq!(transaction.fee, Amount::from(200));
        assert_eq!(transaction.quote_id.as_deref(), Some(quote_id.as_str()));
        assert_eq!(transaction.payment_request.as_deref(), Some("lnbc1000..."));
        assert_eq!(transaction.payment_proof.as_deref(), Some("preimage123"));
        assert_eq!(transaction.payment_method, Some(payment_method));
        assert_eq!(transaction.saga_id, Some(saga_id));

        let stored_input = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored_input.len(), 1);
        assert_eq!(stored_input[0].state, State::Spent);

        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(quote.state, MeltQuoteState::Paid);
        assert_eq!(quote.payment_proof.as_deref(), Some("preimage123"));
        assert_eq!(quote.used_by_operation, None);
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_melt_paid_uses_only_pending_melt_inputs() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let other_saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let mut pending_input = test_proof_info(keyset_id, 1200, mint_url.clone(), State::Pending);
        pending_input.used_by_operation = Some(saga_id);
        let pending_input_y = pending_input.y;

        let mut spent_swap_input = test_proof_info(keyset_id, 300, mint_url.clone(), State::Spent);
        spent_swap_input.used_by_operation = Some(saga_id);
        let spent_swap_input_y = spent_swap_input.y;

        let mut other_pending = test_proof_info(keyset_id, 900, mint_url.clone(), State::Pending);
        other_pending.used_by_operation = Some(other_saga_id);
        let other_pending_y = other_pending.y;

        db.update_proofs(vec![pending_input, spent_swap_input, other_pending], vec![])
            .await
            .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(1000),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata: HashMap::new(),
                final_proof_ys: None,
                change_blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        db.add_melt_quote(melt_quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id,
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(1000),
            request: Some("lnbc1000...".to_string()),
            payment_preimage: Some("preimage123".to_string()),
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        assert!(result.is_some());

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].ys, vec![pending_input_y]);
        assert!(!transactions[0].ys.contains(&spent_swap_input_y));
        assert!(!transactions[0].ys.contains(&other_pending_y));
        assert_eq!(transactions[0].fee, Amount::from(200));
    }

    #[tokio::test]
    async fn test_recover_melt_paid_legacy_finalizes_after_inputs_spent() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let mut spent_input = test_proof_info(keyset_id, 1200, mint_url.clone(), State::Spent);
        spent_input.used_by_operation = Some(saga_id);
        let spent_input_y = spent_input.y;

        db.update_proofs(vec![spent_input], vec![]).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(1000),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata: HashMap::new(),
                final_proof_ys: None,
                change_blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        db.add_melt_quote(melt_quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id,
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(1000),
            request: Some("lnbc1000...".to_string()),
            payment_preimage: Some("preimage123".to_string()),
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        let finalized = result.expect("legacy spent input should finalize");
        assert_eq!(finalized.fee_paid(), Amount::from(200));
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].ys, vec![spent_input_y]);
        assert_eq!(transactions[0].fee, Amount::from(200));

        let stored_input = db.get_proofs_by_ys(vec![spent_input_y]).await.unwrap();
        assert_eq!(stored_input.len(), 1);
        assert_eq!(stored_input[0].state, State::Spent);
    }

    #[tokio::test]
    async fn test_recover_melt_paid_uses_final_input_ys_after_inputs_spent() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let mut spent_melt_input = test_proof_info(keyset_id, 1200, mint_url.clone(), State::Spent);
        spent_melt_input.used_by_operation = Some(saga_id);
        let spent_melt_input_y = spent_melt_input.y;

        let mut spent_swap_input = test_proof_info(keyset_id, 300, mint_url.clone(), State::Spent);
        spent_swap_input.used_by_operation = Some(saga_id);
        let spent_swap_input_y = spent_swap_input.y;

        db.update_proofs(vec![spent_melt_input, spent_swap_input], vec![])
            .await
            .unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(1000),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata: HashMap::new(),
                final_proof_ys: Some(vec![spent_melt_input_y]),
                change_blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        db.add_melt_quote(melt_quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id,
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(1000),
            request: Some("lnbc1000...".to_string()),
            payment_preimage: Some("preimage123".to_string()),
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        assert!(result.is_some());

        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].ys, vec![spent_melt_input_y]);
        assert!(!transactions[0].ys.contains(&spent_swap_input_y));
        assert_eq!(transactions[0].fee, Amount::from(200));
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_recover_melt_paid_restores_persisted_change_when_status_omits_change() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset = crate::wallet::test_utils::test_keyset();
        let keyset_id = keyset.id;
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        db.add_mint(mint_url.clone(), None).await.unwrap();
        db.add_mint_keysets(
            mint_url.clone(),
            vec![cdk_common::nuts::KeySetInfo {
                id: keyset.id,
                unit: keyset.unit.clone(),
                active: keyset.active.unwrap_or(true),
                input_fee_ppk: keyset.input_fee_ppk,
                final_expiry: keyset.final_expiry,
            }],
        )
        .await
        .unwrap();
        db.add_keys(keyset.clone()).await.unwrap();

        let mut pending_input = test_proof_info(keyset_id, 1200, mint_url.clone(), State::Pending);
        pending_input.used_by_operation = Some(saga_id);
        let pending_input_y = pending_input.y;
        db.update_proofs(vec![pending_input], vec![]).await.unwrap();

        let premint_secrets =
            PreMintSecrets::from_seed_blank(keyset_id, 0, &seed, Amount::from(150))
                .expect("blank premint secrets");
        let blinded_messages = premint_secrets.blinded_messages();
        let counter_end = blinded_messages.len() as u32;

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(1000),
                fee_reserve: Amount::from(10),
                counter_start: Some(0),
                counter_end: Some(counter_end),
                change_amount: Some(Amount::from(150)),
                metadata: HashMap::new(),
                final_proof_ys: None,
                change_blinded_messages: Some(blinded_messages.clone()),
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        db.add_melt_quote(melt_quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id.clone(),
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(1000),
            request: Some("lnbc1000...".to_string()),
            payment_preimage: Some("preimage123".to_string()),
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));
        mock_client._set_restore_response(Ok(restore_response_with_amounts(
            &blinded_messages,
            &[128, 16, 4, 2],
        )));
        let wallet = crate::wallet::WalletBuilder::new()
            .mint_url(mint_url)
            .unit(CurrencyUnit::Sat)
            .localstore(db.clone())
            .seed(seed)
            .shared_client(mock_client)
            .build()
            .unwrap();
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        let finalized = result.expect("melt should finalize");
        assert_eq!(finalized.fee_paid(), Amount::from(50));
        assert_eq!(
            Amount::try_sum(
                finalized
                    .change()
                    .expect("change should be recovered")
                    .iter()
                    .map(|proof| proof.amount)
            )
            .unwrap(),
            Amount::from(150)
        );
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].fee, Amount::from(50));

        let stored_input = db.get_proofs_by_ys(vec![pending_input_y]).await.unwrap();
        assert_eq!(stored_input.len(), 1);
        assert_eq!(stored_input[0].state, State::Spent);

        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(quote.state, MeltQuoteState::Paid);
        assert_eq!(quote.payment_proof.as_deref(), Some("preimage123"));
    }

    #[tokio::test]
    async fn test_recover_melt_paid_keeps_saga_when_empty_restore_exceeds_fee_reserve() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let mut pending_input = test_proof_info(keyset_id, 1200, mint_url.clone(), State::Pending);
        pending_input.used_by_operation = Some(saga_id);
        let pending_input_y = pending_input.y;
        db.update_proofs(vec![pending_input], vec![]).await.unwrap();

        let premint_secrets =
            PreMintSecrets::blank(keyset_id, Amount::from(150)).expect("blank premint secrets");
        let blinded_messages = premint_secrets.blinded_messages();
        let counter_end = blinded_messages.len() as u32;

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(1000),
                fee_reserve: Amount::from(10),
                counter_start: Some(0),
                counter_end: Some(counter_end),
                change_amount: Some(Amount::from(150)),
                metadata: HashMap::new(),
                final_proof_ys: None,
                change_blinded_messages: Some(blinded_messages),
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        db.add_melt_quote(melt_quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id.clone(),
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(1000),
            request: Some("lnbc1000...".to_string()),
            payment_preimage: Some("preimage123".to_string()),
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs: vec![],
            signatures: vec![],
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await;
        assert!(result.is_err());
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
        assert!(db
            .list_transactions(None, None, None)
            .await
            .unwrap()
            .is_empty());
        let stored_input = db.get_proofs_by_ys(vec![pending_input_y]).await.unwrap();
        assert_eq!(stored_input.len(), 1);
        assert_eq!(stored_input[0].state, State::Pending);
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(quote.state, MeltQuoteState::Unpaid);
        assert!(quote.payment_proof.is_none());
    }

    #[tokio::test]
    async fn test_recover_melt_paid_keeps_saga_when_restore_fails_ambiguously() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let mut pending_input = test_proof_info(keyset_id, 1200, mint_url.clone(), State::Pending);
        pending_input.used_by_operation = Some(saga_id);
        let pending_input_y = pending_input.y;
        db.update_proofs(vec![pending_input], vec![]).await.unwrap();

        let premint_secrets =
            PreMintSecrets::blank(keyset_id, Amount::from(150)).expect("blank premint secrets");
        let blinded_messages = premint_secrets.blinded_messages();
        let counter_end = blinded_messages.len() as u32;

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(1000),
                fee_reserve: Amount::from(10),
                counter_start: Some(0),
                counter_end: Some(counter_end),
                change_amount: Some(Amount::from(150)),
                metadata: HashMap::new(),
                final_proof_ys: None,
                change_blinded_messages: Some(blinded_messages),
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        db.add_melt_quote(melt_quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id.clone(),
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(1000),
            request: Some("lnbc1000...".to_string()),
            payment_preimage: Some("preimage123".to_string()),
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));
        mock_client._set_restore_response(Err(crate::Error::Timeout));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await;

        assert!(result.is_err());
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
        assert!(db
            .list_transactions(None, None, None)
            .await
            .unwrap()
            .is_empty());

        let stored_input = db.get_proofs_by_ys(vec![pending_input_y]).await.unwrap();
        assert_eq!(stored_input.len(), 1);
        assert_eq!(stored_input[0].state, State::Pending);

        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(quote.state, MeltQuoteState::Unpaid);
        assert!(quote.payment_proof.is_none());
    }

    #[tokio::test]
    async fn test_recover_melt_paid_keeps_saga_when_change_recovery_data_is_missing() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let mut pending_input = test_proof_info(keyset_id, 1200, mint_url.clone(), State::Pending);
        pending_input.used_by_operation = Some(saga_id);
        let pending_input_y = pending_input.y;
        db.update_proofs(vec![pending_input], vec![]).await.unwrap();

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(1000),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: Some(Amount::from(150)),
                metadata: HashMap::new(),
                final_proof_ys: None,
                change_blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        melt_quote.used_by_operation = Some(saga_id.to_string());
        db.add_melt_quote(melt_quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id.clone(),
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(1000),
            request: Some("lnbc1000...".to_string()),
            payment_preimage: Some("preimage123".to_string()),
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await;
        assert!(result.is_err());
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
        assert!(db
            .list_transactions(None, None, None)
            .await
            .unwrap()
            .is_empty());
        let stored_input = db.get_proofs_by_ys(vec![pending_input_y]).await.unwrap();
        assert_eq!(stored_input.len(), 1);
        assert_eq!(stored_input[0].state, State::Pending);
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(quote.state, MeltQuoteState::Unpaid);
        assert!(quote.payment_proof.is_none());
        assert_eq!(quote.used_by_operation, Some(saga_id.to_string()));
    }

    #[tokio::test]
    async fn test_recover_incomplete_sagas_retains_paid_melt_with_definitive_restore_failure() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        let mut pending_input = test_proof_info(keyset_id, 1200, mint_url.clone(), State::Pending);
        pending_input.used_by_operation = Some(saga_id);
        let pending_input_y = pending_input.y;
        db.update_proofs(vec![pending_input], vec![]).await.unwrap();

        let premint_secrets =
            PreMintSecrets::blank(keyset_id, Amount::from(150)).expect("blank premint secrets");
        let blinded_messages = premint_secrets.blinded_messages();
        let counter_end = blinded_messages.len() as u32;

        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(1000),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(1000),
                fee_reserve: Amount::from(10),
                counter_start: Some(0),
                counter_end: Some(counter_end),
                change_amount: Some(Amount::from(150)),
                metadata: HashMap::new(),
                final_proof_ys: None,
                change_blinded_messages: Some(blinded_messages),
            }),
        );
        db.add_saga(saga).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        melt_quote.used_by_operation = Some(saga_id.to_string());
        db.add_melt_quote(melt_quote).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id.clone(),
            state: MeltQuoteState::Paid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(1000),
            request: Some("lnbc1000...".to_string()),
            payment_preimage: Some("preimage123".to_string()),
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));
        mock_client._set_restore_response(Err(crate::Error::HttpError(
            Some(404),
            "Not Found".to_string(),
        )));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let report = wallet.recover_incomplete_sagas().await.unwrap();

        assert_eq!(report.recovered, 0);
        assert_eq!(report.compensated, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.failed, 1);
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
        assert!(db
            .list_transactions(None, None, None)
            .await
            .unwrap()
            .is_empty());
        let stored_input = db.get_proofs_by_ys(vec![pending_input_y]).await.unwrap();
        assert_eq!(stored_input.len(), 1);
        assert_eq!(stored_input[0].state, State::Pending);
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        assert_eq!(quote.state, MeltQuoteState::Unpaid);
        assert!(quote.payment_proof.is_none());
        assert_eq!(quote.used_by_operation, Some(saga_id.to_string()));
    }

    #[tokio::test]
    async fn test_recover_melt_melt_requested_quote_unpaid() {
        // Mock: quote Unpaid → compensate
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        // Create and reserve proofs
        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        // Create saga in MeltRequested state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(100),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata: HashMap::new(),
                final_proof_ys: Some(vec![proof_y]),
                change_blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        // Store melt quote
        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        db.add_melt_quote(melt_quote).await.unwrap();

        // Mock: quote is Unpaid
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id,
            state: MeltQuoteState::Unpaid,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(100),
            request: Some("lnbc100...".to_string()),
            payment_preimage: None,
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        // Verify compensation
        assert!(result.is_some());
        let finalized = result.unwrap();
        assert!(
            finalized.state() == MeltQuoteState::Unpaid
                || finalized.state() == MeltQuoteState::Failed
        );

        // Proofs should be released
        let proofs = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);

        // Saga should be deleted
        assert!(db.get_saga(&saga_id).await.unwrap().is_none());
        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Failed);
    }

    #[tokio::test]
    async fn test_recover_melt_melt_requested_quote_pending() {
        // Mock: quote Pending → skip
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let saga_id = uuid::Uuid::new_v4();
        let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

        // Create and reserve proofs
        let proof_info = test_proof_info(keyset_id, 100, mint_url.clone(), State::Unspent);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();

        // Create saga in MeltRequested state
        let saga = WalletSaga::new(
            saga_id,
            WalletSagaState::Melt(MeltSagaState::MeltRequested),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Melt(MeltOperationData {
                quote_id: quote_id.clone(),
                amount: Amount::from(100),
                fee_reserve: Amount::from(10),
                counter_start: None,
                counter_end: None,
                change_amount: None,
                metadata: HashMap::new(),
                final_proof_ys: Some(vec![proof_y]),
                change_blinded_messages: None,
            }),
        );
        db.add_saga(saga).await.unwrap();

        // Store melt quote
        let mut melt_quote = test_melt_quote();
        melt_quote.id = quote_id.clone();
        db.add_melt_quote(melt_quote).await.unwrap();

        // Mock: quote is Pending (no payment_proof)
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
            quote: quote_id,
            state: MeltQuoteState::Pending,
            expiry: 9999999999,
            fee_reserve: Amount::from(10),
            amount: Amount::from(100),
            request: Some("lnbc100...".to_string()),
            payment_preimage: None,
            change: None,
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
        }));

        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;
        let result = wallet
            .resume_melt_saga(&db.get_saga(&saga_id).await.unwrap().unwrap())
            .await
            .unwrap();

        // Should skip (None returned for pending)
        assert!(result.is_none());

        // Proofs should still be reserved
        let reserved = db.get_reserved_proofs(&saga_id).await.unwrap();
        assert_eq!(reserved.len(), 1);

        // Saga should still exist
        assert!(db.get_saga(&saga_id).await.unwrap().is_some());
        let transactions = db.list_transactions(None, None, None).await.unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].status, TransactionStatus::Pending);
    }

    /// A pass that finds the payment pending stores that on the quote. When the
    /// payment then fails, no saga is left to correct it, so compensation must.
    #[tokio::test]
    async fn test_recover_melt_failed_after_pending_clears_pending_quote() {
        for failed_state in [MeltQuoteState::Unpaid, MeltQuoteState::Failed] {
            let db = create_test_db().await;
            let mint_url = test_mint_url();
            let saga_id = uuid::Uuid::new_v4();
            let quote_id = format!("test_melt_quote_{}", uuid::Uuid::new_v4());

            let proof_info =
                test_proof_info(test_keyset_id(), 100, mint_url.clone(), State::Unspent);
            let proof_y = proof_info.y;
            db.update_proofs(vec![proof_info], vec![]).await.unwrap();
            db.reserve_proofs(vec![proof_y], &saga_id).await.unwrap();
            db.add_saga(WalletSaga::new(
                saga_id,
                WalletSagaState::Melt(MeltSagaState::MeltRequested),
                Amount::from(100),
                mint_url,
                CurrencyUnit::Sat,
                OperationData::Melt(MeltOperationData {
                    quote_id: quote_id.clone(),
                    amount: Amount::from(100),
                    fee_reserve: Amount::from(10),
                    counter_start: None,
                    counter_end: None,
                    change_amount: None,
                    metadata: HashMap::new(),
                    final_proof_ys: Some(vec![proof_y]),
                    change_blinded_messages: None,
                }),
            ))
            .await
            .unwrap();
            let mut melt_quote = test_melt_quote();
            melt_quote.id = quote_id.clone();
            db.add_melt_quote(melt_quote).await.unwrap();
            db.reserve_melt_quote(&quote_id, &saga_id).await.unwrap();

            let mock_client = Arc::new(MockMintConnector::new());
            let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
            let report_state = |state| {
                mock_client.set_melt_quote_status_response(Ok(MeltQuoteBolt11Response {
                    quote: quote_id.clone(),
                    state,
                    expiry: 9999999999,
                    fee_reserve: Amount::from(10),
                    amount: Amount::from(100),
                    request: Some("lnbc100...".to_string()),
                    payment_preimage: None,
                    change: None,
                    unit: Some(CurrencyUnit::Sat),
                    method: PaymentMethod::BOLT11,
                }))
            };

            report_state(MeltQuoteState::Pending);
            let report = wallet.recover_incomplete_sagas().await.unwrap();
            assert_eq!(report.skipped, 1);
            assert_eq!(wallet.get_pending_melt_quotes().await.unwrap().len(), 1);

            report_state(failed_state);
            let report = wallet.recover_incomplete_sagas().await.unwrap();
            assert_eq!(report.compensated, 1);

            let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
            assert_eq!(
                quote.state,
                MeltQuoteState::Unpaid,
                "mint reported {failed_state:?}"
            );
            assert_eq!(quote.used_by_operation, None);
            assert!(wallet.get_pending_melt_quotes().await.unwrap().is_empty());
            assert!(db.get_saga(&saga_id).await.unwrap().is_none());
            let unspent = db
                .get_proofs(None, None, Some(vec![State::Unspent]), None)
                .await
                .unwrap();
            assert_eq!(unspent.len(), 1);
        }
    }
}
