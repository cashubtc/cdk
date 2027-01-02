//! Tests for the CLN and LND expose_private_channels feature
//!
//! Verifies that when expose_private_channels is enabled, bolt11 invoices
//! include route hints for private (unannounced) channels.
//!
//! CLN topology:
//!   CLN-1 has public channels (to LND-1, LND-2) and a private channel (to CLN-2).
//!   With expose_private_channels=true, private channels become route hint
//!   candidates. CLN selects among all candidates per invoice, so the private
//!   channel may not appear in every invoice but must appear in at least one.
//!
//! LND topology:
//!   LND-1 has a public channel and a private channel to LND-2.
//!
//! Requires regtest environment with CLN and LND nodes running.

use std::str::FromStr;
use std::time::Duration;

use anyhow::Result;
use cashu::Bolt11Invoice;
use cdk::nuts::CurrencyUnit;
use cdk_common::payment::{Bolt11IncomingPaymentOptions, IncomingPaymentOptions, MintPayment};
use cdk_integration_tests::init_regtest::{
    create_cln_backend_with_options, create_lnd_backend, generate_block, get_cln_dir,
    get_lnd_cert_file_path, get_lnd_dir, get_lnd_macaroon_path, init_bitcoin_client, LND_RPC_ADDR,
    LND_TWO_RPC_ADDR,
};
use cdk_integration_tests::ln_regtest::ln_client::{ClnClient, LightningClient, LndClient};

fn get_work_dir() -> std::path::PathBuf {
    match std::env::var("CDK_ITESTS_DIR") {
        Ok(dir) => std::path::PathBuf::from(dir),
        Err(_) => panic!("CDK_ITESTS_DIR not set"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_expose_private_channels() -> Result<()> {
    // Skip if not in regtest environment
    if std::env::var("CDK_TEST_REGTEST").is_err() {
        return Ok(());
    }

    let work_dir = get_work_dir();

    // Connect to CLN-1 and CLN-2
    let cln_one_dir = get_cln_dir(&work_dir, "one");
    let cln_two_dir = get_cln_dir(&work_dir, "two");

    let cln_one = ClnClient::new(cln_one_dir, None).await?;
    let cln_two = ClnClient::new(cln_two_dir, None).await?;

    // Open a private channel from CLN-1 to CLN-2
    let cln_two_info = cln_two.get_connect_info().await?;
    cln_one
        .connect_peer(
            cln_two_info.pubkey.clone(),
            cln_two_info.address.clone(),
            cln_two_info.port,
        )
        .await
        .ok(); // May already be connected

    // Only open private channel if it doesn't already exist
    if let Err(e) = cln_one
        .open_private_channel(100_000, &cln_two_info.pubkey, Some(50_000))
        .await
    {
        println!("Private channel already exists or could not be opened: {e}");
    } else {
        // Mine blocks to confirm the new channel
        let bitcoin_client = init_bitcoin_client()?;
        generate_block(&bitcoin_client)?;
    }

    // Wait for channels to be active
    cln_one.wait_channels_active().await?;

    // Create backend with expose_private_channels = true
    let cln_backend = create_cln_backend_with_options(&cln_one, true).await?;

    let max_attempts = 100;
    let mut found = false;

    for i in 0..max_attempts {
        let amount = cdk_common::amount::Amount::new(10_000, CurrencyUnit::Msat);
        let response = cln_backend
            .create_incoming_payment_request(IncomingPaymentOptions::Bolt11(
                Bolt11IncomingPaymentOptions {
                    amount,
                    description: Some(format!("test exposed {i}")),
                    unix_expiry: None,
                },
            ))
            .await?;

        let invoice = Bolt11Invoice::from_str(&response.request)?;
        let hints = invoice.route_hints();

        let has_private_channel_hint = hints.iter().any(|hint| {
            hint.0
                .iter()
                .any(|hop| hop.src_node_id.to_string() == cln_two_info.pubkey)
        });

        println!(
            "Invoice {i}: private_channel_hint={has_private_channel_hint}, total_hints={}",
            hints.len()
        );

        if has_private_channel_hint {
            println!("Private channel hint found on attempt {i}");
            found = true;
            break;
        }
    }

    assert!(
        found,
        "None of {max_attempts} invoices included the private channel route hint. \
         expose_private_channels=true should make private channels route hint candidates."
    );

    Ok(())
}

async fn lnd_client(name: &str, rpc_addr: &str) -> Result<LndClient> {
    let dir = get_lnd_dir(&get_work_dir(), name);
    LndClient::new(
        format!("https://{rpc_addr}"),
        get_lnd_cert_file_path(&dir),
        get_lnd_macaroon_path(&dir),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_lnd_expose_private_channels() -> Result<()> {
    // Skip if not in regtest environment
    if std::env::var("CDK_TEST_REGTEST").is_err() {
        return Ok(());
    }

    let lnd_one = lnd_client("one", LND_RPC_ADDR).await?;
    let lnd_two = lnd_client("two", LND_TWO_RPC_ADDR).await?;
    let lnd_two_pubkey = lnd_two.get_connect_info().await?.pubkey;

    // LND only hints channels that can receive the invoice amount, so push some
    // of the balance to LND-2.
    lnd_one
        .open_private_channel(100_000, &lnd_two_pubkey, Some(50_000))
        .await?;
    generate_block(&init_bitcoin_client()?)?;

    let options = || {
        IncomingPaymentOptions::Bolt11(Bolt11IncomingPaymentOptions {
            amount: cdk_common::amount::Amount::new(10_000, CurrencyUnit::Msat),
            description: None,
            unix_expiry: None,
        })
    };

    // The new channel takes a moment to become active, so retry until it is hinted.
    let exposed = create_lnd_backend(&lnd_one)
        .await?
        .with_expose_private_channels(true);
    let mut hinted = false;
    for _ in 0..60 {
        let response = exposed.create_incoming_payment_request(options()).await?;
        hinted = Bolt11Invoice::from_str(&response.request)?
            .route_hints()
            .iter()
            .flat_map(|hint| hint.0.iter())
            .any(|hop| hop.src_node_id.to_string() == lnd_two_pubkey);
        if hinted {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(hinted, "invoice should hint the private channel to LND-2");

    // The same channel must stay undisclosed by default.
    let response = create_lnd_backend(&lnd_one)
        .await?
        .create_incoming_payment_request(options())
        .await?;
    assert!(Bolt11Invoice::from_str(&response.request)?
        .route_hints()
        .is_empty());

    Ok(())
}
