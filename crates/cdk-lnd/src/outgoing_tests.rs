//! Exercise outgoing payment dispatch, monitoring, and MPP flows against the mock LND server.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cdk_common::bitcoin::hashes::sha256;
use cdk_common::bitcoin::secp256k1::{Secp256k1, SecretKey};
use cdk_common::database::{self, KVStore, KVStoreDatabase, KVStoreTransaction, MintDatabase};
use cdk_common::lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
use cdk_common::nuts::{MeltOptions, Mpp};
use cdk_common::payment::{Bolt11OutgoingPaymentOptions, MintPayment};
use cdk_common::QuoteId;
use futures::{Stream, StreamExt};
use tokio::sync::Notify;

use super::grpc_tests::*;
use super::incoming::LAST_SETTLE_INDEX_KV_KEY;
use super::*;
use crate::lnrpc::payment::PaymentStatus;

fn test_invoice_with_amount(amount_msat: u64, hash_byte: u8) -> Bolt11Invoice {
    let key = SecretKey::from_slice(&[1; 32]).unwrap();
    InvoiceBuilder::new(Currency::Regtest)
        .description("hold test".to_owned())
        .payment_hash(sha256::Hash::from_byte_array([hash_byte; 32]))
        .payment_secret(PaymentSecret([43; 32]))
        .amount_milli_satoshis(amount_msat)
        .duration_since_epoch(Duration::from_secs(unix_time()))
        .expiry_time(Duration::from_secs(3600))
        .min_final_cltv_expiry_delta(144)
        .build_signed(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &key))
        .unwrap()
}

fn options_with_hash(quote_id: QuoteId, hash_byte: u8) -> OutgoingPaymentOptions {
    OutgoingPaymentOptions::Bolt11(Box::new(Bolt11OutgoingPaymentOptions {
        bolt11: test_invoice_with_amount(10_000, hash_byte),
        max_fee_amount: None,
        timeout_secs: None,
        melt_options: None,
        quote_id,
    }))
}

fn options(quote_id: QuoteId) -> OutgoingPaymentOptions {
    options_with_hash(quote_id, 42)
}

fn sample_route(total_amt_msat: i64) -> lnrpc::Route {
    lnrpc::Route {
        total_amt_msat,
        hops: vec![lnrpc::Hop::default()],
        ..Default::default()
    }
}

fn mpp_options(quote_id: QuoteId, total_msat: u64, partial_msat: u64) -> OutgoingPaymentOptions {
    OutgoingPaymentOptions::Bolt11(Box::new(Bolt11OutgoingPaymentOptions {
        bolt11: test_invoice_with_amount(total_msat, 44),
        max_fee_amount: Some(Amount::new(10_000, CurrencyUnit::Msat)),
        timeout_secs: None,
        melt_options: Some(MeltOptions::Mpp {
            mpp: Mpp {
                amount: partial_msat.into(),
            },
        }),
        quote_id,
    }))
}

fn payment_record(status: PaymentStatus, index: u64, preimage: &str) -> lnrpc::Payment {
    lnrpc::Payment {
        status: status as i32,
        value_msat: if status == PaymentStatus::Succeeded {
            10_000
        } else {
            0
        },
        fee_msat: if status == PaymentStatus::Succeeded {
            200
        } else {
            0
        },
        payment_preimage: preimage.to_string(),
        payment_index: index,
        creation_time_ns: (index * 1_000) as i64,
        ..Default::default()
    }
}

fn mpp_settled_payment(route: lnrpc::Route, preimage: &str, index: u64) -> lnrpc::Payment {
    lnrpc::Payment {
        status: PaymentStatus::Succeeded as i32,
        value_msat: 100_000,
        fee_msat: 250,
        payment_preimage: preimage.to_string(),
        payment_index: index,
        creation_time_ns: (index * 1_000) as i64,
        htlcs: vec![lnrpc::HtlcAttempt {
            status: lnrpc::htlc_attempt::HtlcStatus::Succeeded as i32,
            route: Some(route),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn immediate_payment_override(payment: lnrpc::Payment) -> TrackBehavior {
    let gate = Arc::new(Notify::new());
    gate.notify_one();
    TrackBehavior::DelayedPayment(Box::new(payment), gate)
}

async fn push_not_found_overrides(state: &MockLnd, count: usize) {
    let mut overrides = state.track_overrides.lock().await;
    for _ in 0..count {
        overrides.push_back(TrackBehavior::HeadersThenTrailer(tonic::Code::NotFound));
    }
}

async fn push_query_route(state: &MockLnd, route: lnrpc::Route) {
    state
        .query_routes_responses
        .lock()
        .await
        .push_back(lnrpc::QueryRoutesResponse {
            routes: vec![route],
            ..Default::default()
        });
}

async fn push_send_to_route(
    state: &MockLnd,
    resp: Result<lnrpc::HtlcAttempt, tonic::Code>,
    updated_payment: Option<lnrpc::Payment>,
) {
    state
        .send_to_route_responses
        .lock()
        .await
        .push_back((resp, updated_payment));
}

async fn expect_payment_successful(
    events: &mut Pin<Box<dyn Stream<Item = Event> + Send>>,
    expected_quote_id: &QuoteId,
) -> MakePaymentResponse {
    match next_event(events).await {
        Event::PaymentSuccessful { quote_id, details } => {
            assert_eq!(&quote_id, expected_quote_id);
            details
        }
        other => panic!("expected PaymentSuccessful({expected_quote_id}), got {other:?}"),
    }
}

async fn expect_payment_failed(
    events: &mut Pin<Box<dyn Stream<Item = Event> + Send>>,
    expected_quote_id: &QuoteId,
) {
    match next_event(events).await {
        Event::PaymentFailed { quote_id, .. } => assert_eq!(&quote_id, expected_quote_id),
        other => panic!("expected PaymentFailed({expected_quote_id}), got {other:?}"),
    }
}

async fn wait_for_send(state: &MockLnd) {
    wait_until("SendPaymentV2 should be invoked", || async {
        state.sends.load(Ordering::SeqCst) > 0
    })
    .await;
}

struct TempSqlitePath(PathBuf);

impl TempSqlitePath {
    fn new(prefix: &str) -> Self {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Self(std::env::temp_dir().join(format!("{prefix}-{}-{unique}.sqlite", std::process::id())))
    }
}

impl Drop for TempSqlitePath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(self.0.with_extension("sqlite-shm"));
    }
}

/// KV store whose reads and transactions stall indefinitely, used to verify
/// end-to-end deadlines on `check_outgoing_payment` and zero-KV hot paths.
struct StalledKvStore;

#[async_trait::async_trait]
impl KVStoreDatabase for StalledKvStore {
    type Err = database::Error;

    async fn kv_read(
        &self,
        _primary_namespace: &str,
        _secondary_namespace: &str,
        _key: &str,
    ) -> Result<Option<Vec<u8>>, Self::Err> {
        futures::future::pending().await
    }

    async fn kv_list(
        &self,
        _primary_namespace: &str,
        _secondary_namespace: &str,
    ) -> Result<Vec<String>, Self::Err> {
        futures::future::pending().await
    }
}

#[async_trait::async_trait]
impl KVStore for StalledKvStore {
    async fn begin_transaction(
        &self,
    ) -> Result<Box<dyn KVStoreTransaction<Self::Err> + Send + Sync>, database::Error> {
        futures::future::pending().await
    }
}

async fn assert_times_out_at_rpc_timeout<T, E, F>(fut: F) -> E
where
    F: std::future::Future<Output = Result<T, E>>,
{
    tokio::pin!(fut);
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut fut)
        .await
        .is_err());
    tokio::time::pause();
    tokio::time::advance(crate::RPC_TIMEOUT).await;
    let err = match fut.await {
        Ok(_) => panic!("future should have timed out at RPC_TIMEOUT"),
        Err(err) => err,
    };
    tokio::time::resume();
    err
}

async fn dispatch_ambiguous(backend: &Lnd, state: &MockLnd, quote_id: QuoteId) {
    let sends_before = state.sends.load(Ordering::SeqCst);
    state.silent_send.store(true, Ordering::SeqCst);
    state.send_leaves_missing.store(true, Ordering::SeqCst);

    let dispatch = tokio::spawn({
        let backend = backend.clone();
        async move {
            backend
                .make_payment(&CurrencyUnit::Sat, options(quote_id))
                .await
        }
    });
    wait_until("SendPaymentV2 should be invoked", || async {
        state.sends.load(Ordering::SeqCst) > sends_before
    })
    .await;

    tokio::time::pause();
    tokio::time::advance(crate::RPC_TIMEOUT).await;
    assert!(dispatch.await.unwrap().is_err());
    tokio::time::resume();
    state.silent_send.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn fast_payment_terminal_outcomes_return_without_background_tracking() {
    for (lnd_status, expected_state, expected_proof, expected_spent) in [
        (
            PaymentStatus::Succeeded,
            MeltQuoteState::Paid,
            Some("preimage"),
            // 10_501 msat rounds up to 11 sat.
            Amount::new(11, CurrencyUnit::Sat),
        ),
        (
            PaymentStatus::Failed,
            MeltQuoteState::Failed,
            None,
            Amount::new(0, CurrencyUnit::Sat),
        ),
    ] {
        let (backend, state, _server) = fixture_with_wait(Duration::from_secs(3)).await;
        let quote_id = QuoteId::new();
        let dispatch = tokio::spawn({
            let backend = backend.clone();
            async move {
                backend
                    .make_payment(&CurrencyUnit::Sat, options(quote_id))
                    .await
            }
        });

        wait_for_send(&state).await;

        // Settle or fail promptly within the bounded dispatch wait window.
        tokio::time::sleep(Duration::from_millis(20)).await;
        state.set_status(lnd_status);

        let response = dispatch.await.unwrap().unwrap();
        assert_eq!(response.status, expected_state);
        assert_eq!(response.payment_proof.as_deref(), expected_proof);
        assert_eq!(response.total_spent, expected_spent);
        // Synchronous terminal result must not remain in background tracking.
        assert_eq!(backend.outgoing_monitor.tracked_count().await, 0);
        // Only the single pre-dispatch TrackPaymentV2 lookup should have happened.
        assert_eq!(state.tracks.lock().await.len(), 1);
    }
}

#[tokio::test]
async fn pending_dispatch_and_status_complete_through_event_stream() {
    let (backend, state, _server) = fixture().await;
    let mut events = backend.wait_payment_event().await.unwrap();
    assert!(backend.is_payment_event_stream_active());

    let quote_id = QuoteId::new();
    let response = tokio::time::timeout(
        Duration::from_secs(3),
        backend.make_payment(&CurrencyUnit::Sat, options(quote_id.clone())),
    )
    .await
    .expect("hold dispatch must return promptly")
    .unwrap();
    assert_eq!(response.status, MeltQuoteState::Pending);
    assert!(response.payment_proof.is_none());
    assert_eq!(response.total_spent, Amount::new(0, CurrencyUnit::Sat));

    state.set_status(PaymentStatus::InFlight);
    let checked = tokio::time::timeout(
        Duration::from_secs(3),
        backend.check_outgoing_payment(&response.payment_lookup_id),
    )
    .await
    .expect("hold status must return promptly")
    .unwrap();
    assert_eq!(checked.status, MeltQuoteState::Pending);
    assert!(checked.payment_proof.is_none());

    state.set_status(PaymentStatus::Succeeded);
    let details = expect_payment_successful(&mut events, &quote_id).await;
    assert_eq!(details.status, MeltQuoteState::Paid);
    assert_eq!(details.payment_lookup_id, response.payment_lookup_id);
    assert_eq!(details.total_spent, Amount::new(10_501, CurrencyUnit::Msat));
    assert_eq!(details.payment_proof.as_deref(), Some("preimage"));
    assert_eq!(state.sends.load(Ordering::SeqCst), 1);

    backend.cancel_payment_event_stream();
    assert!(!backend.is_payment_event_stream_active());
    assert!(events.next().await.is_none());
}

#[tokio::test]
async fn pending_failure_is_reported_and_status_is_terminal() {
    let (backend, state, _server) = fixture().await;
    let mut events = backend.wait_payment_event().await.unwrap();
    let quote_id = QuoteId::new();
    let response = backend
        .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
        .await
        .unwrap();
    assert_eq!(response.status, MeltQuoteState::Pending);

    state.set_status(PaymentStatus::Failed);
    expect_payment_failed(&mut events, &quote_id).await;

    let checked = backend
        .check_outgoing_payment(&response.payment_lookup_id)
        .await
        .unwrap();
    assert_eq!(checked.status, MeltQuoteState::Failed);
    assert_eq!(checked.total_spent.value(), 0);
    assert!(checked.payment_proof.is_none());
}

#[tokio::test]
async fn pre_dispatch_pending_registers_for_background_events() {
    let (backend, state, _server) = fixture().await;
    state.set_status(PaymentStatus::InFlight);
    let mut events = backend.wait_payment_event().await.unwrap();
    let quote_id = QuoteId::new();

    let response = backend
        .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
        .await
        .unwrap();
    assert_eq!(response.status, MeltQuoteState::Pending);
    assert_eq!(state.sends.load(Ordering::SeqCst), 0);

    state.set_status(PaymentStatus::Succeeded);
    expect_payment_successful(&mut events, &quote_id).await;
}

#[tokio::test]
async fn subscription_reconnect_replays_retained_terminal_event_when_lnd_unavailable() {
    let (backend, state, _server) = fixture().await;
    let quote_id = QuoteId::new();
    backend
        .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
        .await
        .unwrap();
    state.set_status(PaymentStatus::Succeeded);

    let mut events = backend.wait_payment_event().await.unwrap();
    expect_payment_successful(&mut events, &quote_id).await;
    drop(events); // Disconnect before the consumer acknowledges delivery.
    assert!(!backend.is_payment_event_stream_active());

    // Make LND's TrackPaymentV2 completely unavailable to prove reconnect
    // replays the retained terminal event directly without re-querying LND.
    state.track_always_unavailable.store(true, Ordering::SeqCst);
    let tracks_before = state.tracks.lock().await.len();

    let mut events = backend.wait_payment_event().await.unwrap();
    expect_payment_successful(&mut events, &quote_id).await;
    assert_eq!(state.tracks.lock().await.len(), tracks_before);

    // Polling again acknowledges delivery and drops the retained event.
    assert_no_event(
        &mut events,
        Duration::from_millis(100),
        "no duplicate event after replay",
    )
    .await;
    drop(events);

    let mut events = backend.wait_payment_event().await.unwrap();
    assert_no_event(
        &mut events,
        Duration::from_millis(100),
        "acknowledged event must not replay on reconnect",
    )
    .await;
    assert_eq!(state.sends.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn transport_failure_reconnects_without_failing_or_resending_payment() {
    let (backend, state, _server) = fixture().await;
    let mut events = backend.wait_payment_event().await.unwrap();
    let quote_id = QuoteId::new();
    backend
        .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
        .await
        .unwrap();

    wait_until("background watcher attached", || async {
        state.tracks.lock().await.len() >= 2
    })
    .await;

    state.payment.send_replace(None); // Break the active gRPC stream.
    assert_no_event(
        &mut events,
        Duration::from_millis(100),
        "transport drop must not emit failure",
    )
    .await;

    state.set_status(PaymentStatus::Succeeded);
    expect_payment_successful(&mut events, &quote_id).await;
    assert!(state.tracks.lock().await.len() >= 3);
    assert_eq!(state.sends.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unknown_and_timed_out_lookups_never_report_failure() {
    let (backend, state, _server) = fixture().await;
    let id = PaymentIdentifier::PaymentHash([1; 32]);
    assert_eq!(
        backend.check_outgoing_payment(&id).await.unwrap().status,
        MeltQuoteState::Unknown
    );

    state.set_status(PaymentStatus::InFlight);
    state.silent.store(true, Ordering::SeqCst);
    let _ = assert_times_out_at_rpc_timeout(backend.check_outgoing_payment(&id)).await;
}

#[tokio::test]
async fn retry_does_not_emit_previous_failure_while_dispatching() {
    let (backend, state, _server) = fixture().await;
    state.set_payment(payment_record(PaymentStatus::Failed, 1, ""));
    let gate = state.send_gate.acquire().await.unwrap();
    let quote_id = QuoteId::new();
    let dispatch = tokio::spawn({
        let backend = backend.clone();
        let quote_id = quote_id.clone();
        async move {
            backend
                .make_payment(&CurrencyUnit::Sat, options(quote_id))
                .await
        }
    });

    wait_for_send(&state).await;

    // Start the watcher while LND still exposes the previous failed attempt.
    let mut events = backend.wait_payment_event().await.unwrap();
    assert_no_event(
        &mut events,
        Duration::from_millis(100),
        "watcher must wait while dispatch is in flight",
    )
    .await;
    drop(gate);
    assert_eq!(
        dispatch.await.unwrap().unwrap().status,
        MeltQuoteState::Pending
    );

    state.set_payment(payment_record(PaymentStatus::Succeeded, 2, "preimage"));
    expect_payment_successful(&mut events, &quote_id).await;
}

#[tokio::test]
async fn ambiguous_retry_barrier_ignores_stale_and_accepts_newer_attempts() {
    let (backend, state, _server) = fixture().await;
    let payment_lookup_id = PaymentIdentifier::PaymentHash([42; 32]);

    // Prior failed attempt (index 1) followed by an ambiguous retry.
    state.set_payment(payment_record(PaymentStatus::Failed, 1, ""));
    let quote_id = QuoteId::new();
    dispatch_ambiguous(&backend, &state, quote_id.clone()).await;

    // Stale index 1 is ignored on status lookup.
    assert_eq!(
        backend
            .check_outgoing_payment(&payment_lookup_id)
            .await
            .unwrap()
            .status,
        MeltQuoteState::Unknown
    );

    // Start a delayed status snapshot returning stale index 1 BEFORE opening
    // the event stream so `delayed_check` deterministically claims the override.
    let release_old_snapshot = Arc::new(Notify::new());
    state
        .track_overrides
        .lock()
        .await
        .push_back(TrackBehavior::DelayedPayment(
            Box::new(payment_record(PaymentStatus::Failed, 1, "")),
            Arc::clone(&release_old_snapshot),
        ));
    let tracks_before = state.tracks.lock().await.len();
    let delayed_check = tokio::spawn({
        let backend = backend.clone();
        let id = payment_lookup_id.clone();
        async move { backend.check_outgoing_payment(&id).await.unwrap() }
    });
    wait_until("delayed TrackPaymentV2 arrives", || async {
        state.tracks.lock().await.len() > tracks_before
    })
    .await;

    // Background watcher ignores stale index 1 (never emitting PaymentFailed)
    // and then emits PaymentSuccessful once strictly newer index 2 settles.
    let mut events = backend.wait_payment_event().await.unwrap();
    assert_no_event(
        &mut events,
        Duration::from_millis(60),
        "watcher must ignore stale index 1",
    )
    .await;
    state.set_payment(payment_record(
        PaymentStatus::Succeeded,
        2,
        "retry-preimage",
    ));
    let details = expect_payment_successful(&mut events, &quote_id).await;
    assert_eq!(details.payment_proof.as_deref(), Some("retry-preimage"));
    assert_eq!(state.sends.load(Ordering::SeqCst), 1);
    // Acknowledge quote_1's terminal event so it is not replayed on reconnect.
    ack_next(&mut events).await;
    assert_eq!(
        backend
            .check_outgoing_payment(&payment_lookup_id)
            .await
            .unwrap()
            .status,
        MeltQuoteState::Paid
    );

    // Releasing the delayed stale snapshot after settlement MUST still report Unknown.
    release_old_snapshot.notify_one();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), delayed_check)
            .await
            .unwrap()
            .unwrap()
            .status,
        MeltQuoteState::Unknown
    );

    // Strictly newer failed attempt (index 3 > barrier 1) is accepted as terminal.
    drop(events);
    let quote_2 = QuoteId::new();
    state.set_payment(payment_record(PaymentStatus::Failed, 1, ""));
    dispatch_ambiguous(&backend, &state, quote_2.clone()).await;
    state.set_payment(payment_record(PaymentStatus::Failed, 3, ""));
    let mut events = backend.wait_payment_event().await.unwrap();
    expect_payment_failed(&mut events, &quote_2).await;
    assert_eq!(
        backend
            .check_outgoing_payment(&payment_lookup_id)
            .await
            .unwrap()
            .status,
        MeltQuoteState::Failed
    );
}

#[tokio::test]
async fn ambiguous_not_found_handles_mid_stream_trailers_resets_on_transient_and_persists_across_reconnect(
) {
    let (backend, state, _server) = fixture().await;
    state.silent.store(true, Ordering::SeqCst);
    dispatch_ambiguous(&backend, &state, QuoteId::new()).await;

    push_not_found_overrides(&state, 3).await;
    state
        .track_overrides
        .lock()
        .await
        .push_back(TrackBehavior::TrailersOnly(tonic::Code::Unavailable));
    push_not_found_overrides(&state, 5).await;
    state.set_status(PaymentStatus::InFlight);

    let events = backend.wait_payment_event().await.unwrap();
    wait_until(
        "scripted mid-stream NotFound and Unavailable responses",
        || async { state.tracks.lock().await.len() >= 11 },
    )
    .await;
    assert_eq!(backend.outgoing_monitor.tracked_count().await, 1);

    // Reattach: consecutive counter (5) must persist so 1 more NotFound abandons.
    drop(events);
    push_not_found_overrides(&state, 1).await;

    let mut events = backend.wait_payment_event().await.unwrap();
    wait_until(
        "6th consecutive NotFound after reconnect should stop watcher",
        || async { backend.outgoing_monitor.tracked_count().await == 0 },
    )
    .await;
    assert_no_event(
        &mut events,
        Duration::from_millis(100),
        "abandoning ambiguous watcher must not emit failure",
    )
    .await;
}

#[tokio::test]
async fn mpp_non_paid_responses_report_zero_total_spent() {
    let (backend, state, _server) = fixture().await;
    let route = sample_route(30_250);

    for (htlc_status, expected_state) in [
        (
            lnrpc::htlc_attempt::HtlcStatus::InFlight,
            MeltQuoteState::Pending,
        ),
        (
            lnrpc::htlc_attempt::HtlcStatus::Failed,
            MeltQuoteState::Unpaid,
        ),
    ] {
        push_query_route(&state, route.clone()).await;
        push_send_to_route(
            &state,
            Ok(lnrpc::HtlcAttempt {
                status: htlc_status as i32,
                route: Some(route.clone()),
                ..Default::default()
            }),
            None,
        )
        .await;

        let resp = backend
            .make_payment(
                &CurrencyUnit::Sat,
                mpp_options(QuoteId::new(), 100_000, 30_000),
            )
            .await
            .unwrap();
        assert_eq!(resp.status, expected_state);
        assert_eq!(resp.total_spent, Amount::new(0, CurrencyUnit::Sat));
        assert!(resp.payment_proof.is_none());
    }
}

#[tokio::test]
async fn mpp_background_settlement_reports_settled_local_htlc_spend() {
    let (backend, state, _server) = fixture().await;
    let mut events = backend.wait_payment_event().await.unwrap();
    let quote_id = QuoteId::new();

    let route = sample_route(30_250);
    push_query_route(&state, route.clone()).await;
    push_send_to_route(
        &state,
        Ok(lnrpc::HtlcAttempt {
            status: lnrpc::htlc_attempt::HtlcStatus::InFlight as i32,
            route: Some(route.clone()),
            ..Default::default()
        }),
        None,
    )
    .await;

    let response = backend
        .make_payment(
            &CurrencyUnit::Sat,
            mpp_options(quote_id.clone(), 100_000, 30_000),
        )
        .await
        .unwrap();
    assert_eq!(response.status, MeltQuoteState::Pending);
    assert_eq!(response.total_spent, Amount::new(0, CurrencyUnit::Sat));

    // When the externally coordinated MPP invoice settles, LND reports the
    // full invoice amount in `value_msat` (100_000 msat), while this node's
    // settled local HTLC route reflects its actual shard + fee (30_250 msat).
    state.set_payment(lnrpc::Payment {
        status: PaymentStatus::Succeeded as i32,
        value_msat: 100_000,
        fee_msat: 250,
        payment_preimage: "mpp-preimage".to_string(),
        htlcs: vec![
            lnrpc::HtlcAttempt {
                status: lnrpc::htlc_attempt::HtlcStatus::Failed as i32,
                route: Some(lnrpc::Route {
                    total_amt_msat: 30_900,
                    ..Default::default()
                }),
                ..Default::default()
            },
            lnrpc::HtlcAttempt {
                status: lnrpc::htlc_attempt::HtlcStatus::Succeeded as i32,
                route: Some(route),
                ..Default::default()
            },
        ],
        ..Default::default()
    });

    let details = expect_payment_successful(&mut events, &quote_id).await;
    assert_eq!(details.status, MeltQuoteState::Paid);
    assert_eq!(details.total_spent, Amount::new(30_250, CurrencyUnit::Msat));
    assert_eq!(details.payment_proof.as_deref(), Some("mpp-preimage"));
}

#[tokio::test]
async fn cancel_immediately_stops_unpolled_stream_and_allows_resubscribe() {
    let (backend, state, _server) = fixture().await;
    let quote_id = QuoteId::new();
    backend
        .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
        .await
        .unwrap();

    // Hold stream 1 without polling it after cancellation.
    let mut unpolled_stream = backend.wait_payment_event().await.unwrap();
    assert!(backend.is_payment_event_stream_active());

    wait_until("watcher should attach while stream is active", || async {
        backend.outgoing_monitor.active_watcher_count().await >= 1
    })
    .await;

    // Cancel without polling or dropping `unpolled_stream`.
    backend.cancel_payment_event_stream();
    assert!(!backend.is_payment_event_stream_active());
    wait_until(
        "watchers should stop immediately on cancellation even while stream is unpolled",
        || async { backend.outgoing_monitor.active_watcher_count().await == 0 },
    )
    .await;

    // Keep `unpolled_stream` alive across resubscribe to ensure renewable token
    // allows a fresh subscription on the same Lnd instance.
    let mut events = backend.wait_payment_event().await.unwrap();
    assert!(backend.is_payment_event_stream_active());

    state.set_status(PaymentStatus::Succeeded);
    expect_payment_successful(&mut events, &quote_id).await;

    assert!(
        tokio::time::timeout(Duration::from_secs(2), unpolled_stream.next())
            .await
            .unwrap()
            .is_none()
    );
    drop(unpolled_stream);
    assert!(backend.is_payment_event_stream_active());
    drop(events);
    assert!(!backend.is_payment_event_stream_active());
}

#[tokio::test]
async fn idle_invoice_subscription_withholding_headers_does_not_block_outgoing_events() {
    let (backend, state, _server) = fixture().await;
    state.hold_invoice_headers.store(true, Ordering::SeqCst);

    // `wait_payment_event` must return immediately even when LND withholds
    // `SubscribeInvoices` HTTP/2 response headers on an idle node.
    let mut events = tokio::time::timeout(Duration::from_secs(2), backend.wait_payment_event())
        .await
        .expect("wait_payment_event must not block on idle SubscribeInvoices headers")
        .unwrap();

    let quote_id = QuoteId::new();
    let response = backend
        .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
        .await
        .unwrap();
    assert_eq!(response.status, MeltQuoteState::Pending);

    state.set_status(PaymentStatus::Succeeded);
    expect_payment_successful(&mut events, &quote_id).await;
    assert!(
        state.invoice_subscriptions.load(Ordering::SeqCst) >= 1,
        "incoming invoice subscription should still have been started in the background"
    );

    // Release headers cleanly on teardown.
    state.invoice_headers_gate.notify_waiters();
}

#[tokio::test]
async fn sqlite_incoming_kv_write_does_not_deadlock_outgoing_event_handler() {
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let armed = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let barrier_kv: DynKVStore = Arc::new(HookKvStore {
        inner: Arc::clone(&sqlite),
        hook: KvWriteHook::Barrier {
            key: None,
            armed: Arc::clone(&armed),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
    });

    let (backend, state, _server) = fixture_with_kv(barrier_kv).await;
    let mut events = backend.wait_payment_event().await.unwrap();
    wait_for_invoice_subscriber(&state).await;

    let quote_id = QuoteId::new();
    backend
        .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
        .await
        .unwrap();

    // Deliver a settled incoming invoice, then arm the KV write barrier so the
    // incoming task enters SQLite `BEGIN IMMEDIATE` when the consumer polls for
    // the outgoing event.
    let _ = state.invoices.send(settled_invoice(7, 7, 3, 5_000));
    expect_payment_received(&mut events, 7).await;

    armed.store(true, Ordering::SeqCst);
    state.set_status(PaymentStatus::Succeeded);
    expect_payment_successful(&mut events, &quote_id).await;
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .expect("incoming task should enter SQLite KV write transaction");

    // Acquire a competing SQLite write transaction WITHOUT polling `events`.
    let outgoing_db = Arc::clone(&sqlite);
    let outgoing_tx_task = tokio::spawn(async move {
        let tx = MintDatabase::begin_transaction(outgoing_db.as_ref())
            .await
            .expect("outgoing handler should acquire SQLite write transaction");
        tx.commit().await.expect("outgoing commit should succeed");
    });

    release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), outgoing_tx_task)
        .await
        .expect(
            "outgoing SQLite write transaction must not deadlock while combined stream is unpolled",
        )
        .unwrap();
    wait_until("settle_index 3 persisted", || async {
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY)
            .await
            .as_deref()
            == Some(b"3".as_slice())
    })
    .await;
}

#[tokio::test]
async fn concurrent_subscribers_receive_events_and_disconnect_independently() {
    let (backend, state, _server) = fixture().await;
    let mut events_a = backend.wait_payment_event().await.unwrap();
    let mut events_b = backend.wait_payment_event().await.unwrap();
    assert!(backend.is_payment_event_stream_active());

    let quote_1 = QuoteId::new();
    backend
        .make_payment(&CurrencyUnit::Sat, options(quote_1.clone()))
        .await
        .unwrap();

    wait_until("shared watcher attached", || async {
        backend.outgoing_monitor.active_watcher_count().await >= 1
    })
    .await;
    // Both subscribers share one watcher rather than displacing each other.
    assert_eq!(backend.outgoing_monitor.active_watcher_count().await, 1);

    state.set_status(PaymentStatus::Succeeded);
    expect_payment_successful(&mut events_a, &quote_1).await;
    expect_payment_successful(&mut events_b, &quote_1).await;

    // Dropping subscriber A must keep subscriber B active and uninterrupted.
    drop(events_a);
    assert!(backend.is_payment_event_stream_active());

    // Dispatch a second payment and verify subscriber B continues receiving
    // events without needing to reconnect.
    state.payment.send_replace(None);
    let quote_2 = QuoteId::new();
    backend
        .make_payment(&CurrencyUnit::Sat, options_with_hash(quote_2.clone(), 45))
        .await
        .unwrap();

    state.set_status(PaymentStatus::Succeeded);
    expect_payment_successful(&mut events_b, &quote_2).await;

    // Dropping the last subscriber clears active state and stops watchers.
    drop(events_b);
    assert!(!backend.is_payment_event_stream_active());
    wait_until("watchers stopped after last subscriber dropped", || async {
        backend.outgoing_monitor.active_watcher_count().await == 0
    })
    .await;
}

#[tokio::test]
async fn mpp_retry_after_route_failure_protects_ambiguous_dispatch_and_monitors_settlement() {
    let (backend, state, _server) = fixture().await;
    let quote_id = QuoteId::new();
    let payment_lookup_id = PaymentIdentifier::PaymentHash([44; 32]);

    let route = sample_route(30_250);

    // Route attempt 1 fails with retryable TEMPORARY_CHANNEL_FAILURE (code 15)
    // and LND records a FAILED payment attempt at payment_index 1.
    // Route attempt 2 fails ambiguously with Unavailable, leaving payment_index 1
    // exposed in LND until attempt 2 settles.
    push_query_route(&state, route.clone()).await;
    push_query_route(&state, route.clone()).await;
    push_send_to_route(
        &state,
        Ok(lnrpc::HtlcAttempt {
            status: lnrpc::htlc_attempt::HtlcStatus::Failed as i32,
            failure: Some(lnrpc::Failure {
                code: 15,
                ..Default::default()
            }),
            ..Default::default()
        }),
        Some(payment_record(PaymentStatus::Failed, 1, "")),
    )
    .await;
    push_send_to_route(&state, Err(tonic::Code::Unavailable), None).await;

    let err = backend
        .make_payment(
            &CurrencyUnit::Sat,
            mpp_options(quote_id.clone(), 100_000, 30_000),
        )
        .await
        .expect_err("ambiguous second SendToRouteV2 must return Err");
    assert!(!err.to_string().is_empty());

    // Status recheck MUST NOT inherit attempt 1's payment_index 1 FAILED record.
    let checked = backend
        .check_outgoing_payment(&payment_lookup_id)
        .await
        .unwrap();
    assert_eq!(checked.status, MeltQuoteState::Unknown);

    // Background watcher must be registered for the ambiguous MPP dispatch and
    // must ignore attempt 1's FAILED record until attempt 2 settles.
    let mut events = backend.wait_payment_event().await.unwrap();
    assert_no_event(
        &mut events,
        Duration::from_millis(120),
        "watcher must ignore stale MPP attempt 1 failure",
    )
    .await;

    state.set_payment(mpp_settled_payment(route, "mpp-retry-preimage", 2));

    let details = expect_payment_successful(&mut events, &quote_id).await;
    assert_eq!(details.total_spent, Amount::new(30_250, CurrencyUnit::Msat));
    assert_eq!(details.payment_proof.as_deref(), Some("mpp-retry-preimage"));
}

#[tokio::test]
async fn mpp_paid_response_without_route_returns_error_and_reconciles() {
    let (backend, state, _server) = fixture().await;
    let quote_id = QuoteId::new();
    let payment_lookup_id = PaymentIdentifier::PaymentHash([44; 32]);

    let route = sample_route(30_250);
    push_query_route(&state, route.clone()).await;
    // Malformed Succeeded response with route = None must NOT silently report
    // Paid with 0 spent.
    push_send_to_route(
        &state,
        Ok(lnrpc::HtlcAttempt {
            status: lnrpc::htlc_attempt::HtlcStatus::Succeeded as i32,
            preimage: b"preimage".to_vec(),
            route: None,
            ..Default::default()
        }),
        Some(mpp_settled_payment(route, "reconciled-preimage", 0)),
    )
    .await;

    assert!(backend
        .make_payment(
            &CurrencyUnit::Sat,
            mpp_options(quote_id.clone(), 100_000, 30_000),
        )
        .await
        .is_err());

    // Authoritative status lookup and background watcher reconcile real spend.
    let checked = backend
        .check_outgoing_payment(&payment_lookup_id)
        .await
        .unwrap();
    assert_eq!(checked.status, MeltQuoteState::Paid);
    assert_eq!(checked.total_spent, Amount::new(30_250, CurrencyUnit::Msat));

    let mut events = backend.wait_payment_event().await.unwrap();
    let details = expect_payment_successful(&mut events, &quote_id).await;
    assert_eq!(details.total_spent, Amount::new(30_250, CurrencyUnit::Msat));
    assert_eq!(
        details.payment_proof.as_deref(),
        Some("reconciled-preimage")
    );
}

#[tokio::test]
async fn overlapping_watcher_generations_preserve_newer_retry_failure_barrier() {
    let (backend, state, _server) = fixture().await;
    let payment_lookup_id = PaymentIdentifier::PaymentHash([42; 32]);
    let mut events = backend.wait_payment_event().await.unwrap();

    // Generation 1 starts and parks as Pending with an active background watcher.
    let quote_1 = QuoteId::new();
    let first = backend
        .make_payment(&CurrencyUnit::Sat, options(quote_1.clone()))
        .await
        .unwrap();
    assert_eq!(first.status, MeltQuoteState::Pending);
    wait_until("gen 1 watcher active", || async {
        backend.outgoing_monitor.active_watcher_count().await >= 1
    })
    .await;

    // Generation 2 persists monotonic barrier (1, 1_000) and transitions to Ambiguous.
    let quote_2 = QuoteId::new();
    outgoing::persist_stale_failure_barrier(
        &backend.kv_store,
        [42; 32],
        outgoing::PaymentFingerprint::for_test(1, 1_000),
    )
    .await
    .unwrap();
    let gen2_guard = backend
        .outgoing_monitor
        .register_dispatch(quote_2.clone(), [42; 32]);
    drop(gen2_guard);

    // Index 1 FAILED is suppressed for both status lookup and watchers.
    state.set_payment(payment_record(PaymentStatus::Failed, 1, ""));
    assert_eq!(
        backend
            .check_outgoing_payment(&payment_lookup_id)
            .await
            .unwrap()
            .status,
        MeltQuoteState::Unknown
    );
    assert_no_event(
        &mut events,
        Duration::from_millis(120),
        "stale index 1 failure must be suppressed for all watchers",
    )
    .await;

    // Once LND advances to index 2 Succeeded, generation 2 settles.
    state.set_payment(payment_record(PaymentStatus::Succeeded, 2, "gen2-preimage"));
    let mut seen = Vec::new();
    while seen.len() < 2 {
        if let Event::PaymentSuccessful { quote_id, .. } = next_event(&mut events).await {
            seen.push(quote_id);
        }
    }
    assert!(seen.contains(&quote_2));
}

#[tokio::test]
async fn persisted_stale_failure_barrier_survives_restart_across_lookup_paths() {
    let db = TempSqlitePath::new("cdk-lnd-restart-barrier");
    let hash = [42; 32];
    let payment_lookup_id = PaymentIdentifier::PaymentHash(hash);

    // 1. Persist barrier 5 on disk (and verify CAS never downgrades under concurrent writers).
    {
        let sqlite_1 = Arc::new(cdk_sqlite::MintSqliteDatabase::new(&db.0).await.unwrap());
        let kv_1: DynKVStore = Arc::clone(&sqlite_1) as _;
        let fp1 = outgoing::PaymentFingerprint::for_test(1, 1_000);
        let fp3 = outgoing::PaymentFingerprint::for_test(3, 3_000);
        let fp5 = outgoing::PaymentFingerprint::for_test(5, 5_000);
        outgoing::persist_stale_failure_barrier(&kv_1, hash, fp1)
            .await
            .unwrap();
        let (r3, r5) = tokio::join!(
            outgoing::persist_stale_failure_barrier(&kv_1, hash, fp3),
            outgoing::persist_stale_failure_barrier(&kv_1, hash, fp5),
        );
        r3.unwrap();
        r5.unwrap();
        outgoing::persist_stale_failure_barrier(&kv_1, hash, fp1)
            .await
            .unwrap();
        let stored = sqlite_1
            .kv_read(
                LND_KV_PRIMARY_NAMESPACE,
                "stale_failure_barriers",
                &hex::encode(hash),
            )
            .await
            .unwrap()
            .expect("barrier must remain persisted");
        assert_eq!(stored.as_slice(), &fp5.to_bytes());
    }

    // 2. Reopen independently on disk with a fresh Lnd backend.
    let sqlite_2: DynKVStore = Arc::new(cdk_sqlite::MintSqliteDatabase::new(&db.0).await.unwrap());
    let (backend, state, _server) = fixture_with_kv(sqlite_2).await;

    // 2a. Direct lookup rejects stale Failed (index 3 <= 5) and accepts newer Failed (index 6 > 5).
    state.set_payment(payment_record(PaymentStatus::Failed, 3, ""));
    assert_eq!(
        backend
            .check_outgoing_payment(&payment_lookup_id)
            .await
            .unwrap()
            .status,
        MeltQuoteState::Unknown
    );
    state.set_payment(payment_record(PaymentStatus::Failed, 6, ""));
    assert_eq!(
        backend
            .check_outgoing_payment(&payment_lookup_id)
            .await
            .unwrap()
            .status,
        MeltQuoteState::Failed
    );

    // 2b. Watcher after delayed older-Failed, Pending, or NotFound pre-dispatch
    //     lookup MUST ignore stale Failed (index 3 <= 5) and emit later Succeeded.
    let mut events = backend.wait_payment_event().await.unwrap();
    for (idx, first_override, preimage, ambiguous) in [
        (
            6u64,
            immediate_payment_override(payment_record(PaymentStatus::Failed, 1, "")),
            "after-delayed-failed",
            true,
        ),
        (
            7u64,
            immediate_payment_override(payment_record(PaymentStatus::InFlight, 7, "")),
            "after-pending-lookup",
            false,
        ),
        (
            8u64,
            TrackBehavior::TrailersOnly(tonic::Code::NotFound),
            "after-notfound-lookup",
            true,
        ),
    ] {
        {
            let mut overrides = state.track_overrides.lock().await;
            overrides.push_back(first_override);
            overrides.push_back(immediate_payment_override(payment_record(
                PaymentStatus::Failed,
                3,
                "",
            )));
        }
        state.set_payment(payment_record(PaymentStatus::Succeeded, idx, preimage));

        let quote_id = QuoteId::new();
        if ambiguous {
            dispatch_ambiguous(&backend, &state, quote_id.clone()).await;
        } else {
            let resp = backend
                .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
                .await
                .unwrap();
            assert_eq!(resp.status, MeltQuoteState::Pending);
        }

        let details = expect_payment_successful(&mut events, &quote_id).await;
        assert_eq!(details.payment_proof.as_deref(), Some(preimage));
        ack_next(&mut events).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cancel_and_subscribe_interleavings_remain_consistent() {
    let (backend, state, _server) = fixture().await;

    let drain_settled = |backend: Lnd, state: MockLnd| async move {
        state.set_status(PaymentStatus::Succeeded);
        let mut drain = backend.wait_payment_event().await.unwrap();
        let _ = next_event(&mut drain).await;
        ack_next(&mut drain).await;
    };

    // Multi-threaded race stress: every round ends cleanly live or cleanly cancelled.
    for round in 0..10u8 {
        state.payment.send_replace(None);
        let quote_id = QuoteId::new();
        backend
            .make_payment(
                &CurrencyUnit::Sat,
                options_with_hash(quote_id.clone(), 60 + round),
            )
            .await
            .unwrap();

        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let (sub_res, cancel_res) = tokio::join!(
            tokio::spawn({
                let b = backend.clone();
                let bar = Arc::clone(&barrier);
                async move {
                    bar.wait().await;
                    b.wait_payment_event().await.unwrap()
                }
            }),
            tokio::spawn({
                let b = backend.clone();
                let bar = Arc::clone(&barrier);
                async move {
                    bar.wait().await;
                    b.cancel_payment_event_stream();
                }
            }),
        );
        cancel_res.unwrap();
        let mut events = sub_res.unwrap();

        if backend.is_payment_event_stream_active() {
            state.set_status(PaymentStatus::Succeeded);
            expect_payment_successful(&mut events, &quote_id).await;
            ack_next(&mut events).await;
            drop(events);
            assert!(!backend.is_payment_event_stream_active());
        } else {
            wait_until("cancelled race leaves zero watchers", || async {
                backend.outgoing_monitor.active_watcher_count().await == 0
            })
            .await;
            assert!(tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .unwrap()
                .is_none());
            drain_settled(backend.clone(), state.clone()).await;
        }
    }
}

#[tokio::test]
async fn check_outgoing_payment_bounds_total_time_including_stalled_kv_store() {
    let (backend, state, _server) = fixture_with_kv(Arc::new(StalledKvStore)).await;
    let id = PaymentIdentifier::PaymentHash([42; 32]);

    state.set_status(PaymentStatus::InFlight);
    let checked = tokio::time::timeout(Duration::from_secs(2), backend.check_outgoing_payment(&id))
        .await
        .expect("InFlight check must not wait on KV store")
        .unwrap();
    assert_eq!(checked.status, MeltQuoteState::Pending);

    state.set_status(PaymentStatus::Failed);
    let _ = assert_times_out_at_rpc_timeout(backend.check_outgoing_payment(&id)).await;
}

#[tokio::test]
async fn track_existing_registers_new_watcher_when_earlier_terminal_event_is_unacknowledged() {
    let (backend, state, _server) = fixture().await;
    let quote_id = QuoteId::new();
    let mut events = backend.wait_payment_event().await.unwrap();

    backend
        .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
        .await
        .unwrap();
    state.set_payment(payment_record(PaymentStatus::Failed, 1, ""));
    expect_payment_failed(&mut events, &quote_id).await;

    state.set_payment(payment_record(PaymentStatus::InFlight, 2, ""));
    let retry_resp = backend
        .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
        .await
        .unwrap();
    assert_eq!(retry_resp.status, MeltQuoteState::Pending);

    ack_next(&mut events).await;
    state.set_payment(payment_record(
        PaymentStatus::Succeeded,
        2,
        "retry-2-preimage",
    ));
    let details = expect_payment_successful(&mut events, &quote_id).await;
    assert_eq!(details.payment_proof.as_deref(), Some("retry-2-preimage"));
}

#[tokio::test]
async fn incoming_invoice_subscription_errors_do_not_interrupt_outgoing_watchers() {
    let (backend, state, _server) = fixture().await;
    state
        .invoice_always_unavailable
        .store(true, Ordering::SeqCst);

    let mut events = backend.wait_payment_event().await.unwrap();
    let quote_id = QuoteId::new();
    let resp = backend
        .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
        .await
        .unwrap();
    assert_eq!(resp.status, MeltQuoteState::Pending);

    wait_until(
        "incoming subscription should keep retrying independently",
        || async { state.invoice_subscriptions.load(Ordering::SeqCst) >= 3 },
    )
    .await;
    assert_eq!(state.tracks.lock().await.len(), 2);

    state.set_status(PaymentStatus::Succeeded);
    expect_payment_successful(&mut events, &quote_id).await;
    assert_eq!(state.tracks.lock().await.len(), 2);
}

#[tokio::test]
async fn track_existing_promotes_ambiguous_watcher_and_prevents_abandonment() {
    let (backend, state, _server) = fixture().await;
    state.silent.store(true, Ordering::SeqCst);
    let quote_id = QuoteId::new();
    dispatch_ambiguous(&backend, &state, quote_id.clone()).await;

    push_not_found_overrides(&state, 5).await;
    state.set_status(PaymentStatus::InFlight);

    let events = backend.wait_payment_event().await.unwrap();
    wait_until("5 NotFound + silent InFlight tracks", || async {
        state.tracks.lock().await.len() >= 7
    })
    .await;
    assert_eq!(backend.outgoing_monitor.tracked_count().await, 1);

    state.silent.store(false, Ordering::SeqCst);
    let resp = backend
        .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
        .await
        .unwrap();
    assert_eq!(resp.status, MeltQuoteState::Pending);

    drop(events);
    push_not_found_overrides(&state, 8).await;
    let tracks_before = state.tracks.lock().await.len();
    let mut events = backend.wait_payment_event().await.unwrap();
    wait_until("8 NotFound + reattached track", || async {
        state.tracks.lock().await.len() >= tracks_before + 9
    })
    .await;
    assert_eq!(backend.outgoing_monitor.tracked_count().await, 1);

    state.set_status(PaymentStatus::Succeeded);
    expect_payment_successful(&mut events, &quote_id).await;
}

#[tokio::test]
async fn ambiguous_watcher_promoted_on_inflight_update_does_not_abandon_after_six_not_found() {
    let (backend, state, _server) = fixture().await;
    let quote_id = QuoteId::new();
    dispatch_ambiguous(&backend, &state, quote_id.clone()).await;

    state
        .track_overrides
        .lock()
        .await
        .push_back(immediate_payment_override(payment_record(
            PaymentStatus::InFlight,
            10,
            "",
        )));
    push_not_found_overrides(&state, 6).await;
    state.set_payment(payment_record(
        PaymentStatus::Succeeded,
        10,
        "promoted-by-watcher",
    ));

    let mut events = backend.wait_payment_event().await.unwrap();
    let details = expect_payment_successful(&mut events, &quote_id).await;
    assert_eq!(
        details.payment_proof.as_deref(),
        Some("promoted-by-watcher")
    );
    assert!(state.tracks.lock().await.len() >= 9);
}

#[tokio::test]
async fn delayed_first_send_update_shares_single_dispatch_deadline() {
    let (backend, state, _server) = fixture_with_wait(Duration::from_millis(250)).await;
    let mut events = backend.wait_payment_event().await.unwrap();

    let permit = state.send_gate.acquire().await.unwrap();
    let quote_id = QuoteId::new();
    let start = tokio::time::Instant::now();
    let pay_task = tokio::spawn({
        let backend = backend.clone();
        let quote_id = quote_id.clone();
        async move {
            backend
                .make_payment(&CurrencyUnit::Sat, options(quote_id))
                .await
        }
    });

    wait_for_send(&state).await;
    // Delay the first `Initiated` update by 180ms; with a shared 250ms
    // deadline from dispatch, `make_payment` must return `Pending` near 250ms
    // rather than waiting another full 250ms (~430ms).
    tokio::time::sleep(Duration::from_millis(180)).await;
    drop(permit);

    let response = pay_task.await.unwrap().unwrap();
    let elapsed = start.elapsed();
    assert_eq!(response.status, MeltQuoteState::Pending);
    assert!(
        elapsed < Duration::from_millis(360),
        "delayed first update must share the original dispatch deadline (elapsed {elapsed:?})"
    );

    state.set_status(PaymentStatus::Succeeded);
    let details = expect_payment_successful(&mut events, &quote_id).await;
    assert_eq!(details.payment_proof.as_deref(), Some("preimage"));
}

#[tokio::test]
async fn stale_failure_barrier_preserves_database_errors_distinct_from_timeouts() {
    struct FailingKvStore;

    #[async_trait::async_trait]
    impl cdk_common::database::KVStoreDatabase for FailingKvStore {
        type Err = cdk_common::database::Error;

        async fn kv_read(
            &self,
            _p: &str,
            _s: &str,
            _k: &str,
        ) -> Result<Option<Vec<u8>>, Self::Err> {
            Err(cdk_common::database::Error::Internal(
                "injected barrier read failure".to_owned(),
            ))
        }

        async fn kv_list(&self, _p: &str, _s: &str) -> Result<Vec<String>, Self::Err> {
            Ok(Vec::new())
        }
    }

    #[async_trait::async_trait]
    impl cdk_common::database::KVStore for FailingKvStore {
        async fn begin_transaction(
            &self,
        ) -> Result<
            Box<dyn cdk_common::database::KVStoreTransaction<Self::Err> + Send + Sync>,
            Self::Err,
        > {
            Err(cdk_common::database::Error::Internal(
                "injected barrier write failure".to_owned(),
            ))
        }
    }

    let hash = [42; 32];
    let fp = outgoing::PaymentFingerprint::for_test(1, 1_000);
    let failing_kv: DynKVStore = Arc::new(FailingKvStore);
    let write_err = outgoing::persist_stale_failure_barrier(&failing_kv, hash, fp)
        .await
        .expect_err("storage failure must return Error::Database");
    assert!(
        matches!(&write_err, Error::Database(msg) if msg.contains("injected barrier write failure")),
        "expected Error::Database with storage cause, got {write_err:?}"
    );

    let (backend, state, _server) = fixture_with_kv(failing_kv).await;
    state.set_status(PaymentStatus::Failed);
    let read_err = backend
        .check_outgoing_payment_with_fingerprint(&PaymentIdentifier::PaymentHash(hash))
        .await
        .expect_err("barrier read failure must return Error::Database");
    assert!(
        matches!(&read_err, Error::Database(msg) if msg.contains("injected barrier read failure")),
        "expected Error::Database with read cause, got {read_err:?}"
    );

    let stalled_kv: DynKVStore = Arc::new(StalledKvStore);
    let timeout_err = assert_times_out_at_rpc_timeout(outgoing::persist_stale_failure_barrier(
        &stalled_kv,
        hash,
        fp,
    ))
    .await;
    assert!(
        matches!(timeout_err, Error::UnknownPaymentStatus),
        "expected Error::UnknownPaymentStatus on timeout, got {timeout_err:?}"
    );
}

fn new_current_thread_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn start_external_mock_lnd() -> (
    tokio::runtime::Runtime,
    String,
    DynKVStore,
    MockLnd,
    tokio_util::sync::DropGuard,
) {
    // Host the mock LND server on a dedicated runtime that outlives temporary
    // initialization runtimes, mirroring an external LND daemon.
    let server_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (backend_on_server, state, server) = server_rt.block_on(fixture());
    let address = backend_on_server._address.clone();
    let kv_store = backend_on_server.kv_store.clone();
    drop(backend_on_server);
    (server_rt, address, kv_store, state, server)
}

#[test]
fn subscription_survives_dropping_initialization_tokio_runtime() {
    let (server_rt, address, kv_store, state, _server) = start_external_mock_lnd();

    // Construct Lnd and even open/drop a stream on a temporary init runtime,
    // then shut down that runtime completely.
    let init_rt = new_current_thread_runtime();
    let backend = init_rt.block_on(async {
        let backend = build_test_backend(address, kv_store, Duration::from_millis(50));
        let sub = backend.wait_payment_event().await.unwrap();
        drop(sub);
        backend
    });
    drop(init_rt);

    // Subscribe and dispatch on a fresh serving runtime: outgoing monitor must
    // respawn cleanly and both incoming and outgoing events must be delivered.
    let serve_rt = new_current_thread_runtime();
    serve_rt.block_on(async {
        let mut events = backend.wait_payment_event().await.unwrap();
        let quote_id = QuoteId::new();
        let response = backend
            .make_payment(&CurrencyUnit::Sat, options(quote_id.clone()))
            .await
            .unwrap();
        assert_eq!(response.status, MeltQuoteState::Pending);

        state.set_status(PaymentStatus::Succeeded);
        let details = expect_payment_successful(&mut events, &quote_id).await;
        assert_eq!(details.payment_proof.as_deref(), Some("preimage"));

        let _ = state.invoices.send(settled_invoice(201, 1, 1, 2_000));
        expect_payment_received(&mut events, 201).await;
    });

    drop(backend);
    drop(server_rt);
}

#[test]
fn subscription_and_stop_survive_idle_initialization_tokio_runtime() {
    let (server_rt, address, kv_store, state, _server) = start_external_mock_lnd();

    // Subscribe on a current-thread init runtime so the outgoing monitor actor
    // is spawned on `init_rt`, then let `block_on` return while keeping
    // `init_rt` alive and idle (never polled again).
    let init_rt = new_current_thread_runtime();
    let quote_from_init = QuoteId::new();
    let (backend, backend_stop_only) = init_rt.block_on(async {
        let backend_stop_only =
            build_test_backend(address.clone(), kv_store.clone(), Duration::from_millis(50));
        let sub = backend_stop_only.wait_payment_event().await.unwrap();
        drop(sub);
        backend_stop_only.stop().await.unwrap();

        let backend = build_test_backend(address, kv_store, Duration::from_millis(50));
        let sub = backend.wait_payment_event().await.unwrap();
        drop(sub);
        backend.stop().await.unwrap();

        // Register an existing pending payment while the actor is still pinned
        // to init_rt (without opening a pooled HTTP/2 connection on init_rt).
        backend
            .outgoing_monitor
            .register_existing(quote_from_init.clone(), [42; 32]);

        (backend, backend_stop_only)
    });

    // Keep `init_rt` alive (unpolled) throughout the serving runtime's work.
    let serve_rt = new_current_thread_runtime();
    serve_rt.block_on(async {
        // Calling stop() directly on a backend whose actor is parked on an idle
        // runtime must finish promptly instead of waiting forever on CancelAll.
        tokio::time::timeout(Duration::from_secs(1), backend_stop_only.stop())
            .await
            .expect("stop() must not hang waiting on idle initialization runtime")
            .unwrap();

        // Subscribing on the serving runtime must migrate the monitor actor off
        // the idle init_rt while preserving the pending payment tracked there.
        let mut events = backend.wait_payment_event().await.unwrap();
        state.set_status(PaymentStatus::Succeeded);
        let init_details = expect_payment_successful(&mut events, &quote_from_init).await;
        assert_eq!(init_details.payment_proof.as_deref(), Some("preimage"));

        // Fresh outgoing payments and incoming invoices on serve_rt work too.
        state.payment.send_replace(None);
        let quote_on_serve = QuoteId::new();
        let response = backend
            .make_payment(
                &CurrencyUnit::Sat,
                options_with_hash(quote_on_serve.clone(), 46),
            )
            .await
            .unwrap();
        assert_eq!(response.status, MeltQuoteState::Pending);
        state.set_status(PaymentStatus::Succeeded);
        let serve_details = expect_payment_successful(&mut events, &quote_on_serve).await;
        assert_eq!(serve_details.payment_proof.as_deref(), Some("preimage"));

        let _ = state.invoices.send(settled_invoice(202, 1, 1, 2_000));
        expect_payment_received(&mut events, 202).await;

        tokio::time::timeout(Duration::from_secs(1), backend.stop())
            .await
            .expect("stop() on serving runtime must complete promptly")
            .unwrap();
    });

    drop(backend);
    drop(backend_stop_only);
    drop(init_rt);
    drop(server_rt);
}

#[test]
fn cross_runtime_migration_cancels_live_subscription_on_idle_runtime() {
    let (server_rt, address, kv_store, state, _server) = start_external_mock_lnd();

    // Keep runtime A alive and idle while its subscription stream stays open.
    let rt_a = new_current_thread_runtime();
    let quote_id = QuoteId::new();
    let (backend, mut events_a) = rt_a.block_on(async {
        let backend = build_test_backend(address, kv_store, Duration::from_millis(50));
        let events_a = backend.wait_payment_event().await.unwrap();
        assert!(backend.is_payment_event_stream_active());
        backend
            .outgoing_monitor
            .register_existing(quote_id.clone(), [42; 32]);
        (backend, events_a)
    });

    // Attach from runtime B while runtime A is idle and still holds `events_a`.
    let rt_b = new_current_thread_runtime();
    rt_b.block_on(async {
        let mut events_b = backend.wait_payment_event().await.unwrap();
        assert!(backend.is_payment_event_stream_active());

        // Settling the payment must deliver to runtime B's active subscription.
        state.set_status(PaymentStatus::Succeeded);
        let details = expect_payment_successful(&mut events_b, &quote_id).await;
        assert_eq!(details.payment_proof.as_deref(), Some("preimage"));
        ack_next(&mut events_b).await;

        // Dropping runtime B's stream must leave no active streams or watchers
        // even though runtime A's stream has not been dropped or polled yet.
        drop(events_b);
        assert!(
            !backend.is_payment_event_stream_active(),
            "migrated runtime A subscription must not remain active"
        );
        wait_until("no watchers remain after runtime B detaches", || async {
            backend.outgoing_monitor.active_watcher_count().await == 0
        })
        .await;

        // Polling runtime A's old stream while runtime A is still idle must
        // terminate immediately instead of stranding on an unpolled sender.
        let ended = tokio::time::timeout(Duration::from_secs(1), events_a.next())
            .await
            .expect("migrated runtime A subscription must terminate immediately");
        assert!(
            ended.is_none(),
            "migrated runtime A subscription must end with None"
        );
    });

    drop(events_a);
    drop(backend);
    drop(rt_b);
    drop(rt_a);
    drop(server_rt);
}
