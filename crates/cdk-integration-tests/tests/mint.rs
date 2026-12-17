//! Mint Tests
//!
//! This file contains tests that focus on the mint's internal functionality without client interaction.
//! These tests verify the mint's behavior in isolation, such as keyset management, database operations,
//! and other mint-specific functionality that doesn't require wallet clients.
//!
//! Test Categories:
//! - Keyset rotation and management
//! - Database transaction handling
//! - Internal state transitions
//! - Fee calculation and enforcement
//! - Proof validation and state management

use bip39::Mnemonic;
use cashu::nut00::KnownMethod;
use cashu::util::unix_time;
use cashu::PaymentMethod;
use cdk::cdk_database::{MintDatabase, MintQuotesDatabase};
use cdk::mint::MintQuote;
use cdk::nuts::CurrencyUnit;
use cdk::Amount;
use cdk_common::payment::PaymentIdentifier;
use cdk_integration_tests::harness::{MintDbKind, TestHarness};
use tokio::task::JoinSet;

async fn create_isolated_mint_harness() -> TestHarness {
    TestHarness::builder()
        .mint_db(MintDbKind::Memory)
        .custom_methods::<[&str; 0], &str>([])
        .start_mint(false)
        .build()
        .await
        .expect("failed to build isolated mint harness")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_correct_keyset() {
    let harness = create_isolated_mint_harness().await;
    let mint = harness.mint();

    let active = mint.get_active_keysets();
    let active = active
        .get(&CurrencyUnit::Sat)
        .expect("There is a keyset for unit");
    let old_keyset_info = mint.get_keyset_info(active).expect("There is keyset");

    mint.rotate_keyset(
        CurrencyUnit::Sat,
        cdk_integration_tests::standard_keyset_amounts(32),
        0,
        true,
        None,
    )
    .await
    .unwrap();

    let active = mint.get_active_keysets();
    let active = active
        .get(&CurrencyUnit::Sat)
        .expect("There is a keyset for unit");
    let keyset_info = mint.get_keyset_info(active).expect("There is keyset");

    assert_ne!(keyset_info.id, old_keyset_info.id);

    mint.rotate_keyset(
        CurrencyUnit::Sat,
        cdk_integration_tests::standard_keyset_amounts(32),
        0,
        true,
        None,
    )
    .await
    .unwrap();

    let active = mint.get_active_keysets();
    let active = active
        .get(&CurrencyUnit::Sat)
        .expect("There is a keyset for unit");
    let new_keyset_info = mint.get_keyset_info(active).expect("There is keyset");

    assert_ne!(new_keyset_info.id, keyset_info.id);
}

/// Test concurrent payment processing to verify race condition fix
///
/// This test simulates the real-world race condition where multiple concurrent
/// payment notifications arrive for the same payment_id. Before the fix, this
/// would cause "Payment ID already exists" errors. After the fix, all but one
/// should gracefully handle the duplicate and return a Duplicate error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_duplicate_payment_handling() {
    let harness = create_isolated_mint_harness().await;
    let database = harness.localstore().clone();

    // Create a mint quote
    let current_time = cdk::util::unix_time();
    let mint_quote = MintQuote::new(
        None,
        "concurrent_test_invoice".to_string(),
        CurrencyUnit::Sat,
        Some(Amount::from(1000).with_unit(CurrencyUnit::Sat)),
        current_time + 3600, // expires in 1 hour
        PaymentIdentifier::CustomId("test_lookup_id".to_string()),
        None,
        Amount::ZERO.with_unit(CurrencyUnit::Sat),
        Amount::ZERO.with_unit(CurrencyUnit::Sat),
        PaymentMethod::Known(KnownMethod::Bolt11),
        current_time,
        current_time,
        vec![],
        vec![],
        None, // extra_json
    );

    // Add the quote to the database
    {
        let mut tx = MintDatabase::begin_transaction(&*database).await.unwrap();
        tx.add_mint_quote(mint_quote.clone()).await.unwrap();
        tx.commit().await.unwrap();
    }

    // Simulate 10 concurrent payment notifications with the SAME payment_id
    let payment_id = "duplicate_payment_test_12345";
    let mut join_set = JoinSet::new();

    for i in 0..10 {
        let db_clone = database.clone();
        let quote_id = mint_quote.id.clone();
        let payment_id_clone = payment_id.to_string();

        join_set.spawn(async move {
            let mut tx = MintDatabase::begin_transaction(&*db_clone).await.unwrap();
            let mut quote_from_db = tx
                .get_mint_quote(&quote_id)
                .await
                .expect("no error")
                .expect("some value");

            let result = if let Err(err) = quote_from_db.add_payment(
                Amount::from(10).with_unit(CurrencyUnit::Sat),
                payment_id_clone,
                None,
            ) {
                Err(err)
            } else {
                tx.update_mint_quote(&mut quote_from_db)
                    .await
                    .map_err(cdk_common::Error::Database)
            };

            if result.is_ok() {
                tx.commit().await.unwrap();
            }

            (i, result)
        });
    }

    // Collect results
    let mut success_count = 0;
    let mut duplicate_errors = 0;
    let mut other_errors = Vec::new();

    while let Some(result) = join_set.join_next().await {
        let (task_id, db_result) = result.unwrap();
        match db_result {
            Ok(_) => success_count += 1,
            Err(e) => {
                let err_str = format!("{:?}", e);
                if err_str.contains("Duplicate") {
                    duplicate_errors += 1;
                } else {
                    other_errors.push((task_id, err_str));
                }
            }
        }
    }

    // Verify results
    assert_eq!(
        success_count, 1,
        "Exactly one task should successfully process the payment (got {})",
        success_count
    );
    assert!(
        other_errors.is_empty(),
        "No unexpected errors should occur. Got: {:?}",
        other_errors
    );
    assert_eq!(
        duplicate_errors, 9,
        "Nine tasks should receive Duplicate error (got {})",
        duplicate_errors
    );

    // Verify the quote was incremented exactly once
    let final_quote = MintQuotesDatabase::get_mint_quote(&*database, &mint_quote.id)
        .await
        .unwrap()
        .expect("Quote should exist");

    assert_eq!(
        final_quote.amount_paid(),
        Amount::from(10).with_unit(CurrencyUnit::Sat),
        "Quote amount should be incremented exactly once"
    );
    assert_eq!(
        final_quote.payments.len(),
        1,
        "Should have exactly one payment recorded"
    );
    assert_eq!(
        final_quote.payments[0].payment_id, payment_id,
        "Payment ID should match"
    );
}

/// Test that rotating a keyset with a final_expiry sets the expiry on the old keyset
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_rotate_keyset_with_expiry() {
    let harness = create_isolated_mint_harness().await;
    let mint = harness.mint();

    // Get the initial active keyset
    let active = mint.get_active_keysets();
    let active_id = active
        .get(&CurrencyUnit::Sat)
        .expect("There is a keyset for unit");
    let initial_keyset = mint.get_keyset_info(active_id).expect("There is keyset");
    assert!(initial_keyset.active);

    // Rotate with a past expiry timestamp
    let past_expiry = cdk::util::unix_time().saturating_sub(3600);
    mint.rotate_keyset(
        CurrencyUnit::Sat,
        cdk_integration_tests::standard_keyset_amounts(32),
        0,
        true,
        Some(past_expiry),
    )
    .await
    .unwrap();

    // The old keyset should now be inactive
    let old_keyset = mint
        .get_keyset_info(&initial_keyset.id)
        .expect("Old keyset still exists");
    assert!(!old_keyset.active, "Old keyset should be inactive");

    // The new keyset should be active
    let active = mint.get_active_keysets();
    let new_active_id = active
        .get(&CurrencyUnit::Sat)
        .expect("There is an active keyset");
    assert_ne!(
        *new_active_id, initial_keyset.id,
        "New active keyset should differ from old"
    );

    // Rotate again without expiry
    mint.rotate_keyset(
        CurrencyUnit::Sat,
        cdk_integration_tests::standard_keyset_amounts(32),
        0,
        true,
        None,
    )
    .await
    .unwrap();

    // Should now have 3 keysets total
    let keysets = mint.keysets();
    assert!(
        keysets.keysets.len() >= 3,
        "Should have at least 3 keysets after two rotations, got {}",
        keysets.keysets.len()
    );

    // Exactly one should be active
    let active_count = keysets.keysets.iter().filter(|k| k.active).count();
    assert_eq!(active_count, 1, "Exactly one keyset should be active");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_builder_does_not_replace_all_expired_keysets() {
    let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");

    let harness1 = TestHarness::builder()
        .mint_db(MintDbKind::Memory)
        .custom_methods::<[&str; 0], &str>([])
        .seed(seed)
        .start_mint(false)
        .build()
        .await
        .expect("build first mint");
    let localstore = harness1.localstore().clone();
    let mint = harness1.mint();

    assert_eq!(mint.keysets().keysets.len(), 1);

    // Include the expired timestamp when deriving the v2 keyset ID.
    mint.rotate_keyset(
        CurrencyUnit::Sat,
        cdk_integration_tests::standard_keyset_amounts(32),
        0,
        true,
        Some(unix_time().saturating_sub(1)),
    )
    .await
    .unwrap();

    let count_before_rebuild = mint.keysets().keysets.len();
    assert_eq!(count_before_rebuild, 2);

    drop(harness1);

    let harness2 = TestHarness::builder()
        .existing_localstore(localstore)
        .custom_methods::<[&str; 0], &str>([])
        .seed(seed)
        .start_mint(false)
        .build()
        .await
        .expect("rebuild mint");

    assert_eq!(
        harness2.mint().keysets().keysets.len(),
        count_before_rebuild
    );
}
