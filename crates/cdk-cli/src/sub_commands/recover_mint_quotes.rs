use std::num::NonZeroU64;

use anyhow::{bail, Result};
use cdk::mint_url::MintUrl;
use cdk::nuts::{CurrencyUnit, PaymentMethod, PublicKey};
use cdk::wallet::quote_recovery::{CancellationToken, QuoteKeyDerivation, QuoteRecoveryRequest};
use cdk::wallet::WalletRepository;
use clap::{Args, ValueEnum};

use crate::utils::get_or_create_wallet;

#[derive(Clone, Copy, ValueEnum)]
enum Derivation {
    Nut20,
    #[value(name = "nut13-0x04")]
    Nut13,
}

#[derive(Args)]
pub struct RecoverMintQuotes {
    mint_url: MintUrl,
    #[arg(long, default_value = "bolt11")]
    method: String,
    #[arg(long)]
    from_counter: u64,
    #[arg(long)]
    to_counter: u64,
    #[arg(long)]
    batch_size: Option<NonZeroU64>,
    #[arg(long)]
    page_size: Option<NonZeroU64>,
    #[arg(long, value_enum, default_value = "nut20")]
    derivation: Derivation,
    #[arg(long)]
    historical_mint_identity: Option<PublicKey>,
    #[arg(long)]
    only_mintable: bool,
    #[arg(long)]
    import: bool,
}

pub async fn run(
    repository: &WalletRepository,
    args: &RecoverMintQuotes,
    unit: &CurrencyUnit,
) -> Result<()> {
    let derivation = match (args.derivation, args.historical_mint_identity) {
        (Derivation::Nut20, None) => QuoteKeyDerivation::Nut20,
        (Derivation::Nut13, Some(identity)) => QuoteKeyDerivation::Nut13(identity),
        _ => bail!("Use --historical-mint-identity with --derivation nut13-0x04"),
    };
    let wallet = get_or_create_wallet(repository, &args.mint_url, unit).await?;
    let cancellation = CancellationToken::new();
    let signal = cancellation.clone();
    let signal_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    let report = wallet
        .recover_mint_quotes(QuoteRecoveryRequest {
            method: PaymentMethod::from(args.method.as_str()),
            counters: args.from_counter..args.to_counter,
            derivation,
            batch_size: args.batch_size,
            page_size: args.page_size,
            only_mintable: args.only_mintable,
            import: args.import,
            cancellation: Some(cancellation),
        })
        .await;
    signal_task.abort();
    let report = report?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    if report.stopped.is_some() {
        bail!(
            "Recovery incomplete. Resume from counter {}",
            report.next_counter
        );
    }
    Ok(())
}
