//! Explicit recovery through a nominated delegate.

use std::collections::{BTreeMap, HashSet};

use cdk_common::nutxx::{
    DelegationCheckStateRequest, DelegationCheckStateResponse, DelegationProofState,
};
use cdk_common::wallet::saga::{DelegatedOperationData, DelegatedRequest};
use cdk_common::wallet::{
    KeysetLoadPolicy, MeltSagaState, OperationData, ReceiveOptions, SwapOutput, SwapSagaState,
    WalletSaga, WalletSagaState,
};
use cdk_common::{MeltRequest, PaymentMethod, ProofId, ProofsMethods};
use uuid::Uuid;

use super::nutroot::{check_received_v3_proof, V3Spends};
use super::recovery::{
    OutputRecoveryMode, OutputRecoveryParams, OutputRecoveryResult, RecoveryAction,
};
use crate::nuts::{
    Id, KeySetVersion, LegacyDleq, MeltQuoteState, PreMintSecrets, Proofs, RestoreResponse, State,
    SwapRequest, Token,
};
use crate::{Amount, Error, MeltQuoteResponse, Wallet};

/// Operation to prepare at the explicitly selected delegate.
#[derive(Debug, Clone)]
pub enum DelegatedPayment {
    /// Exchange the issuer's ecash for the delegate's ecash.
    Swap,
    /// Pay a quote created at the delegate.
    Melt {
        /// Payment method of the quote.
        method: PaymentMethod,
        /// Quote ID assigned by the delegate.
        quote_id: String,
        /// For on-chain payments, the selected fee option.
        fee_index: Option<u32>,
    },
}

impl Wallet {
    /// Query state at this delegate for one of the original issuer's full keyset IDs.
    /// Results retain the order and duplicates in `ys`.
    pub async fn delegated_proof_states(
        &self,
        id: Id,
        ys: Vec<ProofId>,
    ) -> Result<Vec<DelegationProofState>, Error> {
        let DelegationCheckStateResponse { states } = self
            .client
            .post_delegation_check_state(DelegationCheckStateRequest { id, ys: ys.clone() })
            .await?;
        if !states.iter().map(|state| state.y).eq(ys) {
            return Err(Error::InvalidMintResponse(
                "delegated proof state order mismatch".into(),
            ));
        }
        Ok(states)
    }

    /// Prepare a recovery operation at this delegate, with the original issuer's cached metadata.
    /// Both wallets must share a local database. Save the signed request and output secrets before submitting it with
    /// [`Self::resume_delegated_payment`].
    pub async fn prepare_delegated_payment(
        &self,
        issuer: &Wallet,
        token: &Token,
        payment: DelegatedPayment,
        options: &ReceiveOptions,
    ) -> Result<Uuid, Error> {
        if token.mint_url()? != issuer.mint_url || issuer.mint_url == self.mint_url {
            return Err(Error::IncorrectMint);
        }
        if !std::sync::Arc::ptr_eq(&self.localstore, &issuer.localstore) {
            return Err(Error::InvalidOperationState);
        }
        if token.unit().as_ref() != Some(&self.unit) || issuer.unit != self.unit {
            return Err(Error::UnsupportedUnit);
        }
        let primary = issuer
            .localstore
            .get_mint(issuer.mint_url.clone())
            .await?
            .and_then(|info| info.nuts.nutxx)
            .ok_or(Error::DelegationInactive)?;
        if !primary.supported
            || !primary
                .delegates
                .iter()
                .any(|delegate| delegate.mint_url == self.mint_url)
        {
            return Err(Error::DelegationInactive);
        }
        let keysets = issuer
            .localstore
            .get_mint_keysets(issuer.mint_url.clone())
            .await?
            .ok_or(Error::DelegationKeyset)?;
        let inputs = token.proofs(&keysets)?;
        super::receive::check_proof_count(inputs.len(), super::MAX_RECEIVE_PROOFS)?;
        if inputs.is_empty()
            || inputs.iter().any(|proof| {
                proof.keyset_id.get_version() != KeySetVersion::Version02
                    || !keysets
                        .iter()
                        .any(|keyset| keyset.id == proof.keyset_id && keyset.unit == self.unit)
            })
        {
            return Err(Error::DelegationKeyset);
        }
        if inputs.ys()?.into_iter().collect::<HashSet<_>>().len() != inputs.len() {
            return Err(Error::DuplicateInputs);
        }

        let delegate_info = self.client.get_mint_info().await?;
        let delegated = delegate_info
            .nuts
            .nutxx
            .filter(|settings| settings.supported)
            .and_then(|settings| {
                settings
                    .delegate_for
                    .into_iter()
                    .find(|entry| entry.mint_url == issuer.mint_url)
            })
            .ok_or(Error::DelegationInactive)?;
        if inputs
            .iter()
            .any(|proof| !delegated.keysets.contains(&proof.keyset_id))
        {
            return Err(Error::DelegationKeyset);
        }
        let inputs = issuer
            .verify_received_signatures(inputs, KeysetLoadPolicy::CacheOnly, LegacyDleq::Optional)
            .await?;
        // Check eligibility before reserving issuer proofs in the wallet.
        if !self.delegated_inputs_match(&inputs, State::Unspent).await? {
            return Err(Error::DelegationInactive);
        }
        let rates = keysets
            .into_iter()
            .map(|keyset| (keyset.id, keyset.input_fee_ppk))
            .collect();
        let input_fee = crate::fees::calculate_fee(&inputs.count_by_keyset(), &rates)?.total;
        let total = inputs.total_amount()?;
        let available = total
            .checked_sub(input_fee)
            .ok_or(Error::InsufficientFunds)?;

        let mut keys = V3Spends::new();
        for proof in inputs.iter().filter(|proof| proof.spend_info.is_some()) {
            let spend = check_received_v3_proof(
                proof,
                &options.signing_keys,
                options.v3_min_refund_horizon,
                options
                    .v3_script_path
                    .then_some(options.preimages.as_slice()),
                &delegate_info.nuts.nut10,
            )?;
            keys.insert(proof.secret.v3_point()?, spend);
        }
        let owned = inputs
            .iter()
            .filter(|proof| proof.spend_info.is_none())
            .cloned()
            .collect();
        let owned_keys = issuer.own_v3_keys(&owned).await?;

        let id = self
            .active_keyset_with_policy(KeysetLoadPolicy::Refresh)
            .await?
            .id;
        let (state, request, premint) = match payment {
            DelegatedPayment::Swap => {
                if available == Amount::ZERO {
                    return Err(Error::InsufficientFunds);
                }
                let amounts = self.get_keyset_fees_and_amounts_by_id(id).await?;
                let split = &options.amount_split_target;
                let count = available.split_targeted(split, &amounts)?.len() as u32;
                let end = self.localstore.increment_keyset_counter(&id, count).await?;
                let premint = PreMintSecrets::from_seed(
                    id,
                    end - count,
                    &self.seed,
                    available,
                    split,
                    &amounts,
                )?;
                let mut request = SwapRequest::new(inputs.clone(), premint.blinded_messages());
                Self::sign_v3_swap_inputs(
                    &request.transaction()?,
                    request.inputs_mut(),
                    owned_keys,
                    &keys,
                )?;
                (
                    WalletSagaState::Swap(SwapSagaState::SwapRequested),
                    DelegatedRequest::Swap(request),
                    premint,
                )
            }
            DelegatedPayment::Melt {
                method,
                quote_id,
                fee_index,
            } => {
                let quote = self
                    .client
                    .get_melt_quote_status(method.clone(), &quote_id)
                    .await?;
                validate_quote(self, &quote, &method, &quote_id)?;
                if quote.state() != MeltQuoteState::Unpaid || quote.payment_proof().is_some() {
                    return Err(Error::InvalidOperationState);
                }
                let fee_reserve = match (&quote, fee_index) {
                    (MeltQuoteResponse::Onchain(q), Some(index)) => {
                        q.fee_options
                            .iter()
                            .find(|option| option.fee_index == index)
                            .ok_or(Error::InvalidPaymentRequest)?
                            .fee_reserve
                    }
                    (MeltQuoteResponse::Onchain(_), None) | (_, Some(_)) => {
                        return Err(Error::InvalidPaymentRequest)
                    }
                    (_, None) => quote.fee_reserve(),
                };
                let max_change = available
                    .checked_sub(quote.amount())
                    .ok_or(Error::InsufficientFunds)?;
                let min_change = max_change
                    .checked_sub(fee_reserve)
                    .ok_or(Error::InsufficientFunds)?;
                let count = match u64::from(max_change) {
                    0 => 0,
                    amount => (u64::BITS - (amount - 1).leading_zeros()).max(1),
                };
                let end = self.localstore.increment_keyset_counter(&id, count).await?;
                let premint =
                    PreMintSecrets::from_seed_blank(id, end - count, &self.seed, max_change)?;
                let change = (!premint.is_empty()).then(|| premint.blinded_messages());
                let mut request =
                    MeltRequest::new(quote_id, inputs.clone(), change).prefer_async(true);
                if let Some(index) = fee_index {
                    request = request.fee_index(index);
                }
                let quote_total = quote
                    .amount()
                    .checked_add(fee_reserve)
                    .ok_or(Error::AmountOverflow)?;
                Self::sign_v3_swap_inputs(
                    &request.transaction(quote_total)?,
                    request.inputs_mut(),
                    owned_keys,
                    &keys,
                )?;
                (
                    WalletSagaState::Melt(MeltSagaState::MeltRequested),
                    DelegatedRequest::Melt {
                        method,
                        request,
                        min_change,
                        max_change,
                    },
                    premint,
                )
            }
        };
        let outputs = premint
            .secrets
            .into_iter()
            .map(|p| SwapOutput {
                blinded_message: p.blinded_message,
                secret: p.secret,
                r: p.r,
                derivation_index: p.derivation_index,
                spend_info: None,
            })
            .collect();
        let op = Uuid::now_v7();
        self.localstore
            .add_delegated_saga(WalletSaga::new(
                op,
                state,
                total,
                self.mint_url.clone(),
                self.unit.clone(),
                OperationData::Delegated(Box::new(DelegatedOperationData {
                    issuer: issuer.mint_url.clone(),
                    inputs,
                    request,
                    outputs,
                })),
            ))
            .await?;
        Ok(op)
    }

    /// Resume a prepared delegate operation at this wallet's mint.
    /// Returns false while the payment or receipt of its outputs is unresolved.
    /// Retrying uses the same quote and exact request.
    pub async fn resume_delegated_payment(&self, id: &Uuid) -> Result<bool, Error> {
        let Some(saga) = self.localstore.get_saga(id).await? else {
            return Err(Error::InvalidOperationState);
        };
        if saga.mint_url != self.mint_url || saga.unit != self.unit {
            return Err(Error::IncorrectMint);
        }
        let OperationData::Delegated(data) = &saga.data else {
            return Err(Error::InvalidOperationState);
        };
        Ok(self.resume_delegated_saga(id, data).await? == RecoveryAction::Recovered)
    }

    pub(super) async fn resume_delegated_saga(
        &self,
        id: &Uuid,
        data: &DelegatedOperationData,
    ) -> Result<RecoveryAction, Error> {
        let blinded = data
            .outputs
            .iter()
            .map(|out| out.blinded_message.clone())
            .collect::<Vec<_>>();
        // Restore at the accepting mint before a request can be sent again.
        let restored = if blinded.is_empty() {
            RestoreResponse {
                outputs: Vec::new(),
                signatures: Vec::new(),
            }
        } else {
            self.client
                .post_restore(cdk_common::RestoreRequest {
                    outputs: blinded.clone(),
                })
                .await?
        };
        let (restored, mode, change_range) = match &data.request {
            DelegatedRequest::Swap(request) => {
                let restored = if restored.signatures.is_empty() && restored.outputs.is_empty() {
                    if !self
                        .delegated_inputs_match(&data.inputs, State::Unspent)
                        .await?
                    {
                        return Ok(RecoveryAction::Skipped);
                    }
                    let response = self.client.post_swap(request.clone()).await?;
                    RestoreResponse {
                        outputs: blinded.clone(),
                        signatures: response.signatures,
                    }
                } else {
                    restored
                };
                (restored, OutputRecoveryMode::Complete, None)
            }
            DelegatedRequest::Melt {
                method,
                request,
                min_change,
                max_change,
            } => {
                let quote_id = request.quote_id();
                let mut quote = self
                    .client
                    .get_melt_quote_status(method.clone(), quote_id)
                    .await?;
                validate_quote(self, &quote, method, quote_id)?;
                if quote.state() == MeltQuoteState::Unpaid
                    && quote.payment_proof().is_none()
                    && restored.signatures.is_empty()
                    && restored.outputs.is_empty()
                    && self
                        .delegated_inputs_match(&data.inputs, State::Unspent)
                        .await?
                {
                    quote = self.client.post_melt(method, request.clone()).await?;
                    validate_quote(self, &quote, method, quote_id)?;
                }
                if quote.state() != MeltQuoteState::Paid
                    || !self
                        .delegated_inputs_match(&data.inputs, State::Spent)
                        .await?
                {
                    return Ok(RecoveryAction::Skipped);
                }
                let restored = if restored.signatures.is_empty() && restored.outputs.is_empty() {
                    let signatures = quote.change().cloned().unwrap_or_default();
                    RestoreResponse {
                        outputs: blinded.iter().take(signatures.len()).cloned().collect(),
                        signatures,
                    }
                } else {
                    restored
                };
                (
                    restored,
                    OutputRecoveryMode::Partial,
                    Some((*min_change, *max_change)),
                )
            }
        };
        let params = OutputRecoveryParams {
            blinded_messages: &blinded,
            counter_start: 0,
            counter_end: 0,
        };
        let outputs = match self
            .construct_recovered_outputs(id, "Delegation", params, mode, restored)
            .await?
        {
            OutputRecoveryResult::Restored(outputs) => outputs,
            OutputRecoveryResult::EmptyResponse if change_range.is_some() => Vec::new(),
            _ => return Ok(RecoveryAction::Skipped),
        };
        if let Some((min, max)) = change_range {
            let change = Amount::try_sum(outputs.iter().map(|output| output.proof.amount))?;
            if !(min..=max).contains(&change) {
                return Ok(RecoveryAction::Skipped);
            }
        }
        let completed = self
            .localstore
            .complete_delegated_saga(id, &data.issuer, &data.inputs.ys()?, outputs)
            .await?;
        Ok(if completed {
            RecoveryAction::Recovered
        } else {
            RecoveryAction::Skipped
        })
    }

    async fn delegated_inputs_match(
        &self,
        inputs: &Proofs,
        expected: State,
    ) -> Result<bool, Error> {
        let mut grouped = BTreeMap::<Id, Vec<ProofId>>::new();
        for proof in inputs {
            grouped.entry(proof.keyset_id).or_default().push(proof.y()?);
        }
        for (id, ys) in grouped {
            if self
                .delegated_proof_states(id, ys)
                .await?
                .iter()
                .any(|state| state.state != expected)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn validate_quote(
    wallet: &Wallet,
    quote: &MeltQuoteResponse<String>,
    method: &PaymentMethod,
    quote_id: &str,
) -> Result<(), Error> {
    if quote.quote() != quote_id
        || &quote.method() != method
        || quote.unit().is_some_and(|unit| unit != wallet.unit)
    {
        return Err(Error::InvalidMintResponse(
            "delegate returned an unrelated quote".into(),
        ));
    }
    Ok(())
}

#[cfg(all(test, feature = "mint"))]
mod tests;
