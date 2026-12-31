//! Loopback gRPC server integration tests for `cdk-mint-rpc`.

use std::collections::{HashMap, HashSet};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;

use bip39::Mnemonic;
use cdk::mint::{MintBuilder, MintMeltLimits};
use cdk::nuts::{CurrencyUnit, PaymentMethod};
use cdk::types::QuoteTTL;
use cdk_common::nut00::KnownMethod;
use cdk_fake_wallet::FakeWallet;
use cdk_mint_rpc::info::mint_info_service_client::MintInfoServiceClient;
use cdk_mint_rpc::info::GetInfoRequest;
use cdk_mint_rpc::keyset::keyset_service_client::KeysetServiceClient;
use cdk_mint_rpc::keyset::GetKeysetTotalsRequest;
use cdk_mint_rpc::payment_method::payment_method_service_client::PaymentMethodServiceClient;
use cdk_mint_rpc::payment_method::UpdateDisabledRequest;
use cdk_mint_rpc::quote::quote_service_client::QuoteServiceClient;
use cdk_mint_rpc::quote::GetQuoteTtlRequest;
use cdk_mint_rpc::wallet::wallet_service_client::WalletServiceClient;
use cdk_mint_rpc::wallet::GetBalanceRequest;
use cdk_mint_rpc::MintRPCServer;
use tokio::time::{sleep, timeout, Duration};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};
use tonic::Code;

const TIMEOUT: Duration = Duration::from_secs(5);

/// Creates an RPC server for a test mint on a free loopback port.
async fn create_test_rpc_server() -> (MintRPCServer, SocketAddr) {
    let db = Arc::new(
        cdk_sqlite::mint::memory::empty()
            .await
            .expect("in-memory sqlite db"),
    );

    let mut mint_builder = MintBuilder::new(db.clone());

    let fee_reserve = cdk::types::FeeReserve {
        min_fee_reserve: 1.into(),
        percent_fee_reserve: 1.0,
    };

    let fake_backend = FakeWallet::new(
        fee_reserve,
        HashMap::default(),
        HashSet::default(),
        2,
        CurrencyUnit::Sat,
    );

    mint_builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Bolt11),
            MintMeltLimits::new(1, 10_000),
            Arc::new(fake_backend),
        )
        .await
        .expect("add fake payment processor");

    let mnemonic = Mnemonic::generate(12).expect("generate mnemonic");

    mint_builder = mint_builder
        .with_name("test mint".to_string())
        .with_description("test mint".to_string());

    let mint = mint_builder
        .build_with_seed(db, &mnemonic.to_seed_normalized(""))
        .await
        .expect("build mint");

    mint.set_quote_ttl(QuoteTTL::new(10000, 10000))
        .await
        .expect("set quote ttl");

    mint.start().await.expect("start mint");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test RPC port");
    let addr = listener.local_addr().expect("test RPC address");
    drop(listener);

    let server = MintRPCServer::new("127.0.0.1", addr.port(), mint).expect("create RPC server");
    (server, addr)
}

fn tls_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/tls")
}

fn read_tls_file(name: &str) -> String {
    std::fs::read_to_string(tls_dir().join(name)).expect("read test TLS file")
}

fn plaintext_endpoint(addr: SocketAddr) -> Endpoint {
    Channel::from_shared(format!("http://{addr}")).expect("valid RPC endpoint")
}

/// Builds a TLS endpoint that presents the named client certificate, if any.
fn tls_endpoint(addr: SocketAddr, client_name: Option<&str>) -> Endpoint {
    let mut tls =
        ClientTlsConfig::new().ca_certificate(Certificate::from_pem(read_tls_file("ca.pem")));
    if let Some(name) = client_name {
        tls = tls.identity(Identity::from_pem(
            read_tls_file(&format!("{name}.pem")),
            read_tls_file(&format!("{name}.key")),
        ));
    }

    Channel::from_shared(format!("https://{addr}"))
        .expect("valid RPC endpoint")
        .tls_config(tls)
        .expect("valid client TLS config")
}

/// Connects to a server that may still be starting.
async fn connect(endpoint: &Endpoint) -> Channel {
    timeout(TIMEOUT, async {
        loop {
            if let Ok(channel) = endpoint.connect().await {
                break channel;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("RPC server should accept connections")
}

async fn stop(server: MintRPCServer) {
    timeout(TIMEOUT, server.stop())
        .await
        .expect("RPC server should stop in time")
        .expect("RPC server should stop cleanly");
}

/// Makes one call to each management service.
async fn assert_all_services_respond(channel: Channel) {
    let info = MintInfoServiceClient::new(channel.clone())
        .get_info(GetInfoRequest {})
        .await
        .expect("info service should respond")
        .into_inner();
    assert_eq!(info.name.as_deref(), Some("test mint"));

    KeysetServiceClient::new(channel.clone())
        .get_keyset_totals(GetKeysetTotalsRequest {})
        .await
        .expect("keyset service should respond");

    // This service has no read call. Omitting both fields changes nothing.
    PaymentMethodServiceClient::new(channel.clone())
        .update_disabled(UpdateDisabledRequest {
            mint_disabled: None,
            melt_disabled: None,
        })
        .await
        .expect("payment method service should respond");

    let quote_ttl = QuoteServiceClient::new(channel.clone())
        .get_quote_ttl(GetQuoteTtlRequest {})
        .await
        .expect("quote service should respond")
        .into_inner();
    assert_eq!(quote_ttl.mint_ttl, 10000);

    // The service itself returns this error; an unregistered one returns
    // `Unimplemented`.
    let wallet_error = WalletServiceClient::new(channel)
        .get_balance(GetBalanceRequest {})
        .await
        .expect_err("test mint has no on-chain wallet");
    assert_eq!(wallet_error.code(), Code::FailedPrecondition);
}

/// Checks that the server refuses a client while connecting or on its first
/// call. With TLS 1.3 a client can connect before its certificate is checked.
async fn assert_refused(endpoint: Endpoint) {
    timeout(TIMEOUT, async {
        if let Ok(channel) = endpoint.connect().await {
            MintInfoServiceClient::new(channel)
                .get_info(GetInfoRequest {})
                .await
                .expect_err("RPC server should refuse the client");
        }
    })
    .await
    .expect("RPC server should refuse the client in time");
}

#[tokio::test]
async fn test_all_services_respond_without_tls() {
    let (mut server, addr) = create_test_rpc_server().await;
    server.start(None).await.expect("RPC server should start");

    assert_all_services_respond(connect(&plaintext_endpoint(addr)).await).await;

    stop(server).await;
}

#[tokio::test]
async fn test_all_services_respond_with_tls() {
    let (mut server, addr) = create_test_rpc_server().await;
    server
        .start(Some(tls_dir()))
        .await
        .expect("RPC server should start");

    assert_all_services_respond(connect(&tls_endpoint(addr, Some("client"))).await).await;

    stop(server).await;
}

#[tokio::test]
async fn test_tls_refuses_clients_without_a_trusted_certificate() {
    let (mut server, addr) = create_test_rpc_server().await;
    server
        .start(Some(tls_dir()))
        .await
        .expect("RPC server should start");

    // Wait for startup, so a refusal below can't be a server that isn't listening.
    let trusted = tls_endpoint(addr, Some("client"));
    connect(&trusted).await;

    assert_refused(tls_endpoint(addr, None)).await;
    assert_refused(tls_endpoint(addr, Some("untrusted-client"))).await;

    MintInfoServiceClient::new(connect(&trusted).await)
        .get_info(GetInfoRequest {})
        .await
        .expect("RPC server should still accept a trusted client");

    stop(server).await;
}
