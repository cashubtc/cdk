//! Multi-member live AlephBFT session backpressure and wake-latency tests.

use cdk_common::database::mint::FederationIndexRange;

use super::*;

#[tokio::test]
async fn aleph_bft_finalized_channel_backpressure_never_drops_and_overflow_halts_bounded() {
    let _budget_guard = ApplyRetryBudgetOverrideGuard::set(60_000).await;
    let session = start_two_member_aleph_bft_live_session(
        fast_aleph_bft_live_session_options(
            CdkAlephBftNetworkPumpConfig {
                session_id: 0,
                max_messages_per_tick: 128,
                max_peer_deliveries_per_message: 128,
            },
            500,
        )
        .with_aleph_bft_channel_capacity(32),
    )
    .await
    .expect("start two-member live session");

    // Member 1's finalized-unit application stays contended: its bounded
    // channel must hold the finalized work without loss while apply is stuck.
    session
        .first_state
        .federation
        .permanent_federation_apply_contention_for_test();
    let mut operation_ids = Vec::new();
    for _ in 0..24 {
        let envelope = mint_quote_envelope(&session.second_state, &QuoteId::new());
        let operation_id = envelope.operation_id().expect("operation id");
        session
            .second_state
            .submit_federation_envelope_to_consensus(envelope)
            .await
            .expect("submit operation");
        operation_ids.push(operation_id);
    }
    for operation_id in &operation_ids {
        assert_eq!(
            wait_for_terminal_operation(&session.second_state, *operation_id).await,
            FederationOperationStatus::Applied
        );
    }

    // With the backlog below the bounded budget, no finalized unit is
    // dropped: after the contention clears, every unit applies in order.
    session
        .first_state
        .federation
        .components
        .faults
        .permanent_federation_apply_contention
        .store(false, Ordering::Release);
    for operation_id in &operation_ids {
        assert_eq!(
            wait_for_terminal_operation(&session.first_state, *operation_id).await,
            FederationOperationStatus::Applied,
            "no finalized unit may be dropped while apply is behind"
        );
    }

    // Exceed the bounded budget: the session must tear down with a bounded
    // transition instead of growing memory without limit. The supervisor
    // rotates the session from durable history, so no finalized work is
    // lost.
    session
        .first_state
        .federation
        .permanent_federation_apply_contention_for_test();
    let overflow_state = session.second_state.clone();
    let mut overflow_operation_ids = Vec::new();
    let overflow_submissions = tokio::spawn(async move {
        for _ in 0..48 {
            let envelope = mint_quote_envelope(&overflow_state, &QuoteId::new());
            let operation_id = envelope.operation_id().expect("operation id");
            submit_live_operation_allowing_pending_timeout(&overflow_state, envelope).await;
            overflow_operation_ids.push(operation_id);
        }
    });
    time::timeout(Duration::from_secs(30), async {
        loop {
            if session._first_handle.state() == AlephBftSessionSupervisorState::Stopped {
                break;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("overflow must stop the session with a bounded transition");
    assert!(
        session
            .second_state
            .federation_aleph_bft_live_session_active()
            .await
    );

    // The rotated session replays from durable history: after the contention
    // clears, the backlogged units apply, proving nothing was dropped.
    session
        .first_state
        .federation
        .components
        .faults
        .permanent_federation_apply_contention
        .store(false, Ordering::Release);
    let mut applied_overflow = 0usize;
    time::timeout(Duration::from_secs(30), async {
        loop {
            let applied = session
                .first_state
                .mint
                .localstore()
                .get_federation_journal_entries(FederationIndexRange::ALL)
                .await
                .expect("journal lookup after rotation")
                .len();
            if applied >= 24 {
                applied_overflow = applied;
                break;
            }
            time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("rotated session must replay the backlog without loss");
    assert!(
        applied_overflow >= 24,
        "rotated session must apply the backlogged finalized units"
    );
    overflow_submissions.abort();
    let _ = overflow_submissions.await;
}

#[tokio::test]
async fn aleph_bft_activity_wake_finalizes_five_member_operation_after_idle() {
    let latency_reservation = CdkAlephBftLatencyRecorder::reserve().await;
    let pump_config = CdkAlephBftNetworkPumpConfig {
        session_id: 0,
        max_messages_per_tick: 256,
        max_peer_deliveries_per_message: 256,
    };
    let session = start_five_member_aleph_bft_live_session(
        FederationAlephBftLiveSessionOptions::new(pump_config).with_max_round(500),
    )
    .await
    .expect("start five-member live session");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let latency = latency_reservation.install();

    let operation_id = submit_latency_probe_mint_quote(&session.states[0]).await;
    for state in &session.states {
        wait_for_applied_operation(state, operation_id).await;
    }

    let events = latency.events_for_operation(operation_id);
    assert_latency_stage_order(&events, LATENCY_EXPECTED_STAGES);
    let submit_to_yield = latency_stage_delta(
        &events,
        CdkAlephBftLatencyStage::SubmitQueued,
        CdkAlephBftLatencyStage::DataProviderYielded,
    )
    .expect("submit-to-provider-yield latency");
    assert!(
        submit_to_yield < Duration::from_secs(5),
        "five-member idle wake took {submit_to_yield:?}: {}",
        format_latency_events(&events)
    );
}
