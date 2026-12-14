use std::collections::{BTreeMap, BTreeSet};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aleph_bft::{
    create_config, default_delay_config, run_session, Config as AlephBftConfig, DelayConfig, Index,
    NodeCount, Terminator,
};
use cdk::federation::{
    FederationAlephBftActivityRequest, FederationAlephBftError, FederationError,
    FederationOperationId, MemberConfigPublic, MemberId,
};
use cdk_common::database::mint::FederationIndexRange;
use cdk_common::database::DynMintDatabase;
use cdk_http_client::Transport;
use futures::channel::oneshot;
use futures::future::join_all;
use futures::FutureExt;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

mod faults;

use crate::FederationNode;

#[cfg(any(test, feature = "test-utils"))]
pub use self::faults::TestAlephBftSessionFaults;
pub use self::faults::{AlephBftSessionFaults, NoAlephBftSessionFaults};
use crate::consensus::aleph_bft_network::{
    run_cdk_aleph_bft_network_pump, CdkAlephBftNetworkInboundHandle, CdkAlephBftNetworkPumpConfig,
};
use crate::consensus::aleph_bft_runtime::{
    aleph_bft_session_cut_round, CdkAlephBftActivityHint, CdkAlephBftFinalizedUnitsReceiver,
    CdkAlephBftKeychain, CdkAlephBftNetwork, CdkAlephBftNetworkData, CdkAlephBftReplayReadiness,
    CdkAlephBftSessionIo, CdkAlephBftTokioSpawnHandle, CDK_ALEPH_BFT_NETWORK_ACTIVITY_GRACE,
};
use crate::is_retryable_federation_apply_error;
use crate::network::peer_client::FederationRestPeerClient;
use crate::sync::sync_config::FederationPeerSyncConfig;

// AlephBFT validates its default delay schedule by summing all configured
// round delays. Keep production live sessions comfortably bounded; natural
// completion now rotates into the next session, while longer process-level
// checkpoint windows remain separate coverage.
const CDK_ALEPH_BFT_MAX_ROUND: u16 = 3000;
const CDK_ALEPH_BFT_IDLE_SLOWDOWN_AFTER_ROUND: usize = 64;
const CDK_ALEPH_BFT_IDLE_UNIT_CREATION_DELAY: Duration = Duration::from_secs(2);
const CDK_ALEPH_BFT_ACTIVITY_BROADCAST_MIN_INTERVAL: Duration = Duration::from_millis(500);
const CDK_ALEPH_BFT_ESSENTIAL_TASK_ROOT_EXIT_GRACE: Duration = Duration::from_secs(1);
static NEXT_ALEPH_BFT_SESSION_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_aleph_bft_session_generation() -> Result<u64, cdk::Error> {
    NEXT_ALEPH_BFT_SESSION_GENERATION
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |generation| {
            generation.checked_add(1)
        })
        .map_err(|_| cdk::Error::Custom("AlephBFT session generation overflowed".to_string()))
}

#[derive(Debug, Clone)]
pub struct FederationAlephBftLiveSessionOptions {
    pump_config: CdkAlephBftNetworkPumpConfig,
    max_round: u16,
    time_to_reach_max_round: Duration,
    delay_config: Option<DelayConfig>,
    active_unit_interval: Duration,
    automatic_rotation_limit: Option<usize>,
    replay_target_next_unit_index_by_member: BTreeMap<MemberId, u64>,
    aleph_bft_channel_capacity: usize,
    faults: Arc<dyn AlephBftSessionFaults>,
}

impl FederationAlephBftLiveSessionOptions {
    pub fn new(pump_config: CdkAlephBftNetworkPumpConfig) -> Self {
        Self {
            pump_config,
            ..Self::default()
        }
    }

    /// Override the bounded AlephBFT channel capacity for this session
    /// (tests use small values; production keeps the default).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_aleph_bft_channel_capacity(mut self, capacity: usize) -> Self {
        self.aleph_bft_channel_capacity = capacity;
        self
    }

    pub fn from_sync_config(
        pump_config: CdkAlephBftNetworkPumpConfig,
        sync_config: FederationPeerSyncConfig,
    ) -> Self {
        let mut options = Self::new(pump_config);
        options.active_unit_interval = sync_config.aleph_bft_active_unit_interval;
        if let Some(max_round) = sync_config.aleph_bft_live_session_max_round {
            let rotation_limit = sync_config
                .aleph_bft_live_session_rotation_limit
                .unwrap_or(1);
            options = options
                .with_max_round(max_round)
                .with_automatic_rotation_limit(rotation_limit);
        }
        options
    }

    pub fn with_max_round(mut self, max_round: u16) -> Self {
        self.max_round = max_round;
        self
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn max_round(&self) -> u16 {
        self.max_round
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_delay_config(mut self, delay_config: DelayConfig) -> Self {
        self.delay_config = Some(delay_config);
        self
    }

    pub fn with_automatic_rotation_limit(mut self, limit: usize) -> Self {
        self.automatic_rotation_limit = Some(limit);
        self
    }

    pub fn with_replay_target_next_unit_index_by_member(
        mut self,
        replay_target_next_unit_index_by_member: BTreeMap<MemberId, u64>,
    ) -> Self {
        self.replay_target_next_unit_index_by_member = replay_target_next_unit_index_by_member;
        self
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn automatic_rotation_limit(&self) -> Option<usize> {
        self.automatic_rotation_limit
    }

    /// Inject session faults; production sessions keep the default, which
    /// injects none.
    #[must_use]
    pub fn with_faults(mut self, faults: Arc<dyn AlephBftSessionFaults>) -> Self {
        self.faults = faults;
        self
    }

    fn automatic_rotation_enabled(&self) -> bool {
        self.automatic_rotation_limit != Some(0)
    }

    pub fn after_automatic_rotation(&self) -> Self {
        let mut next = self.clone();
        next.replay_target_next_unit_index_by_member.clear();
        next.faults = self.faults.after_automatic_rotation();
        if let Some(limit) = next.automatic_rotation_limit {
            let remaining = limit.saturating_sub(1);
            if remaining == 0 {
                next.max_round = CDK_ALEPH_BFT_MAX_ROUND;
                next.automatic_rotation_limit = None;
            } else {
                next.automatic_rotation_limit = Some(remaining);
            }
        }
        next
    }

    fn without_sync_warmup_round_cap(mut self) -> Self {
        self.max_round = CDK_ALEPH_BFT_MAX_ROUND;
        self.automatic_rotation_limit = None;
        self
    }
}

impl Default for FederationAlephBftLiveSessionOptions {
    fn default() -> Self {
        Self {
            pump_config: CdkAlephBftNetworkPumpConfig::default(),
            max_round: CDK_ALEPH_BFT_MAX_ROUND,
            time_to_reach_max_round: Duration::from_secs(0),
            delay_config: None,
            active_unit_interval: FederationPeerSyncConfig::default()
                .aleph_bft_active_unit_interval,
            automatic_rotation_limit: None,
            replay_target_next_unit_index_by_member: BTreeMap::new(),
            aleph_bft_channel_capacity: crate::FEDERATION_ALEPH_BFT_CHANNEL_CAPACITY,
            faults: Arc::new(NoAlephBftSessionFaults),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AlephBftSessionCompletion {
    /// The session finalized the deterministic cut round without backup I/O failure.
    CompletedCutRound,
    /// The supervisor explicitly requested shutdown (e.g., stop or catch-up).
    StoppedByRequest,
    /// The backup writer recorded a storage failure and AlephBFT exited early.
    BackupWriteFailed(String),
    /// The root session task or an essential spawned task panicked.
    Panicked,
    /// The session exited before finalizing any units on a stored backup (or empty start).
    ExitedEarlyUnusableBackup,
    /// The session returned mid-session before reaching the deterministic cut round.
    ExitedEarlyMidSession,
}

fn classify_aleph_bft_session_completion(
    cut_round_reached: bool,
    termination_requested: bool,
    backup_writer_error: Option<String>,
    backup_chunks_at_start: usize,
    persisted_chunks: usize,
    saw_finalized_unit: bool,
) -> AlephBftSessionCompletion {
    if termination_requested {
        return AlephBftSessionCompletion::StoppedByRequest;
    }
    if let Some(err) = backup_writer_error {
        return AlephBftSessionCompletion::BackupWriteFailed(err);
    }
    if cut_round_reached {
        return AlephBftSessionCompletion::CompletedCutRound;
    }
    if persisted_chunks == backup_chunks_at_start && !saw_finalized_unit {
        return AlephBftSessionCompletion::ExitedEarlyUnusableBackup;
    }
    AlephBftSessionCompletion::ExitedEarlyMidSession
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinalizedUnitApplyLoopExit {
    Drained,
    Superseded { expected_session: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AlephBftEssentialTaskEvent {
    Root(AlephBftSessionCompletion),
    FinalizedPayloadApplyFailed(String),
    FinalizedPayloadApplyPanicked,
    FinalizedPayloadApplyStopped,
    FinalizedPayloadApplySuperseded { expected_session: u64 },
    NetworkPumpPanicked,
    NetworkPumpStopped,
}

impl AlephBftEssentialTaskEvent {
    fn is_root_coupled_stop(&self) -> bool {
        matches!(
            self,
            Self::FinalizedPayloadApplyStopped | Self::NetworkPumpStopped
        )
    }
}

/// Router-startup decision for the live upstream AlephBFT session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FederationAlephBftLiveSessionStartupDecision {
    /// The mint is not configured as a federation member.
    NoFederationConfig,
    /// Federation state is missing its consensus runtime.
    MissingConsensusRuntime,
    /// A live session inbound queue is already installed.
    AlreadyStarted,
    /// The member holds state below every peer's retention floor and waits
    /// for an operator reset; it takes no part in consensus.
    ResetRequired,
    /// AlephBFT is configured, but no remote peer can participate.
    NoRemotePeers {
        /// Local federation member.
        local_member: MemberId,
    },
    /// Spawn the live session for the configured remote peers.
    Spawn {
        /// Local federation member.
        local_member: MemberId,
        /// Number of remote peers used by the network pump.
        peer_count: usize,
        /// Current AlephBFT session.
        session_id: u64,
    },
}

/// Decide whether router startup should spawn the live upstream AlephBFT session.
pub async fn federation_aleph_bft_live_session_startup_decision(
    state: &FederationNode,
) -> Result<FederationAlephBftLiveSessionStartupDecision, cdk::Error> {
    let Some(config) = state.mint.federation_config() else {
        return Ok(FederationAlephBftLiveSessionStartupDecision::NoFederationConfig);
    };
    if state
        .federation_sync_status()
        .await
        .is_some_and(|status| status.is_reset_required())
    {
        return Ok(FederationAlephBftLiveSessionStartupDecision::ResetRequired);
    }
    if state
        .federation
        .aleph_bft_live_session
        .read()
        .await
        .is_some()
        || state
            .federation
            .aleph_bft_network_inbound
            .read()
            .await
            .is_some()
    {
        return Ok(FederationAlephBftLiveSessionStartupDecision::AlreadyStarted);
    }

    let Some(consensus) = &state.federation.consensus() else {
        return Ok(FederationAlephBftLiveSessionStartupDecision::MissingConsensusRuntime);
    };
    let session_id = consensus.lock().await.aleph_bft_status()?.session;
    let local_member = config.member_id();
    let peer_count = config
        .public_config()
        .members
        .values()
        .filter(|member| member.member_id != local_member)
        .count();
    if peer_count == 0 {
        return Ok(FederationAlephBftLiveSessionStartupDecision::NoRemotePeers { local_member });
    }

    Ok(FederationAlephBftLiveSessionStartupDecision::Spawn {
        local_member,
        peer_count,
        session_id,
    })
}

/// Live upstream AlephBFT session tasks owned by router state.
pub struct AlephBftSessionSupervisor {
    session_id: u64,
    generation: u64,
    state: Mutex<AlephBftSessionSupervisorState>,
    exit: Mutex<Option<oneshot::Sender<()>>>,
    activity_hint: CdkAlephBftActivityHint,
    replay_readiness: Arc<CdkAlephBftReplayReadiness>,
    spawn_handle: CdkAlephBftTokioSpawnHandle,
    activity_sender: mpsc::Sender<FederationOperationId>,
    tasks: Mutex<Option<AlephBftSessionTasks>>,
    termination_requested: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlephBftSessionSupervisorState {
    Constructing,
    Running,
    Stopping,
    Stopped,
}

struct AlephBftSessionTasks {
    session: JoinHandle<()>,
    activity_broadcast_task: JoinHandle<()>,
    network_pump_task: JoinHandle<()>,
    apply_task: JoinHandle<Result<(), String>>,
    completion_watcher_task: JoinHandle<()>,
}

impl AlephBftSessionTasks {
    fn abort(&self, abort_completion_watcher: bool) {
        self.session.abort();
        self.activity_broadcast_task.abort();
        self.network_pump_task.abort();
        self.apply_task.abort();
        if abort_completion_watcher {
            self.completion_watcher_task.abort();
        }
    }

    async fn join(self, join_completion_watcher: bool) {
        let _ = self.session.await;
        let _ = self.activity_broadcast_task.await;
        let _ = self.network_pump_task.await;
        let _ = self.apply_task.await;
        if join_completion_watcher {
            let _ = self.completion_watcher_task.await;
        }
    }

    async fn drain_for_rotation(
        self,
        spawn_handle: &CdkAlephBftTokioSpawnHandle,
    ) -> Result<(), cdk::Error> {
        // Stop non-apply support tasks first, then wait for the completed
        // session task and its AlephBFT subtasks to finish so every sender
        // clone of `finalized_units` is dropped. Never abort `apply_task`:
        // let it drain every buffered finalized unit emitted by the completed
        // session before advancing consensus to the next session.
        self.activity_broadcast_task.abort();
        self.network_pump_task.abort();
        let _ = self.session.await;
        spawn_handle.abort_all_and_wait().await;
        let _ = self.activity_broadcast_task.await;
        let _ = self.network_pump_task.await;
        match self.apply_task.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(reason)) => Err(cdk::Error::Custom(format!(
                "AlephBFT finalized-payload apply task failed while draining session for rotation: {reason}"
            ))),
            Err(err) => Err(cdk::Error::Custom(format!(
                "AlephBFT finalized-payload apply task terminated abnormally while draining session for rotation: {err}"
            ))),
        }
    }
}

impl std::fmt::Debug for AlephBftSessionSupervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlephBftSessionSupervisor")
            .finish_non_exhaustive()
    }
}

impl AlephBftSessionSupervisor {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn replay_ready(&self) -> bool {
        self.replay_readiness.is_ready()
    }

    pub async fn wait_until_replay_ready(&self) {
        self.replay_readiness.wait_until_ready().await;
    }

    fn activate(&self) -> Result<(), cdk::Error> {
        let mut state = self.state.lock().map_err(|_| {
            cdk::Error::Custom("AlephBFT session supervisor state lock poisoned".to_string())
        })?;
        if *state != AlephBftSessionSupervisorState::Constructing {
            return Err(cdk::Error::Custom(
                "AlephBFT session supervisor was not constructing during activation".to_string(),
            ));
        }
        *state = AlephBftSessionSupervisorState::Running;
        Ok(())
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn state(&self) -> AlephBftSessionSupervisorState {
        self.state
            .lock()
            .map(|state| *state)
            .unwrap_or(AlephBftSessionSupervisorState::Stopped)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn activity_is_active(&self) -> bool {
        self.activity_hint.is_active()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn clear_network_activity(&self) {
        self.activity_hint.clear_network_activity();
    }

    pub fn mark_activity(&self, operation_id: FederationOperationId, broadcast: bool) {
        self.activity_hint.mark_local_pending();
        if !broadcast {
            return;
        }
        if self.activity_sender.try_send(operation_id).is_err() {
            tracing::debug!(
                %operation_id,
                "AlephBFT activity broadcast queue is full or closed; dropping activity hint"
            );
        }
    }

    pub fn mark_local_activity(&self) {
        self.activity_hint.mark_local_pending();
    }

    pub fn mark_peer_activity(&self, operation_id: FederationOperationId) {
        self.activity_hint
            .mark_network_activity([operation_id.to_bytes()]);
    }

    async fn shutdown(&self) {
        self.shutdown_inner(true).await;
    }

    async fn shutdown_from_completion_watcher(&self) {
        self.shutdown_inner(false).await;
    }

    async fn shutdown_for_rotation(&self) -> Result<(), cdk::Error> {
        let should_stop = match self.state.lock() {
            Ok(mut state)
                if matches!(
                    *state,
                    AlephBftSessionSupervisorState::Constructing
                        | AlephBftSessionSupervisorState::Running
                ) =>
            {
                *state = AlephBftSessionSupervisorState::Stopping;
                true
            }
            _ => false,
        };
        if !should_stop {
            return Ok(());
        }
        self.termination_requested.store(true, Ordering::Release);
        if let Ok(mut exit) = self.exit.lock() {
            if let Some(exit) = exit.take() {
                let _ = exit.send(());
            }
        }
        let tasks = self.tasks.lock().ok().and_then(|mut tasks| tasks.take());
        let drain_result = match tasks {
            Some(tasks) => tasks.drain_for_rotation(&self.spawn_handle).await,
            None => {
                self.spawn_handle.abort_all_and_wait().await;
                Ok(())
            }
        };
        if let Ok(mut state) = self.state.lock() {
            *state = AlephBftSessionSupervisorState::Stopped;
        }
        drain_result
    }

    async fn shutdown_inner(&self, stop_completion_watcher: bool) {
        let should_stop = match self.state.lock() {
            Ok(mut state)
                if matches!(
                    *state,
                    AlephBftSessionSupervisorState::Constructing
                        | AlephBftSessionSupervisorState::Running
                ) =>
            {
                *state = AlephBftSessionSupervisorState::Stopping;
                true
            }
            _ => false,
        };
        if !should_stop {
            return;
        }
        self.termination_requested.store(true, Ordering::Release);
        if let Ok(mut exit) = self.exit.lock() {
            if let Some(exit) = exit.take() {
                let _ = exit.send(());
            }
        }
        self.spawn_handle.abort_all();
        let tasks = self.tasks.lock().ok().and_then(|mut tasks| tasks.take());
        if let Some(tasks) = tasks {
            tasks.abort(stop_completion_watcher);
            tasks.join(stop_completion_watcher).await;
        }
        self.spawn_handle.abort_all_and_wait().await;
        if let Ok(mut state) = self.state.lock() {
            *state = AlephBftSessionSupervisorState::Stopped;
        }
    }

    fn abort(&self) {
        if let Ok(mut state) = self.state.lock() {
            *state = AlephBftSessionSupervisorState::Stopped;
        }
        self.termination_requested.store(true, Ordering::Release);
        if let Ok(mut exit) = self.exit.lock() {
            if let Some(exit) = exit.take() {
                let _ = exit.send(());
            }
        }
        self.spawn_handle.abort_all();
        if let Ok(tasks) = self.tasks.lock() {
            if let Some(tasks) = tasks.as_ref() {
                tasks.abort(true);
            }
        }
    }
}

impl Drop for AlephBftSessionSupervisor {
    fn drop(&mut self) {
        self.abort();
    }
}

async fn await_aleph_bft_session_activation(mut activation: watch::Receiver<bool>) -> bool {
    loop {
        if *activation.borrow_and_update() {
            return true;
        }
        if activation.changed().await.is_err() {
            return false;
        }
    }
}

/// Start the live upstream AlephBFT session with its quorum-supported replay target
/// using an existing peer client (sharing its outbound admission semaphores).
pub async fn start_federation_aleph_bft_live_session_with_replay_target_and_client<T>(
    state: &FederationNode,
    replay_target_next_unit_index_by_member: BTreeMap<MemberId, u64>,
    client: FederationRestPeerClient<T>,
) -> Result<Option<Arc<AlephBftSessionSupervisor>>, cdk::Error>
where
    T: Transport + 'static,
{
    let sync_config = client.sync_config;
    start_federation_aleph_bft_live_session_with_options_and_client_inner(
        state,
        FederationAlephBftLiveSessionOptions::from_sync_config(
            cdk_aleph_bft_network_pump_config(sync_config),
            sync_config,
        )
        .with_replay_target_next_unit_index_by_member(replay_target_next_unit_index_by_member),
        client,
        true,
    )
    .await
}

/// Start the live upstream AlephBFT session with its quorum-supported replay target.
pub async fn start_federation_aleph_bft_live_session_with_replay_target_and_transport<T>(
    state: &FederationNode,
    sync_config: FederationPeerSyncConfig,
    replay_target_next_unit_index_by_member: BTreeMap<MemberId, u64>,
    transport: T,
) -> Result<Option<Arc<AlephBftSessionSupervisor>>, cdk::Error>
where
    T: Transport + 'static,
{
    start_federation_aleph_bft_live_session_with_options_and_transport(
        state,
        sync_config,
        FederationAlephBftLiveSessionOptions::from_sync_config(
            cdk_aleph_bft_network_pump_config(sync_config),
            sync_config,
        )
        .with_replay_target_next_unit_index_by_member(replay_target_next_unit_index_by_member),
        transport,
    )
    .await
}

fn cdk_aleph_bft_network_pump_config(
    sync_config: FederationPeerSyncConfig,
) -> CdkAlephBftNetworkPumpConfig {
    CdkAlephBftNetworkPumpConfig {
        max_messages_per_tick: sync_config.aleph_bft_network_pump_max_messages_per_tick,
        ..CdkAlephBftNetworkPumpConfig::default()
    }
}

/// Start the live upstream AlephBFT session with explicit testable work bounds.
#[cfg(any(test, feature = "test-utils"))]
pub async fn start_federation_aleph_bft_live_session_with_config(
    state: &FederationNode,
    sync_config: FederationPeerSyncConfig,
    pump_config: CdkAlephBftNetworkPumpConfig,
) -> Result<Option<Arc<AlephBftSessionSupervisor>>, cdk::Error> {
    let client = state.federation.peer_client_with_sync_config(sync_config)?;
    start_federation_aleph_bft_live_session_with_options_and_client_inner(
        state,
        FederationAlephBftLiveSessionOptions::from_sync_config(pump_config, sync_config),
        client,
        true,
    )
    .await
}

/// Start the live upstream AlephBFT session with an injected private REST transport.
#[cfg(any(test, feature = "test-utils"))]
pub async fn start_federation_aleph_bft_live_session_with_transport<T>(
    state: &FederationNode,
    sync_config: FederationPeerSyncConfig,
    pump_config: CdkAlephBftNetworkPumpConfig,
    transport: T,
) -> Result<Option<Arc<AlephBftSessionSupervisor>>, cdk::Error>
where
    T: Transport + 'static,
{
    start_federation_aleph_bft_live_session_with_options_and_transport(
        state,
        sync_config,
        FederationAlephBftLiveSessionOptions::from_sync_config(pump_config, sync_config),
        transport,
    )
    .await
}

pub async fn start_federation_aleph_bft_live_session_with_options_and_transport<T>(
    state: &FederationNode,
    sync_config: FederationPeerSyncConfig,
    options: FederationAlephBftLiveSessionOptions,
    transport: T,
) -> Result<Option<Arc<AlephBftSessionSupervisor>>, cdk::Error>
where
    T: Transport + 'static,
{
    let config =
        state.mint.federation_config().cloned().ok_or_else(|| {
            cdk::Error::Custom("AlephBFT live session missing config".to_string())
        })?;
    let client = FederationRestPeerClient::new_with_validated_config(
        transport,
        config.public_config(),
        config.private_config().clone(),
        sync_config,
    )
    .map_err(|err| {
        cdk::Error::Custom(format!(
            "Could not create AlephBFT live session peer client: {err}"
        ))
    })?;
    start_federation_aleph_bft_live_session_with_options_and_client_inner(
        state, options, client, true,
    )
    .await
}

async fn start_federation_aleph_bft_live_session_with_options_and_client_inner<T>(
    state: &FederationNode,
    options: FederationAlephBftLiveSessionOptions,
    client: FederationRestPeerClient<T>,
    restore_recovered_startup_round_cap: bool,
) -> Result<Option<Arc<AlephBftSessionSupervisor>>, cdk::Error>
where
    T: Transport + 'static,
{
    let sync_config = client.sync_config;
    sync_config.validate().map_err(|err| {
        cdk::Error::Custom(format!("Invalid AlephBFT live session sync config: {err}"))
    })?;
    options.pump_config.validate()?;

    let decision = federation_aleph_bft_live_session_startup_decision(state).await?;
    let FederationAlephBftLiveSessionStartupDecision::Spawn { session_id, .. } = decision else {
        return Ok(None);
    };
    let pump_config = CdkAlephBftNetworkPumpConfig {
        session_id,
        ..options.pump_config
    };
    let halt_epoch = state.federation.aleph_bft_halt_epoch.load(Ordering::SeqCst);

    let config =
        state.mint.federation_config().cloned().ok_or_else(|| {
            cdk::Error::Custom("AlephBFT live session missing config".to_string())
        })?;
    let public_config = config.public_config().clone();
    let private_config = config.private_config().clone();
    let activity_peers = public_config
        .members
        .values()
        .filter(|member| member.member_id != private_config.member_id)
        .cloned()
        .collect::<Vec<_>>();
    let keychain =
        CdkAlephBftKeychain::try_new_for_validated_config(&public_config, private_config.clone())?;
    let consensus = state.federation.consensus().cloned().ok_or_else(|| {
        cdk::Error::Custom("AlephBFT live session missing consensus runtime".to_string())
    })?;
    let db = state.mint.localstore();
    let mut tx = db.begin_transaction().await.map_err(|err| {
        cdk::Error::Custom(format!(
            "AlephBFT active session transaction begin failed: {err}"
        ))
    })?;
    tx.set_federation_aleph_bft_active_session(session_id)
        .await
        .map_err(|err| {
            cdk::Error::Custom(format!("AlephBFT active session persistence failed: {err}"))
        })?;
    tx.commit().await.map_err(|err| {
        cdk::Error::Custom(format!(
            "AlephBFT active session transaction commit failed: {err}"
        ))
    })?;
    let existing_session_backup_chunks = db
        .get_federation_aleph_bft_backup_chunks(session_id, FederationIndexRange::limited(0, 1))
        .await
        .map_err(|err| {
            cdk::Error::Custom(format!(
                "AlephBFT network retry backup lookup failed: {err}"
            ))
        })?;
    let has_existing_session_backup = !existing_session_backup_chunks.is_empty();
    let options = if restore_recovered_startup_round_cap {
        aleph_bft_live_session_options_for_startup(options, session_id, has_existing_session_backup)
    } else {
        options
    };
    let activity_hint = CdkAlephBftActivityHint::default();
    let cut_round = aleph_bft_session_cut_round(options.max_round);
    let session_io = CdkAlephBftSessionIo::from_db_with_cut_round(
        Arc::clone(&consensus),
        Arc::clone(&db),
        session_id,
        options.replay_target_next_unit_index_by_member.clone(),
        activity_hint.clone(),
        keychain.clone(),
        options.aleph_bft_channel_capacity,
        cut_round,
    )
    .await?;
    let replay_readiness = session_io.replay_readiness();
    let cut_round_reached = session_io.cut_round_reached();
    let pending_activity_operation_ids = pending_aleph_bft_operation_ids(&db, session_id).await?;
    let (local_io, finalized_units, backup_writer, backup_chunks_at_start) =
        session_io.into_parts();
    let (network, mut network_handle) =
        CdkAlephBftNetwork::<CdkAlephBftNetworkData>::new_pair_with_capacity(
            options.aleph_bft_channel_capacity,
        );
    let inbound = Arc::new(CdkAlephBftNetworkInboundHandle::with_activity_hint(
        session_id,
        &network_handle,
        activity_hint.clone(),
    ));

    let aleph_config = aleph_bft_config(
        NodeCount(public_config.members.len()),
        keychain.index(),
        session_id,
        &options,
        activity_hint.clone(),
    )?;
    let rotation_client = client.clone();
    if options.faults.fail_before_task_spawn() {
        return Err(cdk::Error::Custom(
            "injected AlephBFT pre-spawn startup failure".to_string(),
        ));
    }
    let (exit_sender, exit_receiver) = oneshot::channel();
    let terminator = Terminator::create_root(exit_receiver, "cdk-aleph-bft-session");
    let spawn_handle = CdkAlephBftTokioSpawnHandle::default();
    let generation = next_aleph_bft_session_generation()?;
    let (essential_event_sender, essential_event_receiver) = mpsc::channel(64);
    let (published_sender, published_receiver) = oneshot::channel();
    let (activation_sender, activation_receiver) = watch::channel(false);

    let session_keychain = keychain.clone();
    let session_spawn_handle = spawn_handle.clone();
    let session_replay_readiness = Arc::clone(&replay_readiness);
    let root_event_sender = essential_event_sender.clone();
    let session_activation = activation_receiver.clone();
    let termination_requested = Arc::new(AtomicBool::new(false));
    let session_termination_requested = termination_requested.clone();
    let panic_session_task = options.faults.panic_session_task();
    let root_task_activation_observer = options.faults.root_task_activation_observer();
    let session_task = tokio::spawn(async move {
        if !await_aleph_bft_session_activation(session_activation).await {
            return;
        }
        if let Some(observer) = root_task_activation_observer {
            observer.store(true, Ordering::SeqCst);
        }
        let completion_spawn_handle = session_spawn_handle.clone();
        let session = async move {
            if panic_session_task {
                panic!("injected AlephBFT root session task panic");
            }
            run_session(
                aleph_config,
                local_io,
                network,
                session_keychain,
                session_spawn_handle,
                terminator,
            )
            .await;
        };
        let completion = match AssertUnwindSafe(session).catch_unwind().await {
            Ok(()) if completion_spawn_handle.essential_task_panicked() => {
                AlephBftSessionCompletion::Panicked
            }
            Ok(()) => classify_aleph_bft_session_completion(
                cut_round_reached.load(Ordering::Acquire),
                session_termination_requested.load(Ordering::Acquire),
                backup_writer.last_error(),
                backup_chunks_at_start,
                backup_writer.persisted_chunks(),
                session_replay_readiness.saw_finalized_unit(),
            ),
            Err(_) => AlephBftSessionCompletion::Panicked,
        };
        let _ = root_event_sender
            .send(AlephBftEssentialTaskEvent::Root(completion))
            .await;
    });
    let (activity_sender, activity_receiver) = mpsc::channel(64);
    let activity_activation = activation_receiver.clone();
    let activity_client = client.clone();
    let activity_db = Arc::clone(&db);
    let activity_broadcast_hint = activity_hint.clone();
    let activity_broadcast_task = tokio::spawn(async move {
        if !await_aleph_bft_session_activation(activity_activation).await {
            return;
        }
        run_aleph_bft_activity_broadcast_loop(
            activity_client,
            activity_peers,
            session_id,
            activity_db,
            activity_broadcast_hint,
            pending_activity_operation_ids,
            activity_receiver,
        )
        .await;
    });
    let pump_keychain = keychain.clone();
    let network_event_sender = essential_event_sender.clone();
    let network_activation = activation_receiver.clone();
    let panic_network_pump_task = options.faults.panic_network_pump_task();
    let network_pump_task = tokio::spawn(async move {
        if !await_aleph_bft_session_activation(network_activation).await {
            return;
        }
        let pump = async move {
            if panic_network_pump_task {
                panic!("injected AlephBFT network pump task panic");
            }
            if let Err(err) = run_cdk_aleph_bft_network_pump(
                &mut network_handle,
                &pump_keychain,
                &client,
                pump_config,
            )
            .await
            {
                tracing::warn!("AlephBFT network pump stopped with error: {}", err);
            }
        };
        match AssertUnwindSafe(pump).catch_unwind().await {
            Ok(()) => {
                let _ = network_event_sender
                    .send(AlephBftEssentialTaskEvent::NetworkPumpStopped)
                    .await;
            }
            Err(_) => {
                let _ = network_event_sender
                    .send(AlephBftEssentialTaskEvent::NetworkPumpPanicked)
                    .await;
            }
        }
    });

    let apply_state = state.clone();
    let apply_event_sender = essential_event_sender;
    let apply_activation = activation_receiver;
    let fail_next_finalized_payload_apply = options.faults.fail_finalized_payload_apply();
    let apply_task = tokio::spawn(async move {
        if !await_aleph_bft_session_activation(apply_activation).await {
            return Ok(());
        }
        let apply_loop = run_federation_aleph_bft_finalized_unit_apply_loop(
            apply_state,
            finalized_units,
            fail_next_finalized_payload_apply,
        );
        match AssertUnwindSafe(apply_loop).catch_unwind().await {
            Ok(Ok(FinalizedUnitApplyLoopExit::Drained)) => {
                let _ = apply_event_sender
                    .send(AlephBftEssentialTaskEvent::FinalizedPayloadApplyStopped)
                    .await;
                Ok(())
            }
            Ok(Ok(FinalizedUnitApplyLoopExit::Superseded { expected_session })) => {
                let _ = apply_event_sender
                    .send(
                        AlephBftEssentialTaskEvent::FinalizedPayloadApplySuperseded {
                            expected_session,
                        },
                    )
                    .await;
                Ok(())
            }
            Ok(Err(err)) => {
                let reason = err.to_string();
                tracing::error!(
                    "AlephBFT finalized-payload apply task stopped after a non-retryable error: {}",
                    reason
                );
                let _ = apply_event_sender
                    .send(AlephBftEssentialTaskEvent::FinalizedPayloadApplyFailed(
                        reason.clone(),
                    ))
                    .await;
                Err(reason)
            }
            Err(_) => {
                let _ = apply_event_sender
                    .send(AlephBftEssentialTaskEvent::FinalizedPayloadApplyPanicked)
                    .await;
                Err("AlephBFT finalized-payload apply task panicked".to_string())
            }
        }
    });
    let publication_pause = options.faults.publication_pause();
    let completion_watcher_task = spawn_federation_aleph_bft_session_completion_watcher(
        state.clone(),
        options,
        rotation_client,
        session_id,
        generation,
        published_receiver,
        essential_event_receiver,
    );
    let handle = Arc::new(AlephBftSessionSupervisor {
        session_id,
        generation,
        state: Mutex::new(AlephBftSessionSupervisorState::Constructing),
        exit: Mutex::new(Some(exit_sender)),
        activity_hint,
        replay_readiness,
        spawn_handle,
        activity_sender,
        tasks: Mutex::new(Some(AlephBftSessionTasks {
            session: session_task,
            activity_broadcast_task,
            network_pump_task,
            apply_task,
            completion_watcher_task,
        })),
        termination_requested,
    });
    if let Some((reached, release)) = publication_pause {
        reached.notify_one();
        release.notified().await;
    }
    let mut live_session = state.federation.aleph_bft_live_session.write().await;
    if state.federation.aleph_bft_halt_epoch.load(Ordering::SeqCst) != halt_epoch {
        drop(live_session);
        handle.shutdown().await;
        return Err(cdk::Error::Custom(
            "AlephBFT live session became halted before publication".to_string(),
        ));
    }
    if live_session.is_some() {
        drop(live_session);
        handle.shutdown().await;
        return Err(cdk::Error::Custom(
            "AlephBFT live session was concurrently published".to_string(),
        ));
    }
    if let Err(err) = handle.activate() {
        drop(live_session);
        handle.shutdown().await;
        return Err(err);
    }
    let mut network_inbound = state.federation.aleph_bft_network_inbound.write().await;
    *network_inbound = Some(inbound);
    *live_session = Some(Arc::clone(&handle));
    drop(network_inbound);
    drop(live_session);
    spawn_federation_aleph_bft_replay_readiness_watcher(state.clone(), Arc::clone(&handle));
    let _ = published_sender.send(());
    activation_sender.send_replace(true);

    Ok(Some(handle))
}

fn spawn_federation_aleph_bft_replay_readiness_watcher(
    state: FederationNode,
    handle: Arc<AlephBftSessionSupervisor>,
) {
    let tasks = state.federation.tasks.clone();
    let stop = tasks.stop_token();
    tasks.spawn("AlephBFT replay readiness", false, async move {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = handle.wait_until_replay_ready() => {}
        }
        let live_session = state.federation.aleph_bft_live_session.read().await;
        if live_session
            .as_ref()
            .is_none_or(|current| current.generation() != handle.generation())
            || matches!(
                state.federation_sync_status().await,
                Some(
                    crate::FederationSyncStatus::Halted { .. }
                        | crate::FederationSyncStatus::ResetRequired { .. }
                )
            )
        {
            return;
        }
        state.federation.mark_healthy_after_replay().await;
        drop(live_session);
    });
}

async fn pending_aleph_bft_operation_ids(
    db: &DynMintDatabase,
    session_id: u64,
) -> Result<BTreeSet<FederationOperationId>, cdk::Error> {
    Ok(db
        .get_federation_aleph_bft_pending_operations(session_id)
        .await?
        .into_iter()
        .map(|operation| operation.operation_id)
        .collect())
}

async fn run_aleph_bft_activity_broadcast_loop<T>(
    client: FederationRestPeerClient<T>,
    peers: Vec<MemberConfigPublic>,
    session_id: u64,
    db: DynMintDatabase,
    activity_hint: CdkAlephBftActivityHint,
    pending_operation_ids: BTreeSet<FederationOperationId>,
    activity_receiver: mpsc::Receiver<FederationOperationId>,
) where
    T: Transport + 'static,
{
    run_aleph_bft_activity_broadcast_loop_with_interval(
        client,
        peers,
        session_id,
        db,
        activity_hint,
        pending_operation_ids,
        activity_receiver,
        CDK_ALEPH_BFT_ACTIVITY_BROADCAST_MIN_INTERVAL,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_aleph_bft_activity_broadcast_loop_with_interval<T>(
    client: FederationRestPeerClient<T>,
    peers: Vec<MemberConfigPublic>,
    session_id: u64,
    db: DynMintDatabase,
    activity_hint: CdkAlephBftActivityHint,
    pending_operation_ids: BTreeSet<FederationOperationId>,
    mut activity_receiver: mpsc::Receiver<FederationOperationId>,
    min_broadcast_interval: Duration,
) where
    T: Transport + 'static,
{
    let refresh_interval = aleph_bft_activity_refresh_interval();
    let mut active_operation_id = pending_operation_ids.into_iter().next();
    let mut last_broadcast_at: Option<tokio::time::Instant> = None;
    let mut next_refresh_at = tokio::time::Instant::now() + refresh_interval;

    if let Some(operation_id) = active_operation_id {
        refresh_aleph_bft_operation_activity(
            &client,
            &peers,
            session_id,
            &activity_hint,
            operation_id,
            false,
        )
        .await;
        last_broadcast_at = Some(tokio::time::Instant::now());
        next_refresh_at = tokio::time::Instant::now() + refresh_interval;
    }

    loop {
        if active_operation_id.is_none() {
            let Some(mut operation_id) = activity_receiver.recv().await else {
                return;
            };
            while let Ok(extra_operation_id) = activity_receiver.try_recv() {
                operation_id = extra_operation_id;
            }
            active_operation_id = Some(operation_id);
            // Idle -> active transition always broadcasts immediately to wake peers.
            refresh_aleph_bft_operation_activity(
                &client,
                &peers,
                session_id,
                &activity_hint,
                operation_id,
                true,
            )
            .await;
            let now = tokio::time::Instant::now();
            last_broadcast_at = Some(now);
            next_refresh_at = now + refresh_interval;
            continue;
        }

        tokio::select! {
            operation_id = activity_receiver.recv() => {
                let Some(mut operation_id) = operation_id else {
                    return;
                };
                while let Ok(extra_operation_id) = activity_receiver.try_recv() {
                    operation_id = extra_operation_id;
                }
                active_operation_id = Some(operation_id);
                activity_hint.mark_local_pending();

                let now = tokio::time::Instant::now();
                let should_broadcast = match last_broadcast_at {
                    Some(last) => now.saturating_duration_since(last) >= min_broadcast_interval,
                    None => true,
                };
                if should_broadcast {
                    refresh_aleph_bft_operation_activity(
                        &client,
                        &peers,
                        session_id,
                        &activity_hint,
                        operation_id,
                        true,
                    )
                    .await;
                    last_broadcast_at = Some(tokio::time::Instant::now());
                }
            }
            () = tokio::time::sleep_until(next_refresh_at) => {
                next_refresh_at = tokio::time::Instant::now() + refresh_interval;
                match pending_aleph_bft_operation_ids(&db, session_id).await {
                    Ok(durable_operation_ids) => {
                        active_operation_id = durable_operation_ids.into_iter().next();
                    }
                    Err(err) => {
                        tracing::warn!(
                            session_id,
                            "AlephBFT activity refresh could not load pending operations: {}",
                            err
                        );
                    }
                }
                if let Some(operation_id) = active_operation_id {
                    refresh_aleph_bft_operation_activity(
                        &client,
                        &peers,
                        session_id,
                        &activity_hint,
                        operation_id,
                        false,
                    )
                    .await;
                    last_broadcast_at = Some(tokio::time::Instant::now());
                }
            }
        }
    }
}

fn aleph_bft_activity_refresh_interval() -> Duration {
    let interval = CDK_ALEPH_BFT_NETWORK_ACTIVITY_GRACE / 2;
    if interval.is_zero() {
        Duration::from_millis(1)
    } else {
        interval
    }
}

async fn refresh_aleph_bft_operation_activity<T>(
    client: &FederationRestPeerClient<T>,
    peers: &[MemberConfigPublic],
    session_id: u64,
    activity_hint: &CdkAlephBftActivityHint,
    operation_id: FederationOperationId,
    warn_if_unreachable: bool,
) where
    T: Transport,
{
    // One operation-bound lease is enough to keep the shared session active.
    activity_hint.mark_local_pending();
    broadcast_aleph_bft_operation_activity(
        client,
        peers,
        session_id,
        operation_id,
        warn_if_unreachable,
    )
    .await;
}

async fn broadcast_aleph_bft_operation_activity<T>(
    client: &FederationRestPeerClient<T>,
    peers: &[MemberConfigPublic],
    session_id: u64,
    operation_id: FederationOperationId,
    warn_if_unreachable: bool,
) where
    T: Transport,
{
    let request = FederationAlephBftActivityRequest::new(session_id, operation_id);
    let outcomes = join_all(
        peers
            .iter()
            .map(|peer| client.submit_aleph_bft_activity(peer, &request)),
    )
    .await;
    let mut accepted = 0usize;
    let mut failed = 0usize;
    for outcome in outcomes {
        match outcome {
            Ok(_) => accepted = accepted.saturating_add(1),
            Err(_) => failed = failed.saturating_add(1),
        }
    }
    if accepted == 0 {
        if warn_if_unreachable {
            tracing::warn!(
                %operation_id,
                session_id,
                failed_members = failed,
                "AlephBFT activity wake reached no remote member"
            );
        } else {
            tracing::debug!(
                %operation_id,
                session_id,
                failed_members = failed,
                "AlephBFT pending-work activity refresh reached no remote member"
            );
        }
    } else if failed > 0 {
        tracing::debug!(
            %operation_id,
            session_id,
            accepted_members = accepted,
            failed_members = failed,
            "AlephBFT activity wake reached only part of the federation"
        );
    }
}

fn aleph_bft_config(
    node_count: NodeCount,
    node_index: aleph_bft::NodeIndex,
    session_id: u64,
    options: &FederationAlephBftLiveSessionOptions,
    activity_hint: CdkAlephBftActivityHint,
) -> Result<AlephBftConfig, cdk::Error> {
    let config = match options.delay_config.clone() {
        Some(delay_config) => create_config(
            node_count,
            node_index,
            session_id,
            options.max_round,
            delay_config,
            options.time_to_reach_max_round,
        ),
        None => create_config(
            node_count,
            node_index,
            session_id,
            options.max_round,
            cdk_aleph_bft_delay_config_with_activity(
                activity_hint,
                options.active_unit_interval,
                aleph_bft_session_cut_round(options.max_round),
            ),
            options.time_to_reach_max_round,
        ),
    };
    config.map_err(|_| cdk::Error::Custom("Invalid AlephBFT live session config".to_string()))
}

fn aleph_bft_live_session_options_for_startup(
    mut options: FederationAlephBftLiveSessionOptions,
    session_id: u64,
    _has_existing_session_backup: bool,
) -> FederationAlephBftLiveSessionOptions {
    if let Some(limit) = options.automatic_rotation_limit {
        if session_id >= limit as u64 {
            return options.without_sync_warmup_round_cap();
        }
        options.automatic_rotation_limit = Some(limit.saturating_sub(session_id as usize));
    }

    options
}

#[cfg(test)]
fn cdk_aleph_bft_delay_config() -> DelayConfig {
    cdk_aleph_bft_delay_config_with_activity(
        CdkAlephBftActivityHint::default(),
        FederationPeerSyncConfig::default().aleph_bft_active_unit_interval,
        aleph_bft_session_cut_round(CDK_ALEPH_BFT_MAX_ROUND),
    )
}

fn cdk_aleph_bft_delay_config_with_activity(
    activity_hint: CdkAlephBftActivityHint,
    active_unit_interval: Duration,
    cut_round: u16,
) -> DelayConfig {
    let mut delay_config = default_delay_config();
    let startup_unit_creation_delay = (delay_config.unit_creation_delay)(0);
    let cut_round = usize::from(cut_round);
    delay_config.unit_creation_delay = Arc::new(move |round| {
        if round == 0 {
            startup_unit_creation_delay
        } else if round >= cut_round || activity_hint.is_active() {
            active_unit_interval
        } else if round > CDK_ALEPH_BFT_IDLE_SLOWDOWN_AFTER_ROUND {
            CDK_ALEPH_BFT_IDLE_UNIT_CREATION_DELAY
        } else {
            active_unit_interval
        }
    });
    delay_config
}

// Keep the session/generation and publication/completion fences explicit at this
// restart boundary; each refers to independently supervised lifecycle state.
#[allow(clippy::too_many_arguments)]
fn spawn_federation_aleph_bft_session_completion_watcher<T>(
    state: FederationNode,
    options: FederationAlephBftLiveSessionOptions,
    client: FederationRestPeerClient<T>,
    completed_session: u64,
    generation: u64,
    published_receiver: oneshot::Receiver<()>,
    mut essential_event_receiver: mpsc::Receiver<AlephBftEssentialTaskEvent>,
) -> JoinHandle<()>
where
    T: Transport + 'static,
{
    tokio::spawn(async move {
        if published_receiver.await.is_err() {
            return;
        }
        let Some(mut event) = essential_event_receiver.recv().await else {
            tracing::debug!(
                completed_session,
                generation,
                "AlephBFT live session stopped before an essential task outcome"
            );
            return;
        };
        if event.is_root_coupled_stop() {
            if let Ok(Some(root_or_failure)) =
                tokio::time::timeout(CDK_ALEPH_BFT_ESSENTIAL_TASK_ROOT_EXIT_GRACE, async {
                    while let Some(next) = essential_event_receiver.recv().await {
                        if !next.is_root_coupled_stop() {
                            return Some(next);
                        }
                    }
                    None
                })
                .await
            {
                event = root_or_failure;
            }
        }
        match event {
            AlephBftEssentialTaskEvent::Root(AlephBftSessionCompletion::CompletedCutRound) => {
                if !options.automatic_rotation_enabled() {
                    halt_federation_aleph_bft_generation(
                        &state,
                        completed_session,
                        FederationAlephBftHaltTarget::Generation(generation),
                        "completed with automatic rotation disabled",
                        true,
                    )
                    .await;
                    return;
                }
                let mut state = state;
                let next_options = options.after_automatic_rotation();
                if let Err(err) = Box::pin(
                    rotate_federation_aleph_bft_completed_live_session_with_options_and_client(
                        &mut state,
                        next_options,
                        client,
                        completed_session,
                    ),
                )
                .await
                {
                    tracing::warn!(
                        completed_session,
                        "AlephBFT automatic live-session rotation failed: {}",
                        err
                    );
                    halt_federation_aleph_bft_generation(
                        &state,
                        completed_session,
                        FederationAlephBftHaltTarget::GenerationOrNone(generation),
                        "automatic rotation failed",
                        true,
                    )
                    .await;
                }
            }
            AlephBftEssentialTaskEvent::Root(AlephBftSessionCompletion::StoppedByRequest) => {
                tracing::debug!(
                    completed_session,
                    generation,
                    "AlephBFT live session stopped by explicit shutdown request"
                );
            }
            AlephBftEssentialTaskEvent::Root(AlephBftSessionCompletion::BackupWriteFailed(err)) => {
                let reason = format!("stopped after a session backup write failure: {err}");
                halt_federation_aleph_bft_generation(
                    &state,
                    completed_session,
                    FederationAlephBftHaltTarget::Generation(generation),
                    &reason,
                    true,
                )
                .await;
            }
            AlephBftEssentialTaskEvent::Root(AlephBftSessionCompletion::Panicked) => {
                halt_federation_aleph_bft_generation(
                    &state,
                    completed_session,
                    FederationAlephBftHaltTarget::Generation(generation),
                    "stopped after a root task panic",
                    true,
                )
                .await;
            }
            AlephBftEssentialTaskEvent::Root(
                AlephBftSessionCompletion::ExitedEarlyUnusableBackup,
            ) => {
                quarantine_federation_aleph_bft_session_backup(&state, completed_session).await;
                stop_federation_aleph_bft_generation_for_backup_recovery(
                    &state,
                    completed_session,
                    generation,
                    "exited early on unusable stored backup; quarantined the bytes for peer recovery",
                )
                .await;
            }
            AlephBftEssentialTaskEvent::Root(AlephBftSessionCompletion::ExitedEarlyMidSession) => {
                halt_federation_aleph_bft_generation(
                    &state,
                    completed_session,
                    FederationAlephBftHaltTarget::Generation(generation),
                    "exited before reaching the deterministic session cut round",
                    true,
                )
                .await;
            }
            AlephBftEssentialTaskEvent::FinalizedPayloadApplyFailed(error) => {
                let reason = format!(
                    "stopped after a non-retryable finalized-payload apply failure: {error}"
                );
                halt_federation_aleph_bft_generation(
                    &state,
                    completed_session,
                    FederationAlephBftHaltTarget::Generation(generation),
                    &reason,
                    true,
                )
                .await;
            }
            AlephBftEssentialTaskEvent::FinalizedPayloadApplyPanicked => {
                halt_federation_aleph_bft_generation(
                    &state,
                    completed_session,
                    FederationAlephBftHaltTarget::Generation(generation),
                    "stopped after the finalized-payload apply task panicked",
                    true,
                )
                .await;
            }
            AlephBftEssentialTaskEvent::FinalizedPayloadApplyStopped => {
                halt_federation_aleph_bft_generation(
                    &state,
                    completed_session,
                    FederationAlephBftHaltTarget::Generation(generation),
                    "stopped after the finalized-payload apply task exited unexpectedly",
                    true,
                )
                .await;
            }
            AlephBftEssentialTaskEvent::FinalizedPayloadApplySuperseded { expected_session } => {
                let reason = format!(
                    "stopped stale session {completed_session} after consensus advanced to session {expected_session}"
                );
                stop_federation_aleph_bft_generation_for_backup_recovery(
                    &state,
                    completed_session,
                    generation,
                    &reason,
                )
                .await;
            }
            AlephBftEssentialTaskEvent::NetworkPumpPanicked => {
                halt_federation_aleph_bft_generation(
                    &state,
                    completed_session,
                    FederationAlephBftHaltTarget::Generation(generation),
                    "stopped after the network pump task panicked",
                    true,
                )
                .await;
            }
            AlephBftEssentialTaskEvent::NetworkPumpStopped => {
                halt_federation_aleph_bft_generation(
                    &state,
                    completed_session,
                    FederationAlephBftHaltTarget::Generation(generation),
                    "stopped after the network pump task exited unexpectedly",
                    true,
                )
                .await;
            }
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FederationAlephBftHaltTarget {
    Current,
    Generation(u64),
    GenerationOrNone(u64),
}

/// Remove every stored AlephBFT backup chunk for one session so unusable
/// bytes are neither reloaded at the next start nor served to peers again.
async fn quarantine_federation_aleph_bft_session_backup(state: &FederationNode, session_id: u64) {
    let db = state.mint.localstore();
    let result = async {
        let mut tx = db.begin_transaction().await?;
        tx.replace_federation_aleph_bft_backup_chunks(session_id, &[])
            .await?;
        tx.commit().await
    }
    .await;
    match result {
        Ok(()) => {
            tracing::warn!(
                session_id,
                "Quarantined unusable AlephBFT backup bytes after the session exited early"
            );
        }
        Err(err) => {
            tracing::error!(
                session_id,
                "Could not quarantine unusable AlephBFT backup bytes: {}",
                err
            );
        }
    }
}

/// Stop one AlephBFT session generation after the upstream session exited
/// early on unusable stored backup. Unlike a halt this stays recoverable:
/// peer sync fetches a valid backup for the same session and restarts it, so
/// the member rejoins instead of rotating unilaterally and splitting the
/// federation across sessions.
async fn stop_federation_aleph_bft_generation_for_backup_recovery(
    state: &FederationNode,
    session_id: u64,
    generation: u64,
    reason: &str,
) {
    let mut live_session = state.federation.aleph_bft_live_session.write().await;
    let target_matches = live_session
        .as_ref()
        .is_some_and(|supervisor| supervisor.generation() == generation);
    if !target_matches {
        tracing::debug!(
            session_id,
            generation,
            "Ignoring stale AlephBFT backup-recovery stop from an inactive live-session generation"
        );
        return;
    }

    let supervisor = live_session.take();
    let mut network_inbound = state.federation.aleph_bft_network_inbound.write().await;
    *network_inbound = None;
    state
        .federation
        .aleph_bft_halt_epoch
        .fetch_add(1, Ordering::SeqCst);
    tracing::warn!(
        session_id,
        reason,
        "AlephBFT live session stopped for backup recovery"
    );
    let operation_count = match state.federation.consensus() {
        Some(consensus) => consensus.lock().await.status().accepted_operation_count,
        None => 0,
    };
    state.mark_federation_awaiting_quorum(operation_count).await;
    drop(network_inbound);
    drop(live_session);
    if let Some(supervisor) = supervisor {
        supervisor.shutdown_from_completion_watcher().await;
    }
}

async fn halt_federation_aleph_bft_generation(
    state: &FederationNode,
    session_id: u64,
    target: FederationAlephBftHaltTarget,
    reason: &str,
    called_from_completion_watcher: bool,
) {
    let mut live_session = state.federation.aleph_bft_live_session.write().await;
    let target_matches = match (target, live_session.as_ref()) {
        (FederationAlephBftHaltTarget::Current, _) => true,
        (FederationAlephBftHaltTarget::Generation(expected), Some(supervisor)) => {
            supervisor.generation() == expected
        }
        (FederationAlephBftHaltTarget::Generation(_), None) => false,
        (FederationAlephBftHaltTarget::GenerationOrNone(expected), Some(supervisor)) => {
            supervisor.generation() == expected
        }
        (FederationAlephBftHaltTarget::GenerationOrNone(_), None) => true,
    };
    if !target_matches {
        tracing::debug!(
            session_id,
            ?target,
            "Ignoring stale AlephBFT halt from an inactive live-session generation"
        );
        return;
    }

    let supervisor = live_session.take();
    let mut network_inbound = state.federation.aleph_bft_network_inbound.write().await;
    *network_inbound = None;
    state
        .federation
        .aleph_bft_halt_epoch
        .fetch_add(1, Ordering::SeqCst);
    tracing::error!(session_id, reason, "AlephBFT live session halted");
    state
        .mark_federation_halted(format!("AlephBFT live session {session_id} {reason}"))
        .await;
    drop(network_inbound);
    drop(live_session);
    if let Some(supervisor) = supervisor {
        if called_from_completion_watcher {
            supervisor.shutdown_from_completion_watcher().await;
        } else {
            supervisor.shutdown().await;
        }
    }
}

pub async fn halt_current_federation_aleph_bft_session(state: &FederationNode, reason: &str) {
    let session_id = state
        .federation
        .aleph_bft_live_session
        .read()
        .await
        .as_ref()
        .map_or(0, |supervisor| supervisor.session_id);
    halt_federation_aleph_bft_generation(
        state,
        session_id,
        FederationAlephBftHaltTarget::Current,
        reason,
        false,
    )
    .await;
}

pub async fn stop_current_federation_aleph_bft_session_for_catch_up(state: &FederationNode) {
    let mut live_session = state.federation.aleph_bft_live_session.write().await;
    let supervisor = live_session.take();
    let mut network_inbound = state.federation.aleph_bft_network_inbound.write().await;
    *network_inbound = None;
    state
        .federation
        .aleph_bft_halt_epoch
        .fetch_add(1, Ordering::SeqCst);
    drop(network_inbound);
    drop(live_session);
    if let Some(supervisor) = supervisor {
        tracing::info!(
            session_id = supervisor.session_id,
            "Stopping stale AlephBFT live session before checkpoint catch-up"
        );
        supervisor.shutdown().await;
    }
}

#[cfg(any(test, feature = "test-utils"))]
pub async fn halt_federation_aleph_bft_generation_for_test(
    state: &FederationNode,
    session_id: u64,
    generation: u64,
) {
    halt_federation_aleph_bft_generation(
        state,
        session_id,
        FederationAlephBftHaltTarget::Generation(generation),
        "injected stale generation failure",
        false,
    )
    .await;
}

/// Rotate a live upstream AlephBFT task into the next empty session.
#[cfg(any(test, feature = "test-utils"))]
pub async fn rotate_federation_aleph_bft_live_session_to_next_empty_with_transport<T>(
    state: &mut FederationNode,
    sync_config: FederationPeerSyncConfig,
    pump_config: CdkAlephBftNetworkPumpConfig,
    transport: T,
) -> Result<Option<Arc<AlephBftSessionSupervisor>>, cdk::Error>
where
    T: Transport + 'static,
{
    rotate_federation_aleph_bft_live_session_to_next_empty_with_options_and_transport(
        state,
        sync_config,
        FederationAlephBftLiveSessionOptions::from_sync_config(pump_config, sync_config),
        transport,
    )
    .await
}

#[cfg(any(test, feature = "test-utils"))]
async fn rotate_federation_aleph_bft_live_session_to_next_empty_with_options_and_transport<T>(
    state: &mut FederationNode,
    sync_config: FederationPeerSyncConfig,
    options: FederationAlephBftLiveSessionOptions,
    transport: T,
) -> Result<Option<Arc<AlephBftSessionSupervisor>>, cdk::Error>
where
    T: Transport + 'static,
{
    sync_config.validate().map_err(|err| {
        cdk::Error::Custom(format!(
            "Invalid AlephBFT live session rotation sync config: {err}"
        ))
    })?;
    options.pump_config.validate()?;

    if state
        .federation
        .aleph_bft_live_session
        .read()
        .await
        .is_none()
    {
        return Ok(None);
    }

    let Some(consensus) = state.federation.consensus().cloned() else {
        return Err(cdk::federation::FederationError::RuntimeUnavailable {
            component: "consensus",
        }
        .into());
    };

    let next_session = {
        let consensus = consensus.lock().await;
        let status = consensus.aleph_bft_status().map_err(cdk::Error::from)?;
        let pending = consensus.pending_mempool_len();
        if pending != 0 {
            return Err(cdk::federation::FederationError::AlephBft(
                FederationAlephBftError::SessionRotationBlocked {
                    session: status.session,
                    pending_items: pending,
                },
            )
            .into());
        }

        status.session.checked_add(1).ok_or_else(|| {
            cdk::Error::Custom("AlephBFT live session rotation overflowed session id".to_string())
        })?
    };

    let previous_handle = state.federation.aleph_bft_live_session.write().await.take();
    if let Some(handle) = previous_handle {
        handle.shutdown().await;
    }
    *state.federation.aleph_bft_network_inbound.write().await = None;

    {
        let mut consensus = consensus.lock().await;
        let status = consensus.aleph_bft_status().map_err(cdk::Error::from)?;
        let pending = consensus.pending_mempool_len();
        if pending != 0 {
            return Err(cdk::federation::FederationError::AlephBft(
                FederationAlephBftError::SessionRotationBlocked {
                    session: status.session,
                    pending_items: pending,
                },
            )
            .into());
        }
        consensus
            .begin_aleph_bft_session(next_session)
            .map_err(cdk::Error::from)?;
    }

    let config =
        state.mint.federation_config().cloned().ok_or_else(|| {
            cdk::Error::Custom("AlephBFT live session missing config".to_string())
        })?;
    let client = FederationRestPeerClient::new_with_validated_config(
        transport,
        config.public_config(),
        config.private_config().clone(),
        sync_config,
    )
    .map_err(|err| {
        cdk::Error::Custom(format!(
            "Could not create AlephBFT live session peer client: {err}"
        ))
    })?;
    match start_federation_aleph_bft_live_session_with_options_and_client_inner(
        state, options, client, false,
    )
    .await?
    {
        Some(handle) => Ok(Some(handle)),
        None => Err(cdk::Error::Custom(
            "AlephBFT live session rotation could not restart the live session".to_string(),
        )),
    }
}

async fn rotate_federation_aleph_bft_completed_live_session_with_options_and_client<T>(
    state: &mut FederationNode,
    options: FederationAlephBftLiveSessionOptions,
    client: FederationRestPeerClient<T>,
    completed_session: u64,
) -> Result<Option<Arc<AlephBftSessionSupervisor>>, cdk::Error>
where
    T: Transport + 'static,
{
    client.sync_config.validate().map_err(|err| {
        cdk::Error::Custom(format!(
            "Invalid AlephBFT completed-session rotation sync config: {err}"
        ))
    })?;
    options.pump_config.validate()?;

    if state
        .federation
        .aleph_bft_live_session
        .read()
        .await
        .is_none()
    {
        return Ok(None);
    }

    let Some(consensus) = state.federation.consensus().cloned() else {
        return Err(cdk::Error::Custom(
            "AlephBFT completed-session rotation requires federation consensus runtime".to_string(),
        ));
    };

    {
        let consensus = consensus.lock().await;
        let status = consensus.aleph_bft_status().map_err(cdk::Error::from)?;
        if status.session != completed_session {
            return Ok(None);
        }
    }

    let previous_handle = state.federation.aleph_bft_live_session.write().await.take();
    *state.federation.aleph_bft_network_inbound.write().await = None;
    if let Some(handle) = previous_handle {
        handle.shutdown_for_rotation().await?;
    }

    let next_session = {
        let _application = state.federation.components.operation.lock().await;
        let mut consensus = consensus.lock().await;
        let status = consensus.aleph_bft_status().map_err(cdk::Error::from)?;
        if status.session != completed_session {
            return Ok(None);
        }
        let next_session = status.session.checked_add(1).ok_or_else(|| {
            cdk::Error::Custom("AlephBFT live session rotation overflowed session id".to_string())
        })?;
        let requeued_items = consensus
            .begin_aleph_bft_session_requeue_pending_finalization(next_session)
            .map_err(cdk::Error::from)?;
        if requeued_items > 0 {
            tracing::warn!(
                completed_session,
                next_session,
                requeued_items,
                "AlephBFT completed-session rotation requeued unfinalized local items"
            );
        }
        next_session
    };

    tracing::info!(
        completed_session,
        next_session,
        "AlephBFT live session completed; rotating automatically"
    );

    match start_federation_aleph_bft_live_session_with_options_and_client_inner(
        state, options, client, false,
    )
    .await?
    {
        Some(handle) => Ok(Some(handle)),
        None => Err(cdk::Error::Custom(
            "AlephBFT live session rotation could not restart the live session".to_string(),
        )),
    }
}

async fn run_federation_aleph_bft_finalized_unit_apply_loop(
    state: FederationNode,
    mut finalized_units: CdkAlephBftFinalizedUnitsReceiver,
    fail_next_finalized_payload_apply: bool,
) -> Result<FinalizedUnitApplyLoopExit, cdk::Error> {
    while let Some(finalized_unit) = finalized_units.recv().await {
        let creator = finalized_unit.creator();
        let round = finalized_unit.round();
        let operation_ids = finalized_unit.operation_ids().to_vec();
        let payload = match finalized_unit.into_authenticated_payload() {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(
                    %creator,
                    round,
                    "Ignoring malformed finalized AlephBFT unit: {}",
                    err
                );
                continue;
            }
        };
        crate::consensus::aleph_bft_latency::record(
            crate::consensus::aleph_bft_latency::CdkAlephBftLatencyStage::ApplyLoopReceived,
            operation_ids,
        );
        if fail_next_finalized_payload_apply {
            return Err(cdk::Error::AmountOverflow);
        }
        match apply_federation_aleph_bft_finalized_unit_with_retry(&state, payload).await {
            Ok(()) => {}
            Err(cdk::Error::Federation(FederationError::AlephBft(
                FederationAlephBftError::DuplicateUnit { .. },
            ))) => {
                tracing::warn!(
                    %creator,
                    round,
                    "Ignoring duplicate finalized AlephBFT unit"
                );
            }
            Err(cdk::Error::Federation(FederationError::AlephBft(
                FederationAlephBftError::UnitSessionMismatch { expected, found },
            ))) if found < expected => {
                tracing::info!(
                    %creator,
                    round,
                    expected_session = expected,
                    found_session = found,
                    "Stopping stale AlephBFT finalized-unit apply loop after consensus advanced to a newer session"
                );
                return Ok(FinalizedUnitApplyLoopExit::Superseded {
                    expected_session: expected,
                });
            }
            Err(err) => return Err(err),
        }
    }
    Ok(FinalizedUnitApplyLoopExit::Drained)
}

async fn apply_federation_aleph_bft_finalized_unit_with_retry(
    state: &FederationNode,
    payload: cdk::federation::FederationAlephBftUnitPayload,
) -> Result<(), cdk::Error> {
    match crate::retry_transient_storage(
        "AlephBFT finalized-unit apply",
        is_retryable_federation_apply_error,
        || state.apply_federation_aleph_bft_finalized_unit(payload.clone()),
    )
    .await
    {
        Ok(_) => Ok(()),
        Err(crate::TransientRetryFailure::Exhausted {
            error,
            attempts,
            elapsed,
        }) => Err(cdk::Error::Custom(format!(
            "federation AlephBFT finalized-unit apply retry budget exhausted after {} attempts over {:.1}s: {}",
            attempts,
            elapsed.as_secs_f64(),
            error
        ))),
        Err(crate::TransientRetryFailure::Permanent(err)) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cdk::federation::{
        FederationAlephBftPendingOperationRecord, FederationId, FederationOperation,
        FederationOperationEnvelope, FederationSwapOperation,
    };
    use cdk::nuts::SwapRequest;

    use super::*;

    struct TaskDropCounter {
        stopped: Arc<AtomicUsize>,
    }

    impl Drop for TaskDropCounter {
        fn drop(&mut self) {
            self.stopped.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn pending_supervised_task(
        started: Arc<AtomicUsize>,
        stopped: Arc<AtomicUsize>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let _drop_counter = TaskDropCounter { stopped };
            started.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
        })
    }

    #[tokio::test]
    async fn aleph_bft_session_supervisor_shutdown_joins_every_owned_task() {
        let started = Arc::new(AtomicUsize::new(0));
        let stopped = Arc::new(AtomicUsize::new(0));
        let task = || pending_supervised_task(Arc::clone(&started), Arc::clone(&stopped));
        let (exit_sender, _exit_receiver) = oneshot::channel();
        let (activity_sender, _activity_receiver) = mpsc::channel(64);
        let supervisor = AlephBftSessionSupervisor {
            session_id: 0,
            generation: 1,
            state: Mutex::new(AlephBftSessionSupervisorState::Running),
            exit: Mutex::new(Some(exit_sender)),
            activity_hint: CdkAlephBftActivityHint::default(),
            replay_readiness: Arc::new(CdkAlephBftReplayReadiness::ready()),
            spawn_handle: CdkAlephBftTokioSpawnHandle::default(),
            activity_sender,
            tasks: Mutex::new(Some(AlephBftSessionTasks {
                session: task(),
                activity_broadcast_task: task(),
                network_pump_task: task(),
                apply_task: {
                    let started = Arc::clone(&started);
                    let stopped = Arc::clone(&stopped);
                    tokio::spawn(async move {
                        let _drop_counter = TaskDropCounter { stopped };
                        started.fetch_add(1, Ordering::SeqCst);
                        std::future::pending::<Result<(), String>>().await
                    })
                },
                completion_watcher_task: task(),
            })),
            termination_requested: Arc::new(AtomicBool::new(false)),
        };

        while started.load(Ordering::SeqCst) < 5 {
            tokio::task::yield_now().await;
        }
        supervisor.shutdown().await;

        assert_eq!(supervisor.state(), AlephBftSessionSupervisorState::Stopped);
        assert_eq!(stopped.load(Ordering::SeqCst), 5);
        assert!(supervisor
            .tasks
            .lock()
            .expect("supervisor tasks lock")
            .is_none());
    }

    #[tokio::test]
    async fn pending_activity_refresh_loads_only_current_session_operations() {
        let db: DynMintDatabase = Arc::new(
            cdk_sqlite::mint::memory::empty()
                .await
                .expect("pending activity database"),
        );
        assert!(pending_aleph_bft_operation_ids(&db, 7)
            .await
            .expect("empty pending activity lookup")
            .is_empty());

        let envelope = FederationOperationEnvelope::new(
            FederationId::from_bytes([7; 32]),
            FederationOperation::Swap(FederationSwapOperation::new(SwapRequest::new(
                Vec::new(),
                Vec::new(),
            ))),
        );
        let operation_id = envelope.operation_id().expect("pending operation id");
        let pending = FederationAlephBftPendingOperationRecord {
            operation_id,
            session_id: 7,
            envelope,
            ordered_group: None,
        };
        let other_envelope = FederationOperationEnvelope::new(
            FederationId::from_bytes([8; 32]),
            FederationOperation::Swap(FederationSwapOperation::new(SwapRequest::new(
                Vec::new(),
                Vec::new(),
            ))),
        );
        let other_session = FederationAlephBftPendingOperationRecord {
            operation_id: other_envelope
                .operation_id()
                .expect("other pending operation id"),
            session_id: 8,
            envelope: other_envelope,
            ordered_group: None,
        };
        let mut tx = db.begin_transaction().await.expect("pending operation tx");
        tx.add_federation_aleph_bft_pending_operation(&pending)
            .await
            .expect("persist pending operation");
        tx.add_federation_aleph_bft_pending_operation(&other_session)
            .await
            .expect("persist other-session operation");
        tx.commit().await.expect("commit pending operations");

        assert_eq!(
            pending_aleph_bft_operation_ids(&db, 7)
                .await
                .expect("pending activity lookup"),
            BTreeSet::from([operation_id])
        );
    }

    #[test]
    fn pending_activity_refresh_renews_before_network_activity_expires() {
        let refresh_interval = aleph_bft_activity_refresh_interval();

        assert!(!refresh_interval.is_zero());
        assert!(refresh_interval < CDK_ALEPH_BFT_NETWORK_ACTIVITY_GRACE);
    }

    #[test]
    fn finalized_unit_apply_retry_predicate_accepts_transient_storage_contention() {
        assert!(is_retryable_federation_apply_error(
            &cdk::Error::ConcurrentUpdate
        ));
        assert!(is_retryable_federation_apply_error(&cdk::Error::Database(
            cdk::cdk_database::Error::Locked
        )));
    }

    #[test]
    fn finalized_unit_apply_retry_predicate_rejects_consensus_validation_errors() {
        assert!(!is_retryable_federation_apply_error(
            &cdk::Error::AmountOverflow
        ));
        assert!(!is_retryable_federation_apply_error(&cdk::Error::Database(
            cdk::cdk_database::Error::UnknownQuote
        )));
        assert!(!is_retryable_federation_apply_error(&cdk::Error::Database(
            cdk::cdk_database::Error::InvalidDbResponse
        )));
        assert!(!is_retryable_federation_apply_error(&cdk::Error::Database(
            cdk::cdk_database::Error::Database(Box::new(io::Error::other("database is locked"),))
        )));
    }

    #[test]
    fn aleph_bft_live_session_options_restore_unlimited_rotation_after_sync_warmup() {
        let options = FederationAlephBftLiveSessionOptions::default()
            .with_max_round(8)
            .with_automatic_rotation_limit(2)
            .with_replay_target_next_unit_index_by_member(BTreeMap::from([(
                MemberId::new(1).expect("valid member ID"),
                7,
            )]));

        let first_rotation = options.after_automatic_rotation();
        assert_eq!(first_rotation.max_round(), 8);
        assert_eq!(first_rotation.automatic_rotation_limit(), Some(1));
        assert!(first_rotation
            .replay_target_next_unit_index_by_member
            .is_empty());

        let second_rotation = first_rotation.after_automatic_rotation();
        assert_eq!(second_rotation.max_round(), CDK_ALEPH_BFT_MAX_ROUND);
        assert_eq!(second_rotation.automatic_rotation_limit(), None);

        let third_rotation = second_rotation.after_automatic_rotation();
        assert_eq!(third_rotation.max_round(), CDK_ALEPH_BFT_MAX_ROUND);
        assert_eq!(third_rotation.automatic_rotation_limit(), None);
    }

    #[test]
    fn aleph_bft_live_session_startup_round_cap_preserves_in_flight_session_across_restart() {
        let options = FederationAlephBftLiveSessionOptions::default()
            .with_max_round(8)
            .with_automatic_rotation_limit(1);

        let fresh_options = aleph_bft_live_session_options_for_startup(options.clone(), 0, false);
        assert_eq!(fresh_options.max_round(), 8);
        assert_eq!(fresh_options.automatic_rotation_limit(), Some(1));

        // Restarting mid-session with an existing backup must keep the same max_round
        // so all members agree on the deterministic cut round.
        let backup_recovered_options =
            aleph_bft_live_session_options_for_startup(options.clone(), 0, true);
        assert_eq!(backup_recovered_options.max_round(), 8);
        assert_eq!(backup_recovered_options.automatic_rotation_limit(), Some(1));

        // Sessions at or past the warmup rotation limit use the production round cap.
        let later_session_options = aleph_bft_live_session_options_for_startup(options, 1, false);
        assert_eq!(later_session_options.max_round(), CDK_ALEPH_BFT_MAX_ROUND);
        assert_eq!(later_session_options.automatic_rotation_limit(), None);
    }

    #[test]
    fn aleph_bft_live_session_uses_configured_active_cadence_and_pump_limit() {
        let default_sync_config = FederationPeerSyncConfig::default();
        assert_eq!(
            default_sync_config.aleph_bft_active_unit_interval,
            Duration::from_millis(30)
        );
        assert_eq!(
            default_sync_config.aleph_bft_network_pump_max_messages_per_tick,
            64
        );
        assert_eq!(default_sync_config.pending_mempool_item_limit, 4096);
        assert_eq!(default_sync_config.response_waiter_limit, 4096);

        let sync_config = FederationPeerSyncConfig {
            aleph_bft_active_unit_interval: Duration::from_millis(100),
            aleph_bft_network_pump_max_messages_per_tick: 8,
            ..FederationPeerSyncConfig::default()
        };
        let pump_config = cdk_aleph_bft_network_pump_config(sync_config);
        let options =
            FederationAlephBftLiveSessionOptions::from_sync_config(pump_config, sync_config);

        assert_eq!(options.active_unit_interval, Duration::from_millis(100));
        assert_eq!(options.pump_config.max_messages_per_tick, 8);
    }

    #[test]
    fn aleph_bft_live_session_default_delay_slows_idle_tail_rounds() {
        let delay_config = cdk_aleph_bft_delay_config();
        let early_delay =
            (delay_config.unit_creation_delay)(CDK_ALEPH_BFT_IDLE_SLOWDOWN_AFTER_ROUND);
        let tail_delay =
            (delay_config.unit_creation_delay)(CDK_ALEPH_BFT_IDLE_SLOWDOWN_AFTER_ROUND + 1);

        assert_eq!(tail_delay, CDK_ALEPH_BFT_IDLE_UNIT_CREATION_DELAY);
        assert!(tail_delay > early_delay);
    }

    #[test]
    fn aleph_bft_live_session_activity_hint_keeps_tail_rounds_on_active_cadence() {
        let activity_hint = CdkAlephBftActivityHint::default();
        let active_unit_interval = Duration::from_millis(123);
        let delay_config = cdk_aleph_bft_delay_config_with_activity(
            activity_hint.clone(),
            active_unit_interval,
            aleph_bft_session_cut_round(CDK_ALEPH_BFT_MAX_ROUND),
        );
        let default_delay_config = default_delay_config();
        let early_round = CDK_ALEPH_BFT_IDLE_SLOWDOWN_AFTER_ROUND;
        let idle_early_delay = (delay_config.unit_creation_delay)(early_round);
        let tail_round = CDK_ALEPH_BFT_IDLE_SLOWDOWN_AFTER_ROUND + 1;

        assert_eq!(
            (delay_config.unit_creation_delay)(tail_round),
            CDK_ALEPH_BFT_IDLE_UNIT_CREATION_DELAY
        );

        activity_hint.mark_local_pending();
        assert_eq!(
            (delay_config.unit_creation_delay)(early_round),
            active_unit_interval
        );
        assert_eq!(
            (delay_config.unit_creation_delay)(tail_round),
            active_unit_interval
        );
        assert_eq!(
            (delay_config.unit_creation_delay)(early_round),
            idle_early_delay
        );
        assert!(
            (delay_config.unit_creation_delay)(tail_round) < CDK_ALEPH_BFT_IDLE_UNIT_CREATION_DELAY
        );

        activity_hint.set_local_pending(false);
        assert_eq!(
            (delay_config.unit_creation_delay)(tail_round),
            CDK_ALEPH_BFT_IDLE_UNIT_CREATION_DELAY
        );

        activity_hint.mark_network_activity([[1u8; 32]]);
        assert_eq!(
            (delay_config.unit_creation_delay)(tail_round),
            active_unit_interval
        );
        assert_eq!(
            (delay_config.unit_creation_delay)(0),
            (default_delay_config.unit_creation_delay)(0),
            "configured active cadence must preserve the upstream startup delay"
        );
    }

    #[derive(Clone)]
    struct CountingActivityTransport {
        federation_id: cdk::federation::FederationId,
        request_count: Arc<std::sync::atomic::AtomicUsize>,
        request_notify: Arc<tokio::sync::Notify>,
    }

    impl core::fmt::Debug for CountingActivityTransport {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("CountingActivityTransport")
                .field("request_count", &self.request_count.load(Ordering::Acquire))
                .finish_non_exhaustive()
        }
    }

    #[async_trait::async_trait]
    impl Transport for CountingActivityTransport {
        fn with_proxy(
            &mut self,
            _proxy: url::Url,
            _host_matcher: Option<&str>,
            _accept_invalid_certs: bool,
        ) -> Result<(), cdk_http_client::HttpError> {
            Ok(())
        }

        async fn resolve_dns_txt(
            &self,
            _domain: &str,
        ) -> Result<Vec<String>, cdk_http_client::HttpError> {
            Ok(Vec::new())
        }

        async fn http_get(
            &self,
            url: url::Url,
            _auth: Option<cdk::nuts::AuthToken>,
        ) -> Result<cdk_http_client::RawResponse, cdk_http_client::HttpError> {
            Err(cdk_http_client::HttpError::Other(format!(
                "unexpected GET {}",
                url.path()
            )))
        }

        async fn http_post<P>(
            &self,
            url: url::Url,
            _auth_token: Option<cdk::nuts::AuthToken>,
            payload: &P,
        ) -> Result<cdk_http_client::RawResponse, cdk_http_client::HttpError>
        where
            P: serde::Serialize + Send + Sync,
        {
            if url.path().ends_with("/federation/v1/aleph-bft/activity") {
                let body = serde_json::to_vec(payload)?;
                let signed: cdk::federation::FederationSignedRequest<
                    FederationAlephBftActivityRequest,
                > = serde_json::from_slice(&body)?;
                self.request_count.fetch_add(1, Ordering::AcqRel);
                self.request_notify.notify_waiters();
                let response = cdk::federation::FederationAlephBftActivityResponse::new(
                    self.federation_id,
                    signed.payload.session_id,
                    signed.payload.operation_id,
                );
                return Ok(cdk_http_client::RawResponse::new(
                    200,
                    serde_json::to_vec(&response)?,
                ));
            }
            Err(cdk_http_client::HttpError::Other(format!(
                "unexpected POST {}",
                url.path()
            )))
        }

        async fn http_post_form<P>(
            &self,
            url: url::Url,
            _auth_token: Option<cdk::nuts::AuthToken>,
            _payload: &P,
        ) -> Result<cdk_http_client::RawResponse, cdk_http_client::HttpError>
        where
            P: serde::Serialize + Send + Sync,
        {
            Err(cdk_http_client::HttpError::Other(format!(
                "unexpected form POST {}",
                url.path()
            )))
        }
    }

    fn two_member_activity_bundle() -> cdk_common::federation::TrustedDealerConfigBundle {
        use std::str::FromStr;

        use cdk::mint_url::MintUrl;
        use cdk::nuts::{CurrencyUnit, SecretKey};
        use cdk_common::federation::{
            generate_trusted_dealer_configs, ThresholdParams, TrustedDealerKeysetSpec,
            TrustedDealerMember,
        };
        use cdk_common::nuts::nut01::BlsSecretKey;
        use cdk_common::Amount;

        let members = [1u16, 2]
            .into_iter()
            .map(|id| {
                let mut key_bytes = [0u8; 32];
                key_bytes[31] = id as u8;
                let url =
                    MintUrl::from_str(&format!("http://127.0.0.1:{}", 19080 + id)).expect("url");
                TrustedDealerMember::new(
                    MemberId::new(id).expect("member id"),
                    url.clone(),
                    url,
                    SecretKey::from_slice(&key_bytes).expect("secret key"),
                )
            })
            .collect();
        let mut amount_coefficients = BTreeMap::new();
        amount_coefficients.insert(
            Amount::from(1),
            vec![
                BlsSecretKey::from_reduced_bytes(&[1u8; 32]),
                BlsSecretKey::from_reduced_bytes(&[2u8; 32]),
            ],
        );
        generate_trusted_dealer_configs(
            ThresholdParams::new(2, 2, 2).expect("threshold params"),
            members,
            vec![TrustedDealerKeysetSpec::new(
                CurrencyUnit::Sat,
                true,
                0,
                None,
                amount_coefficients,
            )],
        )
        .expect("two-member bundle")
    }

    #[tokio::test(start_paused = true)]
    async fn activity_broadcast_loop_coalesces_bursts_and_rate_limits_while_active() {
        let bundle = two_member_activity_bundle();
        let local_id = MemberId::new(1).expect("member 1");
        let peer_id = MemberId::new(2).expect("member 2");
        let local_private = bundle.private_configs[&local_id].clone();
        let peers = vec![bundle.public_config.members[&peer_id].clone()];
        let transport = CountingActivityTransport {
            federation_id: bundle.public_config.federation_id,
            request_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            request_notify: Arc::new(tokio::sync::Notify::new()),
        };
        let client =
            FederationRestPeerClient::new(transport.clone(), &bundle.public_config, local_private)
                .expect("peer client");
        let db: DynMintDatabase = Arc::new(
            cdk_sqlite::mint::memory::empty()
                .await
                .expect("in-memory mint db"),
        );
        let activity_hint = CdkAlephBftActivityHint::default();
        let (activity_tx, activity_rx) = mpsc::channel(64);
        let loop_task = tokio::spawn(run_aleph_bft_activity_broadcast_loop_with_interval(
            client,
            peers,
            0,
            db,
            activity_hint.clone(),
            BTreeSet::new(),
            activity_rx,
            CDK_ALEPH_BFT_ACTIVITY_BROADCAST_MIN_INTERVAL,
        ));

        // Burst of 10 operations on idle -> active transition coalesces into 1 broadcast.
        for idx in 1u8..=10 {
            activity_tx
                .try_send(FederationOperationId::from_bytes([idx; 32]))
                .expect("send burst op");
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(transport.request_count.load(Ordering::Acquire), 1);
        assert!(activity_hint.is_active());

        // Subsequent operations within the 500ms cooldown do not emit HTTP storms.
        tokio::time::advance(Duration::from_millis(100)).await;
        for idx in 11u8..=20 {
            activity_tx
                .try_send(FederationOperationId::from_bytes([idx; 32]))
                .expect("send active op");
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(transport.request_count.load(Ordering::Acquire), 1);

        // Once 500ms has elapsed, a new operation is permitted to broadcast again.
        tokio::time::advance(Duration::from_millis(450)).await;
        activity_tx
            .try_send(FederationOperationId::from_bytes([21u8; 32]))
            .expect("send post-cooldown op");
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(transport.request_count.load(Ordering::Acquire), 2);

        drop(activity_tx);
        loop_task.await.expect("activity loop exits cleanly");
    }

    #[tokio::test]
    async fn shutdown_for_rotation_drains_buffered_finalized_units_before_returning() {
        let (unit_tx, mut unit_rx) = mpsc::channel::<u64>(4);
        let applied = Arc::new(AtomicBool::new(false));
        let applied_clone = Arc::clone(&applied);
        let (exit_tx, _exit_rx) = oneshot::channel();
        let (activity_tx, _activity_rx) = mpsc::channel(4);

        // Session pushes a trailing finalized unit and completes cleanly (dropping unit_tx).
        let session = tokio::spawn(async move {
            unit_tx.send(42).await.expect("enqueue trailing unit");
        });
        // Apply task takes a brief delay to persist/apply the trailing unit.
        let apply_task = tokio::spawn(async move {
            while let Some(unit) = unit_rx.recv().await {
                assert_eq!(unit, 42);
                tokio::time::sleep(Duration::from_millis(50)).await;
                applied_clone.store(true, Ordering::Release);
            }
            Ok(())
        });
        let activity_broadcast_task = tokio::spawn(std::future::pending());
        let network_pump_task = tokio::spawn(std::future::pending());
        let completion_watcher_task = tokio::spawn(async {});

        // Wait until the session task finishes queueing the trailing unit.
        tokio::time::sleep(Duration::from_millis(10)).await;

        let supervisor = AlephBftSessionSupervisor {
            session_id: 0,
            generation: 1,
            state: Mutex::new(AlephBftSessionSupervisorState::Running),
            exit: Mutex::new(Some(exit_tx)),
            activity_hint: CdkAlephBftActivityHint::default(),
            replay_readiness: Arc::new(CdkAlephBftReplayReadiness::ready()),
            spawn_handle: CdkAlephBftTokioSpawnHandle::default(),
            activity_sender: activity_tx,
            tasks: Mutex::new(Some(AlephBftSessionTasks {
                session,
                activity_broadcast_task,
                network_pump_task,
                apply_task,
                completion_watcher_task,
            })),
            termination_requested: Arc::new(AtomicBool::new(false)),
        };

        supervisor
            .shutdown_for_rotation()
            .await
            .expect("rotation drain must succeed");
        assert!(
            applied.load(Ordering::Acquire),
            "shutdown_for_rotation must drain buffered finalized units in apply_task instead of aborting it"
        );
    }

    #[tokio::test]
    async fn shutdown_for_rotation_surfaces_apply_task_failure_instead_of_advancing() {
        let (unit_tx, mut unit_rx) = mpsc::channel::<u64>(4);
        let (exit_tx, _exit_rx) = oneshot::channel();
        let (activity_tx, _activity_rx) = mpsc::channel(4);

        let session = tokio::spawn(async move {
            unit_tx.send(7).await.expect("enqueue trailing unit");
        });
        let apply_task = tokio::spawn(async move {
            let _ = unit_rx.recv().await;
            Err("simulated non-retryable apply failure".to_string())
        });
        let supervisor = AlephBftSessionSupervisor {
            session_id: 0,
            generation: 1,
            state: Mutex::new(AlephBftSessionSupervisorState::Running),
            exit: Mutex::new(Some(exit_tx)),
            activity_hint: CdkAlephBftActivityHint::default(),
            replay_readiness: Arc::new(CdkAlephBftReplayReadiness::ready()),
            spawn_handle: CdkAlephBftTokioSpawnHandle::default(),
            activity_sender: activity_tx,
            tasks: Mutex::new(Some(AlephBftSessionTasks {
                session,
                activity_broadcast_task: tokio::spawn(std::future::pending()),
                network_pump_task: tokio::spawn(std::future::pending()),
                apply_task,
                completion_watcher_task: tokio::spawn(async {}),
            })),
            termination_requested: Arc::new(AtomicBool::new(false)),
        };

        let err = supervisor
            .shutdown_for_rotation()
            .await
            .expect_err("rotation must fail when draining apply_task reports an error");
        assert!(
            err.to_string()
                .contains("simulated non-retryable apply failure"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn session_completion_classifier_distinguishes_cut_round_completion_from_early_exits() {
        // Explicit termination request never rotates or halts.
        assert_eq!(
            classify_aleph_bft_session_completion(false, true, None, 0, 0, false),
            AlephBftSessionCompletion::StoppedByRequest
        );
        // A recorded backup write error halts instead of rotating, even if chunks grew.
        assert_eq!(
            classify_aleph_bft_session_completion(
                true,
                false,
                Some("disk full".to_string()),
                4,
                5,
                true,
            ),
            AlephBftSessionCompletion::BackupWriteFailed("disk full".to_string())
        );
        // Reaching the deterministic cut round without backup error completes cleanly.
        assert_eq!(
            classify_aleph_bft_session_completion(true, false, None, 4, 5, true),
            AlephBftSessionCompletion::CompletedCutRound
        );
        // Replaying a valid already-completed session backup reaches cut_round without
        // writing new chunks and rotates instead of quarantining.
        assert_eq!(
            classify_aleph_bft_session_completion(true, false, None, 11, 11, true),
            AlephBftSessionCompletion::CompletedCutRound
        );
        // Writing new backup chunks without reaching cut_round must NOT rotate.
        assert_eq!(
            classify_aleph_bft_session_completion(false, false, None, 4, 5, true),
            AlephBftSessionCompletion::ExitedEarlyMidSession
        );
        // Corrupted backup bytes fail inside backup load before any finalized
        // unit is delivered and must remain ExitedEarlyUnusableBackup so quarantine runs.
        assert_eq!(
            classify_aleph_bft_session_completion(false, false, None, 1, 1, false),
            AlephBftSessionCompletion::ExitedEarlyUnusableBackup
        );
        // Zero-chunk degenerate exit remains ExitedEarlyUnusableBackup.
        assert_eq!(
            classify_aleph_bft_session_completion(false, false, None, 0, 0, false),
            AlephBftSessionCompletion::ExitedEarlyUnusableBackup
        );
    }
}
