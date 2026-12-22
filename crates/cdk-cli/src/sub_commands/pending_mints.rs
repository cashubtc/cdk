use anyhow::{anyhow, bail, Result};
use cdk::amount::SplitTarget;
use cdk::nuts::nut00::ProofsMethods;
use cdk::wallet::types::MintQuote;
use cdk::wallet::{Wallet, WalletRepository};
use cdk::{Amount, Error};

use crate::terminal::escape_control;

pub async fn mint_pending(wallet_repository: &WalletRepository) -> Result<()> {
    let mut failed = 0;

    for wallet in wallet_repository.get_wallets().await {
        let (lines, wallet_failed) = claim_paid_quotes(&wallet).await?;
        for line in lines {
            println!("{line}");
        }
        failed += wallet_failed;
    }

    if failed > 0 {
        bail!("Mint quotes that could not be checked or claimed: {failed}");
    }

    Ok(())
}

/// Claims the wallet's paid mint quotes. Returns the lines to print and how many
/// quotes failed.
///
/// Quotes are claimed one at a time, so one that fails is reported without
/// holding back the rest. A NUT-29 batch would be rejected as a whole.
async fn claim_paid_quotes(wallet: &Wallet) -> Result<(Vec<String>, usize)> {
    let mut lines = Vec::new();
    let mut failed = 0;
    let mut claimed = Amount::ZERO;

    for quote in wallet.get_unissued_mint_quotes().await? {
        match claim_quote(wallet, &quote).await {
            Ok(amount) => {
                claimed = claimed
                    .checked_add(amount)
                    .ok_or_else(|| anyhow!("total claimed amount overflowed"))?;
            }
            Err(err) => {
                // An issued quote has nothing left to claim
                if !matches!(err, Error::IssuedQuote) {
                    failed += 1;
                }
                lines.push(format!(
                    "Quote {}: {}",
                    escape_control(&quote.id),
                    escape_control(&err.to_string())
                ));
            }
        }
    }

    lines.push(format!(
        "{}: claimed {claimed} {}",
        escape_control(&wallet.mint_url.to_string()),
        escape_control(&wallet.unit.to_string())
    ));

    Ok((lines, failed))
}

/// Claims whatever the mint reports as paid and not yet issued for `quote`.
async fn claim_quote(wallet: &Wallet, quote: &MintQuote) -> Result<Amount, Error> {
    let updated = wallet.check_mint_quote_status(&quote.id).await?;

    if updated.amount_mintable() == Amount::ZERO {
        // Issued since this wallet last looked, either to another wallet or by
        // an interrupted claim that has since been recovered.
        if updated.amount_issued > quote.amount_issued {
            return Err(Error::IssuedQuote);
        }
        return Ok(Amount::ZERO);
    }

    mint_paid_quote(wallet, &updated.id).await
}

/// Mints a quote that was paid when it was last checked.
async fn mint_paid_quote(wallet: &Wallet, quote_id: &str) -> Result<Amount, Error> {
    let proofs = wallet
        .mint(quote_id, SplitTarget::default(), None)
        .await
        .map_err(|err| match err {
            // Nothing is left to mint, so another run issued it since the check
            Error::AmountUndefined => Error::IssuedQuote,
            err => err,
        })?;

    Ok(proofs.total_amount()?)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::str::FromStr;
    use std::sync::Arc;

    use cdk::mint::{Mint, MintBuilder, MintMeltLimits};
    use cdk::mint_url::MintUrl;
    use cdk::nuts::{CurrencyUnit, PaymentMethod, SecretKey};
    use cdk::types::FeeReserve;
    use cdk::wallet::WalletRepositoryBuilder;
    use cdk_common::payment::{PaymentIdentifier, WaitPaymentResponse};
    use cdk_fake_wallet::FakeWallet;
    use lightning::bolt11_invoice::Bolt11Invoice;

    use super::*;

    /// Fake payments never arrive on their own during a test; see [`pay`].
    const PAYMENT_DELAY_SECS: u64 = 86_400;

    async fn start_mint() -> (Arc<Mint>, MintUrl) {
        let localstore = Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint store"));
        let mut builder = MintBuilder::new(localstore.clone());

        for unit in [CurrencyUnit::Sat, CurrencyUnit::Msat] {
            let backend = FakeWallet::new(
                FeeReserve {
                    min_fee_reserve: 0.into(),
                    percent_fee_reserve: 0.0,
                },
                HashMap::new(),
                HashSet::new(),
                PAYMENT_DELAY_SECS,
                unit.clone(),
            );
            builder
                .add_payment_processor(
                    unit,
                    PaymentMethod::BOLT11,
                    MintMeltLimits::new(1, 10_000),
                    Arc::new(backend),
                )
                .await
                .expect("payment processor");
        }

        let mint = builder
            .build_with_seed(localstore, &[1; 64])
            .await
            .expect("mint builds");
        let router = cdk_axum::create_mint_router(mint.clone(), vec!["bolt11".to_string()])
            .await
            .expect("mint router");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve mint") });

        let mint_url = MintUrl::from_str(&format!("http://{addr}")).expect("mint url");
        (mint, mint_url)
    }

    async fn repository_for(mint_url: &MintUrl, seed: [u8; 64]) -> WalletRepository {
        let localstore = cdk_sqlite::wallet::memory::empty()
            .await
            .expect("wallet store");
        let repository = WalletRepositoryBuilder::new()
            .localstore(Arc::new(localstore))
            .seed(seed)
            .build()
            .await
            .expect("wallet repository");
        repository
            .add_wallet(mint_url.clone())
            .await
            .expect("mint is added");
        repository
    }

    async fn wallet_for(
        repository: &WalletRepository,
        mint_url: &MintUrl,
        unit: CurrencyUnit,
    ) -> Arc<Wallet> {
        repository
            .get_wallet(mint_url, &unit)
            .await
            .expect("wallet")
    }

    async fn balance(wallet: &Wallet) -> Amount {
        wallet.total_balance().await.expect("balance")
    }

    async fn unissued_ids(wallet: &Wallet) -> Vec<String> {
        let quotes = wallet.get_unissued_mint_quotes().await.expect("quotes");
        quotes.into_iter().map(|quote| quote.id).collect()
    }

    async fn store(wallet: &Wallet, quote: &MintQuote) {
        wallet
            .localstore
            .add_mint_quote(quote.clone())
            .await
            .expect("quote is stored");
    }

    async fn new_quote(wallet: &Wallet, amount: u64) -> MintQuote {
        wallet
            .mint_quote(PaymentMethod::BOLT11, Some(amount.into()), None, None)
            .await
            .expect("mint quote")
    }

    /// Records a full payment of `quote` at the mint.
    async fn pay(mint: &Mint, quote: &MintQuote) {
        let invoice = Bolt11Invoice::from_str(&quote.request).expect("bolt11 invoice");
        let identifier = PaymentIdentifier::PaymentHash(*invoice.payment_hash().as_ref());
        mint.pay_mint_quote_for_request_id(WaitPaymentResponse {
            payment_id: identifier.to_string(),
            payment_identifier: identifier,
            payment_amount: quote
                .amount
                .expect("quote amount")
                .with_unit(quote.unit.clone()),
        })
        .await
        .expect("payment is recorded");
    }

    #[tokio::test]
    async fn mint_pending_claims_paid_quotes_once() {
        let (mint, mint_url) = start_mint().await;
        let repository = repository_for(&mint_url, [2; 64]).await;
        let sat_wallet = wallet_for(&repository, &mint_url, CurrencyUnit::Sat).await;
        let msat_wallet = wallet_for(&repository, &mint_url, CurrencyUnit::Msat).await;
        pay(&mint, &new_quote(&sat_wallet, 100).await).await;
        pay(&mint, &new_quote(&msat_wallet, 5_000).await).await;
        let unpaid = [new_quote(&sat_wallet, 50).await.id];

        // The second run has nothing left to claim
        for _ in 0..2 {
            mint_pending(&repository)
                .await
                .expect("mint-pending succeeds");

            assert_eq!(balance(&sat_wallet).await, Amount::from(100));
            assert_eq!(balance(&msat_wallet).await, Amount::from(5_000));
            assert_eq!(unissued_ids(&sat_wallet).await, unpaid);
        }
    }

    #[tokio::test]
    async fn failed_quotes_are_reported_and_do_not_stop_the_others() {
        let (mint, mint_url) = start_mint().await;
        let repository = repository_for(&mint_url, [2; 64]).await;
        let sat_wallet = wallet_for(&repository, &mint_url, CurrencyUnit::Sat).await;
        let msat_wallet = wallet_for(&repository, &mint_url, CurrencyUnit::Msat).await;
        for _ in 0..3 {
            pay(&mint, &new_quote(&sat_wallet, 10).await).await;
        }
        pay(&mint, &new_quote(&msat_wallet, 5_000).await).await;

        // Break the two quotes that are processed first, so the third is only
        // claimed if the command carries on.
        let mut quotes = sat_wallet.get_unissued_mint_quotes().await.expect("quotes");
        let issued = quotes.remove(0);
        let mut wrong_key = quotes.remove(0);

        let other_repository = repository_for(&mint_url, [3; 64]).await;
        let other_wallet = wallet_for(&other_repository, &mint_url, CurrencyUnit::Sat).await;
        store(&other_wallet, &issued).await;
        other_wallet
            .mint(&issued.id, SplitTarget::default(), None)
            .await
            .expect("quote is issued to the other wallet");

        wrong_key.secret_key = Some(SecretKey::generate());
        store(&sat_wallet, &wrong_key).await;

        let (lines, failed) = claim_paid_quotes(&sat_wallet).await.expect("report");
        assert_eq!(failed, 1, "an issued quote is not a failure");
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(
            lines[0],
            format!("Quote {}: Quote already issued", issued.id)
        );
        assert!(
            lines[1].starts_with(&format!("Quote {}: ", wrong_key.id)),
            "{lines:?}"
        );
        assert_eq!(lines[2], format!("{mint_url}: claimed 10 sat"));
        assert_eq!(balance(&sat_wallet).await, Amount::from(10));
        // The rejected quote is kept for another try
        assert_eq!(unissued_ids(&sat_wallet).await, [wrong_key.id]);

        assert_eq!(
            claim_paid_quotes(&msat_wallet).await.expect("report"),
            (vec![format!("{mint_url}: claimed 5000 msat")], 0)
        );
        assert!(mint_pending(&repository).await.is_err());
    }

    #[tokio::test]
    async fn quote_claimed_by_another_run_is_reported_as_issued() {
        let (mint, mint_url) = start_mint().await;
        let repository = repository_for(&mint_url, [2; 64]).await;
        let wallet = wallet_for(&repository, &mint_url, CurrencyUnit::Sat).await;
        let quote = new_quote(&wallet, 10).await;
        pay(&mint, &quote).await;

        // The other run finishes after this one saw the quote as paid
        let checked = wallet
            .check_mint_quote_status(&quote.id)
            .await
            .expect("status");
        assert_eq!(checked.amount_mintable(), Amount::from(10));
        mint_paid_quote(&wallet, &quote.id)
            .await
            .expect("other run claims the quote");

        let err = mint_paid_quote(&wallet, &quote.id)
            .await
            .expect_err("nothing is left to claim");
        assert!(matches!(err, Error::IssuedQuote), "{err}");
        assert_eq!(balance(&wallet).await, Amount::from(10));
    }
}
