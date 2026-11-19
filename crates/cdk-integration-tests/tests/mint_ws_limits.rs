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
use cdk::nuts::{PublicKey, SecretKey};
use cdk::wallet::subscription::{NotificationPayload, SubscriptionManager};
use cdk::wallet::{HttpClient, MintConnector};
use cdk_axum::WsLimits;
use cdk_common::subscription::WalletParams;
use cdk_integration_tests::mint_connector_test;

/// Serve the mint on an ephemeral port, counting the requests that reach the
/// WebSocket route so a test can tell a kept connection from a reconnect.
async fn serve(ws_limits: WsLimits) -> (MintUrl, Arc<AtomicUsize>) {
    let mint = mint_connector_test::build_test_mint().await;
    let router = cdk_axum::create_mint_router_with_custom_cache(
        mint,
        Default::default(),
        vec!["bolt11".to_string()],
        false,
        ws_limits,
    )
    .await
    .expect("build mint router");

    let upgrades = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&upgrades);
    let router = router.layer(from_fn(move |request: Request, next: Next| {
        let counter = Arc::clone(&counter);
        async move {
            if request.uri().path() == "/v1/ws" {
                counter.fetch_add(1, Ordering::Relaxed);
            }
            next.run(request).await
        }
    }));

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

    (url, upgrades)
}

/// The mint takes one subscription per connection, so two of the three topics
/// are refused. Their proofs are unknown to the mint, which has no state to
/// push for the accepted one, so every event the wallet sees came from the
/// poll the refusal triggered.
#[tokio::test]
async fn subscriptions_the_mint_refuses_are_polled_over_http() {
    let (url, upgrades) = serve(WsLimits {
        max_subscriptions_per_connection: 1,
        ..WsLimits::default()
    })
    .await;

    let client: Arc<dyn MintConnector + Send + Sync> = Arc::new(HttpClient::new(url.clone(), None));
    let manager = SubscriptionManager::new(client, false);

    let ys = (0..3)
        .map(|_| SecretKey::generate().public_key())
        .collect::<Vec<PublicKey>>();

    let mut subscription = manager
        .subscribe(
            url,
            WalletParams {
                kind: Kind::ProofState,
                filters: ys.iter().map(PublicKey::to_string).collect(),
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
        upgrades.load(Ordering::Relaxed),
        1,
        "a refusal must not cost the connection the other subscription is on"
    );
}

/// A quote id the mint cannot parse is refused with invalid params however
/// often it is asked, so the stream ends and the consumer reconnects on its own
/// schedule rather than holding a socket that will never serve the topic.
#[tokio::test]
async fn a_refusal_the_mint_will_repeat_ends_the_stream() {
    let (url, upgrades) = serve(WsLimits::default()).await;

    let client: Arc<dyn MintConnector + Send + Sync> = Arc::new(HttpClient::new(url.clone(), None));
    let manager = SubscriptionManager::new(client, false);

    let _subscription = manager
        .subscribe(
            url,
            WalletParams {
                kind: Kind::Bolt11MintQuote,
                filters: vec!["not a quote id".to_string()],
                id: Arc::new("ws-limits".to_string()),
            },
        )
        .expect("subscribe");

    let reconnected = async {
        while upgrades.load(Ordering::Relaxed) < 2 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    tokio::time::timeout(Duration::from_secs(30), reconnected)
        .await
        .expect("the consumer opens a new connection after the stream ends");
}
