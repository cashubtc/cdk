//! Federation mint state integration.

use std::sync::Arc;

use anyhow::Result;

#[cfg(feature = "federation-bdk")]
use cdk::federation::FederationOnchainWalletStatus;
#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
use cdk::federation::{
    FederationAddressAllocationScope, FederationAddressKeychain, FederationChainObservation,
    FederationFrostApplicationId,
};
use cdk::federation::{
    FederationAlephBftUnitPayload, FederationCheckpointError, FederationCheckpointQuorum,
    FederationConsensusRuntimeStatus, FederationDkgActivationRequest,
    FederationDkgFinalizedMemberConfig, FederationDkgParticipantCommitment,
    FederationDkgParticipantCommitmentReveal, FederationDkgSecretShareRequest,
    FederationDkgTranscriptSignatureRequest, FederationError,
    FederationInvalidOperationAlertSummary, FederationJournalAppendOutcome,
    FederationJournalCatchUpResponse, FederationJournalEntry, FederationOperationEnvelope,
    FederationOperationId, FederationOperationKind, FederationOperationStatus,
    FederationRestMessageKind, FederationSubmitOperationResponse, MemberId,
};

use cdk::mint::Mint;

use super::state::*;
use crate::FederationNodeRuntime;

/// A federation member: the mint and the runtime that drives its federation.
#[derive(Clone)]
#[allow(missing_debug_implementations)]
pub struct FederationNode {
    /// The member's mint.
    pub mint: Arc<Mint>,
    /// Consensus, synchronization and custody handles for this member.
    pub federation: FederationNodeRuntime,
}

impl FederationNode {
    /// Validate one bounded local descriptor-wallet observation against
    /// accepted allocation state, then submit it through normal federation
    /// consensus. Raw member-local scans never mutate canonical UTXOs directly.
    #[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
    pub async fn submit_federation_chain_observation(
        &self,
        observation: FederationChainObservation,
    ) -> Result<FederationSubmitOperationResponse, cdk::Error> {
        if let FederationChainObservation::Deposit(deposit) = &observation {
            let allocation = self
                .mint
                .federation_address_allocation(
                    deposit.allocation.scope(),
                    &deposit.allocation.quote,
                )
                .await?
                .ok_or_else(|| {
                    cdk::Error::Custom(
                        "federation chain observation has no accepted address allocation"
                            .to_string(),
                    )
                })?;
            deposit.allocation.validate_allocation(&allocation)?;
            let runtime = self.mint.federation_config().ok_or(cdk::Error::Internal)?;
            let wallet_config = runtime
                .public_config()
                .frost_wallet
                .as_ref()
                .ok_or(cdk::Error::Internal)?;
            let expected_script = wallet_config
                .cdk_onchain_application
                .as_ref()
                .filter(|application| {
                    application.application_id == deposit.allocation.application_id
                        && application.application_key_epoch
                            == deposit.allocation.application_key_epoch
                })
                .map(|_| {
                    wallet_config.derive_cdk_onchain_script(
                        runtime.public_config(),
                        deposit.allocation.application_id,
                        deposit.allocation.application_key_epoch,
                        deposit.allocation.keychain,
                        deposit.allocation.derivation_index,
                    )
                })
                .transpose()?;
            #[cfg(feature = "federation-bark")]
            let expected_script = match expected_script {
                Some(script) => Some(script),
                None => cdk_federation_bark::federation_bark_recovery_application(
                    runtime.public_config(),
                )?
                .filter(|application| {
                    application.application_id() == deposit.allocation.application_id
                        && application.application_key_epoch()
                            == deposit.allocation.application_key_epoch
                })
                .map(|application| {
                    application.derive_script(
                        runtime.public_config(),
                        &wallet_config.root,
                        deposit.allocation.keychain == FederationAddressKeychain::Internal,
                        deposit.allocation.derivation_index,
                    )
                })
                .transpose()?,
            };
            let expected_script = expected_script.ok_or_else(|| {
                cdk::Error::Federation(FederationError::ChainObservationInvalid {
                    reason: "deposit scope is not a configured descriptor application",
                })
            })?;
            if deposit.txout.script_pubkey != expected_script {
                return Err(cdk::Error::Federation(
                    FederationError::ChainObservationInvalid {
                        reason: "deposit script does not match accepted allocation",
                    },
                ));
            }
            #[cfg(feature = "federation-bdk")]
            let local_wallet = self.federation.onchain_wallets().iter().find_map(|wallet| {
                let scope = wallet.scope();
                (scope.application_id() == deposit.allocation.application_id.to_bytes()
                    && scope.application_key_epoch() == deposit.allocation.application_key_epoch)
                    .then(|| wallet.clone())
            });
            #[cfg(not(feature = "federation-bdk"))]
            let local_wallet = None::<cdk_bitcoin_wallet::FederatedDescriptorWallet>;
            #[cfg(feature = "federation-bark")]
            let local_wallet = local_wallet.or_else(|| {
                self.federation.bark_runtime().and_then(|runtime| {
                    let wallet = runtime.recovery_wallet();
                    let scope = wallet.scope();
                    (scope.application_id() == deposit.allocation.application_id.to_bytes()
                        && scope.application_key_epoch()
                            == deposit.allocation.application_key_epoch)
                        .then(|| wallet.as_ref().clone())
                })
            });
            let local_wallet = local_wallet.ok_or_else(|| {
                cdk::Error::Custom(
                    "federation chain observation has no local watch-only wallet".to_string(),
                )
            })?;
            let required_height = deposit.confirmation.map_or(0, |confirmation| {
                confirmation
                    .block_height
                    .saturating_add(confirmation.confirmation_depth.saturating_sub(1))
            });
            local_wallet
                .ensure_ready(required_height)
                .await
                .map_err(|_| {
                    cdk::Error::Custom(
                        "local federation chain view is not ready for observation".to_string(),
                    )
                })?;
        }
        let envelope = self
            .mint
            .federation_config()
            .ok_or(cdk::Error::Internal)?
            .chain_observation_operation(observation)?;
        self.submit_federation_envelope(envelope).await
    }

    /// Allocate or recover one consensus-controlled address. No BDK reveal is
    /// attempted until the operation has a terminal consensus result and the
    /// accepted mapping is readable from materialized state.
    #[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
    pub async fn allocate_federation_onchain_address(
        &self,
        quote: &str,
        application_id: FederationFrostApplicationId,
        application_key_epoch: u64,
        keychain: FederationAddressKeychain,
    ) -> Result<String, cdk::Error> {
        let timer = crate::latency::FederationLatencyTimer::start(
            crate::latency::FederationLatencyCorrelation::Quote,
            quote.to_owned(),
            crate::latency::FederationLatencyBackend::Bdk,
            crate::latency::FederationLatencyDirection::Internal,
            crate::latency::FederationLatencyPhase::BdkAddressAllocation,
        );
        let result = self
            .allocate_federation_onchain_address_inner(
                quote,
                application_id,
                application_key_epoch,
                keychain,
            )
            .await;
        timer.finish(crate::latency::FederationLatencyOutcome::from_success(
            result.is_ok(),
        ));
        result
    }

    #[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
    pub async fn allocate_federation_onchain_address_inner(
        &self,
        quote: &str,
        application_id: FederationFrostApplicationId,
        application_key_epoch: u64,
        keychain: FederationAddressKeychain,
    ) -> Result<String, cdk::Error> {
        if let Some(address) = self
            .reveal_accepted_federation_onchain_address(
                quote,
                application_id,
                application_key_epoch,
                keychain,
            )
            .await?
        {
            return Ok(address);
        }
        let envelope = self
            .mint
            .federation_config()
            .ok_or(cdk::Error::Internal)?
            .address_allocation_operation(quote, application_id, application_key_epoch, keychain)?;
        let response = self.submit_federation_envelope(envelope).await?;
        if let Some(address) = self
            .reveal_accepted_federation_onchain_address(
                quote,
                application_id,
                application_key_epoch,
                keychain,
            )
            .await?
        {
            return Ok(address);
        }
        response.ensure_accepted()?;
        Err(cdk::Error::Custom(
            "accepted federation address allocation is not materialized".to_string(),
        ))
    }

    #[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
    pub async fn reveal_accepted_federation_onchain_address(
        &self,
        quote: &str,
        application_id: FederationFrostApplicationId,
        application_key_epoch: u64,
        keychain: FederationAddressKeychain,
    ) -> Result<Option<String>, cdk::Error> {
        let scope = FederationAddressAllocationScope {
            application_id,
            application_key_epoch,
        };
        let allocation = match self
            .mint
            .federation_address_allocation(scope, quote)
            .await?
        {
            Some(allocation) if allocation.keychain == keychain => allocation,
            Some(_) => {
                return Err(cdk::Error::Federation(
                    FederationError::AddressAllocationConflict {
                        quote: quote.to_string(),
                    },
                ));
            }
            None => return Ok(None),
        };
        #[cfg(feature = "federation-bdk")]
        if let Some(wallet) = self.federation.onchain_wallets().iter().find(|wallet| {
            let wallet_scope = wallet.scope();
            wallet_scope.application_id() == application_id.to_bytes()
                && wallet_scope.application_key_epoch() == application_key_epoch
        }) {
            let wallet_keychain = match keychain {
                FederationAddressKeychain::External => {
                    cdk_bitcoin_wallet::FederatedWalletKeychain::External
                }
                FederationAddressKeychain::Internal => {
                    cdk_bitcoin_wallet::FederatedWalletKeychain::Internal
                }
            };
            return wallet
                .reveal_address(wallet_keychain, allocation.derivation_index)
                .await
                .map(Some)
                .map_err(|_| {
                    cdk::Error::Custom(
                        "accepted federation address allocation could not be revealed locally"
                            .to_string(),
                    )
                });
        }
        #[cfg(feature = "federation-bark")]
        if let Some(runtime) = self.federation.bark_runtime() {
            let wallet = runtime.recovery_wallet();
            let wallet_scope = wallet.scope();
            if wallet_scope.application_id() == application_id.to_bytes()
                && wallet_scope.application_key_epoch() == application_key_epoch
            {
                let wallet_keychain = match keychain {
                    FederationAddressKeychain::External => {
                        cdk_bark::FederatedWalletKeychain::External
                    }
                    FederationAddressKeychain::Internal => {
                        cdk_bark::FederatedWalletKeychain::Internal
                    }
                };
                return wallet
                    .reveal_address(wallet_keychain, allocation.derivation_index)
                    .await
                    .map(Some)
                    .map_err(|_| {
                        cdk::Error::Custom(
                            "accepted Bark recovery allocation could not be revealed locally"
                                .to_string(),
                        )
                    });
            }
        }
        Err(cdk::Error::Custom(
            "accepted federation address allocation has no local descriptor wallet".to_string(),
        ))
    }

    #[cfg(feature = "federation-bdk")]
    pub async fn federation_onchain_wallet_statuses(&self) -> Vec<FederationOnchainWalletStatus> {
        let mut statuses = Vec::with_capacity(self.federation.onchain_wallets().len());
        for wallet in self.federation.onchain_wallets() {
            let status = wallet.sync_status().await;
            let observation_source = wallet.observation_source();
            let correlated_source_warning = matches!(
                observation_source.scope,
                cdk_bitcoin_wallet::FederatedChainSourceScope::Shared
            );
            statuses.push(FederationOnchainWalletStatus {
                source: match status.source {
                    cdk_bitcoin_wallet::ChainSourceKind::Esplora => "esplora",
                    cdk_bitcoin_wallet::ChainSourceKind::BitcoinRpc => "bitcoin_rpc",
                    cdk_bitcoin_wallet::ChainSourceKind::Electrum => "electrum",
                }
                .to_string(),
                source_scope: if correlated_source_warning {
                    "shared"
                } else {
                    "independent"
                }
                .to_string(),
                source_id: observation_source.source_id.clone(),
                correlated_source_warning,
                health: match status.health {
                    cdk_bitcoin_wallet::FederatedWalletSyncHealth::NeverSynced => "never_synced",
                    cdk_bitcoin_wallet::FederatedWalletSyncHealth::Healthy => "healthy",
                    cdk_bitcoin_wallet::FederatedWalletSyncHealth::Degraded => "degraded",
                }
                .to_string(),
                local_tip_height: status.local_tip_height,
                local_tip_hash: status.local_tip_hash,
                last_success_unix: status.last_success_unix,
                consecutive_failures: status.consecutive_failures,
            });
        }
        statuses
    }

    pub async fn federation_pending_mempool_len(&self) -> usize {
        self.federation.pending_mempool_len().await
    }

    pub async fn federation_aleph_bft_status(&self) -> Option<FederationConsensusRuntimeStatus> {
        self.federation.aleph_bft_status().await
    }

    pub async fn federation_aleph_bft_live_session_active(&self) -> bool {
        self.federation.live_session_active().await
    }

    pub async fn federation_aleph_bft_network_inbound_active(&self) -> bool {
        self.federation.network_inbound_active().await
    }

    pub async fn mark_aleph_bft_peer_activity(
        &self,
        session_id: u64,
        operation_id: FederationOperationId,
    ) -> Result<(), cdk::Error> {
        self.federation
            .mark_peer_activity(session_id, operation_id)
            .await
    }

    pub async fn federation_invalid_operation_alert_summaries(
        &self,
    ) -> Vec<FederationInvalidOperationAlertSummary> {
        match &self.federation.invalid_operation_alerts() {
            Some(alerts) => alerts.lock().await.summaries(std::time::Instant::now()),
            None => Vec::new(),
        }
    }

    pub async fn record_federation_invalid_operation_alert(
        &self,
        source: FederationInvalidOperationSource,
    ) {
        let Some(alerts) = &self.federation.invalid_operation_alerts() else {
            return;
        };
        let Some(event) = alerts
            .lock()
            .await
            .record(source, std::time::Instant::now())
        else {
            return;
        };
        tracing::warn!(
            source = event.source.as_str(),
            count = event.count,
            threshold = event.threshold,
            window_secs = event.window_secs,
            "Federation invalid operation alert threshold reached"
        );
    }

    pub fn submit_federation_envelope(
        &self,
        envelope: FederationOperationEnvelope,
    ) -> futures::future::BoxFuture<'_, Result<FederationSubmitOperationResponse, cdk::Error>> {
        Box::pin(self.submit_federation_envelope_inner(envelope))
    }

    pub async fn submit_federation_envelope_inner(
        &self,
        envelope: FederationOperationEnvelope,
    ) -> Result<FederationSubmitOperationResponse, cdk::Error> {
        self.validate_federation_envelope_admission(&envelope)
            .await?;
        let operation_id = envelope.operation_id()?;
        self.ensure_federation_ready_for_public_submit().await?;

        let coordinate_wallet_publication =
            crate::wallet_operation_publisher::coordinates(envelope.operation.kind())
                && self.federation.finality == crate::FederationFinalityMode::Live;
        if coordinate_wallet_publication {
            return Box::pin(
                self.submit_coordinated_wallet_federation_envelope(envelope, operation_id),
            )
            .await;
        }

        self.submit_validated_federation_envelope_to_consensus(envelope, operation_id)
            .await
    }

    pub async fn submit_federation_ordered_successor_group(
        &self,
        envelopes: Vec<FederationOperationEnvelope>,
    ) -> Result<Vec<FederationSubmitOperationResponse>, cdk::Error> {
        let operation_ids = envelopes
            .iter()
            .map(FederationOperationEnvelope::operation_id)
            .collect::<Result<Vec<_>, _>>()?;
        let responses = self
            .submit_federation_ordered_successor_group_raw(envelopes)
            .await?;
        for (response, operation_id) in responses.iter().zip(operation_ids) {
            validate_federation_submit_response(response, operation_id)?;
        }
        Ok(responses)
    }

    /// Submit an ordered successor group and validate each response's identity
    /// without failing early if a trailing opportunistic successor is rejected.
    pub async fn submit_federation_ordered_successor_group_raw(
        &self,
        envelopes: Vec<FederationOperationEnvelope>,
    ) -> Result<Vec<FederationSubmitOperationResponse>, cdk::Error> {
        let Some(first) = envelopes.first() else {
            return Err(FederationError::AlephBft(
                cdk::federation::FederationAlephBftError::OrderedGroupInvalid {
                    reason: "ordered successor group cannot be empty",
                },
            )
            .into());
        };
        self.validate_federation_envelope_admission(first).await?;
        for successor in envelopes.iter().skip(1) {
            self.federation
                .validate_envelope_static_admission(successor)
                .await?;
        }
        let operation_ids = envelopes
            .iter()
            .map(FederationOperationEnvelope::operation_id)
            .collect::<Result<Vec<_>, _>>()?;
        self.ensure_federation_ready_for_public_submit().await?;
        let responses = self.federation.submit_envelope_group(envelopes).await?;
        for (response, operation_id) in responses.iter().zip(operation_ids) {
            response.validate(operation_id)?;
        }
        Ok(responses)
    }

    pub async fn submit_coordinated_wallet_federation_envelope(
        &self,
        envelope: FederationOperationEnvelope,
        operation_id: FederationOperationId,
    ) -> Result<FederationSubmitOperationResponse, cdk::Error> {
        let config = self.mint.federation_config().ok_or(cdk::Error::Internal)?;
        let rank = crate::wallet_operation_publisher::publisher_rank(
            config.public_config().members.keys().copied(),
            operation_id,
            config.member_id(),
        )
        .ok_or(cdk::Error::Internal)?;
        if let Some(delay) = crate::wallet_operation_publisher::prior_publisher_wait(rank) {
            if let Some(response) = crate::wallet_operation_publisher::wait_for_prior_publisher(
                &self.federation,
                operation_id,
                delay,
            )
            .await?
            {
                validate_federation_submit_response(&response, operation_id)?;
                return Ok(*response);
            }
        }

        self.submit_validated_federation_envelope_to_consensus(envelope, operation_id)
            .await
    }

    pub fn submit_federation_envelope_to_consensus(
        &self,
        envelope: FederationOperationEnvelope,
    ) -> futures::future::BoxFuture<'_, Result<FederationSubmitOperationResponse, cdk::Error>> {
        Box::pin(self.submit_federation_envelope_to_consensus_inner(envelope))
    }

    async fn submit_federation_envelope_to_consensus_inner(
        &self,
        envelope: FederationOperationEnvelope,
    ) -> Result<FederationSubmitOperationResponse, cdk::Error> {
        self.validate_federation_envelope_admission(&envelope)
            .await?;
        let operation_id = envelope.operation_id()?;
        self.submit_validated_federation_envelope_to_consensus(envelope, operation_id)
            .await
    }

    async fn submit_validated_federation_envelope_to_consensus(
        &self,
        envelope: FederationOperationEnvelope,
        operation_id: FederationOperationId,
    ) -> Result<FederationSubmitOperationResponse, cdk::Error> {
        let response = self.federation.submit_envelope(envelope).await?;
        validate_federation_submit_response(&response, operation_id)?;
        Ok(response)
    }

    pub async fn validate_federation_envelope_admission(
        &self,
        envelope: &FederationOperationEnvelope,
    ) -> Result<(), cdk::Error> {
        if let Some(config) = self.mint.effective_federation_config().await? {
            match &envelope.operation {
                cdk::federation::FederationOperation::Swap(swap) => {
                    envelope.verify_authorization(config.public_config())?;
                    let operation_id = envelope.operation_id()?;
                    if config.is_operation_admission_verified(operation_id, swap.request.inputs()) {
                        return Ok(());
                    }
                    config
                        .validate_federated_swap_operation_submission_async(swap.clone())
                        .await?;
                    config.record_verified_operation_admission(operation_id, swap.request.inputs());
                    return Ok(());
                }
                cdk::federation::FederationOperation::Melt(melt) => {
                    envelope.verify_authorization(config.public_config())?;
                    let operation_id = envelope.operation_id()?;
                    if config.is_operation_admission_verified(operation_id, melt.request.inputs()) {
                        return Ok(());
                    }
                    config
                        .validate_federated_melt_operation_submission_async(melt.clone())
                        .await?;
                    config.record_verified_operation_admission(operation_id, melt.request.inputs());
                    return Ok(());
                }
                _ => {}
            }
        }
        self.federation.validate_envelope_admission(envelope).await
    }

    pub async fn submit_federation_payment_observation_envelope(
        &self,
        envelope: FederationOperationEnvelope,
    ) -> Result<FederationSubmitOperationResponse, cdk::Error> {
        match envelope.operation.kind() {
            FederationOperationKind::MintQuotePayment
            | FederationOperationKind::MeltQuotePayment => {}
            other => {
                return Err(cdk::Error::Custom(format!(
                    "federation payment observation expected payment operation, got {other}"
                )));
            }
        }
        let operation_id = envelope.operation_id()?;
        let response = self
            .submit_federation_envelope_to_consensus(envelope)
            .await?;
        validate_federation_submit_response(&response, operation_id)?;
        Ok(response)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn wait_for_federation_operation_acceptance(
        &self,
        operation_id: FederationOperationId,
    ) -> Option<FederationSubmitOperationResponse> {
        self.wait_for_federation_operation_acceptance_with_limit(operation_id, usize::MAX)
            .await
            .ok()
            .flatten()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn wait_for_federation_operation_acceptance_with_limit(
        &self,
        operation_id: FederationOperationId,
        waiter_limit: usize,
    ) -> Result<Option<FederationSubmitOperationResponse>, cdk::Error> {
        self.federation
            .wait_for_operation_result_with_limit(operation_id, waiter_limit)
            .await
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn federation_pending_response_waiter_count(&self) -> usize {
        self.federation.pending_response_waiter_count()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn wait_for_federation_pending_response_waiter_count(&self, expected: usize) {
        self.federation
            .wait_for_pending_response_waiter_count(expected)
            .await;
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn federation_response_cache_entry_count(&self) -> usize {
        self.federation.response_cache_entry_count()
    }

    pub fn federation_operation_notification_stats(&self) -> FederationOperationNotificationStats {
        self.federation.operation_notification_stats()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn notify_federation_operation(&self, response: FederationSubmitOperationResponse) {
        self.federation.notify_operation(response);
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn federation_submit_responses_with_current_status(
        &self,
        responses: &[FederationSubmitOperationResponse],
    ) -> Vec<FederationSubmitOperationResponse> {
        self.federation
            .responses_with_current_status(responses)
            .await
    }

    pub async fn apply_federation_aleph_bft_finalized_unit(
        &self,
        payload: FederationAlephBftUnitPayload,
    ) -> Result<Vec<FederationSubmitOperationResponse>, cdk::Error> {
        self.federation.apply_finalized_unit(payload).await
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn apply_federation_catch_up_response(
        &self,
        response: &FederationJournalCatchUpResponse,
    ) -> Result<Vec<FederationJournalEntry>, cdk::Error> {
        self.federation.apply_test_catch_up_response(response).await
    }

    pub async fn apply_federation_checkpoint_catch_up_response(
        &self,
        response: &FederationJournalCatchUpResponse,
        quorum: &FederationCheckpointQuorum,
    ) -> Result<Vec<FederationJournalEntry>, cdk::Error> {
        self.federation
            .apply_checkpoint_catch_up_response(response, quorum)
            .await
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn persist_federation_dkg_sequence(
        &self,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.federation.persist_dkg_sequence(sender, sequence).await
    }

    pub async fn persist_federation_dkg_commitment(
        &self,
        commitment: &FederationDkgParticipantCommitment,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.federation
            .persist_dkg_commitment(commitment, sender, sequence)
            .await
    }

    pub async fn persist_federation_dkg_reveal(
        &self,
        reveal: &FederationDkgParticipantCommitmentReveal,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.federation
            .persist_dkg_reveal(reveal, sender, sequence)
            .await
    }

    pub async fn persist_federation_frost_dkg_round1(
        &self,
        request: &cdk::federation::FederationFrostDkgRound1Request,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.federation
            .persist_frost_dkg_round1(request, sender, sequence)
            .await
    }

    pub async fn persist_federation_frost_dkg_round2(
        &self,
        record: &cdk::federation::FederationFrostDkgRound2Record,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.federation
            .persist_frost_dkg_round2(record, sender, sequence)
            .await
    }

    pub async fn persist_federation_frost_dkg_confirmation(
        &self,
        request: &cdk::federation::FederationFrostDkgConfirmationRequest,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.federation
            .persist_frost_dkg_confirmation(request, sender, sequence)
            .await
    }

    pub async fn persist_federation_dkg_secret_share_contribution(
        &self,
        contribution: &FederationDkgSecretShareRequest,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.federation
            .persist_dkg_secret_share_contribution(contribution, sender, sequence)
            .await
    }

    pub async fn persist_federation_dkg_transcript_signature(
        &self,
        signature: &FederationDkgTranscriptSignatureRequest,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.federation
            .persist_dkg_transcript_signature(signature, sender, sequence)
            .await
    }

    pub async fn persist_federation_dkg_activation(
        &self,
        activation: &FederationDkgActivationRequest,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.federation
            .persist_dkg_activation(activation, sender, sequence)
            .await
    }

    pub fn ready_federation_dkg_finalized_member_config(
        &self,
    ) -> Option<Arc<FederationDkgFinalizedMemberConfig>> {
        self.federation.ready_dkg_finalized_member_config()
    }

    pub async fn remember_federation_dkg_finalized_member_config(
        &self,
        finalized: Arc<FederationDkgFinalizedMemberConfig>,
    ) -> Result<(), cdk::Error> {
        self.federation
            .remember_dkg_finalized_member_config(finalized)
            .await
    }

    pub async fn record_federation_sequence(
        &self,
        kind: FederationRestMessageKind,
        sender: MemberId,
        sequence: u64,
    ) {
        self.federation
            .record_sequence(kind, sender, sequence)
            .await;
    }

    pub async fn restore_federation_startup_readiness(&self) {
        self.federation.restore_startup_readiness().await;
    }

    pub async fn federation_sync_status(&self) -> Option<FederationSyncStatus> {
        self.federation.sync_status().await
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn federation_sync_transition_stats(&self) -> Option<FederationSyncTransitionStats> {
        let sync = self.federation.sync_handle()?;
        Some(sync.lock().await.transition_stats())
    }

    pub async fn mark_federation_lagging(
        &self,
        peer: MemberId,
        local_operation_count: u64,
        peer_operation_count: u64,
    ) {
        self.federation
            .mark_lagging(peer, local_operation_count, peer_operation_count)
            .await;
    }

    pub async fn mark_federation_awaiting_quorum(&self, operation_count: u64) {
        self.federation.mark_awaiting_quorum(operation_count).await;
    }

    pub async fn mark_federation_catching_up(&self, peer: MemberId) {
        self.federation.mark_catching_up(peer).await;
    }

    pub async fn mark_federation_healthy(&self) {
        self.federation.mark_healthy().await;
    }

    pub async fn mark_federation_halted<S>(&self, reason: S)
    where
        S: Into<String>,
    {
        self.federation.mark_halted(reason.into()).await;
    }

    pub async fn ensure_federation_ready_for_public_submit(&self) -> Result<(), cdk::Error> {
        self.ensure_federation_ready_for_authoritative_read().await
    }

    pub async fn ensure_federation_ready_for_authoritative_read(&self) -> Result<(), cdk::Error> {
        self.federation.ensure_ready_for_authoritative_read().await
    }

    pub async fn audit_trusted_federation_checkpoint(
        &self,
    ) -> Result<cdk::federation::FederationCheckpointAuditResponse, cdk::Error> {
        let audit = self
            .federation
            .audit_trusted_checkpoint_materialized_state()
            .await;
        if matches!(
            &audit,
            Err(cdk::Error::Federation(
                cdk::federation::FederationError::Checkpoint(
                    FederationCheckpointError::MaterializedStateAuditMismatch { .. }
                )
            ))
        ) {
            crate::halt_current_federation_aleph_bft_session(
                self,
                "failed an operator-requested trusted-checkpoint materialized-state audit",
            )
            .await;
        }
        audit
    }
}

pub fn accepted_federation_journal_entries(
    entries: &[FederationJournalEntry],
) -> Vec<FederationJournalEntry> {
    entries
        .iter()
        .filter(|entry| matches!(entry.status(), FederationOperationStatus::Accepted))
        .cloned()
        .collect()
}

#[cfg(any(test, feature = "test-utils"))]
pub fn should_overlay_local_status_after_aleph_bft_recovery(
    status: FederationOperationStatus,
) -> bool {
    matches!(
        status,
        FederationOperationStatus::Applied | FederationOperationStatus::Rejected
    )
}

#[cfg(any(test, feature = "test-utils"))]
pub fn stale_local_aleph_bft_entries_to_retry(
    local_entries: &[FederationJournalEntry],
    recovered_entries: &[FederationJournalEntry],
) -> Vec<FederationJournalEntry> {
    local_entries
        .iter()
        .zip(recovered_entries.iter())
        .filter_map(|(local_entry, recovered_entry)| {
            let finalized_entry_is_accepted = matches!(
                recovered_entry.status(),
                FederationOperationStatus::Accepted
            );
            let local_entry_needs_retry = matches!(
                local_entry.status(),
                FederationOperationStatus::Accepted | FederationOperationStatus::Failed
            );
            (finalized_entry_is_accepted && local_entry_needs_retry)
                .then(|| recovered_entry.clone())
        })
        .collect()
}

pub fn is_retryable_federation_apply_error(err: &cdk::Error) -> bool {
    match err {
        cdk::Error::ConcurrentUpdate => true,
        cdk::Error::Database(err) => is_retryable_federation_database_error(err),
        _ => false,
    }
}

pub fn is_retryable_federation_database_error(err: &cdk::cdk_database::Error) -> bool {
    matches!(
        err,
        cdk::cdk_database::Error::ConcurrentUpdate | cdk::cdk_database::Error::Locked
    )
}

pub fn federation_submit_response_with_entry(
    response: &FederationSubmitOperationResponse,
    current_entry: FederationJournalEntry,
) -> FederationSubmitOperationResponse {
    let mut response = response.clone();
    match &mut response.outcome {
        FederationJournalAppendOutcome::Appended(entry)
        | FederationJournalAppendOutcome::Duplicate(entry) => {
            *entry = current_entry;
        }
    }
    response
}
