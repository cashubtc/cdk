//! Shared accepted-attempt lookup and signing-retry submission for Bark custody orchestration.

use cdk::federation::{
    FederationBarkActionRecord, FederationBarkOperation, FederationJournalEntry,
    FederationPaymentAdvancement,
};
use cdk::mint::Mint;
use cdk_common::database::mint::FederationJournalEntryKey;

use super::FederatedBarkNode;
use crate::IndexedBarkProjection;

/// Resolve the consensus entry authorizing the action's current custody
/// attempt. The action plan authorizes attempt one; a later attempt is
/// authorized only by its accepted `SigningAttemptAdvanced` transition.
pub async fn accepted_bark_custody_authorization(
    mint: &Mint,
    projection: &IndexedBarkProjection,
    action: &FederationBarkActionRecord,
    plan_entry: &FederationJournalEntry,
) -> Result<FederationJournalEntry, cdk::Error> {
    let operation_id = projection
        .custody_authorization_operation_id(action, plan_entry)
        .ok_or(cdk::Error::Internal)?;
    if operation_id == plan_entry.operation_id {
        return Ok(plan_entry.clone());
    }
    mint.localstore()
        .get_federation_journal_entry(FederationJournalEntryKey::Operation(operation_id), None)
        .await?
        .ok_or(cdk::Error::Internal)
}

/// Submit a consensus-authorized `SigningAttemptAdvanced` retry for `action`
/// when a required custody signer was unavailable.
pub(super) async fn submit_bark_signing_retry(
    state: &dyn FederatedBarkNode,
    action: &FederationBarkActionRecord,
    plan_entry: &FederationJournalEntry,
    phase_label: &'static str,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    let federation = state
        .mint()
        .federation_config()
        .ok_or(cdk::Error::Internal)?;
    let runtime = state.bark_runtime().ok_or(cdk::Error::Internal)?;
    let retry = runtime
        .advance_signing_attempt(action, plan_entry)
        .map_err(|error| error.into_federation_error(phase_label, Some(plan_entry.operation_id)))?;
    let envelope = federation.operation_envelope(super::bark_federation_operation(
        FederationBarkOperation::ActionTransition(retry),
    )?);
    state.submit_envelope(envelope).await?.ensure_accepted()?;
    Ok(FederationPaymentAdvancement::Progressed)
}

/// Handle a custody phase owned by another actor: arm the fallback timer on
/// `observer_fallback_round == 0`, and once `observer_fallback_round > 0`,
/// allow the next canonical actor (from `candidates` if provided, else the
/// full roster) to submit `SigningAttemptAdvanced` to take over execution.
pub(super) async fn submit_bark_actor_failover(
    state: &dyn FederatedBarkNode,
    action: &FederationBarkActionRecord,
    plan_entry: &FederationJournalEntry,
    candidates: Option<&[cdk::federation::MemberId]>,
    observer_fallback_round: u32,
    phase_label: &'static str,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    if observer_fallback_round == 0 {
        return Ok(FederationPaymentAdvancement::AwaitingObserverFallback);
    }
    let federation = state
        .mint()
        .federation_config()
        .ok_or(cdk::Error::Internal)?;
    let next_actor = match candidates {
        Some(candidates) => cdk_federation_bark::federation_bark_next_actor_from_candidates(
            candidates,
            action.actor,
        )?,
        None => cdk_federation_bark::federation_bark_next_actor(
            federation.public_config(),
            action.actor,
        )?,
    };
    if federation.member_id() != next_actor {
        return Ok(FederationPaymentAdvancement::AwaitingObserverFallback);
    }
    let runtime = state.bark_runtime().ok_or(cdk::Error::Internal)?;
    let retry = match candidates {
        Some(candidates) => {
            runtime.advance_actor_attempt_from_candidates(action, plan_entry, candidates)
        }
        None => runtime.advance_actor_attempt(action, plan_entry),
    }
    .map_err(|error| error.into_federation_error(phase_label, Some(plan_entry.operation_id)))?;
    let envelope = federation.operation_envelope(super::bark_federation_operation(
        FederationBarkOperation::ActionTransition(retry),
    )?);
    state.submit_envelope(envelope).await?.ensure_accepted()?;
    Ok(FederationPaymentAdvancement::Progressed)
}
