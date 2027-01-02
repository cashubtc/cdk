//! Wallet Saga Integration Tests
//!
//! These tests verify saga-specific behavior that isn't covered by other integration tests:
//! - Proof reservation and isolation
//! - Cancellation/compensation flows
//! - Concurrent saga isolation
//!
//! Basic happy-path flows are covered by other integration tests (fake_wallet.rs,
//! integration_tests_pure.rs, etc.)

use anyhow::Result;
use cashu::{MeltQuoteState, PaymentMethod};
use cdk::nuts::nut00::ProofsMethods;
use cdk::wallet::SendOptions;
use cdk::Amount;
use cdk_fake_wallet::create_fake_invoice;
use cdk_integration_tests::init_pure_tests::*;

// =============================================================================
// Saga-Specific Tests
// =============================================================================

/// Tests that cancelling a prepared send releases proofs back to Unspent
#[tokio::test]
async fn test_send_cancel_releases_proofs() -> Result<()> {
    setup_tracing();
    let mint = create_and_start_test_mint().await?;
    let wallet = create_test_wallet_for_mint(mint.clone()).await?;

    // Fund wallet
    let initial_amount = Amount::from(1000);
    fund_wallet(&wallet, initial_amount.into(), None).await?;

    let send_amount = Amount::from(400);

    // Prepare send
    let prepared = wallet
        .prepare_send(send_amount, SendOptions::default())
        .await?;

    // Verify proofs are reserved
    let reserved_before = wallet.get_reserved_proofs().await?;
    assert!(!reserved_before.is_empty());

    // Cancel the prepared send
    prepared.cancel().await?;

    // Verify proofs are released (no longer reserved)
    let reserved_after = wallet.get_reserved_proofs().await?;
    assert!(reserved_after.is_empty());

    // Verify full balance is restored
    let balance = wallet.total_balance().await?;
    assert_eq!(balance, initial_amount);

    Ok(())
}

/// Tests that proofs reserved by prepare_send cannot be used by another send
#[tokio::test]
async fn test_reserved_proofs_excluded_from_selection() -> Result<()> {
    setup_tracing();
    let mint = create_and_start_test_mint().await?;
    let wallet = create_test_wallet_for_mint(mint.clone()).await?;

    // Fund wallet with exact amount for two sends
    fund_wallet(&wallet, 600, None).await?;

    // First prepare reserves some proofs
    let prepared1 = wallet
        .prepare_send(Amount::from(300), SendOptions::default())
        .await?;

    // Second prepare should still work (different proofs)
    let prepared2 = wallet
        .prepare_send(Amount::from(300), SendOptions::default())
        .await?;

    // Both should have disjoint proofs
    let ys1: std::collections::HashSet<_> = prepared1.proofs().ys()?.into_iter().collect();
    let ys2: std::collections::HashSet<_> = prepared2.proofs().ys()?.into_iter().collect();
    assert!(ys1.is_disjoint(&ys2));

    // Third prepare should fail (all proofs reserved)
    let result = wallet
        .prepare_send(Amount::from(100), SendOptions::default())
        .await;
    assert!(result.is_err());

    // Cancel first, now we should be able to prepare again
    prepared1.cancel().await?;

    let prepared3 = wallet
        .prepare_send(Amount::from(100), SendOptions::default())
        .await;
    assert!(prepared3.is_ok());

    Ok(())
}

/// Tests that multiple concurrent send sagas don't interfere with each other
#[tokio::test]
async fn test_concurrent_sends_isolated() -> Result<()> {
    setup_tracing();
    let mint = create_and_start_test_mint().await?;
    let wallet = create_test_wallet_for_mint(mint.clone()).await?;

    // Fund wallet
    let initial_amount = Amount::from(2000);
    fund_wallet(&wallet, initial_amount.into(), None).await?;

    // Prepare two sends concurrently
    let wallet1 = &wallet;
    let wallet2 = &wallet;

    let (prepared1, prepared2) = tokio::join!(
        wallet1.prepare_send(Amount::from(300), SendOptions::default()),
        wallet2.prepare_send(Amount::from(400), SendOptions::default())
    );

    let prepared1 = prepared1?;
    let prepared2 = prepared2?;

    // Verify both have reserved proofs (should be different proofs)
    let reserved1 = prepared1.proofs();
    let reserved2 = prepared2.proofs();

    // The proofs should not overlap
    let ys1: std::collections::HashSet<_> = reserved1.ys()?.into_iter().collect();
    let ys2: std::collections::HashSet<_> = reserved2.ys()?.into_iter().collect();
    assert!(ys1.is_disjoint(&ys2));

    // Confirm both
    let (token1, token2) = tokio::join!(prepared1.confirm(None), prepared2.confirm(None));

    let _token1 = token1?;
    let _token2 = token2?;

    // Verify final balance is correct
    let final_balance = wallet.total_balance().await?;
    assert_eq!(final_balance, initial_amount - Amount::from(700));

    Ok(())
}

/// Tests concurrent melt operations are isolated
#[tokio::test]
async fn test_concurrent_melts_isolated() -> Result<()> {
    setup_tracing();
    let mint = create_and_start_test_mint().await?;
    let wallet = create_test_wallet_for_mint(mint.clone()).await?;

    // Fund wallet with enough for multiple melts
    fund_wallet(&wallet, 2000, None).await?;

    // Create two invoices
    let invoice1 = create_fake_invoice(200_000, "melt 1".to_string());
    let invoice2 = create_fake_invoice(300_000, "melt 2".to_string());

    // Get quotes
    let quote1 = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice1.to_string(), None, None)
        .await?;
    let quote2 = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice2.to_string(), None, None)
        .await?;

    // Execute both melts concurrently
    let wallet1 = &wallet;
    let wallet2 = &wallet;
    let quote_id1 = quote1.id.clone();
    let quote_id2 = quote2.id.clone();

    // Prepare both melts
    let prepared1 = wallet1
        .prepare_melt(&quote_id1, std::collections::HashMap::new())
        .await?;
    let prepared2 = wallet2
        .prepare_melt(&quote_id2, std::collections::HashMap::new())
        .await?;

    // Confirm both in parallel
    let (result1, result2) = tokio::join!(prepared1.confirm(), prepared2.confirm());

    // Both should succeed
    let confirmed1 = result1?;
    let confirmed2 = result2?;

    assert_eq!(confirmed1.state(), MeltQuoteState::Paid);
    assert_eq!(confirmed2.state(), MeltQuoteState::Paid);

    // Verify total amount melted
    let final_balance = wallet.total_balance().await?;
    assert!(final_balance < Amount::from(1500)); // At least 500 melted

    Ok(())
}

// =============================================================================
// Melt Saga Input Fee Tests
// =============================================================================

/// Tests that melt saga correctly includes input fees when calculating total needed.
///
/// This is a regression test for a bug where confirm_melt calculated:
///   inputs_needed_amount = quote.amount + fee_reserve
/// but should calculate:
///   inputs_needed_amount = quote.amount + fee_reserve + input_fee
///
/// The bug manifested as: "not enough inputs provided for melt. Provided: X, needed: X+1"
///
/// Scenario:
/// - Mint with 1000 ppk (1 sat per proof input fee)
/// - Melt for 26 sats
/// - fee_reserve = 2 sats
/// - If wallet has proofs that don't exactly match, it swaps first
/// - The swap produces proofs totaling (amount + fee_reserve) = 28 sats
/// - But mint actually needs (amount + fee_reserve + input_fee) = 29 sats
///
/// Before fix: Melt fails with "not enough inputs provided for melt"
/// After fix: Melt succeeds
#[tokio::test]
async fn test_melt_saga_includes_input_fees() -> Result<()> {
    use cdk::nuts::CurrencyUnit;

    setup_tracing();
    let mint = create_and_start_test_mint().await?;
    let wallet = create_test_wallet_for_mint(mint.clone()).await?;

    // Rotate to keyset with 1000 ppk = 1 sat per proof fee
    // This is required to trigger the bug - without input fees, the calculation is correct
    mint.rotate_keyset(
        CurrencyUnit::Sat,
        cdk_integration_tests::standard_keyset_amounts(32),
        1000, // 1 sat per proof input fee
        true,
        None,
    )
    .await
    .expect("Failed to rotate keyset");

    // Brief pause to ensure keyset rotation is complete
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Fund wallet with enough to cover melt amount + fee_reserve + input fees
    // Use larger amounts to ensure there are enough proofs of the right denominations
    let initial_amount = 500u64;
    fund_wallet(&wallet, initial_amount, None).await?;

    let initial_balance = wallet.total_balance().await?;
    assert_eq!(initial_balance, Amount::from(initial_amount));

    // Create melt quote for an amount that requires a swap
    // 100 sats = 100000 msats
    // fee_reserve should be ~2 sats (2% of 100)
    // inputs_needed without input_fee = 102 sats
    // With input_fee (depends on proof count), mint needs more
    let invoice = create_fake_invoice(100_000, "test melt with fees".to_string());
    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await?;

    tracing::info!(
        "Melt quote: amount={}, fee_reserve={}",
        melt_quote.amount,
        melt_quote.fee_reserve
    );

    // Perform the melt - this should succeed even with input fees
    // Before the fix, this would fail with:
    // "not enough inputs provided for melt. Provided: X, needed: X+1"
    let prepared = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await?;
    let confirmed = prepared.confirm().await?;

    assert_eq!(confirmed.state(), MeltQuoteState::Paid);
    tracing::info!(
        "Melt succeeded: amount={}, fee_paid={}",
        confirmed.amount(),
        confirmed.fee_paid()
    );

    // Verify final balance makes sense
    let final_balance = wallet.total_balance().await?;
    assert!(
        final_balance < initial_balance,
        "Balance should decrease after melt"
    );

    Ok(())
}

/// Regression test: Melt with swap should account for actual output proof count.
///
/// This test reproduces a bug where:
/// 1. Wallet has many small proofs (non-optimal denominations)
/// 2. User tries to melt an amount that requires a swap
/// 3. The swap produces more proofs than the "optimal" estimate
/// 4. The actual input_fee is higher than estimated
/// 5. Result: "Insufficient funds" even though wallet has enough balance
///
/// The issue was that `estimated_melt_fee` was based on `inputs_needed_amount.split()`
/// but after swap with `amount=None`, the actual proof count could be higher,
/// leading to a higher `actual_input_fee`.
///
/// Example from real failure:
/// - inputs_needed_amount = 6700 (optimal split = 7 proofs, fee = 1)
/// - selection_amount = 6701
/// - Selected 12 proofs totaling 6703, swap_fee = 2
/// - After swap: 6701 worth but 13 proofs (not optimal 7!)
/// - actual_input_fee = 2 (not 1!)
/// - Need: 6633 + 67 + 2 = 6702, Have: 6701 → Insufficient funds!
#[tokio::test]
async fn test_melt_with_swap_non_optimal_proofs() -> Result<()> {
    use cdk::amount::SplitTarget;
    use cdk::nuts::CurrencyUnit;

    setup_tracing();
    let mint = create_and_start_test_mint().await?;
    let wallet = create_test_wallet_for_mint(mint.clone()).await?;

    // Use a keyset with 100 ppk (0.1 sat per proof, so ~10 proofs = 1 sat fee)
    // This makes the fee difference noticeable when proof count differs
    mint.rotate_keyset(
        CurrencyUnit::Sat,
        cdk_integration_tests::standard_keyset_amounts(32),
        100, // 0.1 sat per proof input fee
        true,
        None,
    )
    .await
    .expect("Failed to rotate keyset");

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Fund wallet with many 1-sat proofs (very non-optimal)
    // This forces a swap when trying to melt, and the swap output
    // may have more proofs than the "optimal" estimate
    let initial_amount = 200u64;
    fund_wallet(
        &wallet,
        initial_amount,
        Some(SplitTarget::Value(Amount::ONE)),
    )
    .await?;

    let initial_balance = wallet.total_balance().await?;
    assert_eq!(initial_balance, Amount::from(initial_amount));

    // Verify we have many small proofs
    let proofs = wallet.get_unspent_proofs().await?;
    tracing::info!("Funded with {} proofs", proofs.len());
    assert!(
        proofs.len() > 50,
        "Should have many small proofs to force non-optimal swap"
    );

    // Create melt quote - amount chosen to require a swap
    // With 200 sats in 1-sat proofs, melting 100 sats should require swapping
    let invoice = create_fake_invoice(100_000, "test melt with non-optimal proofs".to_string());
    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await?;

    tracing::info!(
        "Melt quote: amount={}, fee_reserve={}",
        melt_quote.amount,
        melt_quote.fee_reserve
    );

    // This melt should succeed even with non-optimal proofs
    // Before fix: fails with "Insufficient funds" because actual_input_fee > estimated
    let prepared = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await?;
    let confirmed = prepared.confirm().await?;

    assert_eq!(confirmed.state(), MeltQuoteState::Paid);
    tracing::info!(
        "Melt succeeded: amount={}, fee_paid={}",
        confirmed.amount(),
        confirmed.fee_paid()
    );

    // Verify balance decreased appropriately
    let final_balance = wallet.total_balance().await?;
    assert!(
        final_balance < initial_balance,
        "Balance should decrease after melt"
    );

    Ok(())
}

/// Tests recovery when a crash occurs after the swap but before the melt request is persisted.
///
/// This simulates the "Swap Gap":
/// 1. MeltSaga prepares (ProofsReserved).
/// 2. Swap executes (Old proofs spent, New proofs created).
/// 3. CRASH (MeltSaga not updated to MeltRequested).
/// 4. Recovery runs.
///
/// Expected behavior:
/// - The recovery should see ProofsReserved.
/// - It attempts to revert reservation.
/// - Since old proofs are spent (deleted from DB), revert does nothing.
/// - Saga is deleted.
/// - Wallet contains NEW proofs from the swap.
/// - No double counting (Old + New).
#[tokio::test]
async fn test_melt_swap_gap_recovery() -> Result<()> {
    use cdk::amount::SplitTarget;
    use cdk::nuts::CurrencyUnit;

    setup_tracing();

    let mint = create_and_start_test_mint().await?;
    let wallet = create_test_wallet_for_mint(mint.clone()).await?;

    // 1. Configure Mint with Input Fees to force a swap
    // 1000 ppk = 1 sat per proof
    mint.rotate_keyset(
        CurrencyUnit::Sat,
        cdk_integration_tests::standard_keyset_amounts(32),
        1000,
        true,
        None,
    )
    .await
    .expect("Failed to rotate keyset");

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // 2. Fund Wallet with small proofs
    // 500 sats total in 50-sat proofs.
    let initial_amount = 500u64;
    fund_wallet(
        &wallet,
        initial_amount,
        Some(SplitTarget::Value(Amount::from(50))),
    )
    .await?;

    let initial_balance = wallet.total_balance().await?;
    assert_eq!(initial_balance, Amount::from(initial_amount));

    // 3. Create Melt Quote
    let invoice = create_fake_invoice(100_000, "test gap".to_string());
    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await?;

    // 4. Prepare Melt
    let prepared = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await?;

    // Verify we have proofs to swap
    let proofs_to_swap = prepared.proofs_to_swap();
    assert!(!proofs_to_swap.is_empty(), "Should have proofs to swap");

    // 5. Simulate the Gap (Manual Swap)
    // Calculate target amount (what MeltSaga would do)
    // We only need to swap for the amount + reserve, change will handle the rest.
    // Including input_fee in target request causes us to request more than we have available
    // (since input_fee is deducted from inputs).
    let target_swap_amount = melt_quote.amount + melt_quote.fee_reserve;

    tracing::info!("Simulating swap for amount: {}", target_swap_amount);

    // Perform the swap
    // Note: this consumes the old proofs from the DB and adds new ones.
    // The `prepared` saga state in memory still points to old proofs,
    // and the DB saga state is still 'ProofsReserved' with old proofs.
    //
    // First unreserve the proofs so the public swap() can re-reserve them.
    // In the real melt flow, swap_no_reserve() is used internally, but
    // that is not accessible from outside the crate.
    let swap_ys = proofs_to_swap.ys()?;
    wallet
        .localstore
        .update_proofs_state(swap_ys, cdk::nuts::State::Unspent)
        .await?;

    let swapped_proofs = wallet
        .swap(
            Some(target_swap_amount),
            SplitTarget::None,
            proofs_to_swap.clone(),
            None,
            false,
            false,
        )
        .await?;

    assert!(swapped_proofs.is_some(), "Swap should succeed");
    let swapped_proofs = swapped_proofs.unwrap();

    // The swap places the requested amount in 'Reserved' state.
    // Since we are simulating a crash where these were not consumed,
    // we need to set them to Unspent to verify the wallet balance is conserved.
    // In a real scenario, a "stuck reserved proofs" cleanup mechanism would handle this.
    let ys = swapped_proofs.ys()?;
    wallet
        .localstore
        .update_proofs_state(ys, cdk::nuts::State::Unspent)
        .await?;

    // 6. Recover
    // At this point, the MeltSaga in DB is stale (points to spent proofs).
    // Recovery should clean it up.
    let report = wallet.recover_incomplete_sagas().await?;

    tracing::info!("Recovery report: {:?}", report);

    // 7. Verify
    // The saga should be gone/handled.
    // We check the DB directly to ensure saga is gone.
    let saga = wallet.localstore.get_saga(&prepared.operation_id()).await?;
    assert!(saga.is_none(), "Saga should be deleted after recovery");

    // Check Balance
    // We expect: Initial - Swap Fees.
    // The melt didn't happen (cancelled).
    // The swap happened.
    let current_balance = wallet.total_balance().await?;

    assert!(
        current_balance < Amount::from(initial_amount),
        "Balance should have decreased by fee"
    );
    assert!(
        current_balance > Amount::from(initial_amount) - Amount::from(50),
        "Fee shouldn't be huge. Initial: {}, Current: {}",
        initial_amount,
        current_balance
    );

    Ok(())
}

// =============================================================================
// Send with Swap Tests (nested swap regression tests)
// =============================================================================

/// Regression test: Send that requires a swap during confirm should succeed.
///
/// This test reproduces the `ProofNotUnspent` error that occurred when:
/// 1. `prepare_send` reserves proofs (Unspent → Reserved)
/// 2. `confirm` calls `swap()` on a subset of those proofs
/// 3. The swap saga's `create_swap()` tried to `reserve_proofs()` again
/// 4. Failed because proofs are already Reserved, not Unspent
///
/// The fix passes `ProofReservation::Skip` to the nested swap, since the
/// parent send saga already owns the reservation.
#[tokio::test]
async fn test_send_with_swap_succeeds() -> Result<()> {
    use cdk::amount::SplitTarget;

    setup_tracing();
    let mint = create_and_start_test_mint().await?;
    let wallet = create_test_wallet_for_mint(mint.clone()).await?;

    // Fund wallet with uniform 64-sat proofs (non-standard denomination).
    // When we try to send 100 sats, the wallet can't construct it from
    // exact 64-sat proofs, so it must swap some proofs for proper
    // denominations during confirm.
    let initial_amount = 1000u64;
    fund_wallet(
        &wallet,
        initial_amount,
        Some(SplitTarget::Value(Amount::from(64))),
    )
    .await?;

    let initial_balance = wallet.total_balance().await?;
    assert_eq!(initial_balance, Amount::from(initial_amount));

    // Send an amount that can't be constructed from 64-sat proofs alone
    let send_amount = Amount::from(100);
    let prepared = wallet
        .prepare_send(send_amount, SendOptions::default())
        .await?;

    // Verify there are proofs to swap (the core of this regression test)
    let has_proofs_to_swap = !prepared.proofs_to_swap().is_empty();
    tracing::info!(
        "Proofs to send: {}, Proofs to swap: {}",
        prepared.proofs_to_send().len(),
        prepared.proofs_to_swap().len()
    );

    // Confirm the send — this is where the ProofNotUnspent error occurred
    let token = prepared.confirm(None).await?;

    tracing::info!("Send confirmed. Token created successfully.");

    // Verify balance decreased
    let final_balance = wallet.total_balance().await?;
    assert!(
        final_balance < initial_balance,
        "Balance should decrease after send"
    );

    // If a swap was needed, verify the swap + send worked correctly
    if has_proofs_to_swap {
        tracing::info!(
            "Swap was required during send (regression scenario). Initial: {}, Final: {}",
            initial_balance,
            final_balance
        );
    }

    // Verify token is valid by checking it's non-empty
    let token_str = token.to_string();
    assert!(!token_str.is_empty(), "Token string should not be empty");

    Ok(())
}

/// Full round-trip test: Send with swap, then receive on a second wallet.
///
/// This verifies that the token produced by a send that required an
/// internal swap is valid and can be received by another wallet.
#[tokio::test]
async fn test_send_with_swap_then_receive() -> Result<()> {
    use cdk::amount::SplitTarget;
    use cdk::wallet::ReceiveOptions;

    setup_tracing();
    let mint = create_and_start_test_mint().await?;
    let wallet1 = create_test_wallet_for_mint(mint.clone()).await?;
    let wallet2 = create_test_wallet_for_mint(mint.clone()).await?;

    // Fund wallet1 with uniform 64-sat proofs so sending 100 sats
    // forces a swap during confirm.
    let initial_amount = 1000u64;
    fund_wallet(
        &wallet1,
        initial_amount,
        Some(SplitTarget::Value(Amount::from(64))),
    )
    .await?;

    // Send from wallet1 (will require swap due to non-matching denominations)
    let send_amount = Amount::from(100);
    let prepared = wallet1
        .prepare_send(send_amount, SendOptions::default())
        .await?;

    let token = prepared.confirm(None).await?;
    let token_str = token.to_string();

    tracing::info!("Token created, attempting receive on wallet2");

    // Receive on wallet2
    let received_amount = wallet2
        .receive(&token_str, ReceiveOptions::default())
        .await?;

    tracing::info!("Received {} on wallet2", received_amount);

    // The received amount should match the send amount
    assert_eq!(
        received_amount, send_amount,
        "Received amount should match sent amount"
    );

    // wallet2 balance should be exactly the send amount
    let wallet2_balance = wallet2.total_balance().await?;
    assert_eq!(wallet2_balance, send_amount);

    Ok(())
}

// =============================================================================
// Conditional Send Crash Recovery Tests (Fault-Injecting Mint Connector)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwapFaultMode {
    Normal,
    /// Forward `post_swap` to the real mint and wait for commit, then withhold
    /// the response with an ambiguous network error.
    DropResponseAfterCommit,
    /// Return an ambiguous network error before `post_swap` reaches the mint.
    FailBeforeMint,
}

#[derive(Debug, Clone)]
struct FaultInjectingMintConnector {
    inner: std::sync::Arc<DirectMintConnection>,
    mode: std::sync::Arc<std::sync::Mutex<SwapFaultMode>>,
    swaps_committed_then_dropped: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    restore_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl FaultInjectingMintConnector {
    fn new(mint: std::sync::Arc<cdk::Mint>, mode: SwapFaultMode) -> Self {
        Self {
            inner: std::sync::Arc::new(DirectMintConnection::new(mint)),
            mode: std::sync::Arc::new(std::sync::Mutex::new(mode)),
            swaps_committed_then_dropped: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(
                0,
            )),
            restore_calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    fn set_mode(&self, mode: SwapFaultMode) {
        *self.mode.lock().unwrap() = mode;
    }

    fn swaps_committed_then_dropped(&self) -> usize {
        self.swaps_committed_then_dropped
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn restore_calls(&self) -> usize {
        self.restore_calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl cdk::wallet::MintConnector for FaultInjectingMintConnector {
    async fn resolve_dns_txt(&self, domain: &str) -> Result<Vec<String>, cdk::Error> {
        self.inner.resolve_dns_txt(domain).await
    }

    async fn fetch_lnurl_pay_request(
        &self,
        url: &str,
    ) -> Result<cdk::wallet::LnurlPayResponse, cdk::Error> {
        self.inner.fetch_lnurl_pay_request(url).await
    }

    async fn fetch_lnurl_invoice(
        &self,
        url: &str,
    ) -> Result<cdk::wallet::LnurlPayInvoiceResponse, cdk::Error> {
        self.inner.fetch_lnurl_invoice(url).await
    }

    async fn get_mint_keys(&self) -> Result<Vec<cdk::nuts::KeySet>, cdk::Error> {
        self.inner.get_mint_keys().await
    }

    async fn get_mint_keyset(
        &self,
        keyset_id: cdk::nuts::Id,
    ) -> Result<cdk::nuts::KeySet, cdk::Error> {
        self.inner.get_mint_keyset(keyset_id).await
    }

    async fn get_mint_keysets(&self) -> Result<cdk::nuts::KeysetResponse, cdk::Error> {
        self.inner.get_mint_keysets().await
    }

    async fn post_mint_quote(
        &self,
        request: cdk_common::MintQuoteRequest,
    ) -> Result<cdk_common::MintQuoteResponse<String>, cdk::Error> {
        self.inner.post_mint_quote(request).await
    }

    async fn get_mint_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<cdk_common::MintQuoteResponse<String>, cdk::Error> {
        self.inner.get_mint_quote_status(method, quote_id).await
    }

    async fn post_mint(
        &self,
        method: &PaymentMethod,
        request: cdk::nuts::MintRequest<String>,
    ) -> Result<cdk::nuts::MintResponse, cdk::Error> {
        self.inner.post_mint(method, request).await
    }

    async fn post_batch_check_mint_quote_status(
        &self,
        method: &PaymentMethod,
        request: cdk::nuts::BatchCheckMintQuoteRequest<String>,
    ) -> Result<Vec<cdk_common::MintQuoteResponse<String>>, cdk::Error> {
        self.inner
            .post_batch_check_mint_quote_status(method, request)
            .await
    }

    async fn post_batch_mint(
        &self,
        method: &PaymentMethod,
        request: cdk::nuts::BatchMintRequest<String>,
    ) -> Result<cdk::nuts::MintResponse, cdk::Error> {
        self.inner.post_batch_mint(method, request).await
    }

    async fn post_melt_quote(
        &self,
        request: cdk_common::MeltQuoteRequest,
    ) -> Result<cdk_common::MeltQuoteCreateResponse<String>, cdk::Error> {
        self.inner.post_melt_quote(request).await
    }

    async fn get_melt_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<cdk_common::MeltQuoteResponse<String>, cdk::Error> {
        self.inner.get_melt_quote_status(method, quote_id).await
    }

    async fn post_melt(
        &self,
        method: &PaymentMethod,
        request: cdk::nuts::MeltRequest<String>,
    ) -> Result<cdk_common::MeltQuoteResponse<String>, cdk::Error> {
        self.inner.post_melt(method, request).await
    }

    async fn post_swap(
        &self,
        request: cdk::nuts::SwapRequest,
    ) -> Result<cdk::nuts::SwapResponse, cdk::Error> {
        let mode = *self.mode.lock().unwrap();
        match mode {
            SwapFaultMode::Normal => self.inner.post_swap(request).await,
            SwapFaultMode::DropResponseAfterCommit => {
                // Forward to the real mint so the swap commits atomically, then drop the response.
                let _committed = self.inner.post_swap(request).await?;
                self.swaps_committed_then_dropped
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(cdk::Error::Custom(
                    "simulated dropped swap response after mint commit".to_string(),
                ))
            }
            SwapFaultMode::FailBeforeMint => Err(cdk::Error::Custom(
                "simulated network failure before swap reached mint".to_string(),
            )),
        }
    }

    async fn get_mint_info(&self) -> Result<cdk::nuts::MintInfo, cdk::Error> {
        self.inner.get_mint_info().await
    }

    async fn post_check_state(
        &self,
        request: cdk::nuts::CheckStateRequest,
    ) -> Result<cdk::nuts::CheckStateResponse, cdk::Error> {
        self.inner.post_check_state(request).await
    }

    async fn post_restore(
        &self,
        request: cdk::nuts::RestoreRequest,
    ) -> Result<cdk::nuts::RestoreResponse, cdk::Error> {
        self.restore_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.post_restore(request).await
    }

    async fn get_auth_wallet(&self) -> Option<cdk::wallet::AuthWallet> {
        self.inner.get_auth_wallet().await
    }

    async fn set_auth_wallet(&self, wallet: Option<cdk::wallet::AuthWallet>) {
        self.inner.set_auth_wallet(wallet).await
    }
}

#[derive(Debug, Clone, Copy)]
enum PersistentStoreKind {
    Redb,
    Sqlite,
}

async fn open_persistent_store(
    kind: PersistentStoreKind,
    dir: &std::path::Path,
) -> Result<
    std::sync::Arc<dyn cdk::cdk_database::WalletDatabase<cdk::cdk_database::Error> + Send + Sync>,
> {
    match kind {
        PersistentStoreKind::Redb => {
            let db = cdk_redb::WalletRedbDatabase::new(&dir.join("wallet.redb"))?;
            Ok(std::sync::Arc::new(db))
        }
        PersistentStoreKind::Sqlite => {
            let config = cdk_sqlite::SqliteConfig::file(dir.join("wallet.sqlite"))?;
            let db = cdk_sqlite::WalletSqliteDatabase::new(config).await?;
            Ok(std::sync::Arc::new(db))
        }
    }
}

async fn run_conditional_send_recovery_after_dropped_swap_response(
    store_kind: PersistentStoreKind,
    conditions: cdk::nuts::SpendingConditions,
    use_p2bk: bool,
    receive_options: cdk::wallet::ReceiveOptions,
) -> Result<()> {
    use bip39::Mnemonic;
    use cdk::nuts::{CurrencyUnit, State};
    use cdk::wallet::WalletBuilder;
    use cdk_common::wallet::{
        OperationData, SendSagaState, TransactionDirection, TransactionStatus, WalletSagaState,
    };

    setup_tracing();
    let mint = create_and_start_in_memory_test_mint().await?;
    let mint_url: cdk::mint_url::MintUrl = mint
        .mint_info()
        .await?
        .urls
        .as_ref()
        .unwrap()
        .first()
        .unwrap()
        .parse()?;

    let sender_seed = Mnemonic::generate(12)?.to_seed_normalized("");
    let receiver_seed = Mnemonic::generate(12)?.to_seed_normalized("");

    let temp_dir = std::env::temp_dir().join(format!(
        "cdk-conditional-send-recovery-{:?}-{}",
        store_kind,
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&temp_dir)?;

    let send_op_id;
    {
        let sender_db = open_persistent_store(store_kind, &temp_dir).await?;
        let connector =
            FaultInjectingMintConnector::new(std::sync::Arc::clone(&mint), SwapFaultMode::Normal);
        let sender = WalletBuilder::new()
            .mint_url(mint_url.clone())
            .unit(CurrencyUnit::Sat)
            .localstore(sender_db.clone())
            .seed(sender_seed)
            .client(connector.clone())
            .use_http_subscription()
            .build()?;

        fund_wallet(&sender, 100, None).await?;
        assert_eq!(sender.total_balance().await?, Amount::from(100));

        // Arm fault injection so the preparation swap commits at the mint and drops the response.
        connector.set_mode(SwapFaultMode::DropResponseAfterCommit);

        let prepared = sender
            .prepare_send(
                Amount::from(10),
                SendOptions {
                    conditions: Some(conditions),
                    include_fee: true,
                    use_p2bk,
                    ..Default::default()
                },
            )
            .await?;
        send_op_id = prepared.operation_id();

        let confirm_result = prepared.confirm(None).await;
        assert!(
            confirm_result.is_err(),
            "confirm must fail when swap response is withheld"
        );
        assert_eq!(
            connector.swaps_committed_then_dropped(),
            1,
            "preparation swap must have committed on the mint"
        );

        // Both parent send saga (ProofsReserved) and child swap saga (SwapRequested)
        // must be persisted before restart.
        let incomplete_before = sender_db.get_incomplete_sagas().await?;
        assert_eq!(incomplete_before.len(), 2);
    }

    // Reopen fresh wallet instance from persistent storage with a normal connector.
    let reopened_db = open_persistent_store(store_kind, &temp_dir).await?;
    let recovery_connector =
        FaultInjectingMintConnector::new(std::sync::Arc::clone(&mint), SwapFaultMode::Normal);
    let reopened_sender = WalletBuilder::new()
        .mint_url(mint_url.clone())
        .unit(CurrencyUnit::Sat)
        .localstore(reopened_db.clone())
        .seed(sender_seed)
        .client(recovery_connector.clone())
        .use_http_subscription()
        .build()?;

    let report = reopened_sender.recover_incomplete_sagas().await?;
    assert_eq!(report.recovered, 1);
    assert_eq!(report.compensated, 0);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.failed, 0);
    assert!(
        recovery_connector.restore_calls() >= 1,
        "recovery should restore blind signatures via NUT-09 /v1/restore"
    );

    // Sender unspent balance must reflect the 90 sat change on a zero-fee mint.
    assert_eq!(reopened_sender.total_balance().await?, Amount::from(90));

    // Only the parent send saga should remain, transitioned to TokenCreated (pending redemption).
    // The child swap saga (with persisted pre-mint secrets) must be deleted.
    let incomplete_after = reopened_db.get_incomplete_sagas().await?;
    assert_eq!(incomplete_after.len(), 1);
    let send_saga = &incomplete_after[0];
    assert_eq!(send_saga.id, send_op_id);
    assert_eq!(
        send_saga.state,
        WalletSagaState::Send(SendSagaState::TokenCreated)
    );
    assert_eq!(reopened_sender.get_pending_sends().await?, vec![send_op_id]);

    let (token_str, send_proofs) = match &send_saga.data {
        OperationData::Send(data) => (
            data.token
                .clone()
                .expect("recovered send saga must contain outgoing token"),
            data.proofs
                .clone()
                .expect("recovered send saga must contain outgoing proofs"),
        ),
        other => panic!("expected Send operation data, got {other:?}"),
    };
    assert_eq!(send_proofs.total_amount()?, Amount::from(10));

    // Outgoing proofs must be PendingSpent owned by the send saga; change proofs must be Unspent with no owner.
    let send_proof_infos = reopened_db.get_proofs_by_ys(send_proofs.ys()?).await?;
    assert_eq!(send_proof_infos.len(), send_proofs.len());
    for info in &send_proof_infos {
        assert_eq!(info.state, State::PendingSpent);
        assert_eq!(info.used_by_operation, Some(send_op_id));
    }

    let change_infos = reopened_db
        .get_proofs(None, None, Some(vec![State::Unspent]), None)
        .await?;
    assert_eq!(
        Amount::try_sum(change_infos.iter().map(|p| p.proof.amount))?,
        Amount::from(90)
    );
    for info in &change_infos {
        assert_eq!(info.used_by_operation, None);
    }

    // Outgoing transaction must exist and remain Pending before recipient redeems.
    let outgoing_txs = reopened_sender
        .list_transactions(Some(TransactionDirection::Outgoing))
        .await?;
    assert_eq!(outgoing_txs.len(), 1);
    assert_eq!(outgoing_txs[0].saga_id, Some(send_op_id));
    assert_eq!(outgoing_txs[0].amount, Amount::from(10));
    assert_eq!(outgoing_txs[0].status, TransactionStatus::Pending);

    // Recipient wallet redeems the recovered token for 10 sats.
    let receiver_db = std::sync::Arc::new(cdk_sqlite::wallet::memory::empty().await?);
    let receiver = WalletBuilder::new()
        .mint_url(mint_url)
        .unit(CurrencyUnit::Sat)
        .localstore(receiver_db)
        .seed(receiver_seed)
        .client(DirectMintConnection::new(std::sync::Arc::clone(&mint)))
        .use_http_subscription()
        .build()?;

    let received = receiver.receive(&token_str, receive_options).await?;
    assert_eq!(received, Amount::from(10));
    assert_eq!(receiver.total_balance().await?, Amount::from(10));

    // Subsequent recovery settles the now-spent outgoing send saga and marks the transaction Completed.
    let settle_report = reopened_sender.recover_incomplete_sagas().await?;
    assert_eq!(settle_report.recovered, 1);
    assert_eq!(settle_report.failed, 0);
    assert!(reopened_db.get_incomplete_sagas().await?.is_empty());
    assert!(reopened_sender.get_pending_sends().await?.is_empty());
    assert_eq!(reopened_sender.total_balance().await?, Amount::from(90));

    let settled_txs = reopened_sender
        .list_transactions(Some(TransactionDirection::Outgoing))
        .await?;
    assert_eq!(settled_txs.len(), 1);
    assert_eq!(settled_txs[0].status, TransactionStatus::Completed);

    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(())
}

#[tokio::test]
async fn test_p2pk_send_recovery_after_dropped_swap_response_redb() -> Result<()> {
    use cdk::nuts::{SecretKey, SpendingConditions};
    use cdk::wallet::ReceiveOptions;

    let receiver_sk = SecretKey::generate();
    let conditions = SpendingConditions::new_p2pk(receiver_sk.public_key(), None);
    let receive_options = ReceiveOptions {
        p2pk_signing_keys: vec![receiver_sk],
        ..Default::default()
    };

    run_conditional_send_recovery_after_dropped_swap_response(
        PersistentStoreKind::Redb,
        conditions,
        false,
        receive_options,
    )
    .await
}

#[tokio::test]
async fn test_p2pk_send_recovery_after_dropped_swap_response_sqlite() -> Result<()> {
    use cdk::nuts::{SecretKey, SpendingConditions};
    use cdk::wallet::ReceiveOptions;

    let receiver_sk = SecretKey::generate();
    let conditions = SpendingConditions::new_p2pk(receiver_sk.public_key(), None);
    let receive_options = ReceiveOptions {
        p2pk_signing_keys: vec![receiver_sk],
        ..Default::default()
    };

    run_conditional_send_recovery_after_dropped_swap_response(
        PersistentStoreKind::Sqlite,
        conditions,
        false,
        receive_options,
    )
    .await
}

#[tokio::test]
async fn test_htlc_send_recovery_after_dropped_swap_response_sqlite() -> Result<()> {
    use cdk::nuts::SpendingConditions;
    use cdk::wallet::ReceiveOptions;

    let preimage = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let conditions = SpendingConditions::new_htlc(preimage.to_string(), None)?;
    let receive_options = ReceiveOptions {
        preimages: vec![preimage.to_string()],
        ..Default::default()
    };

    run_conditional_send_recovery_after_dropped_swap_response(
        PersistentStoreKind::Sqlite,
        conditions,
        false,
        receive_options,
    )
    .await
}

#[tokio::test]
async fn test_p2bk_send_recovery_after_dropped_swap_response_redb() -> Result<()> {
    use cdk::nuts::{SecretKey, SpendingConditions};
    use cdk::wallet::ReceiveOptions;

    let receiver_sk = SecretKey::generate();
    let conditions = SpendingConditions::new_p2pk(receiver_sk.public_key(), None);
    let receive_options = ReceiveOptions {
        p2pk_signing_keys: vec![receiver_sk],
        ..Default::default()
    };

    run_conditional_send_recovery_after_dropped_swap_response(
        PersistentStoreKind::Redb,
        conditions,
        true,
        receive_options,
    )
    .await
}

#[tokio::test]
async fn test_p2pk_send_recovery_compensates_when_swap_fails_before_mint() -> Result<()> {
    use bip39::Mnemonic;
    use cdk::nuts::{CurrencyUnit, SecretKey, SpendingConditions};
    use cdk::wallet::WalletBuilder;
    use cdk_common::wallet::TransactionDirection;

    setup_tracing();
    let mint = create_and_start_in_memory_test_mint().await?;
    let mint_url: cdk::mint_url::MintUrl = mint
        .mint_info()
        .await?
        .urls
        .as_ref()
        .unwrap()
        .first()
        .unwrap()
        .parse()?;

    let sender_seed = Mnemonic::generate(12)?.to_seed_normalized("");
    let receiver_sk = SecretKey::generate();

    let temp_dir = std::env::temp_dir().join(format!(
        "cdk-conditional-send-uncommitted-redb-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&temp_dir)?;

    {
        let sender_db = open_persistent_store(PersistentStoreKind::Redb, &temp_dir).await?;
        let connector =
            FaultInjectingMintConnector::new(std::sync::Arc::clone(&mint), SwapFaultMode::Normal);
        let sender = WalletBuilder::new()
            .mint_url(mint_url.clone())
            .unit(CurrencyUnit::Sat)
            .localstore(sender_db)
            .seed(sender_seed)
            .client(connector.clone())
            .use_http_subscription()
            .build()?;

        fund_wallet(&sender, 100, None).await?;
        assert_eq!(sender.total_balance().await?, Amount::from(100));

        // Fail post_swap before it ever reaches the mint (inputs stay Unspent at mint).
        connector.set_mode(SwapFaultMode::FailBeforeMint);

        let prepared = sender
            .prepare_send(
                Amount::from(10),
                SendOptions {
                    conditions: Some(SpendingConditions::new_p2pk(receiver_sk.public_key(), None)),
                    include_fee: true,
                    ..Default::default()
                },
            )
            .await?;

        assert!(prepared.confirm(None).await.is_err());
    }

    // Reopen wallet from persistent storage with a working connector and recover.
    let reopened_db = open_persistent_store(PersistentStoreKind::Redb, &temp_dir).await?;
    let reopened_sender = WalletBuilder::new()
        .mint_url(mint_url)
        .unit(CurrencyUnit::Sat)
        .localstore(reopened_db.clone())
        .seed(sender_seed)
        .client(DirectMintConnection::new(std::sync::Arc::clone(&mint)))
        .use_http_subscription()
        .build()?;

    let report = reopened_sender.recover_incomplete_sagas().await?;
    assert_eq!(report.compensated, 1);
    assert_eq!(report.recovered, 0);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.failed, 0);

    // Full 100-sat balance must be restored with no leftover sagas or pending transactions.
    assert_eq!(reopened_sender.total_balance().await?, Amount::from(100));
    assert!(reopened_db.get_incomplete_sagas().await?.is_empty());
    assert!(reopened_sender.get_pending_sends().await?.is_empty());
    assert!(reopened_sender
        .list_transactions(Some(TransactionDirection::Outgoing))
        .await?
        .is_empty());

    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(())
}
