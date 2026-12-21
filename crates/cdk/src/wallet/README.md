# CDK Wallet

The CDK [`Wallet`] is a high level Cashu wallet. The [`Wallet`] is for a single mint and single unit. Multiple [`Wallet`]s can be created to support multi mints and multi units.


## Keyset loading

Loading fresh mint information prefetches public keys for active, unexpired
keysets in the wallet's currency unit. Wallets sharing a mint cache reuse the
listing and verified keys. A lookup by ID fetches missing keys on demand,
including keys for historical proofs. An explicit `keysets(KeysetLoadPolicy::Refresh)`
call fetches every listed keyset for the wallet's unit.

Use `KeysetLoadPolicy::CacheOnly` for offline operations. To prepare for
offline use, request any historical keys you need while connected. Prefetch
is best effort, so a successful mint info request alone does not guarantee
that all keys are available.

## Example

### Create and Initialize [`Wallet`]

```rust
use std::sync::Arc;
use cdk::nuts::CurrencyUnit;
use cdk::wallet::Wallet;
use cdk_sqlite::wallet::memory;
use rand::random;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let seed = random::<[u8; 64]>();
    let mint_url = "https://testnut.cashudevkit.org";
    let unit = CurrencyUnit::Sat;

    let localstore = memory::empty().await?;
    let wallet = Wallet::new(mint_url, unit, Arc::new(localstore), seed, None)?;

    // Required: Recover crashed operations (swap, send, receive, melt)
    // This prevents proofs from being stuck in reserved states.
    let report = wallet.recover_incomplete_sagas().await?;
    println!("Recovered: {}, Compensated: {}, Skipped: {}, Failed: {}",
        report.recovered, report.compensated, report.skipped, report.failed);

    // Optional: Check and mint pending mint quotes (makes network calls)
    let minted = wallet.mint_unissued_quotes().await?;
    println!("Minted {} from pending quotes", minted);

    Ok(())
}
```
