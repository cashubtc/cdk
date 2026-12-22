//! Loopback gRPC server integration tests for `cdk-mint-rpc`.

use std::collections::{HashMap, HashSet};
use std::net::TcpListener;
use std::sync::Arc;

use bip39::Mnemonic;
use cdk::mint::{MintBuilder, MintMeltLimits};
use cdk::nuts::{CurrencyUnit, PaymentMethod};
use cdk::types::QuoteTTL;
use cdk_common::nut00::KnownMethod;
use cdk_fake_wallet::FakeWallet;
use cdk_mint_rpc::info::mint_info_service_client::MintInfoServiceClient;
use cdk_mint_rpc::info::GetInfoRequest;
use cdk_mint_rpc::MintRPCServer;
use tokio::time::{sleep, timeout, Duration};
use tonic::transport::Channel;

async fn create_test_rpc_server(port: u16) -> MintRPCServer {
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

    MintRPCServer::new("127.0.0.1", port, mint).expect("create RPC server")
}

#[tokio::test]
async fn test_server_accepts_requests_without_version_header() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test RPC port");
    let addr = listener.local_addr().expect("test RPC address");
    drop(listener);

    let mut server = create_test_rpc_server(addr.port()).await;
    server.start(None).await.expect("RPC server should start");

    let endpoint = Channel::from_shared(format!("http://{addr}")).expect("valid RPC endpoint");
    let channel = timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(channel) = endpoint.connect().await {
                break channel;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("RPC server should accept connections");

    MintInfoServiceClient::new(channel)
        .get_info(GetInfoRequest {})
        .await
        .expect("request without version header should succeed");

    timeout(Duration::from_secs(5), server.stop())
        .await
        .expect("RPC server should stop in time")
        .expect("RPC server should stop cleanly");
}
