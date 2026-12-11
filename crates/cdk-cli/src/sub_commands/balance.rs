use std::collections::BTreeMap;

use anyhow::Result;
use cdk::nuts::CurrencyUnit;
use cdk::wallet::WalletRepository;
use cdk::Amount;

use crate::terminal::escape_control;

/// What one wallet holds, split by whether the mint still accepts the proofs
///
/// A wallet whose proofs all sit on expired keysets is spendable-zero, so the
/// two amounts stay apart and such a wallet is still listed.
pub struct MintBalance {
    /// Unit of both amounts
    pub unit: CurrencyUnit,
    /// Unspent balance the mint still accepts as input
    pub spendable: Amount,
    /// Balance stranded on expired keysets
    pub expired: Amount,
}

pub async fn balance(
    wallet_repository: &WalletRepository,
    unit: Option<&CurrencyUnit>,
) -> Result<()> {
    let mint_balances = mint_balances(wallet_repository, unit).await?;

    if mint_balances.is_empty() {
        return Ok(());
    }

    let mut spendable: BTreeMap<CurrencyUnit, Amount> = BTreeMap::new();
    let mut expired: BTreeMap<CurrencyUnit, Amount> = BTreeMap::new();
    for balance in &mint_balances {
        *spendable
            .entry(balance.unit.clone())
            .or_insert(Amount::ZERO) += balance.spendable;
        *expired.entry(balance.unit.clone()).or_insert(Amount::ZERO) += balance.expired;
    }
    expired.retain(|_, amount| *amount > Amount::ZERO);

    println!();
    print_totals("Total balance across all wallets", &spendable);
    if !expired.is_empty() {
        print_totals("Unspendable on expired keysets", &expired);
    }

    Ok(())
}

fn print_totals(label: &str, totals: &BTreeMap<CurrencyUnit, Amount>) {
    let entries: Vec<_> = totals.iter().collect();

    if let [(unit, total)] = entries.as_slice() {
        println!("{label}: {total} {}", escape_control(&unit.to_string()));
        return;
    }

    println!("{label}:");
    for (unit, total) in entries {
        println!("  {total} {}", escape_control(&unit.to_string()));
    }
}

pub async fn mint_balances(
    wallet_repository: &WalletRepository,
    target_unit: Option<&CurrencyUnit>,
) -> Result<Vec<MintBalance>> {
    let mut balances = Vec::new();

    for wallet in wallet_repository.get_wallets().await {
        if target_unit.is_some_and(|unit| wallet.unit != *unit) {
            continue;
        }

        let spendable = wallet.total_balance().await?;
        let expired = wallet.total_expired_balance().await?;
        if spendable == Amount::ZERO && expired == Amount::ZERO {
            continue;
        }

        let stranded = if expired > Amount::ZERO {
            format!(" (+{expired} unspendable on expired keysets)")
        } else {
            String::new()
        };
        println!(
            "{}: {} {spendable} {}{stranded}",
            balances.len(),
            escape_control(&wallet.mint_url.to_string()),
            escape_control(&wallet.unit.to_string())
        );

        balances.push(MintBalance {
            unit: wallet.unit.clone(),
            spendable,
            expired,
        });
    }

    Ok(balances)
}
