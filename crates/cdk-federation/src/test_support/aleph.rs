//! AlephBFT waits, latency probes and synthetic checkpoint history.

use cdk_common::database::mint::{FederationIndexRange, FederationJournalEntryKey};

use super::fixtures_prelude::*;

pub async fn queue_local_aleph_bft_unit(
    state: &FederationNode,
    envelope: FederationOperationEnvelope,
) -> FederationAlephBftUnitPayload {
    let consensus = state.federation.consensus().expect("consensus");
    let mut consensus = consensus.lock().await;
    consensus
        .submit_aleph_bft_envelope(envelope)
        .expect("queue AlephBFT envelope");
    consensus
        .next_aleph_bft_unit_payload()
        .expect("drain AlephBFT unit")
        .expect("queued unit")
}

pub async fn wait_for_local_aleph_bft_unit(
    state: &FederationNode,
) -> FederationAlephBftUnitPayload {
    for _ in 0..50 {
        let maybe_unit = {
            let consensus = state.federation.consensus().expect("consensus");
            let mut consensus = consensus.lock().await;
            consensus
                .next_aleph_bft_unit_payload()
                .expect("drain AlephBFT unit")
        };
        if let Some(unit) = maybe_unit {
            return unit;
        }
        tokio::task::yield_now().await;
    }

    panic!("AlephBFT unit was not queued");
}

pub fn assert_pending_finalization_error(
    err: &cdk::Error,
    operation_id: FederationOperationId,
    timeout_ms: u64,
) {
    assert!(
        !err.is_definitive_failure(),
        "pending finalization must remain retryable: {err}"
    );
    match err {
        cdk::Error::Federation(FederationError::OperationPendingFinalization {
            operation_id: found_operation_id,
            timeout_ms: found_timeout_ms,
        }) => {
            assert_eq!(found_operation_id, &operation_id);
            assert_eq!(*found_timeout_ms, timeout_ms);
        }
        _ => panic!("unexpected error: {err}"),
    }
}

pub async fn submit_latency_probe_mint_quote(state: &FederationNode) -> FederationOperationId {
    let quote_id = QuoteId::new();
    let envelope = mint_quote_envelope(state, &quote_id);
    let operation_id = envelope.operation_id().expect("operation id");
    let submit_state = state.clone();
    let response = tokio::spawn(async move {
        submit_state
            .submit_federation_envelope_to_consensus(envelope)
            .await
    })
    .await
    .expect("submit task")
    .expect("live AlephBFT operation response");

    assert_eq!(response.operation_id, operation_id);
    assert_eq!(
        response.outcome.entry().status(),
        FederationOperationStatus::Applied
    );

    operation_id
}

pub async fn submit_duplicate_latency_probe_mint_quote(
    state: &FederationNode,
) -> FederationOperationId {
    let quote_id = QuoteId::new();
    let envelope = mint_quote_envelope(state, &quote_id);
    let operation_id = envelope.operation_id().expect("operation id");
    let first_state = state.clone();
    let first_envelope = envelope.clone();
    let first = tokio::spawn(async move {
        first_state
            .submit_federation_envelope_to_consensus(first_envelope)
            .await
    });
    let second_state = state.clone();
    let second = tokio::spawn(async move {
        second_state
            .submit_federation_envelope_to_consensus(envelope)
            .await
    });

    let (first_response, second_response) = tokio::join!(first, second);
    let first_response = first_response
        .expect("first submit task")
        .expect("first live AlephBFT operation response");
    let second_response = second_response
        .expect("second submit task")
        .expect("second live AlephBFT operation response");

    for response in [first_response, second_response] {
        assert_eq!(response.operation_id, operation_id);
        assert_eq!(
            response.outcome.entry().status(),
            FederationOperationStatus::Applied
        );
    }

    operation_id
}

pub async fn wait_for_latency_stage(
    recorder: &CdkAlephBftLatencyRecorder,
    operation_id: FederationOperationId,
    stage: CdkAlephBftLatencyStage,
) {
    time::timeout(
        Duration::from_secs(5),
        recorder.wait_for_stage(operation_id, stage),
    )
    .await
    .expect("AlephBFT latency stage was not recorded before timeout")
}

pub fn assert_latency_stage_order(
    events: &[CdkAlephBftLatencyEvent],
    expected: &[CdkAlephBftLatencyStage],
) {
    let mut cursor = 0usize;
    for event in events {
        if event.stage == expected[cursor] {
            cursor += 1;
            if cursor == expected.len() {
                return;
            }
        }
    }

    panic!(
        "AlephBFT latency stages were not observed in order; expected {:?}, got {}",
        expected,
        format_latency_events(events)
    );
}

pub fn latency_stage_delta(
    events: &[CdkAlephBftLatencyEvent],
    start: CdkAlephBftLatencyStage,
    end: CdkAlephBftLatencyStage,
) -> Option<Duration> {
    let start_elapsed = events
        .iter()
        .find(|event| event.stage == start)
        .map(|event| event.elapsed)?;
    let end_elapsed = events
        .iter()
        .find(|event| event.stage == end)
        .map(|event| event.elapsed)?;

    end_elapsed.checked_sub(start_elapsed)
}

pub fn latency_stage_count(
    events: &[CdkAlephBftLatencyEvent],
    stage: CdkAlephBftLatencyStage,
) -> usize {
    events.iter().filter(|event| event.stage == stage).count()
}

pub fn format_latency_events(events: &[CdkAlephBftLatencyEvent]) -> String {
    events
        .iter()
        .map(|event| format!("{:?}@{}ms", event.stage, event.elapsed.as_millis()))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn fast_aleph_bft_live_session_options(
    pump_config: CdkAlephBftNetworkPumpConfig,
    max_round: u16,
) -> FederationAlephBftLiveSessionOptions {
    let mut delay_config = default_delay_config();
    delay_config.tick_interval = Duration::from_millis(5);
    delay_config.unit_rebroadcast_interval_min = Duration::from_millis(20);
    delay_config.unit_rebroadcast_interval_max = Duration::from_millis(40);
    delay_config.unit_creation_delay = Arc::new(|_| Duration::from_millis(10));
    delay_config.coord_request_delay = Arc::new(|_| Duration::from_millis(10));
    delay_config.parent_request_delay = Arc::new(|_| Duration::from_millis(10));
    delay_config.newest_request_delay = Arc::new(|_| Duration::from_millis(10));

    FederationAlephBftLiveSessionOptions::new(pump_config)
        .with_max_round(max_round)
        .with_delay_config(delay_config)
}

pub fn fast_aleph_bft_live_session_options_with_idle_tail(
    pump_config: CdkAlephBftNetworkPumpConfig,
    max_round: u16,
) -> FederationAlephBftLiveSessionOptions {
    let mut delay_config = default_delay_config();
    delay_config.tick_interval = Duration::from_millis(5);
    delay_config.unit_rebroadcast_interval_min = Duration::from_millis(20);
    delay_config.unit_rebroadcast_interval_max = Duration::from_millis(40);
    delay_config.unit_creation_delay = Arc::new(|round| {
        if round > 16 {
            Duration::from_millis(250)
        } else {
            Duration::from_millis(10)
        }
    });
    delay_config.coord_request_delay = Arc::new(|_| Duration::from_millis(10));
    delay_config.parent_request_delay = Arc::new(|_| Duration::from_millis(10));
    delay_config.newest_request_delay = Arc::new(|_| Duration::from_millis(10));

    FederationAlephBftLiveSessionOptions::new(pump_config)
        .with_max_round(max_round)
        .with_delay_config(delay_config)
}

pub async fn wait_for_aleph_bft_session(state: &FederationNode, session_id: u64) {
    time::timeout(Duration::from_secs(10), async {
        loop {
            let status = state
                .federation_aleph_bft_status()
                .await
                .expect("AlephBFT status");
            if status.session == session_id {
                return;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("AlephBFT session did not advance before timeout")
}

pub async fn operation_applied_within(
    state: &FederationNode,
    operation_id: FederationOperationId,
    timeout: Duration,
) -> bool {
    operation_terminal_within(state, operation_id, timeout).await
        == Some(FederationOperationStatus::Applied)
}

pub async fn operation_terminal_within(
    state: &FederationNode,
    operation_id: FederationOperationId,
    timeout: Duration,
) -> Option<FederationOperationStatus> {
    if let Some(entry) = state
        .mint
        .localstore()
        .get_federation_journal_entry(FederationJournalEntryKey::Operation(operation_id), None)
        .await
        .expect("operation status lookup")
    {
        if matches!(
            entry.status(),
            FederationOperationStatus::Applied | FederationOperationStatus::Rejected
        ) {
            return Some(entry.status());
        }
    }

    let response = time::timeout(
        timeout,
        state.wait_for_federation_operation_acceptance(operation_id),
    )
    .await
    .ok()
    .flatten()?;
    let status = response.outcome.entry().status();
    matches!(
        status,
        FederationOperationStatus::Applied | FederationOperationStatus::Rejected
    )
    .then_some(status)
}

pub async fn wait_for_aleph_bft_pending_operations(
    state: &FederationNode,
    session_id: u64,
) -> Vec<FederationAlephBftPendingOperationRecord> {
    time::timeout(Duration::from_secs(5), async {
        loop {
            let pending = state
                .mint
                .localstore()
                .get_federation_aleph_bft_pending_operations(session_id)
                .await
                .expect("AlephBFT pending operation lookup");
            if !pending.is_empty() {
                return pending;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("AlephBFT pending operations were not persisted")
}

pub fn aleph_bft_network_request_contains_operation(
    request: &FederationSignedRequest<FederationAlephBftNetworkMessageRequest>,
    operation_id: FederationOperationId,
) -> bool {
    aleph_bft_network_request_operation_unit_index(request, operation_id).is_some()
}

pub fn aleph_bft_network_request_operation_unit_index(
    request: &FederationSignedRequest<FederationAlephBftNetworkMessageRequest>,
    operation_id: FederationOperationId,
) -> Option<u64> {
    let bytes = request.payload.message_bytes().ok()?;
    let mut input = &bytes[..];
    let message = CdkAlephBftNetworkData::decode(&mut input).ok()?;
    if !input.is_empty() {
        return None;
    }
    message.included_data().iter().find_map(|data| {
        let payload = data.payload();
        payload
            .operation_ids
            .contains(&operation_id)
            .then_some(payload.unit_index)
    })
}

pub async fn wait_for_aleph_bft_backup_bytes(state: &FederationNode, session_id: u64) -> Vec<u8> {
    time::timeout(Duration::from_secs(5), async {
        loop {
            let backup_bytes = state
                .mint
                .localstore()
                .get_federation_aleph_bft_backup_chunks(session_id, FederationIndexRange::ALL)
                .await
                .expect("AlephBFT backup byte lookup")
                .concat();
            if !backup_bytes.is_empty() {
                return backup_bytes;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("AlephBFT backup bytes were not persisted")
}

pub async fn seed_aleph_bft_backup(state: &FederationNode, session_id: u64, backup_bytes: &[u8]) {
    let mut tx = state
        .mint
        .localstore()
        .begin_transaction()
        .await
        .expect("begin AlephBFT backup seed transaction");
    tx.append_federation_aleph_bft_backup_bytes(session_id, backup_bytes)
        .await
        .expect("seed AlephBFT backup bytes");
    tx.set_federation_aleph_bft_active_session(session_id)
        .await
        .expect("seed AlephBFT active session");
    tx.commit()
        .await
        .expect("commit AlephBFT backup seed transaction");
}

pub async fn wait_for_aleph_bft_backup_bytes_longer_than(
    state: &FederationNode,
    session_id: u64,
    previous_len: usize,
) -> Vec<u8> {
    time::timeout(Duration::from_secs(5), async {
        loop {
            let backup_bytes = state
                .mint
                .localstore()
                .get_federation_aleph_bft_backup_chunks(session_id, FederationIndexRange::ALL)
                .await
                .expect("AlephBFT backup byte lookup")
                .concat();
            if backup_bytes.len() > previous_len {
                return backup_bytes;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("AlephBFT backup bytes did not grow")
}

#[cfg(feature = "prometheus")]
pub fn synthetic_conflicting_mint_quote_envelope(
    base: &FederationOperationEnvelope,
    private_config: &MemberConfigPrivate,
    operation_index: u64,
) -> FederationOperationEnvelope {
    let mut envelope = base.clone();
    let FederationOperation::MintQuote(operation) = &mut envelope.operation else {
        panic!("synthetic history base must be a mint quote");
    };
    let cdk::mint::MintQuoteResponse::Bolt11(response) = &mut operation.response else {
        panic!("synthetic history base must use a bolt11 mint quote");
    };
    response
        .request
        .push_str(&format!("-synthetic-conflict-{operation_index}"));
    envelope
        .authorize(private_config)
        .expect("authorize synthetic conflicting operation")
}

#[cfg(feature = "prometheus")]
pub async fn reset_synthetic_history_consensus(
    state: &mut FederationNode,
    public_config: &FederationConfig,
    base_entry: &FederationJournalEntry,
) {
    let frontier = state
        .mint
        .localstore()
        .get_federation_checkpoint_frontier()
        .await
        .expect("synthetic history checkpoint frontier");
    let (status, next_unit_index_by_member) = {
        let consensus = state
            .federation
            .consensus()
            .expect("synthetic history consensus")
            .lock()
            .await;
        (
            consensus.status(),
            consensus.next_unit_index_by_member().clone(),
        )
    };
    let boundary = FederationCheckpointBoundary::from_complete_unit(
        &frontier,
        status.session,
        status.next_unit_finalization_index,
        next_unit_index_by_member,
    )
    .expect("synthetic history complete-unit boundary");
    let checkpoint = boundary
        .recovery_checkpoint(
            public_config,
            None,
            FederationMaterializedStateDigest::genesis(),
        )
        .expect("synthetic history transient checkpoint");
    let mut consensus = FederationConsensusRuntime::checkpoint_base_for_test(
        public_config,
        status.local_member,
        &checkpoint,
    )
    .expect("reset synthetic history consensus");
    consensus
        .register_historical_journal_entry(base_entry.clone())
        .expect("register synthetic history conflict anchor");
    state.federation.member_mut_for_test().consensus = Arc::new(tokio::sync::Mutex::new(consensus));
}

#[cfg(feature = "prometheus")]
pub async fn append_synthetic_history_conflicts(
    state: &mut FederationNode,
    public_config: &FederationConfig,
    local_private: &MemberConfigPrivate,
    base_envelope: &FederationOperationEnvelope,
    base_entry: &FederationJournalEntry,
    mut next_operation_index: u64,
    operation_count: u64,
) {
    while next_operation_index < operation_count {
        let batch_len = usize::try_from(
            operation_count
                .saturating_sub(next_operation_index)
                .min(cdk::federation::FEDERATION_MAX_ALEPH_BFT_UNIT_ITEMS as u64),
        )
        .expect("synthetic batch length fits in usize");
        let items = (0..batch_len)
            .map(|offset| {
                let operation_index = next_operation_index.saturating_add(
                    u64::try_from(offset).expect("synthetic batch offset fits in u64"),
                );
                FederationConsensusItem::operation(synthetic_conflicting_mint_quote_envelope(
                    base_envelope,
                    local_private,
                    operation_index,
                ))
            })
            .collect::<Vec<_>>();
        let (finalized_items, entries) = {
            let mut consensus = state
                .federation
                .consensus()
                .expect("synthetic history consensus")
                .lock()
                .await;
            let status = consensus.status();
            let payload = FederationAlephBftUnitPayload::new(
                status.federation_id,
                status.local_member,
                status.session,
                consensus.next_unit_index(),
                items,
            )
            .expect("synthetic history finalized payload");
            let finalized_start = consensus.finalized_items().len();
            let responses = consensus
                .finalize_aleph_bft_unit(payload)
                .expect("finalize synthetic history batch");
            let finalized_items = consensus.finalized_items()[finalized_start..].to_vec();
            let entries = responses
                .into_iter()
                .map(|response| match response.outcome {
                    FederationJournalAppendOutcome::Appended(entry) => entry,
                    FederationJournalAppendOutcome::Duplicate(_) => {
                        panic!("synthetic history operation must be unique")
                    }
                })
                .collect::<Vec<_>>();
            (finalized_items, entries)
        };
        assert_eq!(finalized_items.len(), batch_len);
        assert_eq!(entries.len(), batch_len);
        assert!(entries.iter().all(|entry| {
            matches!(
                entry.application,
                FederationApplicationState::ConsensusRejected {}
            )
        }));
        state
            .federation
            .persist_finalization(&finalized_items, &entries)
            .await
            .expect("persist synthetic history batch");
        next_operation_index = next_operation_index
            .saturating_add(u64::try_from(batch_len).expect("synthetic batch length fits in u64"));
        reset_synthetic_history_consensus(state, public_config, base_entry).await;
    }
}

#[cfg(feature = "prometheus")]
pub async fn build_synthetic_checkpoint_history(
    state: &mut FederationNode,
    public_config: &FederationConfig,
    local_private: &MemberConfigPrivate,
    peer_private: &MemberConfigPrivate,
    operation_count: u64,
) -> FederationCheckpoint {
    assert!(operation_count > 0, "synthetic history must be non-empty");
    let quote_id = QuoteId::new();
    let base_envelope = mint_quote_envelope(state, &quote_id);
    state
        .submit_federation_envelope(base_envelope.clone())
        .await
        .expect("apply synthetic history conflict anchor");
    let base_entry = state
        .mint
        .localstore()
        .get_federation_journal_entry(
            FederationJournalEntryKey::Operation(
                base_envelope.operation_id().expect("base operation id"),
            ),
            None,
        )
        .await
        .expect("load synthetic history conflict anchor")
        .expect("synthetic history conflict anchor exists");

    append_synthetic_history_conflicts(
        state,
        public_config,
        local_private,
        &base_envelope,
        &base_entry,
        1,
        operation_count,
    )
    .await;

    let frontier = state
        .mint
        .localstore()
        .get_federation_checkpoint_frontier()
        .await
        .expect("completed synthetic history frontier");
    assert_eq!(frontier.journal_next_index, operation_count);
    assert_eq!(frontier.application_next_index, operation_count);
    assert_eq!(frontier.finalized_next_item_index, operation_count);

    let (checkpoint, quorum) = recovery_checkpoint_quorum_for_state(
        state,
        public_config,
        None,
        &[local_private, peer_private],
    )
    .await;
    let mut tx = state
        .mint
        .localstore()
        .begin_transaction()
        .await
        .expect("begin synthetic checkpoint promotion");
    tx.promote_verified_federation_checkpoint(
        &quorum
            .verify(public_config)
            .expect("verify synthetic checkpoint quorum"),
    )
    .await
    .expect("promote synthetic checkpoint");
    tx.commit()
        .await
        .expect("commit synthetic checkpoint promotion");
    checkpoint
}

#[cfg(feature = "prometheus")]
pub fn checkpoint_work_delta(member: &str, work: &str, before: f64) -> f64 {
    prometheus_metric_value(
        "cdk_federation_checkpoint_work_total",
        &[("member", member), ("work", work)],
    ) - before
}

pub async fn seed_synthetic_active_session_backup(
    state: &FederationNode,
    session: u64,
    chunk_count: usize,
    bytes_per_chunk: usize,
) {
    let chunks = (0..chunk_count)
        .map(|index| {
            vec![u8::try_from(index.saturating_add(1)).unwrap_or(u8::MAX); bytes_per_chunk]
        })
        .collect::<Vec<_>>();
    let mut tx = state
        .mint
        .localstore()
        .begin_transaction()
        .await
        .expect("begin synthetic backup transaction");
    tx.replace_federation_aleph_bft_backup_chunks(session, &chunks)
        .await
        .expect("persist synthetic backup chunks");
    tx.set_federation_aleph_bft_active_session(session)
        .await
        .expect("persist synthetic active session");
    tx.commit().await.expect("commit synthetic backup");
}

pub async fn wait_for_applied_operation(
    state: &FederationNode,
    operation_id: FederationOperationId,
) {
    assert!(
        operation_applied_within(state, operation_id, Duration::from_secs(15)).await,
        "operation applied before timeout"
    );
}

pub fn journal_convergence_projection(
    entries: &[FederationJournalEntry],
) -> Vec<(
    u64,
    FederationOperationId,
    FederationJournalDigest,
    FederationJournalDigest,
    FederationOperationStatus,
)> {
    entries
        .iter()
        .map(|entry| {
            (
                entry.index,
                entry.operation_id,
                entry.previous_order_digest,
                entry.order_digest,
                entry.status(),
            )
        })
        .collect()
}

pub async fn wait_for_terminal_operation(
    state: &FederationNode,
    operation_id: FederationOperationId,
) -> FederationOperationStatus {
    operation_terminal_within(state, operation_id, Duration::from_secs(30))
        .await
        .expect("operation reached terminal status before timeout")
}

pub async fn replay_aleph_bft_runtime_after_test_process_restart(state: &mut FederationNode) {
    let (replayed_consensus, replayed_sequences) =
        crate::create_federation_runtime_state(&state.mint)
            .await
            .expect("replay AlephBFT runtime after test process restart");
    state.federation.member_mut_for_test().consensus =
        replayed_consensus.expect("configured member handle");
    state.federation.member_mut_for_test().sequences =
        replayed_sequences.expect("configured member handle");
}

pub async fn submit_live_operation_allowing_pending_timeout(
    state: &FederationNode,
    envelope: FederationOperationEnvelope,
) -> FederationOperationId {
    let operation_id = envelope.operation_id().expect("live operation id");
    match state
        .submit_federation_envelope_to_consensus(envelope)
        .await
    {
        Ok(response) => assert_eq!(response.operation_id, operation_id),
        Err(err) => assert_pending_finalization_error(&err, operation_id, 10_000),
    }

    operation_id
}

pub async fn wait_for_applied_operation_with_context(
    state: &FederationNode,
    operation_id: FederationOperationId,
    context: &str,
) {
    if operation_applied_within(state, operation_id, Duration::from_secs(15)).await {
        return;
    }

    let member_id = state
        .mint
        .federation_config()
        .expect("contextual apply wait federation config")
        .member_id();
    let status = state.federation_aleph_bft_status().await;
    let journal_operation_ids = state
        .mint
        .localstore()
        .get_federation_journal_entries(FederationIndexRange::ALL)
        .await
        .expect("contextual apply wait journal")
        .into_iter()
        .map(|entry| entry.operation_id)
        .collect::<Vec<_>>();
    let pending_operation_ids = state
        .mint
        .localstore()
        .get_federation_aleph_bft_pending_operations(0)
        .await
        .expect("contextual apply wait pending operations")
        .into_iter()
        .map(|operation| operation.operation_id)
        .collect::<Vec<_>>();
    panic!(
        "{context}: operation {operation_id} did not apply on member {member_id} before timeout; status={status:?}; journal_operation_ids={journal_operation_ids:?}; pending_operation_ids={pending_operation_ids:?}"
    );
}

pub const LATENCY_EXPECTED_STAGES: &[CdkAlephBftLatencyStage] = &[
    CdkAlephBftLatencyStage::SubmitQueued,
    CdkAlephBftLatencyStage::DataProviderYielded,
    CdkAlephBftLatencyStage::NetworkMessageDelivered,
    CdkAlephBftLatencyStage::FinalizedDataReceived,
    CdkAlephBftLatencyStage::ApplyLoopReceived,
    CdkAlephBftLatencyStage::ApplyCompleted,
    CdkAlephBftLatencyStage::OperationNotified,
    CdkAlephBftLatencyStage::WaiterReturned,
];

static APPLY_RETRY_BUDGET_OVERRIDE_LOCK: std::sync::OnceLock<Arc<tokio::sync::Mutex<()>>> =
    std::sync::OnceLock::new();

pub struct ApplyRetryBudgetOverrideGuard {
    _lock: tokio::sync::OwnedMutexGuard<()>,
}

impl ApplyRetryBudgetOverrideGuard {
    pub async fn set(millis: u64) -> Self {
        let lock = Arc::clone(
            APPLY_RETRY_BUDGET_OVERRIDE_LOCK.get_or_init(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
        .lock_owned()
        .await;
        crate::FEDERATION_APPLY_RETRY_BUDGET_OVERRIDE_MILLIS
            .store(millis, std::sync::atomic::Ordering::Relaxed);
        Self { _lock: lock }
    }
}

impl Drop for ApplyRetryBudgetOverrideGuard {
    fn drop(&mut self) {
        crate::FEDERATION_APPLY_RETRY_BUDGET_OVERRIDE_MILLIS
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

pub const FEDERATION_ALEPH_BFT_CHANNEL_CAPACITY_TEST: u64 = 128;

pub async fn apply_identical_finalized_unit(
    first: &FederationNode,
    second: &FederationNode,
    items: Vec<FederationConsensusItem>,
) {
    let payload = {
        let consensus = first
            .federation
            .consensus()
            .expect("first agreement consensus")
            .lock()
            .await;
        let status = consensus.status();
        FederationAlephBftUnitPayload::new(
            status.federation_id,
            status.local_member,
            status.session,
            consensus.next_unit_index(),
            items,
        )
        .expect("agreement payload")
    };

    first
        .federation
        .apply_finalized_unit(payload.clone())
        .await
        .expect("apply first agreement unit");
    second
        .federation
        .apply_finalized_unit(payload)
        .await
        .expect("apply second agreement unit");
}
