//! Thin proposer and FROST coordinator failover for the joint on-chain wallet.
//!
//! This module owns only member-local scheduling. Accepted intents, UTXOs,
//! transaction policy, reservations, signing authorization, and finality remain
//! authoritative in the existing consensus projections.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cdk::federation::{
    FederationAcceptedTransaction, FederationAcceptedTransactionState,
    FederationAddressAllocationScope, FederationAddressKeychain, FederationOnchainBatchId,
    FederationOnchainPaymentBatch, FederationOnchainPaymentIntentState,
    FederationTransactionChangeOutput, FederationTransactionInput, FederationTransactionProposal,
    FederationTransactionProposalId, FederationTransactionRecipientOutput,
    FederationTransactionScope, FederationWalletLivenessActivity, FederationWalletLivenessSchedule,
    FederationWalletLivenessStatus, FederationWalletUtxoState,
    FEDERATION_MAX_ONCHAIN_BATCH_INTENTS,
};
use cdk_common::bitcoin::{Amount, FeeRate};
use cdk_http_client::Transport;

use crate::FederationNode;

use crate::custody::frost_signing::FederationFrostSigningCoordinator;
use crate::network::peer_client::FederationRestPeerClient;

const WALLET_LIVENESS_ROUND_INTERVAL: Duration = Duration::from_secs(5);
const DEFAULT_MELT_COALESCING_WINDOW: Duration = Duration::from_millis(100);
const PROPOSER_LEASE: Duration = Duration::from_secs(15);
const SIGNING_ATTEMPT_LEASE: Duration =
    Duration::from_millis(cdk::federation::FEDERATION_WALLET_SIGNING_ATTEMPT_LEASE_MILLIS);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy)]
struct FederationWalletLivenessConfig {
    round_interval: Duration,
    melt_coalescing_window: Duration,
    proposer_lease: Duration,
    signing_attempt_lease: Duration,
    retry_delay: Duration,
    max_retry_delay: Duration,
}

impl Default for FederationWalletLivenessConfig {
    fn default() -> Self {
        Self {
            round_interval: WALLET_LIVENESS_ROUND_INTERVAL,
            melt_coalescing_window: DEFAULT_MELT_COALESCING_WINDOW,
            proposer_lease: PROPOSER_LEASE,
            signing_attempt_lease: SIGNING_ATTEMPT_LEASE,
            retry_delay: RETRY_DELAY,
            max_retry_delay: MAX_RETRY_DELAY,
        }
    }
}

impl FederationWalletLivenessConfig {
    fn validate(self) -> Result<Self, cdk::Error> {
        if self.round_interval.is_zero()
            || self.melt_coalescing_window > self.round_interval
            || self.proposer_lease.is_zero()
            || self.signing_attempt_lease.is_zero()
            || self.signing_attempt_lease != SIGNING_ATTEMPT_LEASE
            || self.retry_delay.is_zero()
            || self.max_retry_delay < self.retry_delay
            || self.max_retry_delay > self.signing_attempt_lease
        {
            return Err(cdk::Error::Custom(
                "federation wallet liveness timing configuration is invalid".to_string(),
            ));
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivenessWakeReason {
    Stopped,
    FallbackTick,
    Immediate,
    MeltCoalesced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LivenessWorkId {
    Proposal(FederationOnchainBatchId),
    Replacement(FederationTransactionProposalId),
    Signing(FederationTransactionProposalId),
}

#[derive(Debug, Clone, Copy)]
struct RetryState {
    failures: u32,
    not_before: Instant,
}

#[derive(Debug)]
struct FederationWalletLivenessInner {
    config: FederationWalletLivenessConfig,
    retries: tokio::sync::Mutex<BTreeMap<LivenessWorkId, RetryState>>,
    status: tokio::sync::RwLock<FederationWalletLivenessStatus>,
    round: tokio::sync::Mutex<()>,
    immediate_wake: tokio::sync::Notify,
    melt_wake: tokio::sync::Notify,
}

/// Replaceable member-local scheduler; all safety decisions remain in consensus.
#[derive(Debug, Clone)]
pub struct FederationWalletLivenessWorker {
    inner: Arc<FederationWalletLivenessInner>,
}

impl Default for FederationWalletLivenessWorker {
    fn default() -> Self {
        Self::new(FederationWalletLivenessConfig::default())
            .expect("default federation wallet liveness configuration")
    }
}

impl FederationWalletLivenessWorker {
    fn new(config: FederationWalletLivenessConfig) -> Result<Self, cdk::Error> {
        Ok(Self {
            inner: Arc::new(FederationWalletLivenessInner {
                config: config.validate()?,
                retries: tokio::sync::Mutex::new(BTreeMap::new()),
                status: tokio::sync::RwLock::new(FederationWalletLivenessStatus::default()),
                round: tokio::sync::Mutex::new(()),
                immediate_wake: tokio::sync::Notify::new(),
                melt_wake: tokio::sync::Notify::new(),
            }),
        })
    }

    /// Construct a liveness worker with a custom melt coalescing window.
    pub fn with_melt_coalescing_window(
        melt_coalescing_window: Duration,
    ) -> Result<Self, cdk::Error> {
        Self::new(FederationWalletLivenessConfig {
            melt_coalescing_window,
            ..FederationWalletLivenessConfig::default()
        })
    }

    /// Construct a liveness worker with custom round and coalescing intervals for tests.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_intervals_for_test(
        round_interval: Duration,
        melt_coalescing_window: Duration,
    ) -> Result<Self, cdk::Error> {
        Self::new(FederationWalletLivenessConfig {
            round_interval,
            melt_coalescing_window,
            ..FederationWalletLivenessConfig::default()
        })
    }

    /// Configured coalescing window applied after new melt intents arrive.
    #[must_use]
    pub fn melt_coalescing_window(&self) -> Duration {
        self.inner.config.melt_coalescing_window
    }

    /// Wake the scheduler when an applied on-chain operation can advance wallet state.
    pub fn notify_accepted_operation(&self, entry: &cdk::federation::FederationJournalEntry) {
        if entry.status() != cdk::federation::FederationOperationStatus::Applied {
            return;
        }
        match &entry.envelope.operation {
            cdk::federation::FederationOperation::Melt(_) => {
                if self.inner.config.melt_coalescing_window.is_zero() {
                    self.inner.immediate_wake.notify_one();
                } else {
                    self.inner.melt_wake.notify_one();
                }
            }
            cdk::federation::FederationOperation::TransactionProposal(_)
            | cdk::federation::FederationOperation::TransactionSigned(_)
            | cdk::federation::FederationOperation::ChainObservation(_) => {
                self.inner.immediate_wake.notify_one();
            }
            _ => {}
        }
    }

    async fn wait_for_next_wake(
        &self,
        stop: &tokio_util::sync::CancellationToken,
        interval: &mut tokio::time::Interval,
    ) -> LivenessWakeReason {
        use futures::FutureExt as _;

        tokio::select! {
            biased;
            _ = stop.cancelled() => LivenessWakeReason::Stopped,
            _ = self.inner.immediate_wake.notified() => LivenessWakeReason::Immediate,
            _ = self.inner.melt_wake.notified() => {
                let coalescing_window = self.inner.config.melt_coalescing_window;
                if coalescing_window.is_zero() {
                    return LivenessWakeReason::MeltCoalesced;
                }
                let reason = tokio::select! {
                    biased;
                    _ = stop.cancelled() => return LivenessWakeReason::Stopped,
                    _ = self.inner.immediate_wake.notified() => LivenessWakeReason::Immediate,
                    _ = tokio::time::sleep(coalescing_window) => LivenessWakeReason::MeltCoalesced,
                };
                // Drain any extra melt wake permit accumulated during the coalescing
                // window; those melts are already committed and will be batched in
                // the upcoming round.
                let _ = self.inner.melt_wake.notified().now_or_never();
                reason
            }
            _ = interval.tick() => LivenessWakeReason::FallbackTick,
        }
    }

    pub async fn status(&self) -> FederationWalletLivenessStatus {
        self.inner.status.read().await.clone()
    }

    pub async fn run_round<T>(
        &self,
        state: &FederationNode,
        client: &FederationRestPeerClient<T>,
        now_epoch_millis: u128,
    ) -> Result<usize, cdk::Error>
    where
        T: Transport,
    {
        let correlation_id = state
            .mint
            .federation_config()
            .map(|runtime| runtime.member_id().to_string())
            .unwrap_or_else(|| "disabled".to_string());
        let timer = crate::latency::FederationLatencyTimer::start(
            crate::latency::FederationLatencyCorrelation::Wallet,
            correlation_id,
            crate::latency::BDK_BACKEND,
            crate::latency::FederationLatencyDirection::Outgoing,
            crate::latency::BDK_LIVENESS_ROUND,
        );
        let result = self.run_round_inner(state, client, now_epoch_millis).await;
        let outcome = match &result {
            Ok(advanced) if *advanced > 0 => crate::latency::FederationLatencyOutcome::Success,
            Ok(_) => crate::latency::FederationLatencyOutcome::Skipped,
            Err(_) => crate::latency::FederationLatencyOutcome::Error,
        };
        timer.finish(outcome);
        result
    }

    async fn run_round_inner<T>(
        &self,
        state: &FederationNode,
        client: &FederationRestPeerClient<T>,
        now_epoch_millis: u128,
    ) -> Result<usize, cdk::Error>
    where
        T: Transport,
    {
        let Ok(_round) = self.inner.round.try_lock() else {
            return Ok(0);
        };
        let Some(runtime) = state.mint.federation_config() else {
            return Ok(0);
        };
        if runtime.public_config().frost_wallet.is_none() {
            return Ok(0);
        }
        if state.federation.onchain_wallets().is_empty()
            || state.federation.frost_signing().is_none()
        {
            return Ok(0);
        }
        state
            .ensure_federation_ready_for_authoritative_read()
            .await?;

        let transaction_state = state.mint.federation_transaction_state().await?;
        let chain_state = state.mint.federation_chain_observation_state().await?;
        let application = runtime.cdk_onchain_application()?;
        let scope = FederationTransactionScope {
            root_key_epoch: application.root_key_epoch,
            application_id: application.application_id,
            application_key_epoch: application.application_key_epoch,
            network: application.network,
            policy_version: application.fee_policy_version,
        };
        let pending = transaction_state
            .intents()
            .values()
            .filter(|record| {
                record.state == FederationOnchainPaymentIntentState::Pending
                    && record.intent.scope == scope
            })
            .map(|record| record.intent.clone())
            .collect::<Vec<_>>();
        let awaiting = transaction_state
            .accepted_transactions()
            .values()
            .filter(|accepted| {
                accepted.state == FederationAcceptedTransactionState::Accepted
                    && accepted.signed.is_none()
            })
            .count();
        {
            let mut status = self.inner.status.write().await;
            status.pending_batches = u64::from(!pending.is_empty());
            status.awaiting_signatures = awaiting.try_into().unwrap_or(u64::MAX);
            status.activity = observed_activity(!pending.is_empty(), awaiting);
        }

        let mut advanced = 0_usize;
        let mut active_work = BTreeSet::new();
        if !pending.is_empty() {
            let cutoff = pending
                .iter()
                .map(|intent| intent.creation_time)
                .max()
                .ok_or_else(|| cdk::Error::Custom("pending batch has no cutoff".to_string()))?;
            let batch = FederationOnchainPaymentBatch::select(
                pending,
                cutoff,
                FEDERATION_MAX_ONCHAIN_BATCH_INTENTS,
            )?;
            active_work.insert(LivenessWorkId::Proposal(batch.batch_id));
            let attempt = lease_attempt(now_epoch_millis, self.inner.config.proposer_lease);
            let schedule = FederationWalletLivenessSchedule::new(
                batch.batch_id.to_bytes(),
                runtime.public_config().members.keys().copied(),
                application.threshold,
            )?;
            if schedule.proposer(attempt)? == runtime.member_id()
                && self
                    .retry_is_due(LivenessWorkId::Proposal(batch.batch_id))
                    .await
            {
                self.set_activity(FederationWalletLivenessActivity::Proposing)
                    .await;
                self.increment_proposal_attempts().await;
                let proposal_timer = crate::latency::FederationLatencyTimer::start(
                    crate::latency::FederationLatencyCorrelation::Batch,
                    batch.batch_id.to_string(),
                    crate::latency::BDK_BACKEND,
                    crate::latency::FederationLatencyDirection::Outgoing,
                    crate::latency::BDK_PROPOSAL_PREPARATION,
                );
                let proposal_result = self
                    .propose_transaction(state, runtime, &chain_state, &transaction_state, &batch)
                    .await;
                proposal_timer.finish(crate::latency::FederationLatencyOutcome::from_success(
                    proposal_result.is_ok(),
                ));
                match proposal_result {
                    Ok(()) => {
                        self.clear_retry(LivenessWorkId::Proposal(batch.batch_id))
                            .await;
                        advanced = advanced.saturating_add(1);
                    }
                    Err(error) => {
                        self.defer(LivenessWorkId::Proposal(batch.batch_id)).await;
                        self.set_activity(FederationWalletLivenessActivity::Backoff)
                            .await;
                        tracing::warn!(
                            "Federation wallet proposer deferred a fail-closed attempt: {}",
                            cdk::federation::redact_federation_operator_message(&error.to_string())
                        );
                    }
                }
            }
        }

        for accepted in transaction_state.accepted_transactions().values() {
            let original_id = accepted.proposal.proposal_id()?;
            if transaction_state.lineage_head(accepted.proposal.batch_id) != Some(original_id)
                || !replacement_can_be_considered(accepted)
            {
                continue;
            }
            let work = LivenessWorkId::Replacement(original_id);
            active_work.insert(work);
            let policy = cdk::mint::FederationOnchainTransactionPolicy::for_version(
                accepted.proposal.scope.policy_version,
            )?;
            let attempt = lease_attempt(now_epoch_millis, self.inner.config.proposer_lease);
            let schedule = FederationWalletLivenessSchedule::new(
                original_id.to_bytes(),
                runtime.public_config().members.keys().copied(),
                application.threshold,
            )?;
            if schedule.proposer(attempt)? != runtime.member_id() || !self.retry_is_due(work).await
            {
                continue;
            }
            self.set_activity(FederationWalletLivenessActivity::Proposing)
                .await;
            self.increment_proposal_attempts().await;
            match self
                .propose_replacement(
                    state,
                    runtime,
                    &chain_state,
                    &transaction_state,
                    accepted,
                    policy,
                )
                .await
            {
                Ok(proposed) => {
                    self.clear_retry(work).await;
                    advanced = advanced.saturating_add(usize::from(proposed));
                }
                Err(error) => {
                    self.defer(work).await;
                    self.set_activity(FederationWalletLivenessActivity::Backoff)
                        .await;
                    tracing::warn!(
                        proposal_id = %original_id,
                        "Federation wallet replacement deferred safely: {}",
                        cdk::federation::redact_federation_operator_message(&error.to_string())
                    );
                }
            }
        }

        for accepted in transaction_state.accepted_transactions().values() {
            if accepted.state != FederationAcceptedTransactionState::Accepted
                || accepted.signed.is_some()
            {
                continue;
            }
            let proposal_id = accepted.proposal.proposal_id()?;
            active_work.insert(LivenessWorkId::Signing(proposal_id));
            if application.root_key_epoch != accepted.proposal.scope.root_key_epoch
                || application.application_id != accepted.proposal.scope.application_id
                || application.application_key_epoch
                    != accepted.proposal.scope.application_key_epoch
            {
                continue;
            }
            let attempt = cdk::federation::federation_wallet_signing_attempt_at(now_epoch_millis);
            let schedule = FederationWalletLivenessSchedule::new(
                proposal_id.to_bytes(),
                runtime.public_config().members.keys().copied(),
                application.threshold,
            )?;
            let plan = schedule.signing_plan(attempt)?;
            if runtime.member_id() != plan.coordinator {
                continue;
            }
            let work = LivenessWorkId::Signing(proposal_id);
            if !self.retry_is_due(work).await {
                continue;
            }
            self.set_activity(FederationWalletLivenessActivity::Signing)
                .await;
            self.increment_signing_attempts().await;
            let signing_timer = crate::latency::FederationLatencyTimer::start(
                crate::latency::FederationLatencyCorrelation::Proposal,
                proposal_id.to_string(),
                crate::latency::BDK_BACKEND,
                crate::latency::FederationLatencyDirection::Outgoing,
                crate::latency::BDK_TRANSACTION_FINALIZATION,
            );
            let signing_result = self
                .sign_transaction(state, client, accepted, attempt, plan.signer_set)
                .await;
            signing_timer.finish(crate::latency::FederationLatencyOutcome::from_success(
                signing_result.is_ok(),
            ));
            match signing_result {
                Ok(()) => {
                    self.clear_retry(work).await;
                    advanced = advanced.saturating_add(1);
                }
                Err(error) => {
                    self.defer(work).await;
                    let mut status = self.inner.status.write().await;
                    status.signer_failures = status.signer_failures.saturating_add(1);
                    status.activity = FederationWalletLivenessActivity::Backoff;
                    drop(status);
                    tracing::warn!(
                        proposal_id = %proposal_id,
                        attempt,
                        "Federation FROST coordinator deferred an unavailable attempt: {}",
                        cdk::federation::redact_federation_operator_message(&error.to_string())
                    );
                }
            }
        }
        self.inner
            .retries
            .lock()
            .await
            .retain(|work, _| active_work.contains(work));
        Ok(advanced)
    }

    async fn propose_transaction(
        &self,
        state: &FederationNode,
        runtime: &cdk::mint::FederationRuntimeConfig,
        chain_state: &cdk::federation::FederationChainObservationState,
        transaction_state: &cdk::federation::FederationTransactionState,
        batch: &FederationOnchainPaymentBatch,
    ) -> Result<(), cdk::Error> {
        let wallet = wallet_for_scope(state, batch.scope).ok_or_else(|| {
            cdk::Error::Custom("proposal scope has no local watch-only wallet".to_string())
        })?;
        wallet.ensure_ready(0).await.map_err(|error| {
            cdk::Error::Custom(format!("federated BDK wallet is not ready: {error}"))
        })?;
        let spendable = chain_state
            .utxos()
            .filter(|utxo| {
                utxo.state == FederationWalletUtxoState::Spendable
                    && !utxo.liability_alarm
                    && utxo.allocation.application_id == batch.scope.application_id
                    && utxo.allocation.application_key_epoch == batch.scope.application_key_epoch
            })
            .collect::<Vec<_>>();
        if spendable.is_empty() {
            return Err(cdk::Error::Custom(
                "no consensus-spendable federation wallet UTXO is available".to_string(),
            ));
        }

        let policy =
            cdk::mint::FederationOnchainTransactionPolicy::for_version(batch.scope.policy_version)?;
        let probe_change_script = wallet
            .peek_federated_script(cdk_bitcoin_wallet::FederatedWalletKeychain::Internal, 0)
            .await;
        let target_blocks = batch
            .intents
            .iter()
            .filter(|intent| policy.validate_onchain_payment_intent(intent).is_ok())
            .map(|intent| intent.fee_target_blocks)
            .min()
            .ok_or_else(|| {
                cdk::Error::Custom("transaction batch has no policy-valid intent".to_string())
            })?;
        let target_blocks = u16::try_from(target_blocks)
            .map_err(|_| cdk::Error::Custom("fee target exceeds u16".to_string()))?;
        let fee_timer = crate::latency::FederationLatencyTimer::start(
            crate::latency::FederationLatencyCorrelation::Batch,
            batch.batch_id.to_string(),
            crate::latency::BDK_BACKEND,
            crate::latency::FederationLatencyDirection::Outgoing,
            crate::latency::BDK_FEE_ESTIMATION,
        );
        let fee_rate_sat_per_vb =
            bounded_fee_rate(policy, wallet.fetch_fee_rate_sat_per_vb(target_blocks)).await;
        fee_timer.finish(crate::latency::FederationLatencyOutcome::Success);
        let (selected_batch, outpoints, fee_rate_sat_per_vb) = select_payable_onchain_batch(
            policy,
            batch,
            &spendable,
            fee_rate_sat_per_vb,
            &probe_change_script,
        )?;
        let batch = &selected_batch;

        let change_key = cdk::federation::federation_onchain_change_allocation_key(batch.batch_id);
        let allocation_scope = FederationAddressAllocationScope {
            application_id: batch.scope.application_id,
            application_key_epoch: batch.scope.application_key_epoch,
        };
        let address_state = state.mint.federation_address_allocation_state().await?;
        let (change_derivation_index, needs_change_allocation) =
            match address_state.allocation(allocation_scope, &change_key) {
                Some(existing) => {
                    if existing.keychain != FederationAddressKeychain::Internal {
                        return Err(cdk::Error::Federation(
                            cdk::federation::FederationError::AddressAllocationConflict {
                                quote: change_key,
                            },
                        ));
                    }
                    (existing.derivation_index, false)
                }
                None => {
                    let next_index = address_state
                        .wallet(allocation_scope)
                        .map_or(0, |wallet_state| wallet_state.internal_next_index);
                    if next_index > u64::from(cdk::federation::FEDERATION_MAX_DERIVATION_INDEX) {
                        return Err(cdk::Error::Federation(
                            cdk::federation::FederationError::AddressDerivationExhausted {
                                keychain: FederationAddressKeychain::Internal,
                            },
                        ));
                    }
                    let index = u32::try_from(next_index).map_err(|_| {
                        cdk::Error::Federation(
                            cdk::federation::FederationError::AddressDerivationExhausted {
                                keychain: FederationAddressKeychain::Internal,
                            },
                        )
                    })?;
                    (index, true)
                }
            };
        let change_script = wallet
            .peek_federated_script(
                cdk_bitcoin_wallet::FederatedWalletKeychain::Internal,
                change_derivation_index,
            )
            .await;
        let recipients = batch
            .intents
            .iter()
            .map(|intent| (intent.destination_script.clone(), intent.amount_sat))
            .collect::<Vec<_>>();
        let fee_rate = FeeRate::from_sat_per_vb(fee_rate_sat_per_vb)
            .ok_or_else(|| cdk::Error::Custom("invalid first-release fee rate".to_string()))?;
        let psbt_timer = crate::latency::FederationLatencyTimer::start(
            crate::latency::FederationLatencyCorrelation::Batch,
            batch.batch_id.to_string(),
            crate::latency::BDK_BACKEND,
            crate::latency::FederationLatencyDirection::Outgoing,
            crate::latency::BDK_PSBT_BUILD,
        );
        let psbt_result = wallet
            .engine()
            .build_federated_psbt(&recipients, fee_rate, change_script.clone(), &outpoints)
            .await;
        psbt_timer.finish(crate::latency::FederationLatencyOutcome::from_success(
            psbt_result.is_ok(),
        ));
        let psbt = psbt_result.map_err(|error| cdk::Error::Custom(error.to_string()))?;
        let by_outpoint = spendable
            .iter()
            .map(|utxo| (utxo.outpoint, *utxo))
            .collect::<BTreeMap<_, _>>();
        let selected_inputs = psbt
            .unsigned_tx
            .input
            .iter()
            .map(|input| {
                let utxo = by_outpoint.get(&input.previous_output).ok_or_else(|| {
                    cdk::Error::Custom(
                        "BDK selected an input outside accepted consensus state".to_string(),
                    )
                })?;
                Ok(FederationTransactionInput {
                    outpoint: utxo.outpoint,
                    previous_output: utxo.txout.clone(),
                    allocation: utxo.allocation.clone(),
                })
            })
            .collect::<Result<Vec<_>, cdk::Error>>()?;
        let input_sum = selected_inputs.iter().try_fold(0_u64, |sum, input| {
            sum.checked_add(input.previous_output.value.to_sat())
                .ok_or_else(|| cdk::Error::Custom("transaction input sum overflow".to_string()))
        })?;
        let output_sum = psbt
            .unsigned_tx
            .output
            .iter()
            .try_fold(0_u64, |sum, output| {
                sum.checked_add(output.value.to_sat()).ok_or_else(|| {
                    cdk::Error::Custom("transaction output sum overflow".to_string())
                })
            })?;
        let fee_sat = input_sum.checked_sub(output_sum).ok_or_else(|| {
            cdk::Error::Custom("transaction outputs exceed selected inputs".to_string())
        })?;
        let contributions = fee_contributions(batch, fee_sat)?;
        let mut assigned_outputs = BTreeSet::new();
        let mut recipient_outputs = Vec::with_capacity(batch.intents.len());
        for (intent, contribution) in batch.intents.iter().zip(contributions) {
            let intent_id = intent.intent_id()?;
            let (index, output) = psbt
                .unsigned_tx
                .output
                .iter()
                .enumerate()
                .find(|(index, output)| {
                    !assigned_outputs.contains(index)
                        && output.script_pubkey == intent.destination_script
                        && output.value == Amount::from_sat(intent.amount_sat)
                })
                .ok_or_else(|| {
                    cdk::Error::Custom(
                        "BDK transaction is missing an authorized recipient".to_string(),
                    )
                })?;
            assigned_outputs.insert(index);
            recipient_outputs.push(FederationTransactionRecipientOutput {
                intent_id,
                output_index: u32::try_from(index).map_err(|_| {
                    cdk::Error::Custom("recipient output index exceeds u32".to_string())
                })?,
                output: output.clone(),
                fee_contribution_sat: contribution,
            });
        }
        let remaining = psbt
            .unsigned_tx
            .output
            .iter()
            .enumerate()
            .filter(|(index, _)| !assigned_outputs.contains(index))
            .collect::<Vec<_>>();
        let change_output = match remaining.as_slice() {
            [] => None,
            [(index, output)] if output.script_pubkey == change_script => {
                Some(FederationTransactionChangeOutput {
                    derivation_index: change_derivation_index,
                    output_index: u32::try_from(*index).map_err(|_| {
                        cdk::Error::Custom("change output index exceeds u32".to_string())
                    })?,
                    output: (*output).clone(),
                })
            }
            _ => {
                return Err(cdk::Error::Custom(
                    "BDK transaction has an unallocated output".to_string(),
                ));
            }
        };
        let has_change_output = change_output.is_some();
        let proposal = FederationTransactionProposal::new(
            batch,
            runtime.member_id(),
            psbt.unsigned_tx,
            selected_inputs,
            recipient_outputs,
            change_output,
            fee_sat,
            None,
        )?;
        runtime.validate_onchain_transaction_proposal(
            chain_state,
            transaction_state.intents(),
            &proposal,
        )?;
        let proposal_envelope = runtime.transaction_proposal_operation(proposal)?;
        if needs_change_allocation && has_change_output {
            let allocation_envelope = runtime.address_allocation_operation(
                &change_key,
                batch.scope.application_id,
                batch.scope.application_key_epoch,
                FederationAddressKeychain::Internal,
            )?;
            let responses = state
                .submit_federation_ordered_successor_group(vec![
                    allocation_envelope,
                    proposal_envelope,
                ])
                .await?;
            let [allocation_response, proposal_response] = responses.as_slice() else {
                return Err(cdk::Error::Internal);
            };
            allocation_response.ensure_accepted()?;
            proposal_response.ensure_accepted()?;
        } else {
            state
                .submit_federation_envelope(proposal_envelope)
                .await?
                .ensure_accepted()?;
        }
        Ok(())
    }

    async fn sign_transaction<T>(
        &self,
        state: &FederationNode,
        client: &FederationRestPeerClient<T>,
        accepted: &FederationAcceptedTransaction,
        attempt: u32,
        signer_set: Vec<cdk::federation::MemberId>,
    ) -> anyhow::Result<()>
    where
        T: Transport,
    {
        let runtime = state
            .mint
            .federation_config()
            .ok_or_else(|| anyhow::anyhow!("federation configuration is unavailable"))?;
        let wallet_config = runtime
            .public_config()
            .frost_wallet
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("FROST wallet configuration is unavailable"))?;
        let application = runtime.cdk_onchain_application()?;
        if application.root_key_epoch != accepted.proposal.scope.root_key_epoch
            || application.application_id != accepted.proposal.scope.application_id
            || application.application_key_epoch != accepted.proposal.scope.application_key_epoch
        {
            anyhow::bail!("accepted FROST application is unavailable");
        }
        let root = wallet_config
            .root(application.root_key_epoch)
            .ok_or_else(|| anyhow::anyhow!("accepted FROST root epoch is unavailable"))?;
        let public = application.derived_public_package(runtime.public_config(), root)?;
        let wallet = wallet_for_scope(state, accepted.proposal.scope)
            .ok_or_else(|| anyhow::anyhow!("accepted transaction has no local BDK wallet"))?;
        let signer_set = signer_set
            .into_iter()
            .map(|member| cdk_frost::MemberId::new(member.get()))
            .collect::<Result<Vec<_>, _>>()?;
        let local_signing = state
            .federation
            .frost_signing()
            .ok_or_else(|| anyhow::anyhow!("local FROST signing runtime is unavailable"))?;
        FederationFrostSigningCoordinator::new(client, public)
            .with_local_signer(runtime.member_id(), &state.mint, local_signing)
            .sign_accepted_transaction(
                state,
                wallet,
                accepted.proposal.proposal_id()?,
                attempt,
                signer_set,
            )
            .await?;
        Ok(())
    }

    async fn propose_replacement(
        &self,
        state: &FederationNode,
        runtime: &cdk::mint::FederationRuntimeConfig,
        chain_state: &cdk::federation::FederationChainObservationState,
        transaction_state: &cdk::federation::FederationTransactionState,
        original: &FederationAcceptedTransaction,
        policy: cdk::mint::FederationOnchainTransactionPolicy,
    ) -> Result<bool, cdk::Error> {
        let original_id = original.proposal.proposal_id()?;
        let wallet = wallet_for_scope(state, original.proposal.scope).ok_or_else(|| {
            cdk::Error::Custom("replacement scope has no local watch-only wallet".to_string())
        })?;
        wallet.ensure_ready(0).await.map_err(|error| {
            cdk::Error::Custom(format!("federated BDK wallet is not ready: {error}"))
        })?;
        let intents = original
            .proposal
            .intent_ids
            .iter()
            .map(|intent_id| {
                transaction_state
                    .intents()
                    .get(intent_id)
                    .map(|record| record.intent.clone())
                    .ok_or_else(|| {
                        cdk::Error::Custom(
                            "replacement lineage references a missing intent".to_string(),
                        )
                    })
            })
            .collect::<Result<Vec<_>, cdk::Error>>()?;
        let batch =
            FederationOnchainPaymentBatch::new(intents, original.proposal.eligibility_cutoff)?;
        if batch.batch_id != original.proposal.batch_id {
            return Err(cdk::Error::Custom(
                "replacement batch differs from its accepted lineage".to_string(),
            ));
        }
        let target_blocks = batch
            .intents
            .iter()
            .map(|intent| intent.fee_target_blocks)
            .min()
            .ok_or_else(|| cdk::Error::Custom("replacement has no fee target".to_string()))?;
        let target_blocks = u16::try_from(target_blocks)
            .map_err(|_| cdk::Error::Custom("fee target exceeds u16".to_string()))?;
        let fee_timer = crate::latency::FederationLatencyTimer::start(
            crate::latency::FederationLatencyCorrelation::Proposal,
            original_id.to_string(),
            crate::latency::BDK_BACKEND,
            crate::latency::FederationLatencyDirection::Outgoing,
            crate::latency::BDK_FEE_ESTIMATION,
        );
        let estimated_sat_per_vb =
            current_fee_rate(policy, wallet.fetch_fee_rate_sat_per_vb(target_blocks)).await;
        fee_timer.finish(crate::latency::FederationLatencyOutcome::Success);
        let Some(estimated_sat_per_vb) = estimated_sat_per_vb else {
            return Ok(false);
        };
        let maximum_fee = batch.intents.iter().try_fold(0_u64, |sum, intent| {
            sum.checked_add(intent.maximum_fee_sat)
                .ok_or_else(|| cdk::Error::Custom("replacement fee cap overflow".to_string()))
        })?;
        let Some(fee_sat) = replacement_fee_sat(
            policy,
            estimated_sat_per_vb,
            original.proposal.fee_sat,
            original.proposal.estimated_signed_weight(),
            maximum_fee,
        )?
        else {
            return Ok(false);
        };
        let extra_fee = fee_sat
            .checked_sub(original.proposal.fee_sat)
            .ok_or_else(|| cdk::Error::Custom("replacement fee did not increase".to_string()))?;
        let original_change = original.proposal.change_output.as_ref().ok_or_else(|| {
            cdk::Error::Custom(
                "first-release RBF requires an accepted change output; CPFP is deferred"
                    .to_string(),
            )
        })?;
        let mut unsigned_transaction = original.proposal.unsigned_transaction.clone();
        let change_index = usize::try_from(original_change.output_index)
            .map_err(|_| cdk::Error::Custom("replacement change index overflow".to_string()))?;
        let change = unsigned_transaction
            .output
            .get_mut(change_index)
            .ok_or_else(|| {
                cdk::Error::Custom("replacement change output is missing".to_string())
            })?;
        change.value = change
            .value
            .checked_sub(Amount::from_sat(extra_fee))
            .ok_or_else(|| {
                cdk::Error::Custom("replacement would consume all change".to_string())
            })?;
        if change.value
            < cdk_common::bitcoin::TxOut::minimal_non_dust(change.script_pubkey.clone()).value
        {
            return Err(cdk::Error::Custom(
                "accepted fee reserves leave no non-dust replacement change".to_string(),
            ));
        }
        let contributions = fee_contributions(&batch, fee_sat)?;
        let contribution_by_intent = batch
            .intent_ids
            .iter()
            .copied()
            .zip(contributions)
            .collect::<BTreeMap<_, _>>();
        let mut recipient_outputs = original.proposal.recipient_outputs.clone();
        for recipient in &mut recipient_outputs {
            let contribution = contribution_by_intent
                .get(&recipient.intent_id)
                .copied()
                .ok_or_else(|| {
                    cdk::Error::Custom(format!(
                        "replacement fee contribution missing for intent {}",
                        recipient.intent_id
                    ))
                })?;
            recipient.fee_contribution_sat = contribution;
        }
        let mut change_output = original_change.clone();
        change_output.output = change.clone();
        let replacement = FederationTransactionProposal::new(
            &batch,
            runtime.member_id(),
            unsigned_transaction,
            original.proposal.selected_inputs.clone(),
            recipient_outputs,
            Some(change_output),
            fee_sat,
            Some(original_id),
        )?;
        runtime.validate_onchain_transaction_replacement(
            chain_state,
            transaction_state.intents(),
            original,
            &replacement,
        )?;
        let envelope = runtime.transaction_proposal_operation(replacement)?;
        state
            .submit_federation_envelope(envelope)
            .await?
            .ensure_accepted()?;
        Ok(true)
    }

    async fn retry_is_due(&self, work: LivenessWorkId) -> bool {
        self.inner
            .retries
            .lock()
            .await
            .get(&work)
            .is_none_or(|retry| Instant::now() >= retry.not_before)
    }

    async fn defer(&self, work: LivenessWorkId) {
        let mut retries = self.inner.retries.lock().await;
        let failures = retries
            .get(&work)
            .map_or(1, |retry| retry.failures.saturating_add(1));
        let exponent = failures.saturating_sub(1).min(31);
        let multiplier = 1_u32.checked_shl(exponent).unwrap_or(u32::MAX);
        let delay = self
            .inner
            .config
            .retry_delay
            .saturating_mul(multiplier)
            .min(self.inner.config.max_retry_delay);
        retries.insert(
            work,
            RetryState {
                failures,
                not_before: Instant::now() + delay,
            },
        );
    }

    async fn clear_retry(&self, work: LivenessWorkId) {
        self.inner.retries.lock().await.remove(&work);
    }

    async fn set_activity(&self, activity: FederationWalletLivenessActivity) {
        self.inner.status.write().await.activity = activity;
    }

    async fn increment_proposal_attempts(&self) {
        let mut status = self.inner.status.write().await;
        status.proposal_attempts = status.proposal_attempts.saturating_add(1);
    }

    async fn increment_signing_attempts(&self) {
        let mut status = self.inner.status.write().await;
        status.signing_attempts = status.signing_attempts.saturating_add(1);
    }

    pub fn spawn(self, state: FederationNode) -> Result<(), cdk::Error> {
        let Some(runtime) = state.mint.federation_config() else {
            return Ok(());
        };
        if runtime.public_config().frost_wallet.is_none()
            || state.federation.onchain_wallets().is_empty()
            || state.federation.frost_signing().is_none()
        {
            return Ok(());
        }
        let client = state.federation.peer_client()?;
        let tasks = state.federation.tasks.clone();
        let stop = tasks.stop_token();
        tasks.spawn("wallet_liveness", true, async move {
            let mut interval = tokio::time::interval(self.inner.config.round_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                if self.wait_for_next_wake(&stop, &mut interval).await
                    == LivenessWakeReason::Stopped
                {
                    break;
                }
                match self.run_round(&state, &client, epoch_millis()).await {
                    Ok(advanced) if advanced > 0 => tracing::debug!(
                        advanced,
                        "Federation wallet liveness worker advanced durable state"
                    ),
                    Ok(_) => {}
                    Err(error) => tracing::warn!(
                        "Federation wallet liveness round failed closed: {}",
                        cdk::federation::redact_federation_operator_message(&error.to_string())
                    ),
                }
            }
        });
        Ok(())
    }
}

fn wallet_for_scope(
    state: &FederationNode,
    scope: FederationTransactionScope,
) -> Option<&cdk_bitcoin_wallet::FederatedBdkWallet> {
    state.federation.onchain_wallets().iter().find(|wallet| {
        let wallet_scope = wallet.scope();
        wallet_scope.root_key_epoch() == scope.root_key_epoch
            && wallet_scope.application_id() == scope.application_id.to_bytes()
            && wallet_scope.application_key_epoch() == scope.application_key_epoch
    })
}

/// Select the largest payable canonical subset of intents from `batch` so an
/// oversized or temporarily unpayable intent cannot head-of-line block smaller
/// withdrawals.
fn select_payable_onchain_batch(
    policy: cdk::mint::FederationOnchainTransactionPolicy,
    batch: &FederationOnchainPaymentBatch,
    spendable: &[&cdk::federation::FederationWalletUtxo],
    fee_rate_sat_per_vb: u64,
    change_script: &cdk_common::bitcoin::ScriptBuf,
) -> Result<
    (
        FederationOnchainPaymentBatch,
        Vec<cdk_common::bitcoin::OutPoint>,
        u64,
    ),
    cdk::Error,
> {
    let valid_intents = batch
        .intents
        .iter()
        .filter(|intent| policy.validate_onchain_payment_intent(intent).is_ok())
        .cloned()
        .collect::<Vec<_>>();
    if valid_intents.is_empty() {
        return Err(cdk::Error::Custom(
            "no policy-valid pending on-chain payment intent is available".to_string(),
        ));
    }
    let full_batch = if valid_intents.len() == batch.intents.len() {
        batch.clone()
    } else {
        FederationOnchainPaymentBatch::new(valid_intents.clone(), batch.eligibility_cutoff)?
    };
    if let Ok((outpoints, effective_rate)) = payment_inputs(
        policy,
        &full_batch,
        spendable,
        fee_rate_sat_per_vb,
        change_script,
    ) {
        return Ok((full_batch, outpoints, effective_rate));
    }

    let mut chosen = Vec::new();
    let mut best: Option<(
        FederationOnchainPaymentBatch,
        Vec<cdk_common::bitcoin::OutPoint>,
        u64,
    )> = None;
    for intent in valid_intents {
        let mut candidate_intents = chosen.clone();
        candidate_intents.push(intent.clone());
        let Ok(candidate_batch) =
            FederationOnchainPaymentBatch::new(candidate_intents, batch.eligibility_cutoff)
        else {
            continue;
        };
        if let Ok((outpoints, effective_rate)) = payment_inputs(
            policy,
            &candidate_batch,
            spendable,
            fee_rate_sat_per_vb,
            change_script,
        ) {
            chosen.push(intent);
            best = Some((candidate_batch, outpoints, effective_rate));
        }
    }

    best.ok_or_else(|| {
        cdk::Error::Custom(
            "insufficient spendable UTXOs within accepted fee reserves for any pending intent"
                .to_string(),
        )
    })
}

/// Inputs and fee rate for a batch's payment transaction.
///
/// Only the inputs the payments need are spent, so payers fund their own
/// payment and not a sweep of the whole wallet. Fails closed when no tiered
/// largest-first, rate-capped selection satisfies the accepted fee reserves.
fn payment_inputs(
    policy: cdk::mint::FederationOnchainTransactionPolicy,
    batch: &FederationOnchainPaymentBatch,
    spendable: &[&cdk::federation::FederationWalletUtxo],
    fee_rate_sat_per_vb: u64,
    change_script: &cdk_common::bitcoin::ScriptBuf,
) -> Result<(Vec<cdk_common::bitcoin::OutPoint>, u64), cdk::Error> {
    let recipients_sat = batch.intents.iter().try_fold(0_u64, |sum, intent| {
        sum.checked_add(intent.amount_sat)
            .ok_or_else(|| cdk::Error::Custom("payment batch amount overflow".to_string()))
    })?;
    let maximum_fee_sat = batch
        .intents
        .iter()
        .try_fold(0_u64, |sum, intent| {
            sum.checked_add(intent.maximum_fee_sat)
                .ok_or_else(|| cdk::Error::Custom("payment batch fee cap overflow".to_string()))
        })?
        .min(policy.maximum_absolute_fee_sat);
    let values = spendable
        .iter()
        .map(|utxo| (utxo.outpoint, utxo.txout.value.to_sat()))
        .collect::<Vec<_>>();
    let change_dust_sat = cdk_common::bitcoin::TxOut::minimal_non_dust(change_script.clone())
        .value
        .to_sat();
    policy
        .select_payment_inputs(
            &values,
            recipients_sat,
            batch.intents.len(),
            fee_rate_sat_per_vb,
            maximum_fee_sat,
            change_dust_sat,
        )
        .ok_or_else(|| {
            cdk::Error::Custom(
                "insufficient spendable UTXOs within accepted fee reserves".to_string(),
            )
        })
}

fn fee_contributions(
    batch: &FederationOnchainPaymentBatch,
    fee_sat: u64,
) -> Result<Vec<u64>, cdk::Error> {
    let mut remaining = fee_sat;
    let contributions = batch
        .intents
        .iter()
        .map(|intent| {
            let contribution = remaining.min(intent.maximum_fee_sat);
            remaining -= contribution;
            contribution
        })
        .collect::<Vec<_>>();
    if remaining != 0 {
        return Err(cdk::Error::Custom(
            "transaction fee exceeds the accepted intent reserves".to_string(),
        ));
    }
    Ok(contributions)
}

fn replacement_can_be_considered(accepted: &FederationAcceptedTransaction) -> bool {
    matches!(
        accepted.state,
        FederationAcceptedTransactionState::BroadcastPending
            | FederationAcceptedTransactionState::Broadcast
    ) && accepted.signed.is_some()
        && accepted
            .broadcast
            .as_ref()
            .is_some_and(|broadcast| !broadcast.observations.is_empty())
}

fn replacement_fee_sat(
    policy: cdk::mint::FederationOnchainTransactionPolicy,
    estimated_sat_per_vb: u64,
    original_fee_sat: u64,
    weight: u64,
    maximum_intent_fee_sat: u64,
) -> Result<Option<u64>, cdk::Error> {
    let estimated_fee = estimated_sat_per_vb
        .checked_mul(weight)
        .and_then(|scaled| scaled.checked_add(3))
        .map(|scaled| scaled / 4)
        .ok_or_else(|| cdk::Error::Custom("replacement fee estimate overflow".to_string()))?;
    if estimated_fee <= original_fee_sat {
        return Ok(None);
    }
    let minimum_fee = original_fee_sat
        .checked_add(policy.minimum_replacement_fee_delta(weight)?)
        .ok_or_else(|| cdk::Error::Custom("replacement fee overflow".to_string()))?;
    let replacement_fee = estimated_fee.max(minimum_fee);
    if replacement_fee > maximum_intent_fee_sat || replacement_fee > policy.maximum_absolute_fee_sat
    {
        return Err(cdk::Error::Custom(
            "accepted fee reserves cannot fund a valid replacement".to_string(),
        ));
    }
    Ok(Some(replacement_fee))
}

async fn bounded_fee_rate<E, F>(
    policy: cdk::mint::FederationOnchainTransactionPolicy,
    estimate: F,
) -> u64
where
    F: std::future::Future<Output = Result<f64, E>>,
{
    current_fee_rate(policy, estimate)
        .await
        .unwrap_or_else(|| bounded_fee_rate_value(policy, None))
}

async fn current_fee_rate<E, F>(
    policy: cdk::mint::FederationOnchainTransactionPolicy,
    estimate: F,
) -> Option<u64>
where
    F: std::future::Future<Output = Result<f64, E>>,
{
    tokio::time::timeout(
        Duration::from_millis(policy.fee_estimation_timeout_millis),
        estimate,
    )
    .await
    .ok()
    .and_then(Result::ok)
    .filter(|value| value.is_finite() && *value > 0.0)
    .map(|value| bounded_fee_rate_value(policy, Some(value)))
}

fn bounded_fee_rate_value(
    policy: cdk::mint::FederationOnchainTransactionPolicy,
    estimate_sat_per_vb: Option<f64>,
) -> u64 {
    let minimum = policy.minimum_fee_rate_sat_per_kwu.saturating_add(249) / 250;
    let maximum = policy.maximum_fee_rate_sat_per_kwu / 250;
    let estimated = estimate_sat_per_vb
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(|value| value.ceil() as u64)
        .unwrap_or(policy.fallback_fee_rate_sat_per_vb);
    estimated.clamp(minimum.max(1), maximum.max(minimum).max(1))
}

#[cfg(test)]
fn change_allocation_key(batch_id: FederationOnchainBatchId) -> String {
    cdk::federation::federation_onchain_change_allocation_key(batch_id)
}

fn lease_attempt(now_epoch_millis: u128, lease: Duration) -> u32 {
    let lease_millis = lease.as_millis().max(1);
    let attempt = now_epoch_millis / lease_millis + 1;
    u32::try_from(attempt).unwrap_or(u32::MAX)
}

#[cfg(test)]
fn lease_elapsed(now_epoch_millis: u128, lease: Duration) -> Duration {
    let lease_millis = lease.as_millis().max(1);
    let elapsed_millis = now_epoch_millis % lease_millis;
    Duration::from_millis(u64::try_from(elapsed_millis).unwrap_or(u64::MAX))
}

fn epoch_millis() -> u128 {
    crate::sync::sync_config::current_epoch_millis()
}

fn observed_activity(
    has_pending_batch: bool,
    awaiting_signatures: usize,
) -> FederationWalletLivenessActivity {
    if has_pending_batch || awaiting_signatures > 0 {
        FederationWalletLivenessActivity::WaitingForLease
    } else {
        FederationWalletLivenessActivity::Idle
    }
}

/// Start chain synchronization only after service construction has succeeded.
/// Reads in flight retain the task group's bounded shutdown grace period.
pub fn spawn_federation_onchain_sync(state: &FederationNode) {
    let Some(sync_interval) = state.federation.onchain_sync_interval else {
        return;
    };
    for wallet in state.federation.onchain_wallets() {
        let sync_wallet = wallet.clone();
        let sync_correlation_id = cdk::federation::FederationOperationId::from_bytes(
            sync_wallet.scope().application_id(),
        )
        .to_string();
        tracing::trace!(
            target: "cdk_axum::federation::transaction_latency",
            event = "configuration",
            correlation = "wallet",
            correlation_id = %sync_correlation_id,
            backend = "bdk",
            phase = "onchain_wallet_sync",
            sync_interval_ms = u64::try_from(sync_interval.as_millis()).unwrap_or(u64::MAX),
            "Federated wallet latency configuration"
        );
        let tasks = state.federation.tasks.clone();
        let stop = tasks.stop_token();
        tasks.spawn("on-chain wallet sync", true, async move {
                const MAX_SYNC_RETRY_BACKOFF: std::time::Duration =
                    std::time::Duration::from_secs(300);
                let initial_backoff = sync_interval.max(std::time::Duration::from_secs(5));
                let mut retry_backoff = initial_backoff;
                let mut delay = std::time::Duration::ZERO;
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        _ = tokio::time::sleep(delay) => {},
                    }
                    let sync_timer = crate::latency::FederationLatencyTimer::start(
                        crate::latency::FederationLatencyCorrelation::Wallet,
                        sync_correlation_id.clone(),
                        crate::latency::BDK_BACKEND,
                        crate::latency::FederationLatencyDirection::Internal,
                        crate::latency::FederationLatencyPhase::ONCHAIN_WALLET_SYNC,
                    );
                    let sync_result = sync_wallet.sync_once().await;
                    sync_timer.finish(
                        crate::latency::FederationLatencyOutcome::from_success(
                            sync_result.is_ok(),
                        ),
                    );
                    match sync_result {
                        Ok(()) => {
                            delay = sync_interval;
                            retry_backoff = initial_backoff;
                        }
                        Err(_) => {
                            let status = sync_wallet.sync_status().await;
                            if status.consecutive_failures == 1
                                || status.consecutive_failures.is_power_of_two()
                            {
                                tracing::warn!(
                                    source = ?status.source,
                                    consecutive_failures = status.consecutive_failures,
                                    retry_delay_secs = retry_backoff.as_secs(),
                                    "Federated BDK synchronization did not complete; wallet remains unavailable for consensus-dependent actions"
                                );
                            }
                            delay = retry_backoff;
                            retry_backoff = (retry_backoff * 2).min(MAX_SYNC_RETRY_BACKOFF);
                        }
                    }
                }
        });
    }
}

#[cfg(test)]
mod tests {
    use cdk::federation::{
        FederationFrostApplicationId, FederationOnchainPaymentIntent, FederationOperationId,
    };
    use cdk_common::bitcoin::{Network, ScriptBuf};

    use super::*;

    #[test]
    fn leases_are_restart_stable_and_advance_at_bounded_boundaries() {
        let lease = Duration::from_secs(10);
        assert_eq!(lease_attempt(100_000, lease), 11);
        assert_eq!(lease_attempt(109_999, lease), 11);
        assert_eq!(lease_attempt(110_000, lease), 12);
        assert_eq!(
            lease_elapsed(119_999, lease),
            lease - Duration::from_millis(1)
        );
    }

    #[test]
    fn retry_backoff_is_bounded_by_the_signing_lease() {
        assert!(FederationWalletLivenessConfig::default().validate().is_ok());
        assert!(FederationWalletLivenessConfig {
            max_retry_delay: SIGNING_ATTEMPT_LEASE + Duration::from_secs(1),
            ..FederationWalletLivenessConfig::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn fee_allocation_is_deterministic_and_never_exceeds_intent_caps() {
        let application_id =
            FederationFrostApplicationId::from_bytes([7; 32]).expect("application id");
        let scope = FederationTransactionScope {
            root_key_epoch: 1,
            application_id,
            application_key_epoch: 1,
            network: Network::Regtest,
            policy_version: 1,
        };
        let intents = [
            ("first", 4_u64, 1_u64),
            ("second", 6_u64, 2_u64),
            ("third", 10_u64, 3_u64),
        ]
        .into_iter()
        .map(|(quote, maximum_fee_sat, creation_time)| {
            FederationOnchainPaymentIntent::new(
                quote.to_string(),
                FederationOperationId::from_bytes([creation_time as u8; 32]),
                ScriptBuf::from_bytes(vec![0x51]),
                1_000,
                maximum_fee_sat,
                0,
                1,
                creation_time,
                scope,
            )
            .expect("intent")
        })
        .collect::<Vec<_>>();
        let batch = FederationOnchainPaymentBatch::new(intents, 3).expect("batch");

        assert_eq!(fee_contributions(&batch, 9).expect("fees"), vec![4, 5, 0]);
        assert!(fee_contributions(&batch, 21).is_err());
        let rebuilt = FederationOnchainPaymentBatch::new(batch.intents.clone(), 3)
            .expect("rebuilt batch after proposer loss");
        assert_eq!(rebuilt.batch_id, batch.batch_id);
        assert_eq!(
            change_allocation_key(rebuilt.batch_id),
            change_allocation_key(batch.batch_id)
        );

        let policy = cdk::mint::FederationOnchainTransactionPolicy::for_version(1)
            .expect("replacement policy");
        assert_eq!(
            replacement_fee_sat(policy, 5, 500, 500, 1_000).expect("funded replacement"),
            Some(625)
        );
        assert!(replacement_fee_sat(policy, 5, 500, 500, 624).is_err());
    }

    #[test]
    fn replacement_requires_a_higher_current_fee_estimate() {
        let policy =
            cdk::mint::FederationOnchainTransactionPolicy::for_version(1).expect("fee policy");
        for estimate in [1, 2, 3, 4] {
            assert_eq!(
                replacement_fee_sat(policy, estimate, 500, 500, 1_000)
                    .expect("unchanged or lower fee estimate"),
                None,
            );
        }
        assert_eq!(
            replacement_fee_sat(policy, 5, 600, 500, 1_000).expect("minimum relay increment"),
            Some(725),
        );
        assert!(replacement_fee_sat(policy, 5, 600, 500, 724).is_err());
        assert!(replacement_fee_sat(policy, u64::MAX, 500, 500, 1_000).is_err());
    }

    #[test]
    fn payment_inputs_does_not_sweep_unsorted_utxos_at_uncapped_fee_rate() {
        use cdk_common::bitcoin::hashes::Hash;
        use cdk_common::bitcoin::{OutPoint, TxOut, Txid};
        use cdk_common::federation::{
            FederationAddressKeychain, FederationAllocatedAddressRef, FederationWalletUtxo,
            FederationWalletUtxoState,
        };

        let policy =
            cdk::mint::FederationOnchainTransactionPolicy::for_version(1).expect("fee policy");
        let application_id =
            FederationFrostApplicationId::from_bytes([7; 32]).expect("application id");
        let scope = FederationTransactionScope {
            root_key_epoch: 1,
            application_id,
            application_key_epoch: 1,
            network: Network::Regtest,
            policy_version: 1,
        };
        let change_script = ScriptBuf::from_bytes([vec![0x51, 32], vec![9; 32]].concat());
        let make_utxo = |marker: u8, value_sat: u64| FederationWalletUtxo {
            outpoint: OutPoint::new(Txid::from_byte_array([marker; 32]), 0),
            txout: TxOut {
                value: Amount::from_sat(value_sat),
                script_pubkey: change_script.clone(),
            },
            allocation: FederationAllocatedAddressRef {
                application_id,
                application_key_epoch: 1,
                quote: format!("q-{marker}"),
                keychain: FederationAddressKeychain::External,
                derivation_index: u32::from(marker),
            },
            block: None,
            state: FederationWalletUtxoState::Spendable,
            required_observers: 1,
            minimum_confirmations: 1,
            observation_epoch: 0,
            observations: BTreeMap::new(),
            reorg_observations: BTreeMap::new(),
            conflicting_observers: BTreeSet::new(),
            liability_issued: false,
            liability_alarm: false,
            spent_operation_index: None,
        };

        let mut utxos = (1..=9)
            .map(|marker| make_utxo(marker, 1_000))
            .collect::<Vec<_>>();
        let big_utxo = make_utxo(99, 100_000);
        let big_outpoint = big_utxo.outpoint;
        utxos.push(big_utxo);
        let refs = utxos.iter().collect::<Vec<_>>();

        let intent = FederationOnchainPaymentIntent::new(
            "melt-80k".to_string(),
            FederationOperationId::from_bytes([42; 32]),
            change_script.clone(),
            80_000,
            32_900,
            0,
            1,
            1,
            scope,
        )
        .expect("intent");
        let batch = FederationOnchainPaymentBatch::new(vec![intent], 1).expect("batch");

        let (selected, rate) =
            payment_inputs(policy, &batch, &refs, 50, &change_script).expect("valid selection");
        assert_eq!(
            selected,
            vec![big_outpoint],
            "must pick only the single 100k UTXO rather than sweeping all 10 UTXOs"
        );
        assert_eq!(rate, 50);

        // When no valid selection exists within maximum_fee_sat, fail closed
        // instead of sweeping unsorted UTXOs at an uncapped rate.
        let unpayable_intent = FederationOnchainPaymentIntent::new(
            "melt-too-small-fee".to_string(),
            FederationOperationId::from_bytes([43; 32]),
            change_script.clone(),
            80_000,
            100,
            0,
            1,
            2,
            scope,
        )
        .expect("unpayable intent");
        let unpayable_batch =
            FederationOnchainPaymentBatch::new(vec![unpayable_intent], 2).expect("unpayable batch");
        assert!(
            payment_inputs(policy, &unpayable_batch, &refs, 50, &change_script).is_err(),
            "must fail closed instead of falling back to an unsorted uncapped sweep"
        );
    }

    #[tokio::test]
    async fn replacement_fee_estimation_never_uses_a_fallback() {
        let mut policy =
            cdk::mint::FederationOnchainTransactionPolicy::for_version(1).expect("fee policy");
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                current_fee_rate(policy, std::future::ready(Ok::<_, ()>(invalid))).await,
                None
            );
        }
        assert_eq!(
            current_fee_rate(policy, std::future::ready(Err::<f64, _>(()))).await,
            None
        );
        policy.fee_estimation_timeout_millis = 1;
        assert_eq!(
            current_fee_rate::<(), _>(policy, std::future::pending()).await,
            None
        );
        assert_eq!(
            current_fee_rate(policy, std::future::ready(Ok::<_, ()>(5.1))).await,
            Some(6)
        );
    }

    #[test]
    fn offline_proposer_failover_rebuilds_the_same_consensus_batch() {
        let application_id =
            FederationFrostApplicationId::from_bytes([11; 32]).expect("application id");
        let scope = FederationTransactionScope {
            root_key_epoch: 1,
            application_id,
            application_key_epoch: 1,
            network: Network::Regtest,
            policy_version: 1,
        };
        let intent = FederationOnchainPaymentIntent::new(
            "offline-proposer".to_string(),
            FederationOperationId::from_bytes([12; 32]),
            ScriptBuf::from_bytes(vec![0x51]),
            1_000,
            10,
            0,
            1,
            7,
            scope,
        )
        .expect("intent");
        let before_build =
            FederationOnchainPaymentBatch::new(vec![intent.clone()], 7).expect("initial batch");
        let after_lost_build =
            FederationOnchainPaymentBatch::new(vec![intent], 7).expect("failover batch");
        let members = (1..=3)
            .map(|member| cdk::federation::MemberId::new(member).expect("member"))
            .collect::<Vec<_>>();
        let schedule =
            FederationWalletLivenessSchedule::new(before_build.batch_id.to_bytes(), members, 2)
                .expect("schedule");

        assert_ne!(
            schedule.proposer(1).expect("initial proposer"),
            schedule.proposer(2).expect("failover proposer")
        );
        assert_eq!(before_build.batch_id, after_lost_build.batch_id);
        assert_eq!(
            change_allocation_key(before_build.batch_id),
            change_allocation_key(after_lost_build.batch_id)
        );
    }

    #[test]
    fn long_idle_period_reactivates_only_when_payment_work_appears() {
        for _ in 0..100_000 {
            assert_eq!(
                observed_activity(false, 0),
                FederationWalletLivenessActivity::Idle
            );
        }
        assert_eq!(
            observed_activity(true, 0),
            FederationWalletLivenessActivity::WaitingForLease
        );
        assert_eq!(
            observed_activity(false, 1),
            FederationWalletLivenessActivity::WaitingForLease
        );
    }

    #[tokio::test]
    async fn fee_source_success_timeout_disagreement_fallback_and_extremes_are_bounded() {
        let policy =
            cdk::mint::FederationOnchainTransactionPolicy::for_version(1).expect("fee policy");
        assert_eq!(bounded_fee_rate_value(policy, Some(5.1)), 6);
        assert_eq!(bounded_fee_rate_value(policy, None), 2);
        assert_eq!(bounded_fee_rate_value(policy, Some(f64::NAN)), 2);
        assert_eq!(bounded_fee_rate_value(policy, Some(1_000_000.0)), 400);
        assert_eq!(bounded_fee_rate_value(policy, Some(7.0)), 7);
        assert_eq!(bounded_fee_rate_value(policy, Some(9.0)), 9);

        let mut timeout_policy = policy;
        timeout_policy.fee_estimation_timeout_millis = 1;
        let timed_out = bounded_fee_rate::<(), _>(timeout_policy, std::future::pending()).await;
        assert_eq!(timed_out, timeout_policy.fallback_fee_rate_sat_per_vb);
    }

    fn test_journal_entry(
        operation: cdk::federation::FederationOperation,
        application: cdk::federation::FederationApplicationState,
    ) -> cdk::federation::FederationJournalEntry {
        let envelope = cdk::federation::FederationOperationEnvelope::new(
            cdk::federation::FederationId::from_bytes([9; 32]),
            operation,
        );
        let operation_id = envelope.operation_id().expect("operation id");
        cdk::federation::FederationJournalEntry {
            index: 1,
            operation_id,
            envelope,
            conflict_keys: Vec::new(),
            previous_order_digest: cdk::federation::FederationJournalDigest::genesis(),
            order_digest: cdk::federation::FederationJournalDigest::genesis(),
            consensus_evidence: None,
            application,
        }
    }

    fn test_melt_operation() -> cdk::federation::FederationOperation {
        cdk::federation::FederationOperation::Melt(cdk::federation::FederationMeltOperation::new(
            cdk::nuts::MeltRequest::new("melt-quote-1".to_string(), Vec::new(), None),
        ))
    }

    fn test_swap_operation() -> cdk::federation::FederationOperation {
        cdk::federation::FederationOperation::Swap(cdk::federation::FederationSwapOperation::new(
            cdk::nuts::SwapRequest::new(Vec::new(), Vec::new()),
        ))
    }

    fn test_chain_observation_operation() -> cdk::federation::FederationOperation {
        use cdk_common::bitcoin::hashes::Hash as _;
        cdk::federation::FederationOperation::ChainObservation(
            cdk::federation::FederationChainObservation::Reorg(
                cdk::federation::FederationDepositReorgObservation {
                    outpoint: cdk_common::bitcoin::OutPoint::null(),
                    disconnected_block_hash: cdk_common::bitcoin::BlockHash::all_zeros(),
                    disconnected_block_height: 1,
                    observation_epoch: 0,
                    observer: cdk::federation::MemberId::new(1).expect("member"),
                    source: cdk::federation::FederationChainSourceDescriptor::new(
                        cdk::federation::FederationChainSourceScope::Independent,
                        "test-source",
                    )
                    .expect("source"),
                },
            ),
        )
    }

    fn test_transaction_proposal_operation() -> cdk::federation::FederationOperation {
        use cdk_common::bitcoin::hashes::Hash as _;
        let application_id =
            FederationFrostApplicationId::from_bytes([13; 32]).expect("application id");
        let scope = FederationTransactionScope {
            root_key_epoch: 1,
            application_id,
            application_key_epoch: 1,
            network: Network::Regtest,
            policy_version: 1,
        };
        let recipient_script = ScriptBuf::from_bytes([vec![0x51, 0x20], vec![2; 32]].concat());
        let input_script = ScriptBuf::from_bytes([vec![0x51, 0x20], vec![3; 32]].concat());
        let intent = FederationOnchainPaymentIntent::new(
            "proposal-wake".to_string(),
            FederationOperationId::from_bytes([14; 32]),
            recipient_script.clone(),
            10_000,
            1_000,
            0,
            1,
            1,
            scope,
        )
        .expect("intent");
        let batch = FederationOnchainPaymentBatch::new(vec![intent.clone()], 1).expect("batch");
        let outpoint = cdk_common::bitcoin::OutPoint::new(
            cdk_common::bitcoin::Txid::from_byte_array([15; 32]),
            0,
        );
        let unsigned_transaction = cdk_common::bitcoin::Transaction {
            version: cdk_common::bitcoin::transaction::Version::TWO,
            lock_time: cdk_common::bitcoin::absolute::LockTime::ZERO,
            input: vec![cdk_common::bitcoin::TxIn {
                previous_output: outpoint,
                script_sig: ScriptBuf::new(),
                sequence: cdk_common::bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: cdk_common::bitcoin::Witness::new(),
            }],
            output: vec![cdk_common::bitcoin::TxOut {
                value: Amount::from_sat(10_000),
                script_pubkey: recipient_script,
            }],
        };
        let proposal = FederationTransactionProposal::new(
            &batch,
            cdk::federation::MemberId::new(1).expect("member"),
            unsigned_transaction.clone(),
            vec![FederationTransactionInput {
                outpoint,
                previous_output: cdk_common::bitcoin::TxOut {
                    value: Amount::from_sat(10_500),
                    script_pubkey: input_script,
                },
                allocation: cdk::federation::FederationAllocatedAddressRef {
                    application_id,
                    application_key_epoch: 1,
                    quote: "deposit".to_string(),
                    keychain: FederationAddressKeychain::External,
                    derivation_index: 0,
                },
            }],
            vec![FederationTransactionRecipientOutput {
                intent_id: intent.intent_id().expect("intent id"),
                output_index: 0,
                output: unsigned_transaction.output[0].clone(),
                fee_contribution_sat: 500,
            }],
            None,
            500,
            None,
        )
        .expect("proposal");
        cdk::federation::FederationOperation::TransactionProposal(proposal)
    }

    fn test_transaction_signed_operation() -> cdk::federation::FederationOperation {
        use cdk_common::bitcoin::hashes::Hash as _;
        let proposal_id = FederationTransactionProposalId::from_bytes([16; 32]);
        let txid = cdk_common::bitcoin::Txid::from_byte_array([17; 32]);
        cdk::federation::FederationOperation::TransactionSigned(
            cdk::federation::FederationSignedTransaction {
                version: 1,
                proposal_id,
                txid,
                transaction_bytes: Vec::new(),
                policy_audit: cdk::federation::FederationTransactionPolicyAudit {
                    proposal_id,
                    txid,
                    fee_sat: 500,
                    fee_rate_sat_per_kwu: 1_000,
                    weight: 500,
                    fee_contributions: BTreeMap::new(),
                    taproot_sighashes: Vec::new(),
                },
                input_signatures: Vec::new(),
            },
        )
    }

    #[test]
    fn melt_coalescing_window_validation_accepts_zero_and_rejects_above_round_interval() {
        let zero = FederationWalletLivenessWorker::with_melt_coalescing_window(Duration::ZERO)
            .expect("zero coalescing window is valid");
        assert_eq!(zero.melt_coalescing_window(), Duration::ZERO);

        let max = FederationWalletLivenessWorker::with_melt_coalescing_window(
            WALLET_LIVENESS_ROUND_INTERVAL,
        )
        .expect("coalescing window equal to round interval is valid");
        assert_eq!(max.melt_coalescing_window(), WALLET_LIVENESS_ROUND_INTERVAL);

        assert!(FederationWalletLivenessWorker::with_melt_coalescing_window(
            WALLET_LIVENESS_ROUND_INTERVAL + Duration::from_millis(1)
        )
        .is_err());
    }

    #[tokio::test]
    async fn wallet_liveness_wakes_immediately_for_proposal_signed_and_chain_observation() {
        let worker = FederationWalletLivenessWorker::with_intervals_for_test(
            Duration::from_secs(60),
            Duration::from_millis(250),
        )
        .expect("worker");
        let stop = tokio_util::sync::CancellationToken::new();
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.tick().await;

        for operation in [
            test_transaction_proposal_operation(),
            test_transaction_signed_operation(),
            test_chain_observation_operation(),
        ] {
            let entry = test_journal_entry(
                operation,
                cdk::federation::FederationApplicationState::Applied {},
            );
            worker.notify_accepted_operation(&entry);
            let started = Instant::now();
            let reason = tokio::time::timeout(
                Duration::from_millis(100),
                worker.wait_for_next_wake(&stop, &mut interval),
            )
            .await
            .expect("immediate wake must not wait for coalescing or fallback interval");
            assert_eq!(reason, LivenessWakeReason::Immediate);
            assert!(started.elapsed() < Duration::from_millis(100));
        }
    }

    #[tokio::test]
    async fn wallet_liveness_coalesces_concurrent_melts_and_preempts_on_immediate_work() {
        let worker = FederationWalletLivenessWorker::with_intervals_for_test(
            Duration::from_secs(60),
            Duration::from_millis(60),
        )
        .expect("worker");
        let stop = tokio_util::sync::CancellationToken::new();
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.tick().await;

        let melt_entry = test_journal_entry(
            test_melt_operation(),
            cdk::federation::FederationApplicationState::Applied {},
        );
        let notifier = worker.clone();
        let melt_for_task = melt_entry.clone();
        let producer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            notifier.notify_accepted_operation(&melt_for_task);
            tokio::time::sleep(Duration::from_millis(10)).await;
            notifier.notify_accepted_operation(&melt_for_task);
        });

        let started = Instant::now();
        worker.notify_accepted_operation(&melt_entry);
        let reason = tokio::time::timeout(
            Duration::from_millis(400),
            worker.wait_for_next_wake(&stop, &mut interval),
        )
        .await
        .expect("coalesced melt wake must complete well before 60s fallback");
        producer.await.expect("producer");
        assert_eq!(reason, LivenessWakeReason::MeltCoalesced);
        assert!(
            started.elapsed() >= Duration::from_millis(50),
            "melt wake must wait for the coalescing window to batch concurrent melts"
        );

        // Concurrent melt permits arriving during the window were drained so no
        // spurious back-to-back wake fires.
        assert!(
            tokio::time::timeout(
                Duration::from_millis(30),
                worker.wait_for_next_wake(&stop, &mut interval),
            )
            .await
            .is_err(),
            "extra melt wake permits during the coalescing window should be drained"
        );

        // An immediate event (TransactionProposal) arriving during the melt
        // coalescing window preempts the delay immediately.
        let notifier = worker.clone();
        let proposal_entry = test_journal_entry(
            test_transaction_proposal_operation(),
            cdk::federation::FederationApplicationState::Applied {},
        );
        let preempt = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            notifier.notify_accepted_operation(&proposal_entry);
        });
        let preempt_started = Instant::now();
        worker.notify_accepted_operation(&melt_entry);
        let reason = tokio::time::timeout(
            Duration::from_millis(200),
            worker.wait_for_next_wake(&stop, &mut interval),
        )
        .await
        .expect("immediate work must preempt coalescing window");
        preempt.await.expect("preempt task");
        assert_eq!(reason, LivenessWakeReason::Immediate);
        assert!(preempt_started.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn wallet_liveness_zero_coalescing_window_wakes_immediately_on_melt() {
        let worker = FederationWalletLivenessWorker::with_intervals_for_test(
            Duration::from_secs(60),
            Duration::ZERO,
        )
        .expect("worker");
        let stop = tokio_util::sync::CancellationToken::new();
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.tick().await;

        let melt_entry = test_journal_entry(
            test_melt_operation(),
            cdk::federation::FederationApplicationState::Applied {},
        );
        worker.notify_accepted_operation(&melt_entry);
        let reason = tokio::time::timeout(
            Duration::from_millis(50),
            worker.wait_for_next_wake(&stop, &mut interval),
        )
        .await
        .expect("zero coalescing window must wake immediately");
        assert_eq!(reason, LivenessWakeReason::Immediate);
    }

    #[tokio::test]
    async fn wallet_liveness_ignores_non_applied_and_unrelated_operations() {
        let worker = FederationWalletLivenessWorker::with_intervals_for_test(
            Duration::from_secs(60),
            Duration::from_millis(10),
        )
        .expect("worker");
        let stop = tokio_util::sync::CancellationToken::new();
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.tick().await;

        worker.notify_accepted_operation(&test_journal_entry(
            test_melt_operation(),
            cdk::federation::FederationApplicationState::Accepted {},
        ));
        worker.notify_accepted_operation(&test_journal_entry(
            test_melt_operation(),
            cdk::federation::FederationApplicationState::Rejected {
                response: cdk::error::ErrorResponse::new(
                    cdk::error::ErrorCode::Unknown(0),
                    "rejected".to_string(),
                ),
            },
        ));
        worker.notify_accepted_operation(&test_journal_entry(
            test_swap_operation(),
            cdk::federation::FederationApplicationState::Applied {},
        ));

        assert!(
            tokio::time::timeout(
                Duration::from_millis(30),
                worker.wait_for_next_wake(&stop, &mut interval),
            )
            .await
            .is_err(),
            "non-applied or unrelated operations must not wake wallet liveness"
        );
    }
}
