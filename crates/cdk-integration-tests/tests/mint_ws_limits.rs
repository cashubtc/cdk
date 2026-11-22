//! A mint with no room for a subscription keeps the connection it has, and the
//! wallet polls the topics that were refused instead of leaving them dark.
//!
//! Runs the real `cdk-axum` router over an in-process mint, with the wallet's
//! own subscription manager as the client.

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::Request;
use axum::middleware::{from_fn, Next};
use cdk::mint_url::MintUrl;
use cdk::nuts::nut17::Kind;
use cdk::nuts::{ProofId, SecretKey, State};
use cdk::wallet::subscription::{NotificationPayload, SubscriptionManager};
use cdk::wallet::{HttpClient, MintConnector};
use cdk::Mint;
use cdk_axum::WsLimits;
use cdk_common::subscription::WalletParams;
use cdk_integration_tests::mint_connector_test;
use tokio::sync::Semaphore;

struct TestMint {
    mint: Arc<Mint>,
    url: MintUrl,
    upgrades: Arc<AtomicUsize>,
    checkstates: Arc<AtomicUsize>,
    first_checkstate: Arc<Semaphore>,
}

/// Serve the mint on an ephemeral port, counting the requests that reach the
/// WebSocket route so a test can tell a kept connection from a reconnect, and
/// the ones that reach the proof-state route so it can see the HTTP polls a
/// refusal triggers.
///
/// `hold_first_checkstate` leaves the first of those polls unanswered until the
/// test adds a permit to `first_checkstate`, which is how a test observes what
/// the wallet's WebSocket loop does while a poll is in flight.
async fn serve(ws_limits: WsLimits, hold_first_checkstate: bool) -> TestMint {
    let mint = mint_connector_test::build_test_mint().await;
    let router = cdk_axum::create_mint_router_with_custom_cache(
        Arc::clone(&mint),
        Default::default(),
        vec!["bolt11".to_string()],
        false,
        ws_limits,
    )
    .await
    .expect("build mint router");

    let upgrades = Arc::new(AtomicUsize::new(0));
    let checkstates = Arc::new(AtomicUsize::new(0));
    let first_checkstate = Arc::new(Semaphore::new(if hold_first_checkstate { 0 } else { 1 }));

    let router = {
        let upgrades = Arc::clone(&upgrades);
        let checkstates = Arc::clone(&checkstates);
        let gate = Arc::clone(&first_checkstate);

        router.layer(from_fn(move |request: Request, next: Next| {
            let upgrades = Arc::clone(&upgrades);
            let checkstates = Arc::clone(&checkstates);
            let gate = Arc::clone(&gate);

            async move {
                let path = request.uri().path();

                if path == "/v1/ws" {
                    upgrades.fetch_add(1, Ordering::Relaxed);
                }

                if path == "/v1/checkstate" && checkstates.fetch_add(1, Ordering::SeqCst) == 0 {
                    let _permit = gate
                        .acquire()
                        .await
                        .expect("the checkstate gate stays open");
                }

                next.run(request).await
            }
        }))
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");

    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve mint router");
    });

    let url = MintUrl::from_str(&format!("http://{addr}")).expect("mint url");

    TestMint {
        mint,
        url,
        upgrades,
        checkstates,
        first_checkstate,
    }
}

/// The mint takes one subscription per connection, so two of the three topics
/// are refused. Their proofs are unknown to the mint, which has no state to
/// push for the accepted one, so every event the wallet sees came from the
/// poll the refusal triggered.
#[tokio::test]
async fn subscriptions_the_mint_refuses_are_polled_over_http() {
    let server = serve(
        WsLimits {
            max_subscriptions_per_connection: 1,
            ..WsLimits::default()
        },
        false,
    )
    .await;

    let client: Arc<dyn MintConnector + Send + Sync> =
        Arc::new(HttpClient::new(server.url.clone(), None));
    let manager = SubscriptionManager::new(client, false);

    let ys = (0..3)
        .map(|_| ProofId::from(SecretKey::generate().public_key()))
        .collect::<Vec<ProofId>>();

    let mut subscription = manager
        .subscribe(
            server.url.clone(),
            WalletParams {
                kind: Kind::ProofState,
                filters: ys.iter().map(ProofId::to_string).collect(),
                id: Arc::new("ws-limits".to_string()),
            },
        )
        .expect("subscribe");

    let polled = async {
        let mut seen = HashSet::new();

        while seen.len() < 2 {
            let event = subscription
                .recv()
                .await
                .expect("the subscription stays open");

            if let NotificationPayload::ProofState(state) = event.into_inner() {
                assert!(ys.contains(&state.y), "an event for a topic we asked for");
                seen.insert(state.y);
            }
        }
    };

    tokio::time::timeout(Duration::from_secs(30), polled)
        .await
        .expect("both refused topics are polled");

    assert_eq!(
        server.upgrades.load(Ordering::Relaxed),
        1,
        "a refusal must not cost the connection the other subscription is on"
    );
}

/// The poll a refusal triggers runs off the WebSocket loop, so a mint that
/// never answers it cannot stop the wallet from serving the connection: a
/// state change the mint publishes while the poll hangs still reaches the
/// subscriber.
///
/// The mint answers the first proof-state poll only once the assertion is
/// done, so the event under test can only have come through the socket. Which
/// of the two topics it accepted is up to the consumer, so the state change is
/// published for both and either one proves the socket was read.
#[tokio::test]
async fn a_poll_for_a_refused_topic_does_not_stall_the_socket() {
    let server = serve(
        WsLimits {
            max_subscriptions_per_connection: 1,
            ..WsLimits::default()
        },
        true,
    )
    .await;

    let client: Arc<dyn MintConnector + Send + Sync> =
        Arc::new(HttpClient::new(server.url.clone(), None));
    let manager = SubscriptionManager::new(client, false);

    let ys = (0..2)
        .map(|_| ProofId::from(SecretKey::generate().public_key()))
        .collect::<Vec<ProofId>>();

    let mut subscription = manager
        .subscribe(
            server.url.clone(),
            WalletParams {
                kind: Kind::ProofState,
                filters: ys.iter().map(ProofId::to_string).collect(),
                id: Arc::new("ws-limits-held".to_string()),
            },
        )
        .expect("subscribe");

    let polling = async {
        while server.checkstates.load(Ordering::SeqCst) < 1 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };

    tokio::time::timeout(Duration::from_secs(30), polling)
        .await
        .expect("the topic the mint had no room for is polled over HTTP");

    for y in &ys {
        server.mint.pubsub_manager().proof_state((*y, State::Spent));
    }

    let notified = async {
        loop {
            let event = subscription
                .recv()
                .await
                .expect("the subscription stays open");

            if let NotificationPayload::ProofState(state) = event.into_inner() {
                assert!(ys.contains(&state.y), "an event for a topic we asked for");

                if state.state == State::Spent {
                    break;
                }
            }
        }
    };

    let served = tokio::time::timeout(Duration::from_secs(10), notified).await;

    server.first_checkstate.add_permits(1);

    served.expect("a notification arrives while the mint leaves the poll unanswered");
}

/// A quote id the mint cannot parse is refused with invalid params however
/// often it is asked, so the stream ends and the consumer reconnects on its own
/// schedule rather than holding a socket that will never serve the topic.
#[tokio::test]
async fn a_refusal_the_mint_will_repeat_ends_the_stream() {
    let server = serve(WsLimits::default(), false).await;

    let client: Arc<dyn MintConnector + Send + Sync> =
        Arc::new(HttpClient::new(server.url.clone(), None));
    let manager = SubscriptionManager::new(client, false);

    let _subscription = manager
        .subscribe(
            server.url.clone(),
            WalletParams {
                kind: Kind::Bolt11MintQuote,
                filters: vec!["not a quote id".to_string()],
                id: Arc::new("ws-limits".to_string()),
            },
        )
        .expect("subscribe");

    let reconnected = async {
        while server.upgrades.load(Ordering::Relaxed) < 2 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    tokio::time::timeout(Duration::from_secs(30), reconnected)
        .await
        .expect("the consumer opens a new connection after the stream ends");
}
