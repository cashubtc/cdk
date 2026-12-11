//! Federated Bark operation application, payment observation bridging, and recovery mutations.

use cdk_common::bitcoin::hashes::{sha256, Hash};
use cdk_common::database;
use cdk_common::database::mint::{
    FederationJournalEntryKey, FederationPaymentObservationSelection,
};
use cdk_common::federation::{
    FederationJournalEntry, FederationMeltQuotePaymentObservation,
    FederationMintQuotePaymentObservation, FederationOperation, FederationOperationId,
    FederationOperationStatus, FederationPaymentObservation, FederationPaymentObservationContext,
    FederationPaymentObservationRecord, MemberId,
};
use cdk_common::payment::PaymentIdentifier;
use cdk_common::{Amount, CurrencyUnit, MintQuoteState};
use cdk_federation_bark::{
    FederationBarkCpfpPackageSet, FederationBarkCpfpPublication, FederationBarkOperation,
    FederationBarkRecoveryState, FederationBarkSemanticPhase,
};

use super::application::{
    finish_federation_apply_transaction, mint_quote_payments_are_final,
    settle_paid_mint_quote_application,
};
use super::helpers::quote_id_from_federation;
use super::projection;
use crate::mint::Mint;
use crate::Error;

/// Whether the quote a payment observation names is final, so the
/// observation is not recorded: nothing it says can change the quote.
///
/// Quote state is consensus state (every member stores it and the
/// materialized-state digest covers it), so every member decides alike. A
/// final quote's earlier observations are retired, and a member may already
/// have deleted them; recording a replay of one would differ between
/// members that deleted it and members that did not.
async fn payment_observation_quote_is_final(
    tx: &mut database::mint::DynMintTransaction,
    observation: &FederationPaymentObservation,
) -> Result<bool, Error> {
    let quote_id = quote_id_from_federation(observation.quote())?;
    Ok(match observation.context() {
        FederationPaymentObservationContext::MintQuote => tx
            .get_mint_quote(&quote_id)
            .await?
            .is_some_and(|quote| mint_quote_payments_are_final(&quote)),
        FederationPaymentObservationContext::MeltQuote => tx
            .get_melt_quote(&quote_id)
            .await?
            .is_some_and(|quote| quote.state == cdk_common::MeltQuoteState::Paid),
    })
}

/// Record a payment observation unless its quote is final.
async fn record_live_payment_observation(
    tx: &mut database::mint::DynMintTransaction,
    record: &FederationPaymentObservationRecord,
) -> Result<(), Error> {
    if !payment_observation_quote_is_final(tx, &record.observation).await? {
        tx.add_federation_payment_observation(record, None).await?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub(super) struct FederationBarkResultObservationKey {
    pub(super) action_id: cdk_federation_bark::FederationBarkActionId,
    pub(super) status: cdk_federation_bark::FederationBarkObservationStatus,
    pub(super) payment_hash: cdk_federation_bark::FederationBarkDigest,
    pub(super) source_scope: cdk_federation_bark::FederationBarkDigest,
    pub(super) amount: Amount,
    pub(super) fee: Amount,
    pub(super) result_hash: cdk_federation_bark::FederationBarkDigest,
}

const FEDERATION_BARK_CERTIFICATE_OBSERVATION_ID_DOMAIN: &[u8] =
    b"cdk/federation/bark-certificate-observation-id/v1";

enum FederationBarkRecoveryMutation {
    Reserve {
        package_set: FederationBarkCpfpPackageSet,
    },
    Publish {
        package_set: FederationBarkCpfpPackageSet,
        registered_operation_id: FederationOperationId,
        publication: FederationBarkCpfpPublication,
    },
}

fn federation_bark_certificate_observation_id(
    operation_id: FederationOperationId,
    observer: MemberId,
) -> FederationOperationId {
    let mut bytes =
        Vec::with_capacity(FEDERATION_BARK_CERTIFICATE_OBSERVATION_ID_DOMAIN.len() + 32 + 2);
    bytes.extend_from_slice(FEDERATION_BARK_CERTIFICATE_OBSERVATION_ID_DOMAIN);
    bytes.extend_from_slice(&operation_id.to_bytes());
    bytes.extend_from_slice(&observer.get().to_be_bytes());
    FederationOperationId::from_bytes(sha256::Hash::hash(&bytes).to_byte_array())
}

#[cfg(test)]
pub(super) fn federation_bark_matching_result_observers(
    projection: &cdk_federation_bark::FederationBarkProjectionSnapshot,
    key: FederationBarkResultObservationKey,
) -> std::collections::BTreeSet<MemberId> {
    projection
        .observations
        .iter()
        .filter_map(|record| match &record.operation {
            cdk_federation_bark::FederationBarkOperation::MemberObservation(observation)
                if observation.action_id == key.action_id
                    && observation.status == key.status
                    && observation.payment_hash == Some(key.payment_hash)
                    && observation.source_scope == key.source_scope
                    && observation.amount == key.amount
                    && observation.fee == key.fee
                    && observation.result_hash == key.result_hash =>
            {
                Some(observation.observer)
            }
            _ => None,
        })
        .collect()
}

#[derive(Debug, Clone)]
pub(super) enum FederationBarkPaymentObservationTemplate {
    Mint(FederationMintQuotePaymentObservation),
    Melt(FederationMeltQuotePaymentObservation),
}

impl FederationBarkPaymentObservationTemplate {
    fn with_observer(&self, observer: MemberId) -> FederationPaymentObservation {
        match self {
            Self::Mint(template) => {
                let mut observation = template.clone();
                observation.observer = observer;
                FederationPaymentObservation::MintQuote(observation)
            }
            Self::Melt(template) => {
                let mut observation = template.clone();
                observation.observer = observer;
                FederationPaymentObservation::MeltQuote(observation)
            }
        }
    }
}

pub(super) fn federation_bark_result_payment_records(
    action_observations: &[cdk_federation_bark::FederationBarkObservationRecord],
    expected: &cdk_federation_bark::FederationBarkMemberObservation,
    required_bark_observers: u16,
    template: &FederationBarkPaymentObservationTemplate,
) -> Vec<FederationPaymentObservationRecord> {
    let Some(payment_hash) = expected.payment_hash else {
        return Vec::new();
    };
    let key = FederationBarkResultObservationKey {
        action_id: expected.action_id,
        status: expected.status,
        payment_hash,
        source_scope: expected.source_scope,
        amount: expected.amount,
        fee: expected.fee,
        result_hash: expected.result_hash,
    };
    let mut matching_by_observer = std::collections::BTreeMap::new();
    for record in action_observations {
        let FederationBarkOperation::MemberObservation(candidate) = &record.operation else {
            continue;
        };
        if candidate.quote.as_deref() != expected.quote.as_deref()
            || candidate.action_id != key.action_id
            || candidate.status != key.status
            || candidate.payment_hash != Some(key.payment_hash)
            || candidate.source_scope != key.source_scope
            || candidate.amount != key.amount
            || candidate.fee != key.fee
            || candidate.result_hash != key.result_hash
        {
            continue;
        }
        matching_by_observer
            .entry(candidate.observer)
            .and_modify(
                |existing: &mut &cdk_federation_bark::FederationBarkObservationRecord| {
                    if record.operation_index < existing.operation_index {
                        *existing = record;
                    }
                },
            )
            .or_insert(record);
    }
    if matching_by_observer.len() < usize::from(required_bark_observers) {
        return Vec::new();
    }

    let mut records = matching_by_observer
        .into_iter()
        .map(|(observer, record)| FederationPaymentObservationRecord {
            operation_id: record.operation_id,
            operation_index: record.operation_index,
            observation: template.with_observer(observer),
        })
        .collect::<Vec<_>>();
    records.sort_by_key(|record| record.operation_index);
    records
}

impl Mint {
    /// Return the replaceable receive-worker actor for one applied Bark receive intent.
    pub async fn federation_bark_receive_actor(
        &self,
        operation_id: FederationOperationId,
    ) -> Result<MemberId, Error> {
        let config = self
            .effective_federation_config()
            .await?
            .ok_or(Error::Internal)?;
        let entry = self
            .localstore
            .get_federation_journal_entry(FederationJournalEntryKey::Operation(operation_id), None)
            .await?
            .ok_or(Error::Internal)?;
        if entry.status() != FederationOperationStatus::Applied
            || !matches!(
                projection::bark_operation(&entry.envelope.operation),
                Ok(cdk_federation_bark::FederationBarkOperation::ReceiveIntent(
                    _
                ))
            )
        {
            return Err(Error::Internal);
        }
        let author = entry
            .envelope
            .verify_authorization(config.public_config())?;
        self.federation_external_action_lease_actor(&config, author, entry.index)
            .await
    }

    async fn federation_bark_result_payment_records(
        &self,
        entry: &FederationJournalEntry,
        observation: &cdk_federation_bark::FederationBarkMemberObservation,
    ) -> Result<Vec<FederationPaymentObservationRecord>, Error> {
        let config = self
            .effective_federation_config()
            .await?
            .ok_or(Error::Internal)?;
        let store = self.federation_bark_store()?;
        let mut observations = store
            .bark_action_observations(observation.action_id)
            .await?;
        if !observations
            .iter()
            .any(|record| record.operation_id == entry.operation_id)
        {
            observations.push(cdk_federation_bark::FederationBarkObservationRecord {
                operation_id: entry.operation_id,
                operation_index: entry.index,
                operation: FederationBarkOperation::MemberObservation(observation.clone()),
            });
        }

        let Some(action) = store.bark_action(observation.action_id).await? else {
            return Err(Error::Internal);
        };
        let Some(template) = self
            .federation_bark_payment_observation_template(&action, observation)
            .await?
        else {
            return Ok(Vec::new());
        };
        Ok(federation_bark_result_payment_records(
            &observations,
            observation,
            config.public_config().threshold_params.signature_threshold,
            &template,
        ))
    }

    async fn federation_bark_certificate_payment_records(
        &self,
        entry: &FederationJournalEntry,
        certificate: &cdk_federation_bark::FederationBarkEvidenceCertificate,
    ) -> Result<Vec<FederationPaymentObservationRecord>, Error> {
        let observer = certificate
            .attestations
            .first()
            .map(|attestation| attestation.signer)
            .ok_or(Error::Internal)?;
        let observation = certificate.observation_for(observer);
        let action = self
            .federation_bark_action(certificate.binding.action_id)
            .await?
            .ok_or(Error::Internal)?;
        let template = self
            .federation_bark_payment_observation_template(&action, &observation)
            .await?
            .ok_or(Error::Internal)?;
        Ok(certificate
            .signers()
            .map(|observer| FederationPaymentObservationRecord {
                operation_id: federation_bark_certificate_observation_id(
                    entry.operation_id,
                    observer,
                ),
                operation_index: entry.index,
                observation: template.with_observer(observer),
            })
            .collect())
    }

    async fn federation_bark_transition_certificate_payment_records(
        &self,
        entry: &FederationJournalEntry,
        transition: &cdk_federation_bark::FederationBarkActionTransition,
    ) -> Result<Vec<FederationPaymentObservationRecord>, Error> {
        let certificate = transition
            .evidence_certificate
            .as_deref()
            .ok_or(Error::Internal)?;
        let observer = certificate
            .attestations
            .first()
            .map(|attestation| attestation.signer)
            .ok_or(Error::Internal)?;
        let observation = certificate.observation_for(observer);
        let current = self
            .federation_bark_action(transition.action_id)
            .await?
            .ok_or(Error::Internal)?;
        let operation = FederationBarkOperation::ActionTransition(transition.clone());
        let action = current.advanced(entry, &operation)?;
        let template = self
            .federation_bark_payment_observation_template(&action, &observation)
            .await?
            .ok_or(Error::Internal)?;
        Ok(certificate
            .signers()
            .map(|observer| FederationPaymentObservationRecord {
                operation_id: federation_bark_certificate_observation_id(
                    entry.operation_id,
                    observer,
                ),
                operation_index: entry.index,
                observation: template.with_observer(observer),
            })
            .collect())
    }

    async fn federation_bark_payment_observation_template(
        &self,
        action: &cdk_federation_bark::FederationBarkActionRecord,
        observation: &cdk_federation_bark::FederationBarkMemberObservation,
    ) -> Result<Option<FederationBarkPaymentObservationTemplate>, Error> {
        match (action.phase, observation.status) {
            (
                cdk_federation_bark::FederationBarkSemanticPhase::ReceiveClaimed,
                cdk_federation_bark::FederationBarkObservationStatus::Succeeded,
            ) => {
                let FederationBarkOperation::ActionTransition(transition) = &action.operation
                else {
                    return Err(Error::Internal);
                };
                let intent = self
                    .federation_bark_receive_intent(action.origin_operation_id)
                    .await?
                    .ok_or(Error::Internal)?;
                let quote_id =
                    quote_id_from_federation(observation.quote.as_deref().ok_or(Error::Internal)?)?;
                let quote = self
                    .localstore
                    .get_mint_quote(&quote_id)
                    .await?
                    .ok_or(Error::UnknownQuote)?;
                let spendable = transition
                    .vtxo_transitions
                    .iter()
                    .filter(|mutation| {
                        mutation.previous_state.is_none()
                            && mutation.new_state
                                == cdk_federation_bark::FederationBarkVtxoState::Spendable
                    })
                    .try_fold(Amount::ZERO, |sum, mutation| {
                        sum.checked_add(mutation.amount).ok_or(Error::Internal)
                    })?;
                if !quote.payment_method.is_bolt11()
                    || quote.unit != CurrencyUnit::Sat
                    || spendable != observation.amount
                    || spendable < intent.cashu_amount
                {
                    return Err(Error::InvalidPaymentRequest);
                }
                Ok(Some(FederationBarkPaymentObservationTemplate::Mint(
                    FederationMintQuotePaymentObservation {
                        quote: quote.id.to_string(),
                        observer: observation.observer,
                        method: quote.payment_method.clone(),
                        state: MintQuoteState::Paid,
                        amount_paid: intent.cashu_amount,
                        amount_issued: Amount::ZERO,
                        payment_id: Some(PaymentIdentifier::QuoteId(quote.id.clone())),
                        payment_proof: None,
                    },
                )))
            }
            (
                cdk_federation_bark::FederationBarkSemanticPhase::PaymentSucceeded,
                cdk_federation_bark::FederationBarkObservationStatus::Succeeded,
            ) => {
                let FederationBarkOperation::ActionTransition(transition) = &action.operation
                else {
                    return Err(Error::Internal);
                };
                let plan_entry = self
                    .localstore
                    .get_federation_journal_entry(
                        FederationJournalEntryKey::Operation(transition.plan_operation_id),
                        None,
                    )
                    .await?
                    .ok_or(Error::Internal)?;
                let FederationBarkOperation::ActionPlan(plan) =
                    projection::bark_operation(&plan_entry.envelope.operation)?
                else {
                    return Err(Error::Internal);
                };
                cdk_federation_bark::validate_federation_bark_send_succeeded_result(
                    &plan, transition,
                )?;
                let proof = transition
                    .artifacts
                    .iter()
                    .find(|artifact| {
                        artifact.kind == cdk_federation_bark::FederationBarkArtifactKind::Proof
                    })
                    .ok_or(Error::Internal)?;
                self.federation_bark_melt_payment_template(
                    observation,
                    &plan,
                    cdk_common::MeltQuoteState::Paid,
                    Some(crate::util::hex::encode(&proof.bytes)),
                )
                .await
                .map(Some)
            }
            (
                cdk_federation_bark::FederationBarkSemanticPhase::RevocationCompleted,
                cdk_federation_bark::FederationBarkObservationStatus::Failed,
            ) => {
                let FederationBarkOperation::ActionTransition(completed) = &action.operation else {
                    return Err(Error::Internal);
                };
                let revocation_entry = self
                    .localstore
                    .get_federation_journal_entry(
                        FederationJournalEntryKey::Operation(completed.plan_operation_id),
                        None,
                    )
                    .await?
                    .ok_or(Error::Internal)?;
                let FederationBarkOperation::ActionPlan(revocation) =
                    projection::bark_operation(&revocation_entry.envelope.operation)?
                else {
                    return Err(Error::Internal);
                };
                if revocation.kind()
                    != cdk_federation_bark::FederationBarkActionKind::FailedSendRevocation
                {
                    return Err(Error::Internal);
                }
                let failed_entry = self
                    .localstore
                    .get_federation_journal_entry(
                        FederationJournalEntryKey::Operation(revocation.predecessor_operation_id),
                        None,
                    )
                    .await?
                    .ok_or(Error::Internal)?;
                let FederationBarkOperation::ActionTransition(failed) =
                    projection::bark_operation(&failed_entry.envelope.operation)?
                else {
                    return Err(Error::Internal);
                };
                let plan_entry = self
                    .localstore
                    .get_federation_journal_entry(
                        FederationJournalEntryKey::Operation(failed.plan_operation_id),
                        None,
                    )
                    .await?
                    .ok_or(Error::Internal)?;
                let FederationBarkOperation::ActionPlan(plan) =
                    projection::bark_operation(&plan_entry.envelope.operation)?
                else {
                    return Err(Error::Internal);
                };
                self.federation_bark_melt_payment_template(
                    observation,
                    &plan,
                    cdk_common::MeltQuoteState::Failed,
                    Some(completed.result_hash.to_hex()),
                )
                .await
                .map(Some)
            }
            _ => Ok(None),
        }
    }

    async fn federation_bark_melt_payment_template(
        &self,
        observation: &cdk_federation_bark::FederationBarkMemberObservation,
        plan: &cdk_federation_bark::FederationBarkActionPlan,
        state: cdk_common::MeltQuoteState,
        payment_proof: Option<String>,
    ) -> Result<FederationBarkPaymentObservationTemplate, Error> {
        let cdk_federation_bark::FederationBarkActionPlanPayload::LightningSend {
            payment_hash,
            external_amount,
            fee_amount,
            ..
        } = &plan.payload
        else {
            return Err(Error::Internal);
        };
        let quote_id =
            quote_id_from_federation(observation.quote.as_deref().ok_or(Error::Internal)?)?;
        let quote = self
            .localstore
            .get_melt_quote(&quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;
        if !quote.payment_method.is_bolt11()
            || quote.unit != CurrencyUnit::Sat
            || observation.payment_hash != Some(*payment_hash)
            || observation.amount != *external_amount
            || observation.fee != *fee_amount
        {
            return Err(Error::InvalidPaymentRequest);
        }
        Ok(FederationBarkPaymentObservationTemplate::Melt(
            FederationMeltQuotePaymentObservation {
                quote: quote.id.to_string(),
                observer: observation.observer,
                method: quote.payment_method.clone(),
                state,
                amount: quote.amount().into(),
                fee_reserve: quote.fee_reserve().into(),
                total_spent: match state {
                    cdk_common::MeltQuoteState::Paid => Some(
                        external_amount
                            .checked_add(*fee_amount)
                            .ok_or(Error::AmountOverflow)?,
                    ),
                    _ => None,
                },
                payment_id: Some(PaymentIdentifier::PaymentHash(payment_hash.to_bytes())),
                payment_proof,
            },
        ))
    }

    pub(super) async fn apply_federation_bark(
        &self,
        entry: &FederationJournalEntry,
        operation: &FederationBarkOperation,
    ) -> Result<(), Error> {
        operation.validate()?;
        if self
            .federation_bark_operation_recorded(entry, operation)
            .await?
        {
            // The projection already holds this exact operation, committed
            // together with its payment and recovery effects. An operation
            // re-ordered after its validity window is already applied; its
            // validation against the action's current phase would fail.
            let transaction = self.localstore.begin_transaction().await?;
            return finish_federation_apply_transaction(transaction, entry, Ok(())).await;
        }
        self.validate_federation_bark_operation_submission(operation, Some(entry.index))
            .await?;
        if let FederationBarkOperation::ReceiveIntent(intent) = operation {
            let runtime_config = self.federation_config().ok_or(Error::Internal)?;
            intent.validate_secret_acknowledgements(runtime_config.public_config())?;
        }
        let application = match &entry.envelope.operation {
            FederationOperation::Application(application) => application,
            _ => return Err(Error::Internal),
        };
        let payment_records = match operation {
            FederationBarkOperation::MemberObservation(observation) => {
                self.federation_bark_result_payment_records(entry, observation)
                    .await?
            }
            FederationBarkOperation::EvidenceCertificate(certificate) => {
                self.federation_bark_certificate_payment_records(entry, certificate)
                    .await?
            }
            FederationBarkOperation::ActionTransition(transition)
                if transition.evidence_certificate.is_some() =>
            {
                self.federation_bark_transition_certificate_payment_records(entry, transition)
                    .await?
            }
            FederationBarkOperation::ReceiveIntent(_)
            | FederationBarkOperation::ReceivePrepared(_)
            | FederationBarkOperation::ActionPlan(_)
            | FederationBarkOperation::ActionTransition(_) => Vec::new(),
        };
        let representative = payment_records
            .iter()
            .find(|record| record.operation_id == entry.operation_id)
            .or_else(|| payment_records.last())
            .cloned();
        let recovery_mutation = self.federation_bark_recovery_mutation(operation).await?;

        if let Some((representative, FederationPaymentObservation::MeltQuote(observation))) =
            representative
                .as_ref()
                .map(|record| (record, &record.observation))
        {
            // Bark melt payment evidence: the projection rows, every
            // observation and the melt outcome commit together with the
            // applied mark, or not at all.
            let config = self
                .effective_federation_config()
                .await?
                .ok_or(Error::Internal)?;
            let mut transaction = self.localstore.begin_transaction().await?;
            let outcome = async {
                transaction
                    .apply_federation_application_operation(entry, application)
                    .await?;
                for record in &payment_records {
                    record_live_payment_observation(&mut transaction, record).await?;
                }

                self.apply_federation_melt_quote_payment_record_in_transaction(
                    &mut transaction,
                    &config,
                    entry,
                    observation,
                    representative,
                )
                .await
            }
            .await;
            let notifications =
                finish_federation_apply_transaction(transaction, entry, outcome).await?;
            notifications.publish(&self.pubsub_manager);
            return Ok(());
        }

        let history_start = if matches!(
            representative.as_ref().map(|record| &record.observation),
            Some(FederationPaymentObservation::MintQuote(_))
        ) {
            self.federation_history_start().await?
        } else {
            None
        };
        let mut transaction = self.localstore.begin_transaction().await?;
        let outcome = async {
            transaction
                .apply_federation_application_operation(entry, application)
                .await?;
            if let Some(mutation) = recovery_mutation {
                Self::apply_federation_bark_recovery_mutation(&mut transaction, entry, mutation)
                    .await?;
            }
            for record in &payment_records {
                record_live_payment_observation(&mut transaction, record).await?;
            }
            let mut paid_notification = None;
            if let Some(FederationPaymentObservation::MintQuote(observation)) =
                representative.as_ref().map(|record| &record.observation)
            {
                let quote_id = quote_id_from_federation(&observation.quote)?;
                let mut quote = transaction
                    .get_mint_quote(&quote_id)
                    .await?
                    .ok_or(Error::UnknownQuote)?;
                let observations = transaction
                    .get_federation_payment_observations(
                        FederationPaymentObservationSelection::Live {
                            context: FederationPaymentObservationContext::MintQuote,
                            quote: &observation.quote,
                        },
                    )
                    .await?
                    .into_iter()
                    .map(|observation| observation.record)
                    .collect::<Vec<_>>();
                if let Some(amount_paid) = self
                    .apply_mint_payment_observations_to_quote(
                        &mut transaction,
                        &mut quote,
                        &observations,
                        history_start,
                    )
                    .await?
                {
                    paid_notification = Some(((*quote).clone(), amount_paid));
                }
                settle_paid_mint_quote_application(&mut transaction, &quote, entry.index).await?;
            }
            Ok(paid_notification)
        }
        .await;
        let paid_notification =
            finish_federation_apply_transaction(transaction, entry, outcome).await?;
        if let Some((quote, amount_paid)) = paid_notification {
            self.pubsub_manager.mint_quote_payment(&quote, amount_paid);
        }
        Ok(())
    }

    /// Whether the Bark projection recorded `entry`'s operation id for its
    /// action (as the action origin, a transition or an observation), or the
    /// action is retired.
    async fn federation_bark_operation_recorded(
        &self,
        entry: &FederationJournalEntry,
        operation: &FederationBarkOperation,
    ) -> Result<bool, Error> {
        let store = self.federation_bark_store()?;
        let action_id = operation.action_id();
        let Some(action) = store.bark_action(action_id).await? else {
            return Ok(false);
        };
        // A retired action changes no more. Its transitions and observations
        // may already be deleted, so this is decided from the action alone.
        if action.retired_operation_index().is_some()
            || action.origin_operation_id == entry.operation_id
            || store
                .bark_action_transitions(action_id)
                .await?
                .iter()
                .any(|transition| transition.operation_id == entry.operation_id)
        {
            return Ok(true);
        }
        Ok(store
            .bark_action_observations(action_id)
            .await?
            .iter()
            .any(|observation| observation.operation_id == entry.operation_id))
    }

    async fn federation_bark_recovery_mutation(
        &self,
        operation: &FederationBarkOperation,
    ) -> Result<Option<FederationBarkRecoveryMutation>, Error> {
        let FederationBarkOperation::ActionTransition(transition) = operation else {
            return Ok(None);
        };
        match transition.phase {
            FederationBarkSemanticPhase::ExitRegistered => {
                let package_sets = transition
                    .artifacts
                    .iter()
                    .filter_map(|artifact| {
                        FederationBarkCpfpPackageSet::from_artifact(artifact).ok()
                    })
                    .collect::<Vec<_>>();
                let [package_set] = package_sets.as_slice() else {
                    return Err(Error::Internal);
                };
                Ok(Some(FederationBarkRecoveryMutation::Reserve {
                    package_set: package_set.clone(),
                }))
            }
            FederationBarkSemanticPhase::ExitPublished => {
                let publications = transition
                    .artifacts
                    .iter()
                    .filter_map(|artifact| {
                        FederationBarkCpfpPublication::from_artifact(artifact).ok()
                    })
                    .collect::<Vec<_>>();
                let [publication] = publications.as_slice() else {
                    return Err(Error::Internal);
                };
                let registered_operation_id = self
                    .federation_bark_store()?
                    .bark_action_transitions(transition.action_id)
                    .await?
                    .iter()
                    .find(|record| {
                        record.action_id == transition.action_id
                            && record.phase == FederationBarkSemanticPhase::ExitRegistered
                    })
                    .map(|record| record.operation_id)
                    .ok_or(Error::Internal)?;
                let registered_entry = self
                    .localstore()
                    .get_federation_journal_entry(
                        FederationJournalEntryKey::Operation(registered_operation_id),
                        None,
                    )
                    .await?
                    .ok_or(Error::Internal)?;
                let FederationBarkOperation::ActionTransition(registered) =
                    projection::bark_operation(&registered_entry.envelope.operation)?
                else {
                    return Err(Error::Internal);
                };
                let package_sets = registered
                    .artifacts
                    .iter()
                    .filter_map(|artifact| {
                        FederationBarkCpfpPackageSet::from_artifact(artifact).ok()
                    })
                    .collect::<Vec<_>>();
                let [package_set] = package_sets.as_slice() else {
                    return Err(Error::Internal);
                };
                let expected = FederationBarkCpfpPublication::new(
                    package_set,
                    publication.signed_children.clone(),
                )?;
                if publication != &expected {
                    return Err(Error::Internal);
                }
                Ok(Some(FederationBarkRecoveryMutation::Publish {
                    package_set: package_set.clone(),
                    registered_operation_id,
                    publication: publication.clone(),
                }))
            }
            _ => Ok(None),
        }
    }

    async fn apply_federation_bark_recovery_mutation(
        transaction: &mut database::mint::DynMintTransaction,
        entry: &FederationJournalEntry,
        mutation: FederationBarkRecoveryMutation,
    ) -> Result<(), Error> {
        let mut recovery_state = cdk_common::federation::FederationStoredState::<
            FederationBarkRecoveryState,
        >::load(transaction)
        .await?;
        match mutation {
            FederationBarkRecoveryMutation::Reserve { package_set } => {
                let outpoints = package_set
                    .packages
                    .iter()
                    .flat_map(|package| &package.recovery_inputs)
                    .map(|input| input.outpoint)
                    .collect::<Vec<_>>();
                if recovery_state.reserve(&package_set, entry.operation_id)? {
                    cdk_common::federation::reserve_federation_chain_utxos_in_tx(
                        transaction,
                        &outpoints,
                    )
                    .await?;
                } else {
                    let chain_state = cdk_common::federation::load_federation_chain_utxos_in_tx(
                        transaction,
                        &outpoints,
                    )
                    .await?;
                    if outpoints.iter().any(|outpoint| {
                        chain_state.utxo(*outpoint).is_none_or(|utxo| {
                            utxo.state
                                != cdk_common::federation::FederationWalletUtxoState::Reserved
                        })
                    }) {
                        return Err(Error::Internal);
                    }
                }
            }
            FederationBarkRecoveryMutation::Publish {
                package_set,
                registered_operation_id,
                publication,
            } => {
                let expected = FederationBarkCpfpPublication::new(
                    &package_set,
                    publication.signed_children.clone(),
                )?;
                if publication != expected {
                    return Err(Error::Internal);
                }
                let outpoints = package_set
                    .packages
                    .iter()
                    .flat_map(|package| &package.recovery_inputs)
                    .map(|input| input.outpoint)
                    .collect::<Vec<_>>();
                if recovery_state.publish(
                    &package_set,
                    registered_operation_id,
                    entry.operation_id,
                    entry.index,
                )? {
                    cdk_common::federation::spend_reserved_federation_chain_utxos_in_tx(
                        transaction,
                        &outpoints,
                        entry.index,
                    )
                    .await?;
                } else {
                    let chain_state = cdk_common::federation::load_federation_chain_utxos_in_tx(
                        transaction,
                        &outpoints,
                    )
                    .await?;
                    if outpoints
                        .iter()
                        .any(|outpoint| !chain_state.is_spent(*outpoint))
                    {
                        return Err(Error::Internal);
                    }
                }
            }
        }
        recovery_state.save(transaction).await
    }
}
