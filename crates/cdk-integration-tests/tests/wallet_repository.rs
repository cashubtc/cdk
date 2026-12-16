//! Integration tests for `WalletRepository`
//!
//! These tests verify `WalletRepository` functionality over an ephemeral
//! in-process `cdk-axum` HTTP server via [`TestHarness`]:
//! - Basic mint/melt operations across mints
//! - Token receive (trusted and previously unadded mints) and send operations
//! - Per-unit balance filtering, proofs, transactions, and restore

use std::str::FromStr;

use bip39::Mnemonic;
use cdk::amount::{Amount, SplitTarget};
use cdk::mint_url::MintUrl;
use cdk::nuts::nut00::{KnownMethod, ProofsMethods};
use cdk::nuts::{CurrencyUnit, MeltQuoteState, MintQuoteState, PaymentMethod, Token};
use cdk::wallet::{ReceiveOptions, SendOptions, WalletRepository};
use cdk_common::wallet::WalletKey;
use cdk_fake_wallet::create_fake_invoice;
use cdk_integration_tests::harness::TestHarness;

/// Helper to fund a `WalletRepository` at a specific mint.
async fn fund_wallet_repository(
    repo: &WalletRepository,
    mint_url: &MintUrl,
    amount: Amount,
) -> Amount {
    let wallet = repo
        .get_wallet(mint_url, &CurrencyUnit::Sat)
        .await
        .expect("wallet not found");
    let mint_quote = wallet
        .mint_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            Some(amount),
            None,
            None,
        )
        .await
        .unwrap();

    let proofs = wallet
        .wait_and_mint_quote(
            mint_quote,
            SplitTarget::default(),
            None,
            std::time::Duration::from_secs(60),
        )
        .await
        .expect("mint failed");

    proofs.total_amount().unwrap()
}

/// Test the direct `mint()` function via `WalletRepository`.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_mint() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let wallet_repository = harness
        .create_wallet_repository()
        .await
        .expect("create wallet repository");

    let mint_url = harness.mint_url().clone();
    wallet_repository
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    let wallet = wallet_repository
        .get_wallet(&mint_url, &CurrencyUnit::Sat)
        .await
        .expect("failed to get wallet");

    let mint_quote = wallet
        .mint_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            Some(100.into()),
            None,
            None,
        )
        .await
        .unwrap();

    let mut quote_status = wallet
        .check_mint_quote_status(&mint_quote.id)
        .await
        .unwrap();

    let timeout = tokio::time::Duration::from_secs(30);
    let start = tokio::time::Instant::now();
    while quote_status.state != MintQuoteState::Paid && quote_status.state != MintQuoteState::Issued
    {
        if start.elapsed() > timeout {
            panic!(
                "Timeout waiting for quote to be paid, state: {:?}",
                quote_status.state
            );
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        quote_status = wallet
            .check_mint_quote_status(&mint_quote.id)
            .await
            .unwrap();
    }

    let proofs = wallet
        .mint(&mint_quote.id, SplitTarget::default(), None)
        .await
        .unwrap();

    let minted_amount = proofs.total_amount().unwrap();
    assert_eq!(minted_amount, 100.into(), "Should mint exactly 100 sats");

    let balances = wallet_repository.total_balance().await.unwrap();
    let balance = balances
        .get(&CurrencyUnit::Sat)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert_eq!(balance, 100.into(), "Total balance should be 100 sats");
}

/// Test melting from a wallet managed by `WalletRepository`.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_melt_auto_select() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let wallet_repository = harness
        .create_wallet_repository()
        .await
        .expect("create wallet repository");

    let mint_url = harness.mint_url().clone();
    wallet_repository
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    let funded_amount = fund_wallet_repository(&wallet_repository, &mint_url, 100.into()).await;
    assert_eq!(funded_amount, 100.into());

    let invoice = create_fake_invoice(50_000, String::new());

    let wallet = wallet_repository
        .get_wallet(&mint_url, &CurrencyUnit::Sat)
        .await
        .unwrap();
    let melt_quote = wallet
        .melt_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            invoice.to_string(),
            None,
            None,
        )
        .await
        .unwrap();
    let melt_result = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap()
        .confirm()
        .await
        .unwrap();

    assert_eq!(
        melt_result.state(),
        MeltQuoteState::Paid,
        "Melt should be paid"
    );
    assert_eq!(melt_result.amount(), 50.into(), "Should melt 50 sats");

    let balances = wallet_repository.total_balance().await.unwrap();
    let balance = balances
        .get(&CurrencyUnit::Sat)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert!(
        balance < 100.into(),
        "Balance should be less than 100 after melt"
    );
}

/// Test receiving a token between two `WalletRepository` instances sharing a trusted mint.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_receive() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let sender_repo = harness
        .create_wallet_repository()
        .await
        .expect("create sender repository");
    let mint_url = harness.mint_url().clone();
    sender_repo
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    let funded_amount = fund_wallet_repository(&sender_repo, &mint_url, 100.into()).await;
    assert_eq!(funded_amount, 100.into());

    let sender_wallet = sender_repo
        .get_wallet(&mint_url, &CurrencyUnit::Sat)
        .await
        .unwrap();
    let prepared_send = sender_wallet
        .prepare_send(50.into(), SendOptions::default())
        .await
        .unwrap();

    let token = prepared_send.confirm(None).await.unwrap();
    let token_string = token.to_string();

    let receiver_repo = harness
        .create_wallet_repository()
        .await
        .expect("create receiver repository");
    receiver_repo
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    let receiver_wallet = receiver_repo
        .get_wallet(&mint_url, &CurrencyUnit::Sat)
        .await
        .unwrap();
    let received_amount = receiver_wallet
        .receive(&token_string, ReceiveOptions::default())
        .await
        .unwrap();

    assert!(
        received_amount > Amount::ZERO,
        "Should receive some amount, got {:?}",
        received_amount
    );

    let receiver_balances = receiver_repo.total_balance().await.unwrap();
    let receiver_balance = receiver_balances
        .get(&CurrencyUnit::Sat)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert!(
        receiver_balance > Amount::ZERO,
        "Receiver should have balance"
    );

    let sender_balances = sender_repo.total_balance().await.unwrap();
    let sender_balance = sender_balances
        .get(&CurrencyUnit::Sat)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert!(
        sender_balance < 100.into(),
        "Sender balance should be less than 100 after send"
    );
}

/// Test receiving a token from a mint that has not yet been added to the receiver's
/// `WalletRepository`:
/// 1. `has_mint` is `false` and `get_wallet` rejects the unknown mint
/// 2. `get_token_data` rejects the token until the mint is registered
/// 3. `get_or_create_wallet` creates and registers the wallet on demand
/// 4. `receive` succeeds and credits the receiver's balance
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_receive_untrusted() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let sender_repo = harness
        .create_wallet_repository()
        .await
        .expect("create sender repository");
    let mint_url = harness.mint_url().clone();
    sender_repo
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    let funded_amount = fund_wallet_repository(&sender_repo, &mint_url, 100.into()).await;
    assert_eq!(funded_amount, 100.into());

    let sender_wallet = sender_repo
        .get_wallet(&mint_url, &CurrencyUnit::Sat)
        .await
        .unwrap();
    let prepared_send = sender_wallet
        .prepare_send(50.into(), SendOptions::default())
        .await
        .unwrap();

    let token = prepared_send.confirm(None).await.unwrap();
    let token_string = token.to_string();

    // Receiver repository does not have this mint registered yet
    let receiver_repo = harness
        .create_wallet_repository()
        .await
        .expect("create receiver repository");
    assert!(
        !receiver_repo.has_mint(&mint_url).await,
        "Untrusted mint must not be present before opt-in"
    );
    assert!(
        matches!(
            receiver_repo
                .get_wallet(&mint_url, &CurrencyUnit::Sat)
                .await,
            Err(cdk::Error::UnknownWallet(_))
        ),
        "get_wallet must reject an unknown mint with UnknownWallet"
    );

    let parsed_token = Token::from_str(&token_string).unwrap();
    assert!(
        matches!(
            receiver_repo.get_token_data(&parsed_token).await,
            Err(cdk::Error::UnknownWallet(_))
        ),
        "get_token_data must reject a token from an unknown mint"
    );

    // Opt in via get_or_create_wallet, inspect token data, and receive
    let receiver_wallet = receiver_repo
        .get_or_create_wallet(
            parsed_token.mint_url().unwrap(),
            parsed_token.unit().unwrap_or_default(),
            None,
        )
        .await
        .expect("get_or_create_wallet should register the mint");
    assert!(
        receiver_repo.has_mint(&mint_url).await,
        "Mint should now be registered in receiver repository"
    );

    let token_data = receiver_repo.get_token_data(&parsed_token).await.unwrap();
    assert_eq!(token_data.mint_url, mint_url);
    assert_eq!(token_data.value, 50.into());

    let received_amount = receiver_wallet
        .receive(&token_string, ReceiveOptions::default())
        .await
        .unwrap();

    assert_eq!(received_amount, 50.into(), "Should receive 50 sats");
    let balances = receiver_repo.total_balance().await.unwrap();
    assert_eq!(balances.get(&CurrencyUnit::Sat), Some(&received_amount));
}

/// Test `prepare_send()` happy path and `get_token_data()`.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_prepare_send_happy_path() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let wallet_repository = harness
        .create_wallet_repository()
        .await
        .expect("create wallet repository");

    let mint_url = harness.mint_url().clone();
    wallet_repository
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    let funded_amount = fund_wallet_repository(&wallet_repository, &mint_url, 100.into()).await;
    assert_eq!(funded_amount, 100.into());

    let wallet = wallet_repository
        .get_wallet(&mint_url, &CurrencyUnit::Sat)
        .await
        .unwrap();
    let prepared_send = wallet
        .prepare_send(50.into(), SendOptions::default())
        .await
        .unwrap();

    let token = prepared_send.confirm(None).await.unwrap();
    let token_string = token.to_string();

    let parsed_token = Token::from_str(&token_string).unwrap();
    let token_mint_url = parsed_token.mint_url().unwrap();
    assert_eq!(token_mint_url, mint_url, "Token mint URL should match");

    let token_data = wallet_repository
        .get_token_data(&parsed_token)
        .await
        .unwrap();
    assert_eq!(token_data.value, 50.into(), "Token value should be 50 sats");

    let balances = wallet_repository.total_balance().await.unwrap();
    let balance = balances
        .get(&CurrencyUnit::Sat)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert_eq!(balance, 50.into(), "Remaining balance should be 50 sats");
}

/// Test `get_balances()` across multiple operations.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_get_balances() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let wallet_repository = harness
        .create_wallet_repository()
        .await
        .expect("create wallet repository");

    let mint_url = harness.mint_url().clone();
    wallet_repository
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    let balances = wallet_repository.get_balances().await.unwrap();
    let initial_balance = balances
        .get(&WalletKey::new(mint_url.clone(), CurrencyUnit::Sat))
        .cloned()
        .unwrap_or(Amount::ZERO);
    assert_eq!(initial_balance, Amount::ZERO, "Initial balance should be 0");

    fund_wallet_repository(&wallet_repository, &mint_url, 100.into()).await;

    let balances = wallet_repository.get_balances().await.unwrap();
    let balance = balances
        .get(&WalletKey::new(mint_url.clone(), CurrencyUnit::Sat))
        .cloned()
        .unwrap_or(Amount::ZERO);
    assert_eq!(balance, 100.into(), "Balance should be 100 sats");

    let total_balances = wallet_repository.total_balance().await.unwrap();
    let total = total_balances
        .get(&CurrencyUnit::Sat)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert_eq!(total, 100.into(), "Total balance should match");
}

/// Test `get_balances_for_unit()` filters correctly by currency unit.
///
/// Regression test for issue #2323.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_get_balances_for_unit() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let wallet_repository = harness
        .create_wallet_repository()
        .await
        .expect("create wallet repository");

    let mint_url = harness.mint_url().clone();
    let second_mint_url = MintUrl::from_str("http://second-mint.example.com:3338/v1")
        .expect("invalid second mint url");

    wallet_repository
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add first mint");
    wallet_repository
        .create_wallet(second_mint_url.clone(), CurrencyUnit::Sat, None)
        .await
        .expect("failed to create second mint wallet");

    fund_wallet_repository(&wallet_repository, &mint_url, 100.into()).await;

    let sat_balances = wallet_repository
        .get_balances_for_unit(&CurrencyUnit::Sat)
        .await
        .expect("get_balances_for_unit failed");

    assert_eq!(sat_balances.len(), 2, "Should have 2 Sat wallets");
    assert_eq!(
        sat_balances
            .get(&WalletKey::new(mint_url.clone(), CurrencyUnit::Sat))
            .cloned()
            .unwrap_or(Amount::ZERO),
        100.into(),
        "First mint should have 100 sats"
    );
    assert_eq!(
        sat_balances
            .get(&WalletKey::new(second_mint_url.clone(), CurrencyUnit::Sat))
            .cloned()
            .unwrap_or(Amount::ZERO),
        Amount::ZERO,
        "Second mint should have 0 sats"
    );

    let msat_balances = wallet_repository
        .get_balances_for_unit(&CurrencyUnit::Msat)
        .await
        .expect("get_balances_for_unit failed");

    assert!(msat_balances.is_empty(), "Should have no Msat wallets");

    let all_balances = wallet_repository.get_balances().await.unwrap();
    assert!(
        all_balances.len() >= sat_balances.len(),
        "get_balances() should return at least as many wallets as get_balances_for_unit(Sat)"
    );
    for (key, amount) in &sat_balances {
        assert_eq!(
            all_balances.get(key),
            Some(amount),
            "sat_balances entry should be present in all_balances"
        );
    }
}

/// Test `list_proofs()` function.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_list_proofs() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let wallet_repository = harness
        .create_wallet_repository()
        .await
        .expect("create wallet repository");

    let mint_url = harness.mint_url().clone();
    wallet_repository
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    let proofs = wallet_repository.list_proofs().await.unwrap();
    let mint_proofs = proofs
        .get(&WalletKey::new(mint_url.clone(), CurrencyUnit::Sat))
        .cloned()
        .unwrap_or_default();
    assert!(mint_proofs.is_empty(), "Should have no proofs initially");

    fund_wallet_repository(&wallet_repository, &mint_url, 100.into()).await;

    let proofs = wallet_repository.list_proofs().await.unwrap();
    let mint_proofs = proofs
        .get(&WalletKey::new(mint_url.clone(), CurrencyUnit::Sat))
        .cloned()
        .unwrap_or_default();
    assert!(!mint_proofs.is_empty(), "Should have proofs after minting");

    let proof_total: Amount = mint_proofs.total_amount().unwrap();
    assert_eq!(proof_total, 100.into(), "Proof total should be 100 sats");
}

/// Test mint management functions (`add_wallet`, `remove_wallet`, `has_mint`).
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_mint_management() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let wallet_repository = harness
        .create_wallet_repository()
        .await
        .expect("create wallet repository");

    let mint_url = harness.mint_url().clone();

    assert!(
        !wallet_repository.has_mint(&mint_url).await,
        "Mint should not be in wallet initially"
    );

    wallet_repository
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    assert!(
        wallet_repository.has_mint(&mint_url).await,
        "Mint should be in wallet after adding"
    );

    let wallets = wallet_repository.get_wallets().await;
    assert!(!wallets.is_empty(), "Should have at least one wallet");

    let wallet = wallet_repository
        .get_wallet(&mint_url, &CurrencyUnit::Sat)
        .await;
    assert!(wallet.is_ok(), "Should be able to get wallet for mint");

    let mint_wallets = wallet_repository.get_wallets_for_mint(&mint_url).await;
    for wallet in mint_wallets {
        wallet_repository
            .remove_wallet(mint_url.clone(), wallet.unit.clone())
            .await
            .unwrap();
    }

    assert!(
        !wallet_repository.has_mint(&mint_url).await,
        "Mint should not be in wallet after removal"
    );
}

/// Test `check_all_mint_quotes()` function.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_check_all_mint_quotes() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let wallet_repository = harness
        .create_wallet_repository()
        .await
        .expect("create wallet repository");

    let mint_url = harness.mint_url().clone();
    wallet_repository
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    let wallet = wallet_repository
        .get_wallet(&mint_url, &CurrencyUnit::Sat)
        .await
        .unwrap();

    let mint_quote = wallet
        .mint_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            Some(100.into()),
            None,
            None,
        )
        .await
        .unwrap();

    let mut quote_status = wallet
        .check_mint_quote_status(&mint_quote.id)
        .await
        .unwrap();

    let timeout = tokio::time::Duration::from_secs(30);
    let start = tokio::time::Instant::now();
    while quote_status.state != MintQuoteState::Paid && quote_status.state != MintQuoteState::Issued
    {
        if start.elapsed() > timeout {
            panic!(
                "Timeout waiting for quote to be paid, state: {:?}",
                quote_status.state
            );
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        quote_status = wallet
            .check_mint_quote_status(&mint_quote.id)
            .await
            .unwrap();
    }

    let minted_amount = wallet_repository
        .check_all_mint_quotes(Some(mint_url.clone()))
        .await
        .unwrap();

    assert_eq!(
        minted_amount,
        100.into(),
        "Should mint 100 sats from paid quote"
    );

    let balances = wallet_repository.total_balance().await.unwrap();
    let balance = balances
        .get(&CurrencyUnit::Sat)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert_eq!(balance, 100.into(), "Balance should be 100 sats");
}

/// Test `restore()` function across fresh storage with the same seed.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_restore() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
    let mint_url = harness.mint_url().clone();

    {
        let wallet1 = harness
            .create_wallet_repository_with_seed(seed)
            .await
            .expect("failed to create wallet");

        wallet1
            .add_wallet(mint_url.clone())
            .await
            .expect("failed to add mint");

        let funded = fund_wallet_repository(&wallet1, &mint_url, 100.into()).await;
        assert_eq!(funded, 100.into());
    }

    let wallet2 = harness
        .create_wallet_repository_with_seed(seed)
        .await
        .expect("failed to create wallet");

    wallet2
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    let balances_before = wallet2.total_balance().await.unwrap();
    let balance_before = balances_before
        .get(&CurrencyUnit::Sat)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert_eq!(balance_before, Amount::ZERO, "Should start with no balance");

    let wallet = wallet2
        .get_wallet(&mint_url, &CurrencyUnit::Sat)
        .await
        .unwrap();
    let restored = wallet.restore().await.unwrap();
    assert_eq!(restored.unspent, 100.into(), "Should restore 100 sats");
}

/// Test melting with explicit mint selection.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_melt_with_mint() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let wallet_repository = harness
        .create_wallet_repository()
        .await
        .expect("create wallet repository");

    let mint_url = harness.mint_url().clone();
    wallet_repository
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    fund_wallet_repository(&wallet_repository, &mint_url, 100.into()).await;

    let invoice = create_fake_invoice(50_000, String::new());

    let wallet = wallet_repository
        .get_wallet(&mint_url, &CurrencyUnit::Sat)
        .await
        .unwrap();

    let melt_quote = wallet
        .melt_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            invoice.to_string(),
            None,
            None,
        )
        .await
        .unwrap();
    let melt_result = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap()
        .confirm()
        .await
        .unwrap();

    assert_eq!(
        melt_result.state(),
        MeltQuoteState::Paid,
        "Melt should be paid"
    );

    let quote_status = wallet
        .check_melt_quote_status(&melt_quote.id)
        .await
        .unwrap();

    assert_eq!(
        quote_status.state,
        MeltQuoteState::Paid,
        "Quote status should be paid"
    );
}

/// Test `list_transactions()` across mint and melt operations.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_repository_list_transactions() {
    let harness = TestHarness::start_http().await.expect("start http harness");
    let wallet_repository = harness
        .create_wallet_repository()
        .await
        .expect("create wallet repository");

    let mint_url = harness.mint_url().clone();
    wallet_repository
        .add_wallet(mint_url.clone())
        .await
        .expect("failed to add mint");

    fund_wallet_repository(&wallet_repository, &mint_url, 100.into()).await;

    let transactions = wallet_repository.list_transactions(None).await.unwrap();
    assert!(
        !transactions.is_empty(),
        "Should have at least one transaction after minting"
    );

    let wallet = wallet_repository
        .get_wallet(&mint_url, &CurrencyUnit::Sat)
        .await
        .unwrap();

    let invoice = create_fake_invoice(50_000, String::new());
    let melt_quote = wallet
        .melt_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            invoice.to_string(),
            None,
            None,
        )
        .await
        .unwrap();
    wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap()
        .confirm()
        .await
        .unwrap();

    let transactions_after = wallet_repository.list_transactions(None).await.unwrap();
    assert!(
        transactions_after.len() > transactions.len(),
        "Should have more transactions after melt"
    );
}
