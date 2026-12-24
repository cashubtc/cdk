//! End-to-end NWC (NIP-47) integration test.
//!
//! This test spins up a local `nostr-rs-relay`, creates a pure test mint with
//! a funded wallet, starts the CDK NWC service backed by a [`WalletNwcHandler`],
//! and uses the `nwc` client crate to exercise the full NIP-47 request/response
//! flow over Nostr:
//!
//! 1. `get_info` — capability advertisement
//! 2. `get_balance` — wallet balance in msat
//! 3. `make_invoice` — create a mint quote (bolt11 invoice)
//! 4. `pay_invoice` — pay a fake invoice via melt
//! 5. `lookup_invoice` — look up a transaction by payment hash
//! 6. `list_transactions` — list wallet transaction history
//!
//! ## Requirements
//!
//! - `nostr-rs-relay` must be on `PATH` (provided by the Nix `regtest` devShell).

use std::sync::Arc;
use std::time::Duration;

use cdk::wallet::WalletNwcHandler;
use cdk_fake_wallet::create_fake_invoice;
use cdk_integration_tests::harness::TestHarness;
use cdk_integration_tests::init_pure_tests::setup_tracing;
use cdk_integration_tests::nostr_relay::NostrRelay;
use cdk_nostr::nwc::{NwcService, NwcServiceConfig};
use nostr::prelude::{Filter, Keys, Kind, PublicKey, RelayUrl, SecretKey};
use nostr_sdk::prelude::Client as NostrClient;
use nwc::prelude::{
    ListTransactionsRequest, LookupInvoiceRequest, MakeInvoiceRequest, NostrWalletConnect,
    NostrWalletConnectUri, PayInvoiceRequest, TransactionState,
};
use tokio_util::sync::CancellationToken;

/// Wait until the service's kind `13194` info event is visible on the relay.
///
/// The service subscribes for requests *before* publishing the info event, so
/// once the info event is fetchable the service is guaranteed to be receiving
/// requests — no arbitrary sleep needed.
async fn wait_for_info_event(
    relay_url: &RelayUrl,
    service_pubkey: PublicKey,
    timeout: Duration,
) -> bool {
    let client = NostrClient::new();
    if client.add_relay(relay_url.clone()).await.is_err() {
        return false;
    }
    client.connect().await;

    let filter = Filter::new()
        .kind(Kind::WalletConnectInfo)
        .author(service_pubkey);

    let deadline = tokio::time::Instant::now() + timeout;
    let found = loop {
        if tokio::time::Instant::now() >= deadline {
            break false;
        }
        match client
            .fetch_events(filter.clone())
            .timeout(Duration::from_secs(2))
            .await
        {
            Ok(events) if !events.is_empty() => break true,
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    };

    client.disconnect().await;
    found
}

/// Full end-to-end NWC flow: client → relay → service → wallet → mint.
#[tokio::test]
async fn nwc_e2e_full_flow() {
    let Some(relay) = NostrRelay::start() else {
        eprintln!("skipping NWC e2e test: nostr-rs-relay not on PATH");
        return;
    };

    assert!(
        relay.wait_ready(Duration::from_secs(10)).await,
        "nostr-rs-relay did not start"
    );

    setup_tracing();

    let harness = TestHarness::start_direct().await.expect("harness");
    let wallet = harness.create_wallet().await.expect("wallet");

    harness
        .fund_wallet(&wallet, 1000, None)
        .await
        .expect("fund wallet");

    let wallet = Arc::new(wallet);

    let service_secret_key = wallet.derive_nwc_secret_key().expect("nwc key");
    let service_keys = Keys::parse(&service_secret_key.to_secret_hex()).expect("keys");
    let client_secret = SecretKey::generate();
    let relay_url = relay.relay_url();

    let service = NwcService::new(NwcServiceConfig {
        service_keys,
        client_secret: client_secret.clone(),
        relays: vec![relay_url.clone()],
        lud16: None,
    })
    .expect("nwc service");

    let connection_uri = service.connection_uri().to_string();
    let service_pubkey = service.service_pubkey();

    let cancel = CancellationToken::new();
    let service_cancel = cancel.clone();
    let handler = Arc::new(WalletNwcHandler::new(wallet.clone(), None));
    let service_task = tokio::spawn(async move {
        if let Err(err) = service.run(handler, service_cancel).await {
            tracing::error!("NWC service stopped: {err}");
        }
    });

    // The service publishes its info event only after its request subscription
    // is live, so seeing the info event means it is ready to serve.
    assert!(
        wait_for_info_event(&relay_url, service_pubkey, Duration::from_secs(10)).await,
        "NWC service did not publish its info event"
    );

    let uri: NostrWalletConnectUri = connection_uri.parse().expect("uri");
    let nwc_client = NostrWalletConnect::builder(uri)
        .timeout(Duration::from_secs(30))
        .build();

    // 1. get_info
    let info = nwc_client.get_info().await.expect("get_info");
    assert_eq!(info.alias.as_deref(), Some("CDK Cashu Wallet"));
    assert!(!info.methods.is_empty());

    // 2. get_balance — 1000 sats = 1,000,000 msat
    let balance = nwc_client.get_balance().await.expect("get_balance");
    assert_eq!(balance.balance, 1_000_000);

    // 3. make_invoice — create a 500 sat mint quote
    let make_invoice_resp = nwc_client
        .make_invoice(MakeInvoiceRequest {
            amount: 500_000,
            description: Some("test invoice".to_string()),
            description_hash: None,
            expiry: None,
        })
        .await
        .expect("make_invoice");
    assert!(!make_invoice_resp.invoice.is_empty());
    let mint_payment_hash = make_invoice_resp.payment_hash.clone();

    // 4. pay_invoice — pay a 100 sat fake invoice via melt
    let fake_invoice = create_fake_invoice(100_000, "test payment".to_string());
    let pay_resp = nwc_client
        .pay_invoice(PayInvoiceRequest {
            id: None,
            invoice: fake_invoice.to_string(),
            amount: None,
        })
        .await
        .expect("pay_invoice");
    // Fake wallet may not return a preimage; the key assertion is that the
    // full NWC round-trip (client → relay → service → wallet → mint) succeeded.
    assert!(pay_resp.fees_paid.is_some());

    // 5. lookup_invoice — the unpaid mint quote should be pending
    let lookup_resp = nwc_client
        .lookup_invoice(LookupInvoiceRequest {
            payment_hash: mint_payment_hash,
            invoice: None,
        })
        .await
        .expect("lookup_invoice");
    assert_eq!(
        lookup_resp.state,
        Some(TransactionState::Pending),
        "unpaid mint quote should be pending"
    );

    // 6. list_transactions — at least the melt (outgoing) transaction
    let transactions = nwc_client
        .list_transactions(ListTransactionsRequest {
            from: None,
            until: None,
            limit: None,
            offset: None,
            unpaid: None,
            transaction_type: None,
        })
        .await
        .expect("list_transactions");
    assert!(
        !transactions.is_empty(),
        "should have at least one transaction"
    );

    nwc_client.shutdown().await;

    // Cancellation alone must stop the service promptly — no abort.
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), service_task)
        .await
        .expect("service should stop on cancellation")
        .expect("service task should not panic");
}
