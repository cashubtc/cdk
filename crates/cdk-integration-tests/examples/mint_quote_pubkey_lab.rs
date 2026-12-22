//! Sign disposable quote lookups for the manual FakeWallet lab.

use std::num::NonZeroU64;

use anyhow::{Context, Result};
use cashu::nuts::nutxx::PostMintQuotesByPubkeyRequest;
use cashu::{MintInfo, PaymentMethod, SecretKey};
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
    let keys = args
        .keys
        .iter()
        .map(|scalar| SecretKey::from_hex(format!("{:064x}", scalar.get())))
        .collect::<Result<Vec<_>, _>>()?;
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
