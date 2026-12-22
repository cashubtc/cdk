//! Sign disposable quote lookups for the manual FakeWallet lab.

use std::num::NonZeroU64;
use std::path::PathBuf;

use anyhow::{Context, Result};
use cashu::nuts::nutxx::PostMintQuotesByPubkeyRequest;
use cashu::{MintInfo, PaymentMethod, PublicKey, SecretKey};
use cdk_common::util::unix_time;
use cdk_http_client::{Async, Transport};
use clap::Parser;

#[derive(Parser)]
struct Args {
    /// Base URL of the disposable mint.
    #[arg(long, default_value = "http://127.0.0.1:18086")]
    mint: String,
    /// Payment method in the lookup endpoint.
    #[arg(long, default_value = "bolt11")]
    method: String,
    /// Ordered fixture signing keys selected by scalar.
    #[arg(long, value_delimiter = ',', default_value = "3,6")]
    keys: Vec<NonZeroU64>,
    /// Disposable mnemonic file from which to derive the requested counters.
    #[arg(long, requires = "counters")]
    seed_file: Option<PathBuf>,
    /// Ordered fixture counters for the supplied mnemonic.
    #[arg(long, value_delimiter = ',', requires = "seed_file")]
    counters: Vec<u64>,
    /// Derive fixture keys in this historical NUT-13 type 0x04 scope.
    #[arg(long, requires = "seed_file")]
    historical_mint_identity: Option<PublicKey>,
    /// Return only quotes with a paid, unissued balance.
    #[arg(long)]
    only_mintable: bool,
    #[arg(long)]
    limit: Option<NonZeroU64>,
    #[arg(long)]
    cursor: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let url = format!("{}/v1/info", args.mint.trim_end_matches('/')).parse()?;
    let info: MintInfo = Async::default()
        .http_get(url, None)
        .await?
        .json_or_status_error()?;
    let keys = match args.seed_file {
        Some(path) => {
            let mnemonic = std::fs::read_to_string(path)?.parse::<bip39::Mnemonic>()?;
            let seed = mnemonic.to_seed_normalized("");
            args.counters
                .iter()
                .map(|counter| match args.historical_mint_identity {
                    Some(identity) => Ok(cashu::nuts::nut13::derive_v3_quote_lock_key(
                        &seed, &identity, *counter,
                    )?),
                    None => Ok(cashu::nuts::nut20::derive_quote_locking_key(
                        &seed,
                        u32::try_from(*counter)?,
                    )?),
                })
                .collect::<Result<Vec<_>>>()?
        }
        None => args
            .keys
            .iter()
            .map(|scalar| SecretKey::from_hex(format!("{:064x}", scalar.get())))
            .collect::<Result<Vec<_>, _>>()?,
    };
    let mut request = PostMintQuotesByPubkeyRequest::sign(
        &PaymentMethod::from(args.method.as_str()),
        &info.pubkey.context("mint identity is missing")?,
        unix_time(),
        args.only_mintable,
        &keys,
    )?;
    request.limit = args.limit;
    request.cursor = args.cursor;
    println!("{}", serde_json::to_string(&request)?);
    Ok(())
}
