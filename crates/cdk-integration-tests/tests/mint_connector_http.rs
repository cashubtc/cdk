//! `MintConnector` suite over a real `HttpClient` talking to a live in-process
//! `cdk-axum` server built on the same mint the direct backend uses. This is the
//! sanity check that the transport and the mint server speak the same language,
//! the same way `mint_db_test!` sanity-checks a database backend.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::Request;
use axum::middleware::{from_fn, Next};
use cdk::amount::SplitTarget;
use cdk::nuts::{CurrencyUnit, MintQuoteState, PaymentMethod};
use cdk::wallet::{HttpClient, Wallet};
use cdk::Amount;
use cdk_axum::cache::{CacheLookup, HttpCache, HttpCacheKey, HttpCacheStorage};
use cdk_integration_tests::mint_connector_test;

/// Serve the real `cdk-axum` router over a fresh mint on an ephemeral port and
/// return an `HttpClient` pointed at it.
///
/// Both of the test mint's payment methods are passed so the per-method routers
/// exist: the shared suite only hits core routes, but matching the mint keeps
/// the server realistic. The serving task is detached and owns the router (and
/// the `Arc<Mint>`) for the lifetime of the `#[tokio::test]` runtime, which
/// tears it down when the test ends.
async fn make_http(_test_name: &str) -> HttpClient {
    let mint = mint_connector_test::build_test_mint().await;

    let router =
        cdk_axum::create_mint_router(mint, vec!["bolt11".to_string(), "paypal".to_string()])
            .await
            .expect("build mint router");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");

    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve mint router");
    });

    HttpClient::new(format!("http://{addr}").parse().expect("mint url"), None)
}

mint_connector_test!(make_http);

/// Replay cache that stops answering once `down` is set.
struct UnreliableCache {
    down: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl HttpCacheStorage for UnreliableCache {
    fn set_expiration_times(&mut self, _cache_ttl: Duration, _cache_tti: Duration) {}

    async fn get(&self, _key: &HttpCacheKey) -> Option<Vec<u8>> {
        None
    }

    async fn lookup(&self, _key: &HttpCacheKey) -> CacheLookup {
        if self.down.load(Ordering::SeqCst) {
            CacheLookup::Unavailable
        } else {
            CacheLookup::Miss
        }
    }

    async fn set(&self, _key: HttpCacheKey, _value: Vec<u8>) {}
}

/// The response to a committed mint is lost and its replay finds the cache
/// down. The wallet must keep the operation and recover the ecash by itself.
#[tokio::test]
async fn wallet_recovers_a_mint_replayed_while_the_cache_is_down() {
    let down = Arc::new(AtomicBool::new(false));
    let router = cdk_axum::create_mint_router_with_custom_cache(
        mint_connector_test::build_test_mint().await,
        HttpCache::new(
            Duration::from_secs(60),
            Duration::from_secs(60),
            Some(Box::new(UnreliableCache {
                down: Arc::clone(&down),
            })),
        ),
        vec!["bolt11".to_string()],
        false,
        cdk_axum::WsLimits::default(),
    )
    .await
    .expect("build mint router");

    // Runs a mint request twice, as a client does when it loses the first
    // response, and answers with the second response.
    let replay = {
        let down = Arc::clone(&down);
        move |request: Request, next: Next| {
            let down = Arc::clone(&down);
            async move {
                if request.uri().path() != "/v1/mint/bolt11" {
                    return next.run(request).await;
                }
                let (parts, body) = request.into_parts();
                let body = to_bytes(body, usize::MAX).await.expect("request body");
                let first = Request::from_parts(parts.clone(), Body::from(body.clone()));
                let lost = next.clone().run(first).await;
                assert!(lost.status().is_success(), "the mint commits");
                down.store(true, Ordering::SeqCst);
                next.run(Request::from_parts(parts, Body::from(body))).await
            }
        }
    };
    let router = router.layer(from_fn(replay));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve mint router");
    });

    let localstore = cdk_sqlite::wallet::memory::empty()
        .await
        .expect("wallet database");
    let wallet = Wallet::new(
        &format!("http://{addr}"),
        CurrencyUnit::Sat,
        Arc::new(localstore),
        [7; 64],
        None,
    )
    .expect("wallet");

    let quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(32)), None, None)
        .await
        .expect("mint quote");
    tokio::time::timeout(Duration::from_secs(20), async {
        while wallet
            .check_mint_quote_status(&quote.id)
            .await
            .expect("quote status")
            .state
            != MintQuoteState::Paid
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the fake backend pays the quote");

    wallet
        .mint(&quote.id, SplitTarget::default(), None)
        .await
        .expect_err("the replay cannot be answered while the cache is down");

    let report = wallet.recover_incomplete_sagas().await.expect("recovery");
    assert_eq!(report.recovered, 1);
    assert_eq!(
        wallet.total_balance().await.expect("balance"),
        Amount::from(32)
    );
}
