//! Compatibility helpers for pure in-process integration tests.
//!
//! New tests should prefer [`crate::harness::TestHarness`] directly, which
//! supports both direct and ephemeral HTTP transports and cleans up temporary
//! database directories automatically on drop.

use std::sync::Arc;

use anyhow::{anyhow, Result};
use bip39::Mnemonic;
use cdk::amount::SplitTarget;
use cdk::nuts::nut00::ProofsMethods;
use cdk::nuts::{CurrencyUnit, PaymentMethod};
use cdk::wallet::{Wallet, WalletBuilder};
use cdk::{Amount, Mint, StreamExt};
use tracing_subscriber::EnvFilter;

pub use crate::direct_connection::DirectMintConnection;
use crate::harness::{create_env_wallet_store_detached, MintDbKind, TestHarness};

/// Initialize tracing subscriber for integration tests.
pub fn setup_tracing() {
    let default_filter = "debug";

    let h2_filter = "h2=warn";
    let hyper_filter = "hyper=warn";
    let tower_filter = "tower=warn";
    let tokio_postgres = "tokio_postgres=warn";

    let env_filter = EnvFilter::new(format!(
        "{default_filter},{h2_filter},{hyper_filter},{tower_filter},{tokio_postgres}"
    ));

    // Ok if successful, Err if already initialized
    // Allows us to setup tracing at the start of several parallel tests
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();
}

/// Build and start a default pure test mint backed by the environment DB.
pub async fn create_and_start_test_mint() -> Result<Arc<Mint>> {
    Ok(TestHarness::builder().build().await?.into_mint_detached())
}

/// Build and start a pure test mint with the given input fee (`fee_ppk`).
pub async fn create_mint_with_fee(fee_ppk: u64) -> Result<Arc<Mint>> {
    Ok(TestHarness::builder()
        .input_fee_ppk(fee_ppk)
        .build()
        .await?
        .into_mint_detached())
}

/// Build and start a pure test mint with optional `(max_inputs, max_outputs)` limits.
pub async fn create_mint_with_limits(limits: Option<(usize, usize)>) -> Result<Arc<Mint>> {
    let mut builder = TestHarness::builder();
    if let Some((max_inputs, max_outputs)) = limits {
        builder = builder.limits(max_inputs, max_outputs);
    }
    Ok(builder.build().await?.into_mint_detached())
}

/// Build and start an in-memory test mint without reading `CDK_TEST_DB_TYPE`,
/// so callers do not need to set (and mutate) that process-global variable.
pub async fn create_and_start_in_memory_test_mint() -> Result<Arc<Mint>> {
    Ok(TestHarness::builder()
        .mint_db(MintDbKind::Memory)
        .build()
        .await?
        .into_mint_detached())
}

/// Create a test wallet connected directly to a mint with a random seed.
pub async fn create_test_wallet_for_mint(mint: Arc<Mint>) -> Result<Wallet> {
    let seed = Mnemonic::generate(12)?.to_seed_normalized("");
    create_test_wallet_for_mint_with_seed(mint, seed).await
}

/// Create a test wallet connected directly to a mint with a specific seed.
///
/// Useful for restore tests where two wallets must share the same seed.
pub async fn create_test_wallet_for_mint_with_seed(
    mint: Arc<Mint>,
    seed: [u8; 64],
) -> Result<Wallet> {
    let connector = DirectMintConnection::new(Arc::clone(&mint));

    let mint_info = mint.mint_info().await?;
    let mint_url = mint_info
        .urls
        .as_ref()
        .ok_or(anyhow!("Test mint URLs list is unset"))?
        .first()
        .ok_or(anyhow!("Test mint has empty URLs list"))?;

    let localstore = create_env_wallet_store_detached().await?;

    let wallet = WalletBuilder::new()
        .mint_url(mint_url.parse().unwrap())
        .unit(CurrencyUnit::Sat)
        .localstore(localstore)
        .seed(seed)
        .client(connector)
        .use_http_subscription()
        .build()?;

    Ok(wallet)
}

/// Fund `wallet` with `amount` sats via `BOLT11` and return the minted total.
pub async fn fund_wallet(
    wallet: &Wallet,
    amount: u64,
    split_target: Option<SplitTarget>,
) -> Result<Amount> {
    let desired_amount = Amount::from(amount);
    let quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(desired_amount), None, None)
        .await?;

    Ok(wallet
        .proof_stream(quote, split_target.unwrap_or_default(), None)
        .next()
        .await
        .expect("proofs")?
        .total_amount()?)
}
