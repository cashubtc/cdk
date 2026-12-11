//! Multi-member live AlephBFT sessions and apply helpers.

use cdk_common::database::mint::FederationIndexRange;

use super::*;

pub(super) struct TwoMemberAlephBftLiveSession {
    pub(super) first_state: FederationNode,
    pub(super) second_state: FederationNode,
    pub(super) _first_handle: Arc<AlephBftSessionSupervisor>,
    pub(super) _second_handle: Arc<AlephBftSessionSupervisor>,
}

pub(super) struct MultiMemberAlephBftLiveSession {
    pub(super) states: Vec<FederationNode>,
    pub(super) dbs: Vec<Arc<cdk_sqlite::MintSqliteDatabase>>,
    pub(super) seeds: Vec<Vec<u8>>,
    pub(super) transport: RouterFederationTransportRegistry,
    pub(super) federation_api_urls: Vec<MintUrl>,
    pub(super) public_config: FederationConfig,
    pub(super) private_configs: Vec<MemberConfigPrivate>,
    pub(super) sync_config: FederationPeerSyncConfig,
    pub(super) _handles: Vec<Arc<AlephBftSessionSupervisor>>,
}

pub(super) async fn start_two_member_aleph_bft_live_session(
    live_options: FederationAlephBftLiveSessionOptions,
) -> Result<TwoMemberAlephBftLiveSession, cdk::Error> {
    let first_url = MintUrl::from_str("http://fed1.test").expect("first federation api url");
    let second_url = MintUrl::from_str("http://fed2.test").expect("second federation api url");
    let (public_config, first_private, second_private) =
        transport_config_with_federation_api_urls(first_url.clone(), second_url.clone());
    let first_db = Arc::new(cdk_sqlite::mint::memory::empty().await.expect("first db"));
    let second_db = Arc::new(cdk_sqlite::mint::memory::empty().await.expect("second db"));
    let first_mnemonic = Mnemonic::generate(12).expect("first mnemonic");
    let second_mnemonic = Mnemonic::generate(12).expect("second mnemonic");
    let first_state = federation_route_state_for_private_with_db_and_aleph_bft(
        public_config.clone(),
        first_private,
        first_db,
        &first_mnemonic.to_seed_normalized(""),
    )
    .await;
    let second_state = federation_route_state_for_private_with_db_and_aleph_bft(
        public_config.clone(),
        second_private,
        second_db,
        &second_mnemonic.to_seed_normalized(""),
    )
    .await;
    let transport = RouterFederationTransportRegistry::default();
    let sync_config = FederationPeerSyncConfig {
        peer_sync_interval: Duration::from_millis(10),
        peer_request_timeout: Duration::from_secs(1),
        operation_submission_timeout: Duration::from_secs(5),
        ..FederationPeerSyncConfig::default()
    };

    let first_handle = start_federation_aleph_bft_live_session_with_options_and_transport(
        &first_state,
        sync_config,
        live_options.clone(),
        transport.clone(),
    )
    .await?
    .expect("first live session handle");
    transport.insert(
        first_url,
        cdk_axum::create_federation_test_router(first_state.clone()),
    );
    let second_handle = start_federation_aleph_bft_live_session_with_options_and_transport(
        &second_state,
        sync_config,
        live_options,
        transport.clone(),
    )
    .await?
    .expect("second live session handle");
    transport.insert(
        second_url,
        cdk_axum::create_federation_test_router(second_state.clone()),
    );

    Ok(TwoMemberAlephBftLiveSession {
        first_state,
        second_state,
        _first_handle: first_handle,
        _second_handle: second_handle,
    })
}

pub(super) async fn start_five_member_aleph_bft_live_session(
    live_options: FederationAlephBftLiveSessionOptions,
) -> Result<MultiMemberAlephBftLiveSession, cdk::Error> {
    start_multi_member_aleph_bft_live_session(5, 3, live_options).await
}

pub(super) async fn start_multi_member_aleph_bft_live_session(
    member_count: u16,
    signature_threshold: u16,
    live_options: FederationAlephBftLiveSessionOptions,
) -> Result<MultiMemberAlephBftLiveSession, cdk::Error> {
    let (session, _) = start_multi_member_aleph_bft_live_session_with_payment_policy(
        member_count,
        signature_threshold,
        live_options,
        FederationPaymentObservationPolicy::development_single_observation_for_testing(),
    )
    .await?;

    Ok(session)
}

pub(super) async fn start_multi_member_aleph_bft_live_session_with_payment_policy(
    member_count: u16,
    signature_threshold: u16,
    live_options: FederationAlephBftLiveSessionOptions,
    payment_observation_policy: FederationPaymentObservationPolicy,
) -> Result<(MultiMemberAlephBftLiveSession, Vec<Arc<AtomicUsize>>), cdk::Error> {
    let federation_api_urls = (1..=member_count)
        .map(|value| {
            MintUrl::from_str(&format!("http://fed{value}.test")).expect("federation api url")
        })
        .collect::<Vec<_>>();
    let (mut public_config, private_configs) = transport_config_with_member_federation_api_urls(
        ThresholdParams::with_bft_consensus(member_count, signature_threshold)
            .expect("threshold params"),
        federation_api_urls.clone(),
    );
    public_config.payment_observation_policy = payment_observation_policy;
    public_config.validate()?;
    let mut states = Vec::new();
    let mut dbs = Vec::new();
    let mut seeds = Vec::new();
    let mut make_payment_calls = Vec::new();
    for private_config in private_configs.iter().cloned() {
        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
        let mnemonic = Mnemonic::generate(12).expect("mnemonic");
        let seed = mnemonic.to_seed_normalized("");
        let (payment_processor, member_make_payment_calls) =
            CountingFakeWallet::with_call_counter();
        states.push(
            federation_route_state_for_private_with_db_and_aleph_bft_payment_processor(
                public_config.clone(),
                private_config,
                Arc::clone(&db),
                &seed,
                payment_processor,
            )
            .await,
        );
        dbs.push(db);
        seeds.push(seed.to_vec());
        make_payment_calls.push(member_make_payment_calls);
    }
    let transport = RouterFederationTransportRegistry::default();
    let sync_config = FederationPeerSyncConfig {
        peer_sync_interval: Duration::from_millis(10),
        peer_request_timeout: Duration::from_secs(2),
        operation_submission_timeout: Duration::from_secs(10),
        ..FederationPeerSyncConfig::default()
    };
    let mut handles = Vec::new();
    for (index, state) in states.iter_mut().enumerate() {
        let handle = start_federation_aleph_bft_live_session_with_options_and_transport(
            state,
            sync_config,
            live_options.clone(),
            transport.clone(),
        )
        .await?
        .expect("live session handle");
        handles.push(handle);
        transport.insert(
            federation_api_urls[index].clone(),
            cdk_axum::create_federation_test_router(state.clone()),
        );
    }

    Ok((
        MultiMemberAlephBftLiveSession {
            states,
            dbs,
            seeds,
            transport,
            federation_api_urls,
            public_config,
            private_configs,
            sync_config,
            _handles: handles,
        },
        make_payment_calls,
    ))
}

pub(super) async fn assert_multi_member_journal_and_state_converged(
    session: &MultiMemberAlephBftLiveSession,
    expected_operation_ids: &[FederationOperationId],
) {
    let expected_entries = session.states[0]
        .mint
        .localstore()
        .get_federation_journal_entries(FederationIndexRange::ALL)
        .await
        .expect("expected converged journal");
    assert_eq!(
        expected_entries
            .iter()
            .map(|entry| entry.operation_id)
            .collect::<Vec<_>>(),
        expected_operation_ids
    );
    let expected_projection = journal_convergence_projection(&expected_entries);
    let expected_digest = materialized_state_digest(&session.states[0], &expected_entries)
        .await
        .expect("expected converged materialized-state digest");
    for state in &session.states {
        let entries = state
            .mint
            .localstore()
            .get_federation_journal_entries(FederationIndexRange::ALL)
            .await
            .expect("converged journal");
        assert_eq!(
            journal_convergence_projection(&entries),
            expected_projection
        );
        assert_eq!(
            materialized_state_digest(state, &entries)
                .await
                .expect("converged materialized-state digest"),
            expected_digest
        );
    }
}

pub(super) async fn run_five_member_restart_case(restarted_indexes: &[usize]) {
    let pump_config = CdkAlephBftNetworkPumpConfig {
        session_id: 0,
        max_messages_per_tick: 256,
        max_peer_deliveries_per_message: 256,
    };
    let live_options = fast_aleph_bft_live_session_options(pump_config, 500);
    let mut session = start_five_member_aleph_bft_live_session(live_options.clone())
        .await
        .expect("five-member restart session");

    let first_quote_id = QuoteId::new();
    let first_envelope = mint_quote_envelope(&session.states[0], &first_quote_id);
    let first_operation_id = first_envelope.operation_id().expect("first operation id");
    session.states[0]
        .submit_federation_envelope_to_consensus(first_envelope)
        .await
        .expect("operation before restart");
    for state in &session.states {
        wait_for_applied_operation(state, first_operation_id).await;
    }
    for &index in restarted_indexes {
        wait_for_aleph_bft_backup_bytes(&session.states[index], 0).await;
        *session.states[index]
            .federation
            .aleph_bft_network_inbound
            .write()
            .await = None;
        *session.states[index]
            .federation
            .aleph_bft_live_session
            .write()
            .await = None;
        session
            .transport
            .remove(&session.federation_api_urls[index]);
    }
    for &index in restarted_indexes.iter().rev() {
        drop(session._handles.remove(index));
    }

    for &index in restarted_indexes {
        let mut state = federation_route_state_for_private_with_db_and_aleph_bft(
            session.public_config.clone(),
            session.private_configs[index].clone(),
            Arc::clone(&session.dbs[index]),
            &session.seeds[index],
        )
        .await;
        replay_aleph_bft_runtime_after_test_process_restart(&mut state).await;
        let handle = start_federation_aleph_bft_live_session_with_options_and_transport(
            &state,
            session.sync_config,
            live_options.clone(),
            session.transport.clone(),
        )
        .await
        .expect("restart live member")
        .expect("restarted live member handle");
        session.transport.insert(
            session.federation_api_urls[index].clone(),
            cdk_axum::create_federation_test_router(state.clone()),
        );
        session.states[index] = state;
        session._handles.push(handle);
    }

    let second_quote_id = QuoteId::new();
    let second_envelope = mint_quote_envelope(&session.states[0], &second_quote_id);
    let second_operation_id = second_envelope
        .operation_id()
        .expect("post-restart operation id");
    session.states[0]
        .submit_federation_envelope_to_consensus(second_envelope)
        .await
        .expect("operation after restart");
    for state in &session.states {
        wait_for_applied_operation(state, second_operation_id).await;
    }
    assert_multi_member_journal_and_state_converged(
        &session,
        &[first_operation_id, second_operation_id],
    )
    .await;
}

pub(super) async fn sync_and_certify_partitioned_member(
    session: &MultiMemberAlephBftLiveSession,
    partitioned_index: usize,
    recovery_live_options: FederationAlephBftLiveSessionOptions,
) {
    let state = &session.states[partitioned_index];
    let public_config = &session.public_config;
    let clients = session
        .private_configs
        .iter()
        .cloned()
        .map(|private_config| {
            FederationRestPeerClient::new_with_config(
                session.transport.clone(),
                public_config,
                private_config,
                session.sync_config,
            )
            .expect("partition recovery peer-sync client")
        })
        .collect::<Vec<_>>();
    let peer_sets = session
        .private_configs
        .iter()
        .map(|private_config| {
            public_config
                .members
                .values()
                .filter(|member| member.member_id != private_config.member_id)
                .cloned()
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    let required_remote_quorum =
        usize::from(public_config.threshold_params.consensus_threshold) - 1;
    let catch_up_deadline = time::Instant::now() + Duration::from_secs(90);
    let mut maximum_synced = 0;
    let mut restarted_with_fast_test_options = false;
    loop {
        for index in 0..session.states.len() {
            let synced = run_federation_peer_sync_round(
                &session.states[index],
                &clients[index],
                &peer_sets[index],
            )
            .await;
            if index == partitioned_index {
                maximum_synced = maximum_synced.max(synced);
            }
        }
        if !restarted_with_fast_test_options
            && state.federation.live_session_active().await
            && matches!(
                state.federation_sync_status().await,
                Some(cdk_federation::FederationSyncStatus::CatchingUp { .. })
            )
        {
            let local_status = local_peer_status(state)
                .await
                .expect("partition recovery local status");
            let mut peer_statuses = Vec::new();
            for peer in &peer_sets[partitioned_index] {
                peer_statuses.push(
                    clients[partitioned_index]
                        .peer_status(peer)
                        .await
                        .expect("partition recovery peer status"),
                );
            }
            let target_session = sync_loop::quorum_compatible_session(
                &local_status,
                &peer_statuses,
                usize::from(public_config.threshold_params.consensus_threshold),
            )
            .expect("partition recovery quorum-compatible session");
            let replay_target = sync_loop::quorum_supported_replay_target(
                &local_status,
                &peer_statuses,
                target_session,
                usize::from(public_config.threshold_params.consensus_threshold),
            );
            stop_current_federation_aleph_bft_session_for_catch_up(state).await;
            start_federation_aleph_bft_live_session_with_options_and_transport(
                state,
                session.sync_config,
                recovery_live_options
                    .clone()
                    .with_replay_target_next_unit_index_by_member(replay_target),
                session.transport.clone(),
            )
            .await
            .expect("restart partition recovery with fast local test options")
            .expect("partition recovery fast live session");
            restarted_with_fast_test_options = true;
        }
        match state.ensure_federation_ready_for_authoritative_read().await {
            Ok(()) => {
                assert!(
                    maximum_synced >= required_remote_quorum,
                    "catch-up certification must reach a remote BFT quorum"
                );
                return;
            }
            Err(_) if time::Instant::now() < catch_up_deadline => {
                time::sleep(Duration::from_millis(20)).await;
            }
            Err(err) => {
                let local_status = local_peer_status(state)
                    .await
                    .expect("partition recovery timeout status");
                let trusted_checkpoint = state
                    .mint
                    .localstore()
                    .get_federation_checkpoint_quorum(FederationCheckpointSelector::Trusted)
                    .await
                    .expect("partition recovery timeout checkpoint")
                    .map(|quorum| quorum.checkpoint.id().expect("trusted checkpoint id"));
                panic!(
                    "partitioned member did not become ready after ordered recovery; maximum synced peers: {maximum_synced}; required remote quorum: {required_remote_quorum}; readiness error: {err}; local_status={local_status:?}; live_session_active={}; replay_ready={}; trusted_checkpoint={trusted_checkpoint:?}",
                    state.federation.live_session_active().await,
                    state.federation.live_session_replay_ready().await,
                )
            }
        }
    }
}
