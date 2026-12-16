//! `MintConnector` suite over a real `HttpClient` talking to a live in-process
//! `cdk-axum` server built on the same mint the direct backend uses. This is the
//! sanity check that the transport and the mint server speak the same language,
//! the same way `mint_db_test!` sanity-checks a database backend.

use cdk::wallet::HttpClient;
use cdk_integration_tests::harness::{MintDbKind, TestHarness, Transport};
use cdk_integration_tests::mint_connector_test;

/// Serve the real `cdk-axum` router over a fresh in-memory mint on an ephemeral
/// port and return an `HttpClient` pointed at it.
async fn make_http(_test_name: &str) -> HttpClient {
    TestHarness::builder()
        .transport(Transport::Http)
        .mint_db(MintDbKind::Memory)
        .build()
        .await
        .expect("build HTTP test harness")
        .into_detached_http_client()
}

mint_connector_test!(make_http);
