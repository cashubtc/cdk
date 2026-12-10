//! Thin failover loop for exact-byte federated Bitcoin broadcast.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cdk::federation::{
    redact_federation_operator_message, FederationAcceptedTransaction,
    FederationAcceptedTransactionState, FederationTransactionBroadcastIntent,
    FederationTransactionBroadcastObservation, FederationTransactionBroadcastResult,
    FederationTransactionProposalId,
};

use crate::FederationNode;

const BROADCAST_ROUND_INTERVAL: Duration = Duration::from_secs(5);
const BROADCAST_RETRY_DELAY: Duration = Duration::from_secs(5);
const BROADCAST_SUCCESS_RECHECK_DELAY: Duration = Duration::from_secs(60);
const BROADCAST_REJECTION_RECHECK_DELAY: Duration = Duration::from_secs(5 * 60);
const MAX_BROADCAST_DETAIL_BYTES: usize = 512;

#[derive(Debug, Clone, Copy)]
struct LocalRetryState {
    not_before: Instant,
}

/// Member-local liveness scheduler; transaction authority remains in consensus state.
#[derive(Debug, Clone, Default)]
pub struct FederationTransactionBroadcaster {
    retries: Arc<tokio::sync::Mutex<BTreeMap<FederationTransactionProposalId, LocalRetryState>>>,
    state_changed: Arc<tokio::sync::Notify>,
}

impl FederationTransactionBroadcaster {
    pub fn notify_accepted_operation(&self, entry: &cdk::federation::FederationJournalEntry) {
        if entry.status() == cdk::federation::FederationOperationStatus::Applied
            && matches!(
                entry.envelope.operation,
                cdk::federation::FederationOperation::TransactionSigned(_)
                    | cdk::federation::FederationOperation::TransactionBroadcastIntent(_)
            )
        {
            // One permit coalesces state changes, including publication during a round.
            self.state_changed.notify_one();
        }
    }

    pub async fn run_round(&self, state: &FederationNode) -> Result<usize, cdk::Error> {
        self.run_matching(state, None, false).await
    }

    /// Immediately retry only one consensus-authorized transaction using its
    /// exact durably persisted signed bytes. This never constructs a spend or
    /// bypasses transaction policy, signature, or broadcast-authorization state.
    pub async fn run_proposal_now(
        &self,
        state: &FederationNode,
        proposal_id: FederationTransactionProposalId,
    ) -> Result<usize, cdk::Error> {
        self.run_matching(state, Some(proposal_id), true).await
    }

    async fn run_matching(
        &self,
        state: &FederationNode,
        proposal_id: Option<FederationTransactionProposalId>,
        ignore_local_retry_delay: bool,
    ) -> Result<usize, cdk::Error> {
        let (correlation, correlation_id) = match proposal_id {
            Some(proposal_id) => (
                super::latency::FederationLatencyCorrelation::Proposal,
                proposal_id.to_string(),
            ),
            None => (
                super::latency::FederationLatencyCorrelation::Wallet,
                state
                    .mint
                    .federation_config()
                    .map(|runtime| runtime.member_id().to_string())
                    .unwrap_or_else(|| "disabled".to_string()),
            ),
        };
        let timer = super::latency::FederationLatencyTimer::start(
            correlation,
            correlation_id,
            super::latency::FederationLatencyBackend::Bdk,
            super::latency::FederationLatencyDirection::Outgoing,
            super::latency::FederationLatencyPhase::BdkBroadcastRound,
        );
        let result = self
            .run_matching_inner(state, proposal_id, ignore_local_retry_delay)
            .await;
        let outcome = match &result {
            Ok(submitted) if *submitted > 0 => super::latency::FederationLatencyOutcome::Success,
            Ok(_) => super::latency::FederationLatencyOutcome::Skipped,
            Err(_) => super::latency::FederationLatencyOutcome::Error,
        };
        timer.finish(outcome);
        result
    }

    async fn run_matching_inner(
        &self,
        state: &FederationNode,
        proposal_id: Option<FederationTransactionProposalId>,
        ignore_local_retry_delay: bool,
    ) -> Result<usize, cdk::Error> {
        let Some(runtime) = state.mint.federation_config() else {
            return Ok(0);
        };
        state
            .ensure_federation_ready_for_authoritative_read()
            .await?;
        let observer = runtime.member_id();
        let mut transaction_state = state.mint.federation_transaction_state().await?;
        let proposal_ids = transaction_state
            .accepted_transactions()
            .keys()
            .copied()
            .collect::<Vec<_>>();
        let mut submitted = 0usize;

        for accepted_proposal_id in proposal_ids {
            if let Some(target_proposal_id) = proposal_id {
                if accepted_proposal_id != target_proposal_id {
                    continue;
                }
            }
            let Some(accepted) = transaction_state.accepted_transaction(accepted_proposal_id)
            else {
                continue;
            };
            let Some(signed) = &accepted.signed else {
                continue;
            };
            if wallet_for_transaction(state, accepted).is_none() {
                continue;
            }
            if accepted.broadcast.is_none() {
                if accepted.state != FederationAcceptedTransactionState::Signed {
                    continue;
                }
                let envelope = runtime.transaction_broadcast_intent_operation(
                    FederationTransactionBroadcastIntent {
                        proposal_id: signed.proposal_id,
                        txid: signed.txid,
                        settlement_policy: runtime
                            .onchain_transaction_settlement_policy(accepted.proposal.scope)?,
                    },
                );
                state.submit_federation_envelope(envelope).await?;
                submitted = submitted.saturating_add(1);
                // Reload durable consensus state after TransactionBroadcastIntent
                // finality so broadcast only uses the persisted signed bytes
                // authorized by the accepted intent, without skipping a cycle.
                transaction_state = state.mint.federation_transaction_state().await?;
            }
            let Some(accepted) = transaction_state.accepted_transaction(accepted_proposal_id)
            else {
                continue;
            };
            let Some(signed) = &accepted.signed else {
                continue;
            };
            let Some(wallet) = wallet_for_transaction(state, accepted) else {
                continue;
            };
            let Some(broadcast) = accepted.broadcast.as_ref() else {
                continue;
            };
            if accepted.state == FederationAcceptedTransactionState::Confirmed {
                continue;
            }
            let attempt = broadcast
                .observations
                .iter()
                .filter(|record| record.observation.observer == observer)
                .map(|record| record.observation.attempt)
                .max()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| cdk::Error::Custom("broadcast attempt overflow".to_string()))?;

            let confirmation_timer = super::latency::FederationLatencyTimer::start(
                super::latency::FederationLatencyCorrelation::Proposal,
                signed.proposal_id.to_string(),
                super::latency::FederationLatencyBackend::Bdk,
                super::latency::FederationLatencyDirection::Outgoing,
                super::latency::FederationLatencyPhase::BdkConfirmationPoll,
            );
            let confirmation = wallet.transaction_confirmation(signed.txid).await;
            confirmation_timer.finish(match confirmation {
                Some(_) => super::latency::FederationLatencyOutcome::Success,
                None => super::latency::FederationLatencyOutcome::Pending,
            });
            match confirmation_observation_action(accepted, broadcast, observer, confirmation) {
                ConfirmationPollDecision::WaitOrDone => continue,
                ConfirmationPollDecision::SubmitConfirmed(confirmation) => {
                    let observation = FederationTransactionBroadcastObservation {
                        proposal_id: signed.proposal_id,
                        txid: signed.txid,
                        observer,
                        attempt,
                        result: FederationTransactionBroadcastResult::Confirmed {
                            block_hash: confirmation.block_hash,
                            block_height: confirmation.block_height,
                            confirmation_depth: confirmation.confirmation_depth,
                        },
                        detail: None,
                    };
                    submit_observation(state, runtime, observation).await?;
                    submitted = submitted.saturating_add(1);
                    continue;
                }
                ConfirmationPollDecision::NotConfirmed => {}
            }
            if !rebroadcast_is_eligible(accepted, &transaction_state) {
                continue;
            }
            if wallet.ensure_ready(0).await.is_err()
                || (!ignore_local_retry_delay && !self.retry_is_due(signed.proposal_id).await)
            {
                continue;
            }

            let transaction = signed.transaction()?;
            if transaction.compute_txid() != signed.txid {
                return Err(cdk::Error::Custom(
                    "durable signed transaction bytes changed before broadcast".to_string(),
                ));
            }
            let broadcast_timer = super::latency::FederationLatencyTimer::start(
                super::latency::FederationLatencyCorrelation::Proposal,
                signed.proposal_id.to_string(),
                super::latency::FederationLatencyBackend::Bdk,
                super::latency::FederationLatencyDirection::Outgoing,
                super::latency::FederationLatencyPhase::BdkBroadcast,
            );
            let backend_result = wallet.engine().broadcast_classified(transaction).await;
            broadcast_timer.finish(super::latency::FederationLatencyOutcome::from_success(
                backend_result.is_ok(),
            ));
            let (result, detail, delay) = classify_broadcast_attempt(backend_result);
            let observation = FederationTransactionBroadcastObservation {
                proposal_id: signed.proposal_id,
                txid: signed.txid,
                observer,
                attempt,
                result,
                detail,
            };
            submit_observation(state, runtime, observation).await?;
            self.defer(signed.proposal_id, delay).await;
            submitted = submitted.saturating_add(1);
        }
        Ok(submitted)
    }

    async fn retry_is_due(&self, proposal_id: FederationTransactionProposalId) -> bool {
        self.retries
            .lock()
            .await
            .get(&proposal_id)
            .is_none_or(|retry| Instant::now() >= retry.not_before)
    }

    async fn defer(&self, proposal_id: FederationTransactionProposalId, delay: Duration) {
        self.retries.lock().await.insert(
            proposal_id,
            LocalRetryState {
                not_before: Instant::now() + delay,
            },
        );
    }

    pub fn spawn(self, state: FederationNode) {
        if state.mint.federation_config().is_none() || state.federation.onchain_wallets().is_empty()
        {
            return;
        }
        let tasks = state.federation.tasks.clone();
        let stop = tasks.stop_token();
        tasks.spawn("broadcast", true, async move {
            let mut interval = tokio::time::interval(BROADCAST_ROUND_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = interval.tick() => {},
                    _ = self.state_changed.notified() => {},
                }
                match self.run_round(&state).await {
                    Ok(submitted) if submitted > 0 => tracing::debug!(
                        submitted,
                        "Federation transaction broadcaster advanced durable state"
                    ),
                    Ok(_) => {}
                    Err(error) => tracing::warn!(
                        "Federation transaction broadcaster failed; exact-byte retry remains pending: {}",
                        error
                    ),
                }
            }
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfirmationPollDecision {
    WaitOrDone,
    SubmitConfirmed(cdk_bitcoin_wallet::FederatedTransactionConfirmation),
    NotConfirmed,
}

fn confirmation_observation_action(
    accepted: &FederationAcceptedTransaction,
    broadcast: &cdk::federation::FederationTransactionBroadcastState,
    observer: cdk::federation::MemberId,
    confirmation: Option<cdk_bitcoin_wallet::FederatedTransactionConfirmation>,
) -> ConfirmationPollDecision {
    if accepted.state == FederationAcceptedTransactionState::Confirmed {
        return ConfirmationPollDecision::WaitOrDone;
    }
    let Some(confirmation) = confirmation else {
        return ConfirmationPollDecision::NotConfirmed;
    };
    let minimum_confirmations = broadcast.settlement_policy.minimum_confirmations;
    if confirmation.confirmation_depth < minimum_confirmations {
        return ConfirmationPollDecision::WaitOrDone;
    }
    let already_recorded_matching_confirmation = broadcast.observations.iter().any(|record| {
        record.observation.observer == observer
            && matches!(
                record.observation.result,
                FederationTransactionBroadcastResult::Confirmed {
                    block_hash,
                    block_height,
                    confirmation_depth,
                } if block_hash == confirmation.block_hash
                    && block_height == confirmation.block_height
                    && confirmation_depth >= minimum_confirmations
            )
    });
    if already_recorded_matching_confirmation {
        ConfirmationPollDecision::WaitOrDone
    } else {
        ConfirmationPollDecision::SubmitConfirmed(confirmation)
    }
}

fn wallet_for_transaction<'a>(
    state: &'a FederationNode,
    accepted: &FederationAcceptedTransaction,
) -> Option<&'a cdk_bitcoin_wallet::FederatedBdkWallet> {
    state.federation.onchain_wallets().iter().find(|wallet| {
        let scope = wallet.scope();
        scope.root_key_epoch() == accepted.proposal.scope.root_key_epoch
            && scope.application_id() == accepted.proposal.scope.application_id.to_bytes()
            && scope.application_key_epoch() == accepted.proposal.scope.application_key_epoch
    })
}

async fn submit_observation(
    state: &FederationNode,
    runtime: &cdk::mint::FederationRuntimeConfig,
    observation: FederationTransactionBroadcastObservation,
) -> Result<(), cdk::Error> {
    let envelope = runtime.transaction_broadcast_observation_operation(observation)?;
    state.submit_federation_envelope(envelope).await?;
    Ok(())
}

fn redacted_detail(message: &str) -> String {
    let mut detail = redact_federation_operator_message(message);
    if detail.len() > MAX_BROADCAST_DETAIL_BYTES {
        let mut end = MAX_BROADCAST_DETAIL_BYTES;
        while !detail.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        detail.truncate(end);
    }
    if redact_federation_operator_message(&detail) == detail
        && !detail.chars().any(char::is_control)
    {
        detail
    } else {
        "backend detail redacted".to_string()
    }
}

fn rebroadcast_is_eligible(
    accepted: &FederationAcceptedTransaction,
    transactions: &cdk::federation::FederationTransactionState,
) -> bool {
    let mut current = accepted;
    let mut follows_replacement = false;
    // A replacement proposal does not establish that its bytes reached Bitcoin.
    // Retain the predecessor until a descendant has accepted broadcast evidence.
    for _ in 0..=transactions.accepted_transactions().len() {
        match current.state {
            FederationAcceptedTransactionState::BroadcastPending
            | FederationAcceptedTransactionState::Broadcast => return true,
            FederationAcceptedTransactionState::Accepted
            | FederationAcceptedTransactionState::Signed => return follows_replacement,
            FederationAcceptedTransactionState::Replaced { by } => {
                let Some(replacement) = transactions.accepted_transaction(by) else {
                    return false;
                };
                if replacement
                    .broadcast
                    .as_ref()
                    .is_some_and(|broadcast| broadcast.first_success.is_some())
                {
                    return false;
                }
                current = replacement;
                follows_replacement = true;
            }
            FederationAcceptedTransactionState::Confirmed
            | FederationAcceptedTransactionState::Abandoned => return false,
        }
    }
    false
}

fn classify_broadcast_attempt(
    result: Result<cdk_bitcoin_wallet::BroadcastOutcome, cdk_bitcoin_wallet::BroadcastFailure>,
) -> (
    FederationTransactionBroadcastResult,
    Option<String>,
    Duration,
) {
    match result {
        Ok(cdk_bitcoin_wallet::BroadcastOutcome::Accepted) => (
            FederationTransactionBroadcastResult::Accepted,
            None,
            BROADCAST_SUCCESS_RECHECK_DELAY,
        ),
        Ok(cdk_bitcoin_wallet::BroadcastOutcome::AlreadyKnown) => (
            FederationTransactionBroadcastResult::AlreadyKnown,
            None,
            BROADCAST_SUCCESS_RECHECK_DELAY,
        ),
        Err(failure) => {
            let (result, delay) = match failure.kind {
                cdk_bitcoin_wallet::BroadcastErrorKind::Rejected => (
                    FederationTransactionBroadcastResult::Rejected,
                    BROADCAST_REJECTION_RECHECK_DELAY,
                ),
                cdk_bitcoin_wallet::BroadcastErrorKind::Transient => (
                    FederationTransactionBroadcastResult::Transient,
                    BROADCAST_RETRY_DELAY,
                ),
                cdk_bitcoin_wallet::BroadcastErrorKind::Unknown => (
                    FederationTransactionBroadcastResult::Unknown,
                    BROADCAST_RETRY_DELAY,
                ),
            };
            (result, Some(redacted_detail(&failure.message)), delay)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_failure_detail_is_redacted_and_bounded() {
        let detail = redacted_detail(&format!(
            "secret=wallet-token endpoint=http://user:pass@example.test/{}",
            "x".repeat(1_000)
        ));

        assert!(detail.len() <= MAX_BROADCAST_DETAIL_BYTES);
        assert!(!detail.contains("wallet-token"));
        assert!(!detail.contains("user:pass"));
        assert_eq!(redact_federation_operator_message(&detail), detail);
    }

    #[test]
    fn every_existing_bdk_broadcast_class_maps_to_federation_state() {
        for (backend, expected, expected_delay) in [
            (
                Ok(cdk_bitcoin_wallet::BroadcastOutcome::Accepted),
                FederationTransactionBroadcastResult::Accepted,
                BROADCAST_SUCCESS_RECHECK_DELAY,
            ),
            (
                Ok(cdk_bitcoin_wallet::BroadcastOutcome::AlreadyKnown),
                FederationTransactionBroadcastResult::AlreadyKnown,
                BROADCAST_SUCCESS_RECHECK_DELAY,
            ),
        ] {
            let (result, detail, delay) = classify_broadcast_attempt(backend);
            assert_eq!(result, expected);
            assert_eq!(detail, None);
            assert_eq!(delay, expected_delay);
        }
        for (kind, expected, expected_delay) in [
            (
                cdk_bitcoin_wallet::BroadcastErrorKind::Rejected,
                FederationTransactionBroadcastResult::Rejected,
                BROADCAST_REJECTION_RECHECK_DELAY,
            ),
            (
                cdk_bitcoin_wallet::BroadcastErrorKind::Transient,
                FederationTransactionBroadcastResult::Transient,
                BROADCAST_RETRY_DELAY,
            ),
            (
                cdk_bitcoin_wallet::BroadcastErrorKind::Unknown,
                FederationTransactionBroadcastResult::Unknown,
                BROADCAST_RETRY_DELAY,
            ),
        ] {
            let (result, detail, delay) =
                classify_broadcast_attempt(Err(cdk_bitcoin_wallet::BroadcastFailure {
                    kind,
                    message: "backend response".to_string(),
                }));
            assert_eq!(result, expected);
            assert_eq!(detail.as_deref(), Some("backend response"));
            assert_eq!(delay, expected_delay);
        }

        let (ambiguous, _, _) =
            classify_broadcast_attempt(Err(cdk_bitcoin_wallet::BroadcastFailure {
                kind: cdk_bitcoin_wallet::BroadcastErrorKind::Unknown,
                message: "response lost".to_string(),
            }));
        let (recovered, _, _) =
            classify_broadcast_attempt(Ok(cdk_bitcoin_wallet::BroadcastOutcome::AlreadyKnown));
        assert_eq!(ambiguous, FederationTransactionBroadcastResult::Unknown);
        assert_eq!(
            recovered,
            FederationTransactionBroadcastResult::AlreadyKnown,
            "a lost accepted response recovers through exact-byte already-known retry"
        );
    }
}
