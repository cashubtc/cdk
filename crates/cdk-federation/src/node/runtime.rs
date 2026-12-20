//! Federation node runtime ownership.

use std::sync::atomic::AtomicU64;
#[cfg(any(test, feature = "test-utils"))]
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use crate::network::peer_client::FederationRestPeerClient;
use crate::node::components::FederationRuntimeComponents;
#[cfg(any(test, feature = "test-utils"))]
use crate::FederationSyncHandle;
use crate::{
    FederationAlephBftLiveSessionState, FederationAlephBftNetworkInboundState,
    FederationConsensusHandle, FederationDkgMemberAdmissionHandle,
    FederationInvalidOperationAlertHandle, FederationNotificationHandle,
    FederationRestAdmissionHandle, FederationSequenceHandle, FederationSyncStatus,
};
use crate::{FederationPeerSyncConfig, FederationTransport};
use cdk::federation::{
    FederationAlephBftError, FederationAlephBftUnitPayload, FederationApplicationState,
    FederationCheckpoint, FederationCheckpointBoundary, FederationCheckpointQuorum,
    FederationCheckpointSignature, FederationCheckpointSummary, FederationConsensusRuntimeStatus,
    FederationError, FederationJournalEntry, FederationMaterializedStateDigest,
    FederationOperationId, FederationOperationStatus, MemberConfigPublic, MemberId,
};
use cdk::mint::{is_definitive_federation_apply_rejection, FederationRuntimeConfig, Mint};

/// Required handles shared by setup and active member operation.
#[allow(missing_debug_implementations)]
#[derive(Clone)]
pub struct FederationMemberContext {
    pub mint: Arc<Mint>,
    pub consensus: FederationConsensusHandle,
    pub sequences: FederationSequenceHandle,
    pub notifications: FederationNotificationHandle,
    pub peer_sync_config: FederationPeerSyncConfig,
    pub private_rest_admission: FederationRestAdmissionHandle,
    pub invalid_operation_alerts: FederationInvalidOperationAlertHandle,
}

impl FederationMemberContext {
    pub fn new(
        mint: Arc<Mint>,
        consensus: FederationConsensusHandle,
        sequences: FederationSequenceHandle,
        peer_sync_config: FederationPeerSyncConfig,
    ) -> Self {
        Self {
            mint,
            consensus,
            sequences,
            peer_sync_config,
            notifications: Arc::new(crate::FederationOperationNotifications::default()),
            private_rest_admission: Arc::new(tokio::sync::Semaphore::new(
                peer_sync_config.private_rest_inbound_concurrency_limit,
            )),
            invalid_operation_alerts: Arc::new(tokio::sync::Mutex::new(
                crate::FederationInvalidOperationAlertTracker::default(),
            )),
        }
    }
}

/// Setup owns authenticated coordination handles but cannot start payment workers.
#[allow(missing_debug_implementations)]
#[derive(Clone)]
pub enum FederationMembership {
    Standalone,
    Setup(FederationMemberContext),
    Active(FederationMemberContext),
}

impl FederationMembership {
    pub fn configured(member: FederationMemberContext) -> Self {
        if member
            .mint
            .federation_config()
            .is_some_and(|config| !config.public_config().keysets.is_empty())
        {
            Self::Active(member)
        } else {
            Self::Setup(member)
        }
    }

    fn context(&self) -> Option<&FederationMemberContext> {
        match self {
            Self::Standalone => None,
            Self::Setup(member) | Self::Active(member) => Some(member),
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self, Self::Active(_))
    }
}

/// Runtime-owned handles for one active federation member.
#[derive(Clone)]
#[allow(missing_debug_implementations)]
pub struct FederationNodeRuntime {
    pub transport: FederationTransport,
    pub membership: FederationMembership,
    pub tasks: crate::node::services::FederationTaskGroup,
    pub payment_observer: crate::FederationPaymentObserver,
    #[cfg(feature = "federation-bdk")]
    pub transaction_broadcaster: crate::FederationTransactionBroadcaster,
    #[cfg(feature = "federation-bdk")]
    pub wallet_liveness: crate::FederationWalletLivenessWorker,
    #[cfg(feature = "federation-bdk")]
    pub onchain_sync_interval: Option<std::time::Duration>,
    pub components: FederationRuntimeComponents,
    pub aleph_bft_network_inbound: FederationAlephBftNetworkInboundState,
    pub aleph_bft_live_session: FederationAlephBftLiveSessionState,
    pub aleph_bft_halt_epoch: Arc<AtomicU64>,
    pub finality: FederationFinalityMode,
    peer_client: Arc<OnceLock<FederationRestPeerClient<FederationTransport>>>,
}

/// How finalized consensus units reach this node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FederationFinalityMode {
    /// From the live AlephBFT session.
    #[default]
    Live,
    /// Each submission is finalized locally at once.
    #[cfg(any(test, feature = "test-utils"))]
    Local,
    /// The test drives finalization explicitly.
    #[cfg(any(test, feature = "test-utils"))]
    Manual,
}

impl FederationNodeRuntime {
    /// Runtime handles for a member before any worker starts.
    pub fn new(
        transport: FederationTransport,
        membership: FederationMembership,
        #[cfg(feature = "federation-bdk")] onchain_sync_interval: Option<std::time::Duration>,
        components: FederationRuntimeComponents,
    ) -> Self {
        Self {
            transport,
            membership,
            tasks: crate::node::services::FederationTaskGroup::default(),
            payment_observer: crate::FederationPaymentObserver::default(),
            #[cfg(feature = "federation-bdk")]
            transaction_broadcaster: crate::FederationTransactionBroadcaster::default(),
            #[cfg(feature = "federation-bdk")]
            wallet_liveness: crate::FederationWalletLivenessWorker::default(),
            #[cfg(feature = "federation-bdk")]
            onchain_sync_interval,
            components,
            aleph_bft_network_inbound: Arc::new(tokio::sync::RwLock::new(None)),
            aleph_bft_live_session: Arc::new(tokio::sync::RwLock::new(None)),
            aleph_bft_halt_epoch: Arc::new(AtomicU64::new(0)),
            finality: FederationFinalityMode::Live,
            peer_client: Arc::new(OnceLock::new()),
        }
    }

    pub fn with_peer_client(
        self,
        peer_client: Option<FederationRestPeerClient<FederationTransport>>,
    ) -> Self {
        if let Some(client) = peer_client {
            let _ = self.peer_client.set(client);
        }
        self
    }

    pub fn with_finality(mut self, finality: FederationFinalityMode) -> Self {
        self.finality = finality;
        self
    }

    /// Return the node's shared outbound peer REST client, initializing it on first use.
    pub fn peer_client(&self) -> Result<FederationRestPeerClient<FederationTransport>, cdk::Error> {
        if let Some(client) = self.peer_client.get() {
            return Ok(client.clone());
        }
        let config = self
            .mint()
            .and_then(|mint| mint.federation_config())
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let sync_config = self.peer_sync_config().unwrap_or_default();
        let client = FederationRestPeerClient::new_with_validated_config(
            self.transport.clone(),
            config.public_config(),
            config.private_config().clone(),
            sync_config,
        )
        .map_err(|err| cdk::Error::Custom(err.to_string()))?;
        Ok(self.peer_client.get_or_init(|| client).clone())
    }

    /// Return the node's shared outbound peer REST client configured with `sync_config`
    /// while sharing the same outbound admission semaphores and sequence counter.
    pub fn peer_client_with_sync_config(
        &self,
        sync_config: FederationPeerSyncConfig,
    ) -> Result<FederationRestPeerClient<FederationTransport>, cdk::Error> {
        self.peer_client()?
            .with_sync_config(sync_config)
            .map_err(|err| cdk::Error::Custom(err.to_string()))
    }
}

pub fn runtime_unavailable(component: &'static str) -> cdk::Error {
    FederationError::RuntimeUnavailable { component }.into()
}

/// The digest of the current materialized state for a checkpoint whose
/// retention floor is `floor`.
pub async fn materialized_state_digest_with_metrics(
    mint: &Mint,
    member_id: MemberId,
    floor: u64,
) -> Result<FederationMaterializedStateDigest, cdk::Error> {
    Ok(
        materialized_state_snapshot_with_metrics(mint, member_id, floor)
            .await?
            .1,
    )
}

/// The current materialized state as frozen snapshot rows, with their
/// digest, for a checkpoint whose retention floor is `floor`.
pub async fn materialized_state_snapshot_with_metrics(
    mint: &Mint,
    member_id: MemberId,
    floor: u64,
) -> Result<
    (
        Vec<cdk::federation::FederationStateSnapshotRow>,
        FederationMaterializedStateDigest,
    ),
    cdk::Error,
> {
    #[cfg(feature = "prometheus")]
    let started_at = std::time::Instant::now();
    #[cfg(feature = "prometheus")]
    let load_started_at = std::time::Instant::now();
    let rows = mint.federation_state_snapshot_rows_at(floor).await;
    #[cfg(feature = "prometheus")]
    cdk_prometheus::METRICS.record_federation_performance_operation(
        cdk_prometheus::FederationPerformanceOperation::MaterializedStateLoad,
        cdk_prometheus::FederationPerformanceOutcome::from_success(rows.is_ok()),
        load_started_at.elapsed().as_secs_f64(),
    );
    let rows = rows?;
    #[cfg(feature = "prometheus")]
    cdk_prometheus::METRICS.record_federation_performance_work(
        cdk_prometheus::FederationPerformanceWork::MaterializedStateRowsLoaded,
        u64::try_from(rows.len()).unwrap_or(u64::MAX),
    );
    #[cfg(feature = "prometheus")]
    let digest_started_at = std::time::Instant::now();
    let digest = cdk::federation::federation_state_snapshot_digest(&rows);
    #[cfg(feature = "prometheus")]
    cdk_prometheus::METRICS.record_federation_performance_operation(
        cdk_prometheus::FederationPerformanceOperation::MaterializedStateDigest,
        cdk_prometheus::FederationPerformanceOutcome::from_success(digest.is_ok()),
        digest_started_at.elapsed().as_secs_f64(),
    );
    let digest = digest?;
    #[cfg(feature = "prometheus")]
    cdk_prometheus::METRICS.record_federation_checkpoint_duration(
        &member_id.to_string(),
        cdk_prometheus::FederationCheckpointOperation::MaterializedStateDigest,
        started_at.elapsed().as_secs_f64(),
    );
    #[cfg(not(feature = "prometheus"))]
    let _ = member_id;
    Ok((rows, digest))
}

pub async fn persist_federation_operation_apply_failure(
    mint: &Mint,
    operation_id: FederationOperationId,
    rejection: Option<&cdk::error::ErrorResponse>,
) -> Result<FederationOperationStatus, cdk::Error> {
    let application = match rejection {
        Some(rejection) => FederationApplicationState::Rejected {
            response: rejection.clone(),
        },
        None => FederationApplicationState::Failed {},
    };
    let status = application.status();
    let db = mint.localstore();
    let mut tx = db.begin_transaction().await?;
    let outcome = tx
        .set_federation_operation_application_state(operation_id, &application)
        .await;
    match outcome {
        Ok(()) => tx.commit().await?,
        Err(error) => {
            tx.rollback().await?;
            return Err(error.into());
        }
    }
    Ok(status)
}

pub async fn mark_federation_operation_apply_failure(
    mint: &Mint,
    operation_id: FederationOperationId,
    error: cdk::Error,
) -> Result<(FederationOperationStatus, cdk::Error), cdk::Error> {
    if !is_definitive_federation_apply_rejection(&error) {
        let status = persist_federation_operation_apply_failure(mint, operation_id, None).await?;
        return Ok((status, error));
    }

    let rejection = cdk::error::ErrorResponse::from(error);
    let status =
        persist_federation_operation_apply_failure(mint, operation_id, Some(&rejection)).await?;
    Ok((status, cdk::Error::from(rejection)))
}

pub async fn apply_federation_journal_entry_for_replay(
    mint: &Mint,
    entry: &FederationJournalEntry,
) -> Result<Option<FederationOperationId>, cdk::Error> {
    if entry.application.is_terminal() {
        return Ok(None);
    }
    let mut replay_entry = entry.clone();
    if replay_entry.status() == FederationOperationStatus::Failed {
        replay_entry.application = FederationApplicationState::Accepted {};
    }
    let label = format!(
        "Federation journal replay apply of operation {}",
        entry.operation_id
    );
    match crate::retry_transient_storage(
        &label,
        crate::is_retryable_federation_apply_error,
        || mint.apply_accepted_federation_operation(&replay_entry),
    )
    .await
    {
        Ok(true) => Ok(Some(entry.operation_id)),
        Ok(false) => Ok(None),
        Err(crate::TransientRetryFailure::Exhausted {
            error,
            attempts,
            elapsed,
        }) => Err(cdk::Error::Custom(format!(
            "federation journal replay apply retry budget exhausted for operation {} after {} attempts over {:.1}s: {}",
            entry.operation_id,
            attempts,
            elapsed.as_secs_f64(),
            error
        ))),
        Err(crate::TransientRetryFailure::Permanent(err)) => {
            let (status, err) =
                mark_federation_operation_apply_failure(mint, entry.operation_id, err).await?;
            if status == FederationOperationStatus::Rejected {
                return Ok(None);
            }
            Err(err)
        }
    }
}

pub fn verify_checkpoint_signature_with_metrics(
    signature: &FederationCheckpointSignature,
    checkpoint: &FederationCheckpoint,
    signer: &MemberConfigPublic,
    local_member: MemberId,
    context: crate::CheckpointSignatureVerificationContext,
) -> Result<(), cdk::Error> {
    #[cfg(feature = "prometheus")]
    let started_at = std::time::Instant::now();
    let result = signature
        .verify(checkpoint, signer)
        .map_err(cdk::Error::from);
    #[cfg(feature = "prometheus")]
    {
        let duration_seconds = started_at.elapsed().as_secs_f64();
        let member = local_member.to_string();
        cdk_prometheus::METRICS.record_federation_checkpoint_work(
            &member,
            cdk_prometheus::FederationCheckpointWork::SignaturesVerified,
            1,
        );
        cdk_prometheus::METRICS.record_federation_checkpoint_duration(
            &member,
            cdk_prometheus::FederationCheckpointOperation::SignatureVerification,
            duration_seconds,
        );
        crate::record_checkpoint_signature_verification_performance(
            context,
            result.is_ok(),
            duration_seconds,
        );
    }
    #[cfg(not(feature = "prometheus"))]
    let _ = (local_member, context);
    result
}

pub fn checkpoint_summary(
    checkpoint: &FederationCheckpoint,
    runtime_config: &FederationRuntimeConfig,
) -> Result<FederationCheckpointSummary, cdk::Error> {
    checkpoint.validate_against_validated_config_with_digest(
        runtime_config.public_config(),
        runtime_config.config_digest(),
    )?;
    Ok(FederationCheckpointSummary::from_checkpoint(checkpoint)?)
}

pub fn stored_checkpoint_quorum_summary(
    quorum: &FederationCheckpointQuorum,
    runtime_config: &FederationRuntimeConfig,
) -> Result<FederationCheckpointSummary, cdk::Error> {
    // This is presentation-only metadata. Stored proofs are verified at startup or ingress, and
    // a peer must verify the full proof after fetching it before making any safety decision.
    checkpoint_summary(&quorum.checkpoint, runtime_config)
}

pub fn checkpoint_matches_boundary(
    checkpoint: &FederationCheckpoint,
    boundary: &FederationCheckpointBoundary,
) -> bool {
    checkpoint
        .committed_frontier()
        .exactly_matches(&boundary.committed_frontier())
}

pub fn finalized_unit_recovery_mismatch(
    payload: &FederationAlephBftUnitPayload,
    reason: &'static str,
) -> cdk::Error {
    FederationError::AlephBft(FederationAlephBftError::RecoveryUnitMismatch {
        reason,
        member_id: payload.submitting_member,
        session: payload.session,
        unit_index: payload.unit_index,
    })
    .into()
}

fn federation_not_ready_error(status: FederationSyncStatus) -> cdk::Error {
    match status {
        FederationSyncStatus::Healthy => runtime_unavailable("readiness gate"),
        FederationSyncStatus::AwaitingQuorum { operation_count } => {
            FederationError::NodeAwaitingQuorum { operation_count }.into()
        }
        FederationSyncStatus::Lagging {
            peer,
            local_operation_count,
            peer_operation_count,
        } => FederationError::NodeLagging {
            peer,
            local_operation_count,
            peer_operation_count,
        }
        .into(),
        FederationSyncStatus::CatchingUp { peer } => {
            FederationError::NodeCatchingUp { peer }.into()
        }
        FederationSyncStatus::Halted { reason } => FederationError::NodeHalted {
            reason: cdk::federation::redact_federation_operator_message(&reason),
        }
        .into(),
        status @ FederationSyncStatus::ResetRequired { .. } => FederationError::NodeHalted {
            reason: status.not_ready_message(),
        }
        .into(),
    }
}

impl FederationNodeRuntime {
    pub fn configured_member(&self) -> Result<&FederationMemberContext, cdk::Error> {
        self.membership
            .context()
            .ok_or_else(|| runtime_unavailable("member context"))
    }

    pub fn mint(&self) -> Option<&Arc<Mint>> {
        self.membership.context().map(|member| &member.mint)
    }

    pub fn consensus(&self) -> Option<&FederationConsensusHandle> {
        self.membership.context().map(|member| &member.consensus)
    }

    pub fn sequences(&self) -> Option<&FederationSequenceHandle> {
        self.membership.context().map(|member| &member.sequences)
    }

    pub fn notifications(&self) -> Option<&FederationNotificationHandle> {
        self.membership
            .context()
            .map(|member| &member.notifications)
    }

    pub fn peer_sync_config(&self) -> Option<FederationPeerSyncConfig> {
        self.membership
            .context()
            .map(|member| member.peer_sync_config)
    }

    pub fn private_rest_admission(&self) -> Option<&FederationRestAdmissionHandle> {
        self.membership
            .context()
            .map(|member| &member.private_rest_admission)
    }

    pub fn invalid_operation_alerts(&self) -> Option<&FederationInvalidOperationAlertHandle> {
        self.membership
            .context()
            .map(|member| &member.invalid_operation_alerts)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn member_mut_for_test(&mut self) -> &mut FederationMemberContext {
        match &mut self.membership {
            FederationMembership::Standalone => panic!("test requires a configured member"),
            FederationMembership::Setup(member) | FederationMembership::Active(member) => member,
        }
    }

    /// Build the inert runtime stored by a standalone mint in a federation-enabled binary.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn disabled() -> Self {
        Self::new(
            crate::default_federation_transport(),
            FederationMembership::Standalone,
            #[cfg(feature = "federation-bdk")]
            None,
            FederationRuntimeComponents::default(),
        )
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn sync_handle(&self) -> Option<&FederationSyncHandle> {
        self.components.readiness.sync.as_ref()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_sync_handle(&mut self, sync: Option<FederationSyncHandle>) {
        self.components.readiness.sync = sync;
    }

    pub fn dkg_auto_start_config(&self) -> Option<&Arc<crate::FederationDkgAutoStartConfig>> {
        self.components.dkg.auto_start_config.as_ref()
    }

    pub fn set_dkg_components(
        &mut self,
        auto_start_config: Option<Arc<crate::FederationDkgAutoStartConfig>>,
        member_admission: Option<FederationDkgMemberAdmissionHandle>,
    ) {
        self.components.dkg.auto_start_config = auto_start_config;
        self.components.dkg.member_admission = member_admission;
    }

    pub fn dkg_member_admission(&self) -> Option<&FederationDkgMemberAdmissionHandle> {
        self.components.dkg.member_admission.as_ref()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_dkg_auto_start_config_for_test(
        &mut self,
        config: Option<Arc<crate::FederationDkgAutoStartConfig>>,
    ) {
        self.components.dkg.auto_start_config = config;
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_dkg_member_admission_for_test(
        &mut self,
        admission: Option<FederationDkgMemberAdmissionHandle>,
    ) {
        self.components.dkg.member_admission = admission;
    }

    #[cfg(feature = "federation-bdk")]
    pub fn onchain_wallets(&self) -> &[cdk_bitcoin_wallet::FederatedBdkWallet] {
        &self.components.wallet.onchain_wallets
    }

    pub fn frost_signing(
        &self,
    ) -> Option<&crate::custody::frost_signing::FederationFrostSigningRuntime> {
        self.components.wallet.frost_signing.as_ref()
    }

    #[cfg(feature = "federation-bark")]
    pub fn bark_receive_secrets(&self) -> Option<Arc<cdk_bark::FederatedBarkReceiveSecretStore>> {
        self.components
            .wallet
            .bark
            .as_ref()
            .map(|runtime| runtime.receive_secret_store())
    }

    #[cfg(feature = "federation-bark")]
    pub fn bark_runtime(&self) -> Option<&Arc<cdk_bark::FederatedBarkRuntime>> {
        self.components.wallet.bark.as_ref()
    }

    #[cfg(feature = "federation-bark")]
    pub fn bark_incoming_lock(&self) -> &Arc<tokio::sync::Mutex<()>> {
        &self.components.wallet.bark_incoming
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_frost_signing_for_test(
        &mut self,
        frost_signing: Option<crate::custody::frost_signing::FederationFrostSigningRuntime>,
    ) {
        self.components.wallet.frost_signing = frost_signing;
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn operation_application_lock_for_test(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.components.operation.application)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn suppress_next_terminal_response_publication_for_test(&self) {
        self.components
            .faults
            .suppress_next_terminal_response_publication
            .store(true, Ordering::Release);
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn fail_next_pending_operation_persistence_for_test(&self) {
        self.components
            .faults
            .fail_next_pending_operation_persistence
            .store(true, Ordering::Release);
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn fail_next_finalization_persistence_for_test(&self) {
        self.components
            .faults
            .fail_next_finalization_persistence
            .store(true, Ordering::Release);
    }

    #[cfg(all(any(test, feature = "test-utils"), feature = "federation-bdk"))]
    pub fn fail_next_onchain_reconciliation_for_test(&self) {
        self.components
            .faults
            .fail_next_onchain_reconciliation
            .store(true, Ordering::Release);
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn permanent_federation_apply_contention_for_test(&self) {
        self.components
            .faults
            .permanent_federation_apply_contention
            .store(true, Ordering::Release);
    }

    #[cfg(all(any(test, feature = "test-utils"), feature = "federation-bdk"))]
    pub async fn bdk_degraded_reason_for_test(&self) -> Option<String> {
        self.components.wallet.bdk_degraded_reason().await
    }

    pub async fn sync_status(&self) -> Option<FederationSyncStatus> {
        self.components.readiness.status().await
    }

    pub async fn subscribe_sync_status(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<FederationSyncStatus>> {
        self.components.readiness.subscribe_status().await
    }

    pub async fn restore_startup_readiness(&self) {
        let Some(sync) = &self.components.readiness.sync else {
            return;
        };
        let Ok(mint) = self.active_mint() else {
            return;
        };
        let initial_status = sync.lock().await.status();
        match &initial_status {
            FederationSyncStatus::Healthy | FederationSyncStatus::AwaitingQuorum { .. } => {}
            FederationSyncStatus::Lagging { .. }
            | FederationSyncStatus::CatchingUp { .. }
            | FederationSyncStatus::Halted { .. }
            | FederationSyncStatus::ResetRequired { .. } => return,
        }

        let frontier = match mint.localstore().get_federation_checkpoint_frontier().await {
            Ok(frontier) => frontier,
            Err(err) => {
                self.finish_startup_revalidation(
                    &initial_status,
                    FederationSyncStatus::Halted {
                        reason: format!(
                            "could not inspect federation startup checkpoint frontier: {err}"
                        ),
                    },
                )
                .await;
                return;
            }
        };
        let next_status = if frontier.materialized_state_audit_mismatch {
            FederationSyncStatus::Halted {
                reason: "materialized-state audit mismatch is latched".to_string(),
            }
        } else {
            FederationSyncStatus::AwaitingQuorum {
                operation_count: frontier.journal_next_index,
            }
        };
        self.finish_startup_revalidation(&initial_status, next_status)
            .await;
    }

    async fn finish_startup_revalidation(
        &self,
        expected: &FederationSyncStatus,
        next: FederationSyncStatus,
    ) {
        self.components
            .readiness
            .finish_startup_revalidation(expected, next)
            .await;
    }

    pub async fn mark_lagging(
        &self,
        peer: MemberId,
        local_operation_count: u64,
        peer_operation_count: u64,
    ) {
        self.components
            .readiness
            .mark_lagging(peer, local_operation_count, peer_operation_count)
            .await;
        #[cfg(feature = "prometheus")]
        self.record_sync_transition(cdk_prometheus::FederationSyncTransition::Lagging);
    }

    pub async fn mark_awaiting_quorum(&self, operation_count: u64) {
        self.components
            .readiness
            .mark_awaiting_quorum(operation_count)
            .await
    }

    pub async fn mark_catching_up(&self, peer: MemberId) {
        self.components.readiness.mark_catching_up(peer).await;
        #[cfg(feature = "prometheus")]
        self.record_sync_transition(cdk_prometheus::FederationSyncTransition::CatchingUp);
    }

    #[cfg(feature = "prometheus")]
    fn record_sync_transition(&self, transition: cdk_prometheus::FederationSyncTransition) {
        let Some(runtime_config) = self.mint().and_then(|mint| mint.federation_config()) else {
            return;
        };
        cdk_prometheus::METRICS
            .record_federation_sync_transition(&runtime_config.member_id().to_string(), transition);
    }

    pub async fn mark_healthy(&self) {
        self.components.readiness.mark_healthy().await
    }

    pub async fn mark_healthy_after_replay(&self) {
        self.components.readiness.mark_healthy_after_replay().await
    }

    pub async fn mark_halted(&self, reason: String) {
        self.components.readiness.mark_halted(reason).await
    }

    /// Halt until an operator resets this member: it holds state, but the
    /// history it needs lies below every peer's retention floor.
    pub async fn mark_reset_required(&self, journal_next_index: u64) {
        self.components
            .readiness
            .mark_reset_required(journal_next_index)
            .await
    }

    pub async fn ensure_ready_for_authoritative_read(&self) -> Result<(), cdk::Error> {
        let Some(status) = self.sync_status().await else {
            return Ok(());
        };
        if !status.is_ready() {
            return Err(federation_not_ready_error(status));
        }
        if self.live_session_available().await {
            return Ok(());
        }
        Err(runtime_unavailable("AlephBFT live session"))
    }

    pub async fn network_inbound_active(&self) -> bool {
        self.aleph_bft_network_inbound.read().await.is_some()
    }

    pub async fn live_session_active(&self) -> bool {
        self.aleph_bft_live_session.read().await.is_some()
    }

    pub async fn live_session_replay_ready(&self) -> bool {
        self.aleph_bft_live_session
            .read()
            .await
            .as_ref()
            .is_some_and(|handle| handle.replay_ready())
    }

    pub async fn live_session_available(&self) -> bool {
        if self.finality != FederationFinalityMode::Live {
            return true;
        }
        self.live_session_active().await && self.network_inbound_active().await
    }

    pub async fn pending_mempool_len(&self) -> usize {
        match &self.consensus() {
            Some(consensus) => consensus.lock().await.pending_mempool_len(),
            None => 0,
        }
    }

    pub async fn aleph_bft_status(&self) -> Option<FederationConsensusRuntimeStatus> {
        let consensus = self.consensus()?;
        consensus.lock().await.aleph_bft_status().ok()
    }

    pub async fn mark_consensus_activity(
        &self,
        operation_id: FederationOperationId,
        broadcast: bool,
    ) {
        let Some(handle) = self.aleph_bft_live_session.read().await.clone() else {
            return;
        };
        handle.mark_activity(operation_id, broadcast);
    }

    pub async fn mark_local_consensus_activity(&self) {
        let Some(handle) = self.aleph_bft_live_session.read().await.clone() else {
            return;
        };
        handle.mark_local_activity();
    }

    pub async fn mark_peer_activity(
        &self,
        session_id: u64,
        operation_id: FederationOperationId,
    ) -> Result<(), cdk::Error> {
        let status = self
            .aleph_bft_status()
            .await
            .ok_or_else(|| runtime_unavailable("AlephBFT consensus"))?;
        if status.session != session_id {
            return Err(cdk::Error::from(FederationError::AlephBft(
                FederationAlephBftError::UnitSessionMismatch {
                    expected: status.session,
                    found: session_id,
                },
            )));
        }
        let handle = self
            .aleph_bft_live_session
            .read()
            .await
            .clone()
            .ok_or_else(|| runtime_unavailable("AlephBFT activity receiver"))?;
        handle.mark_peer_activity(operation_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use cdk::mint::is_definitive_federation_apply_rejection;

    #[test]
    fn ordered_conflicts_are_rejections_without_releasing_wallet_proofs() {
        for error in [
            cdk::Error::PendingQuote,
            cdk::Error::TokenAlreadySpent,
            cdk::Error::TokenPending,
        ] {
            assert!(!error.is_definitive_failure());
            assert!(is_definitive_federation_apply_rejection(&error));
        }
        assert!(is_definitive_federation_apply_rejection(
            &cdk::Error::RequestAlreadyPaid
        ));
        assert!(!is_definitive_federation_apply_rejection(
            &cdk::Error::Internal
        ));
    }
}
