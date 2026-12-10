use cdk::federation::FederationBarkActionKind;

use super::{bark_action_authorizes_output_locator, bark_custody_inputs_are_authorized};

fn pending_claim_input() -> (
    cdk::federation::FederationBarkActionPlan,
    cdk::federation::FederationBarkProjectionSnapshot,
) {
    use cdk::federation::{
        FederationBarkActionId, FederationBarkActionPlan, FederationBarkArtifact,
        FederationBarkArtifactKind, FederationBarkDigest, FederationBarkExternalId,
        FederationBarkProjectionSnapshot, FederationBarkVtxoId, FederationBarkVtxoInput,
        FederationBarkVtxoLocator, FederationBarkVtxoRecord, FederationBarkVtxoState,
        FederationOperationId, MemberId, FEDERATION_BARK_OPERATION_VERSION,
    };

    // Only projection authorization is under test. Plan/artifact validation
    // and cryptographic authorization are separate, earlier boundaries.
    let action_id = FederationBarkActionId::from_bytes([1; 32]).expect("action");
    let operation_id = FederationOperationId::from_bytes([2; 32]);
    let member = MemberId::new(1).expect("member");
    let input = FederationBarkVtxoInput {
        vtxo_id: FederationBarkVtxoId::from_bytes([3; 36]).expect("VTXO"),
        locator: FederationBarkVtxoLocator::vtxo_custody(7),
        amount: 2_048.into(),
    };
    let plan = FederationBarkActionPlan {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id,
        quote: Some("projection-claim".to_string()),
        kind: FederationBarkActionKind::IncomingClaim,
        actor: member,
        predecessor_operation_id: operation_id,
        payment_hash: Some(FederationBarkDigest::from_bytes([4; 32]).expect("payment hash")),
        inputs: vec![input],
        outputs: Vec::new(),
        revocation_locator: None,
        external_amount: 0.into(),
        fee_amount: 0.into(),
        fee_bound: 0.into(),
        artifacts: Vec::new(),
        certified_receive_htlcs: None,
        external_id: FederationBarkExternalId::from_bytes([5; 32]).expect("external ID"),
        signer_set: vec![member],
        attempt: 1,
        expires_at: 1_000,
    };
    let projection = FederationBarkProjectionSnapshot {
        vtxos: vec![FederationBarkVtxoRecord {
            vtxo_id: input.vtxo_id,
            locator: input.locator,
            amount: input.amount,
            expiry_height: 1_000,
            state: FederationBarkVtxoState::PendingSpend,
            artifact: FederationBarkArtifact {
                kind: FederationBarkArtifactKind::Vtxo,
                hash: FederationBarkDigest::from_bytes([6; 32]).expect("artifact hash"),
                bytes: vec![6; 32],
            },
            reservation_action_id: Some(action_id),
            origin_operation_id: operation_id,
            origin_operation_index: 1,
            latest_operation_id: operation_id,
            latest_operation_index: 2,
        }],
        ..Default::default()
    };
    (plan, projection)
}

#[test]
fn bark_custody_pending_claim_input_retains_its_reservation() {
    let (plan, projection) = pending_claim_input();
    assert!(bark_custody_inputs_are_authorized(
        &plan,
        cdk::federation::FederationBarkSemanticPhase::ReceivePreimageDisclosed,
        &projection.vtxos,
    ));
}

#[test]
fn pending_claim_input_requires_the_disclosed_incoming_phase() {
    use cdk::federation::{FederationBarkActionKind as Kind, FederationBarkSemanticPhase as Phase};

    let (mut plan, projection) = pending_claim_input();
    for (kind, phase) in [
        (Kind::IncomingClaim, Phase::ClaimPlanned),
        (Kind::IncomingClaim, Phase::ReceiveClaimed),
        (Kind::LightningSend, Phase::SendPlanned),
        (Kind::FailedSendRevocation, Phase::RevocationPlanned),
        (Kind::Refresh, Phase::RefreshPlanned),
        (Kind::EmergencyExit, Phase::ExitRegistered),
    ] {
        plan.kind = kind;
        assert!(!bark_custody_inputs_are_authorized(
            &plan,
            phase,
            &projection.vtxos
        ));
    }
}

#[test]
fn pending_claim_input_preserves_exact_plan_binding() {
    use cdk::federation::{
        FederationBarkActionId, FederationBarkSemanticPhase as Phase, FederationBarkVtxoId,
    };

    let (plan, projection) = pending_claim_input();
    let mut mismatches = Vec::new();
    let mut wrong_id = projection.clone();
    wrong_id.vtxos[0].vtxo_id = FederationBarkVtxoId::from_bytes([9; 36]).expect("different VTXO");
    mismatches.push(wrong_id);
    let mut wrong_locator = projection.clone();
    wrong_locator.vtxos[0].locator.index += 1;
    mismatches.push(wrong_locator);
    let mut wrong_amount = projection.clone();
    wrong_amount.vtxos[0].amount = 2_049.into();
    mismatches.push(wrong_amount);
    let mut unreserved = projection.clone();
    unreserved.vtxos[0].reservation_action_id = None;
    mismatches.push(unreserved);
    let mut wrong_owner = projection.clone();
    wrong_owner.vtxos[0].reservation_action_id =
        Some(FederationBarkActionId::from_bytes([9; 32]).expect("different action"));
    mismatches.push(wrong_owner);
    let mut absent = projection;
    absent.vtxos.clear();
    mismatches.push(absent);
    for projection in mismatches {
        assert!(!bark_custody_inputs_are_authorized(
            &plan,
            Phase::ReceivePreimageDisclosed,
            &projection.vtxos,
        ));
    }
}

#[test]
fn custody_input_state_preserves_reservation_and_exit_boundaries() {
    use cdk::federation::{
        FederationBarkActionKind as Kind, FederationBarkSemanticPhase as Phase,
        FederationBarkVtxoState as State,
    };

    let (mut plan, mut projection) = pending_claim_input();
    projection.vtxos[0].state = State::Reserved;
    assert!(bark_custody_inputs_are_authorized(
        &plan,
        Phase::ClaimPlanned,
        &projection.vtxos
    ));
    for state in [
        State::Observed,
        State::Spendable,
        State::Spent,
        State::Exiting,
        State::Exited,
    ] {
        projection.vtxos[0].state = state;
        assert!(!bark_custody_inputs_are_authorized(
            &plan,
            Phase::ReceivePreimageDisclosed,
            &projection.vtxos
        ));
    }
    plan.kind = Kind::EmergencyExit;
    projection.vtxos[0].state = State::Exiting;
    assert!(bark_custody_inputs_are_authorized(
        &plan,
        Phase::ExitRegistered,
        &projection.vtxos
    ));
}

#[test]
fn only_refresh_authorizes_an_output_locator() {
    assert!(bark_action_authorizes_output_locator(
        FederationBarkActionKind::Refresh
    ));
    for kind in [
        FederationBarkActionKind::LightningSend,
        FederationBarkActionKind::IncomingClaim,
        FederationBarkActionKind::FailedSendRevocation,
        FederationBarkActionKind::EmergencyExit,
    ] {
        assert!(!bark_action_authorizes_output_locator(kind));
    }
}

#[derive(Debug, Default)]
struct MockBarkStoreState {
    action: Option<cdk_federation_bark::FederationBarkActionRecord>,
    vtxos: Vec<cdk::federation::FederationBarkVtxoRecord>,
    on_first_action_read: Option<(
        cdk_federation_bark::FederationBarkActionRecord,
        Vec<cdk::federation::FederationBarkVtxoRecord>,
        tokio::sync::watch::Sender<u64>,
    )>,
}

#[derive(Debug)]
struct MockBarkStore {
    state: std::sync::Mutex<MockBarkStoreState>,
    action_reads: std::sync::atomic::AtomicUsize,
}

impl MockBarkStore {
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            state: std::sync::Mutex::new(MockBarkStoreState::default()),
            action_reads: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn set_authorized(
        &self,
        action: cdk_federation_bark::FederationBarkActionRecord,
        vtxos: Vec<cdk::federation::FederationBarkVtxoRecord>,
    ) {
        let mut state = self.state.lock().expect("mock bark store mutex");
        state.action = Some(action);
        state.vtxos = vtxos;
    }

    fn inject_race_on_first_read(
        &self,
        action: cdk_federation_bark::FederationBarkActionRecord,
        vtxos: Vec<cdk::federation::FederationBarkVtxoRecord>,
        frontier_tx: tokio::sync::watch::Sender<u64>,
    ) {
        let mut state = self.state.lock().expect("mock bark store mutex");
        state.on_first_action_read = Some((action, vtxos, frontier_tx));
    }

    fn action_reads(&self) -> usize {
        self.action_reads.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl cdk_federation_bark::FederationBarkStore for MockBarkStore {
    async fn bark_action(
        &self,
        action_id: cdk::federation::FederationBarkActionId,
    ) -> Result<Option<cdk_federation_bark::FederationBarkActionRecord>, cdk_common::database::Error>
    {
        self.action_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut state = self.state.lock().expect("mock bark store mutex");
        if let Some((action, vtxos, frontier_tx)) = state.on_first_action_read.take() {
            state.action = Some(action);
            state.vtxos = vtxos;
            frontier_tx.send_modify(|value| *value = (*value).max(1));
            return Ok(None);
        }
        Ok(state
            .action
            .as_ref()
            .filter(|action| action.action_id == action_id)
            .cloned())
    }

    async fn bark_action_transitions(
        &self,
        _action_id: cdk::federation::FederationBarkActionId,
    ) -> Result<Vec<cdk_federation_bark::FederationBarkTransitionRecord>, cdk_common::database::Error>
    {
        Ok(Vec::new())
    }

    async fn bark_action_observations(
        &self,
        _action_id: cdk::federation::FederationBarkActionId,
    ) -> Result<
        Vec<cdk_federation_bark::FederationBarkObservationRecord>,
        cdk_common::database::Error,
    > {
        Ok(Vec::new())
    }

    async fn bark_vtxos_in_state(
        &self,
        _state: cdk::federation::FederationBarkVtxoState,
    ) -> Result<Vec<cdk::federation::FederationBarkVtxoRecord>, cdk_common::database::Error> {
        Ok(Vec::new())
    }

    async fn bark_vtxos(
        &self,
        vtxo_ids: &[cdk::federation::FederationBarkVtxoId],
    ) -> Result<Vec<cdk::federation::FederationBarkVtxoRecord>, cdk_common::database::Error> {
        let state = self.state.lock().expect("mock bark store mutex");
        Ok(state
            .vtxos
            .iter()
            .filter(|vtxo| vtxo_ids.contains(&vtxo.vtxo_id))
            .cloned()
            .collect())
    }

    async fn bark_vtxos_reserved_by(
        &self,
        _action_id: cdk::federation::FederationBarkActionId,
    ) -> Result<Vec<cdk::federation::FederationBarkVtxoRecord>, cdk_common::database::Error> {
        Ok(Vec::new())
    }

    async fn bark_max_locator_index(&self) -> Result<Option<u32>, cdk_common::database::Error> {
        Ok(None)
    }

    async fn bark_projection_frontier(&self) -> Result<Option<u64>, cdk_common::database::Error> {
        Ok(None)
    }

    async fn bark_projection_snapshot(
        &self,
    ) -> Result<cdk::federation::FederationBarkProjectionSnapshot, cdk_common::database::Error>
    {
        Ok(cdk::federation::FederationBarkProjectionSnapshot::default())
    }
}

fn authorized_claim_fixture() -> (
    cdk::federation::FederationBarkActionPlan,
    cdk_federation_bark::FederationBarkActionRecord,
    Vec<cdk::federation::FederationBarkVtxoRecord>,
) {
    let (plan, mut projection) = pending_claim_input();
    projection.vtxos[0].state = cdk::federation::FederationBarkVtxoState::Reserved;
    let operation = cdk::federation::FederationBarkOperation::ActionPlan(plan.clone());
    let action = cdk_federation_bark::FederationBarkActionRecord {
        action_id: plan.action_id,
        quote: plan.quote.clone(),
        payment_hash: plan.payment_hash,
        action_kind: Some(plan.kind),
        phase: cdk::federation::FederationBarkSemanticPhase::ClaimPlanned,
        signing_retry_phase: None,
        actor: plan.actor,
        attempt: plan.attempt,
        origin_operation_id: plan.predecessor_operation_id,
        origin_operation_index: 1,
        latest_operation_id: plan.predecessor_operation_id,
        latest_operation_index: 2,
        plan_operation_id: Some(plan.predecessor_operation_id),
        predecessor_operation_id: Some(plan.predecessor_operation_id),
        operation_commitment: operation.commitment().expect("plan commitment"),
        operation,
        quote_settled_operation_index: None,
    };
    (plan, action, projection.vtxos)
}

async fn test_mint_with_bark_store(store: std::sync::Arc<MockBarkStore>) -> cdk::mint::Mint {
    let db = std::sync::Arc::new(
        cdk_sqlite::mint::memory::empty()
            .await
            .expect("in-memory mint db"),
    );
    cdk::mint::MintBuilder::new(db.clone())
        .with_federation_bark_store(store)
        .build_with_seed(db, &[7_u8; 64])
        .await
        .expect("mint with mock bark store")
}

#[tokio::test]
async fn bark_projection_wait_wakes_immediately_on_frontier_advance() {
    let store = MockBarkStore::new();
    let mint = test_mint_with_bark_store(store.clone()).await;
    let (plan, action, vtxos) = authorized_claim_fixture();
    let (frontier_tx, frontier_rx) = tokio::sync::watch::channel(0_u64);

    let store_for_task = store.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        store_for_task.set_authorized(action, vtxos);
        frontier_tx.send_modify(|value| *value = 1);
    });

    let started = tokio::time::Instant::now();
    // Use a 10s fallback so this can only succeed quickly via the watch notification.
    super::wait_for_bark_custody_projection_inner(
        &mint,
        &plan,
        plan.attempt,
        None,
        frontier_rx,
        std::time::Duration::from_secs(2),
        std::time::Duration::from_secs(10),
    )
    .await
    .expect("projection wait must wake on frontier advance");

    assert!(
        started.elapsed() < std::time::Duration::from_millis(250),
        "expected immediate watch wakeup, took {}ms",
        started.elapsed().as_millis()
    );
    assert!(
        store.action_reads() <= 4,
        "expected event-driven check without polling storm, got {} reads",
        store.action_reads()
    );
}

#[tokio::test]
async fn bark_projection_wait_returns_immediately_when_already_applied() {
    let store = MockBarkStore::new();
    let mint = test_mint_with_bark_store(store.clone()).await;
    let (plan, action, vtxos) = authorized_claim_fixture();
    store.set_authorized(action, vtxos);
    let (_frontier_tx, frontier_rx) = tokio::sync::watch::channel(0_u64);

    let started = tokio::time::Instant::now();
    super::wait_for_bark_custody_projection_inner(
        &mint,
        &plan,
        plan.attempt,
        None,
        frontier_rx,
        std::time::Duration::from_millis(50),
        std::time::Duration::from_secs(10),
    )
    .await
    .expect("already-applied projection must succeed immediately");

    assert!(started.elapsed() < std::time::Duration::from_millis(50));
}

#[tokio::test]
async fn bark_projection_wait_handles_frontier_advance_during_db_read_without_lost_wakeup() {
    let store = MockBarkStore::new();
    let mint = test_mint_with_bark_store(store.clone()).await;
    let (plan, action, vtxos) = authorized_claim_fixture();
    let (frontier_tx, frontier_rx) = tokio::sync::watch::channel(0_u64);
    store.inject_race_on_first_read(action, vtxos, frontier_tx);

    let started = tokio::time::Instant::now();
    super::wait_for_bark_custody_projection_inner(
        &mint,
        &plan,
        plan.attempt,
        None,
        frontier_rx,
        std::time::Duration::from_secs(2),
        std::time::Duration::from_secs(10),
    )
    .await
    .expect("frontier advance during DB read must not lose wakeup");

    assert!(started.elapsed() < std::time::Duration::from_millis(250));
}

#[tokio::test]
async fn bark_projection_wait_times_out_cleanly_without_polling_storm() {
    let store = MockBarkStore::new();
    let mint = test_mint_with_bark_store(store.clone()).await;
    let (plan, _, _) = authorized_claim_fixture();
    let (_frontier_tx, frontier_rx) = tokio::sync::watch::channel(0_u64);

    let result = super::wait_for_bark_custody_projection_inner(
        &mint,
        &plan,
        plan.attempt,
        None,
        frontier_rx,
        std::time::Duration::from_millis(40),
        std::time::Duration::from_secs(10),
    )
    .await;

    assert!(matches!(
        result,
        Err(cdk::Error::Federation(
            cdk::federation::FederationError::FrostSigningInvalid { .. }
        ))
    ));
    assert!(
        store.action_reads() <= 2,
        "timeout must not busy-poll SQLite, got {} reads",
        store.action_reads()
    );
}

#[tokio::test]
async fn bark_projection_wait_does_not_busy_spin_when_sender_dropped() {
    let store = MockBarkStore::new();
    let mint = test_mint_with_bark_store(store.clone()).await;
    let (plan, _, _) = authorized_claim_fixture();
    let (frontier_tx, frontier_rx) = tokio::sync::watch::channel(0_u64);
    drop(frontier_tx);

    let result = super::wait_for_bark_custody_projection_inner(
        &mint,
        &plan,
        plan.attempt,
        None,
        frontier_rx,
        std::time::Duration::from_millis(40),
        std::time::Duration::from_millis(20),
    )
    .await;

    assert!(matches!(
        result,
        Err(cdk::Error::Federation(
            cdk::federation::FederationError::FrostSigningInvalid { .. }
        ))
    ));
    assert!(
        store.action_reads() <= 4,
        "dropped watch sender must not busy-spin, got {} reads",
        store.action_reads()
    );
}
