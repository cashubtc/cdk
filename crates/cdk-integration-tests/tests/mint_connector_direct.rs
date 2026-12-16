//! `MintConnector` suite over the in-process `DirectMintConnection` backend.

use cdk_integration_tests::direct_connection::DirectMintConnection;
use cdk_integration_tests::harness::{MintDbKind, TestHarness};
use cdk_integration_tests::mint_connector_test;

async fn make_direct(_test_name: &str) -> DirectMintConnection {
    TestHarness::builder()
        .mint_db(MintDbKind::Memory)
        .build()
        .await
        .expect("build test harness")
        .direct_connector()
}

mint_connector_test!(make_direct);
