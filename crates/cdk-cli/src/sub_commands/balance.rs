use std::collections::BTreeMap;

use anyhow::Result;
use cdk::nuts::CurrencyUnit;
use cdk::wallet::WalletRepository;
use cdk::Amount;

use crate::terminal::escape_control;

pub async fn balance(
    wallet_repository: &WalletRepository,
    target_unit: Option<&CurrencyUnit>,
) -> Result<()> {
    let mut listed = 0usize;
    let mut spendable_totals: BTreeMap<CurrencyUnit, Amount> = BTreeMap::new();
    let mut expired_totals: BTreeMap<CurrencyUnit, Amount> = BTreeMap::new();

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
            "{listed}: {} {spendable} {}{stranded}",
            escape_control(&wallet.mint_url.to_string()),
            escape_control(&wallet.unit.to_string())
        );
        listed += 1;

        *spendable_totals
            .entry(wallet.unit.clone())
            .or_insert(Amount::ZERO) += spendable;
        if expired > Amount::ZERO {
            *expired_totals
                .entry(wallet.unit.clone())
                .or_insert(Amount::ZERO) += expired;
        }
    }

    if listed == 0 {
        return Ok(());
    }

    println!();
    print_totals("Total balance across all wallets", &spendable_totals);
    if !expired_totals.is_empty() {
        print_totals("Unspendable on expired keysets", &expired_totals);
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
