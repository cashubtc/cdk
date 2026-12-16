//! Fake Wallet Integration Tests
//!
//! This file contains tests for the fake wallet backend functionality running
//! against an ephemeral in-process `cdk-axum` HTTP server via [`TestHarness`].
//!
//! Test Scenarios:
//! - Pending payment states and proof handling
//! - Payment failure cases and proof state management
//! - Witness signature validation (NUT-20)
//! - Cross-unit transaction validation
//! - Overflow and balance validation
//! - Duplicate proof detection
//! - Concurrent melt and mint race-condition protection
//! - Quote status tracking (BOLT11 and BOLT12)

use std::sync::Arc;
use std::time::Duration;

use cashu::Amount;
use cdk::amount::SplitTarget;
use cdk::nuts::nut00::{KnownMethod, ProofsMethods};
use cdk::nuts::{
    CurrencyUnit, MeltQuoteState, MeltRequest, MintQuoteState, MintRequest, PaymentMethod,
    PreMintSecrets, Proofs, SecretKey, State, SwapRequest,
};
use cdk::wallet::types::TransactionDirection;
use cdk::wallet::{MeltOutcome, MintConnector};
use cdk::StreamExt;
use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription};
use cdk_integration_tests::harness::{standard_fee_and_amounts, TestHarness, Transport};

async fn start_http_harness() -> TestHarness {
    TestHarness::start_http()
        .await
        .expect("failed to start HTTP test harness")
}

async fn start_multi_unit_http_harness() -> TestHarness {
    TestHarness::builder()
        .transport(Transport::Http)
        .units(vec![CurrencyUnit::Sat, CurrencyUnit::Usd])
        .fixed_exchange_rates(true)
        .build()
        .await
        .expect("failed to start multi-unit HTTP test harness")
}

async fn start_bolt12_http_harness() -> TestHarness {
    TestHarness::builder()
        .transport(Transport::Http)
        .bolt12(true)
        .build()
        .await
        .expect("failed to start BOLT12 HTTP test harness")
}

/// Tests that when both pay and check return pending status, input proofs should remain pending
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_tokens_pending() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    harness.fund_wallet(&wallet, 100, None).await.unwrap();

    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Pending,
        check_payment_state: MeltQuoteState::Pending,
        pay_err: false,
        check_err: false,
    };

    let invoice = create_fake_invoice(1000, serde_json::to_string(&fake_description).unwrap());

    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let prepared = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap();
    let _res = prepared.confirm_prefer_async().await.unwrap();

    assert!(!wallet
        .localstore
        .get_proofs(None, None, Some(vec![State::Pending]), None)
        .await
        .unwrap()
        .is_empty());
}

/// Tests that an unknown follow-up keeps proofs pending while a confirmed
/// failure returns only that payment's proofs to the wallet.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_melt_payment_fail() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("Failed to create new wallet");

    harness.fund_wallet(&wallet, 100, None).await.unwrap();

    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Unknown,
        check_payment_state: MeltQuoteState::Unknown,
        pay_err: true,
        check_err: false,
    };

    let invoice = create_fake_invoice(1000, serde_json::to_string(&fake_description).unwrap());

    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let prepared = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap();
    let outcome = prepared.confirm_prefer_async().await.unwrap();
    assert!(matches!(outcome, MeltOutcome::Pending(_)));

    let pending_before_failed = wallet
        .localstore
        .get_proofs(None, None, Some(vec![State::Pending]), None)
        .await
        .unwrap()
        .len();
    assert!(pending_before_failed > 0);

    // Model an authoritative backend failure response. A dispatch error remains
    // ambiguous even if an immediate follow-up check reports Failed.
    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Failed,
        check_payment_state: MeltQuoteState::Failed,
        pay_err: false,
        check_err: false,
    };

    let invoice = create_fake_invoice(1000, serde_json::to_string(&fake_description).unwrap());

    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    // A confirmed failure should return an error and release its proofs.
    let melt = tokio::time::timeout(Duration::from_secs(15), async {
        let prepared = wallet
            .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
            .await?;
        prepared.confirm().await
    })
    .await
    .expect("authoritative failure should not remain pending");
    assert!(melt.is_err());

    let pending_after_failed = wallet
        .localstore
        .get_proofs(None, None, Some(vec![State::Pending]), None)
        .await
        .unwrap()
        .len();
    assert_eq!(pending_after_failed, pending_before_failed);
}

/// Tests that when both the pay_invoice and check_invoice both fail,
/// the proofs should remain in pending state
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_melt_payment_fail_and_check() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("Failed to create new wallet");

    harness.fund_wallet(&wallet, 100, None).await.unwrap();

    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Unknown,
        check_payment_state: MeltQuoteState::Unknown,
        pay_err: true,
        check_err: true,
    };

    let invoice = create_fake_invoice(7000, serde_json::to_string(&fake_description).unwrap());

    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let prepared = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap();
    prepared.confirm_prefer_async().await.unwrap();

    assert!(!wallet
        .localstore
        .get_proofs(None, None, Some(vec![State::Pending]), None)
        .await
        .unwrap()
        .is_empty());
}

/// Tests that a failed backend status releases proofs while an unknown status
/// keeps them pending.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_melt_payment_return_fail_status() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("Failed to create new wallet");

    harness.fund_wallet(&wallet, 100, None).await.unwrap();

    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Failed,
        check_payment_state: MeltQuoteState::Failed,
        pay_err: false,
        check_err: false,
    };

    let invoice = create_fake_invoice(7000, serde_json::to_string(&fake_description).unwrap());

    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let melt = async {
        let prepared = wallet
            .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
            .await?;
        prepared.confirm().await
    }
    .await;
    assert!(melt.is_err());

    wallet.check_all_pending_proofs().await.unwrap();

    let pending = wallet
        .localstore
        .get_proofs(None, None, Some(vec![State::Pending]), None)
        .await
        .unwrap();
    assert!(pending.is_empty());

    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Unknown,
        check_payment_state: MeltQuoteState::Unknown,
        pay_err: false,
        check_err: false,
    };

    let invoice = create_fake_invoice(7000, serde_json::to_string(&fake_description).unwrap());

    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let prepared = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap();
    let outcome = prepared.confirm_prefer_async().await.unwrap();
    assert!(matches!(outcome, MeltOutcome::Pending(_)));

    wallet.check_all_pending_proofs().await.unwrap();

    assert!(!wallet
        .localstore
        .get_proofs(None, None, Some(vec![State::Pending]), None)
        .await
        .unwrap()
        .is_empty());
}

/// Tests that when the payment backend returns an error with unknown status,
/// the mint should do a second check and keep proofs pending.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_melt_payment_error_unknown() {
    let harness = start_http_harness().await;
    let wallet = harness.create_wallet().await.unwrap();

    harness.fund_wallet(&wallet, 100, None).await.unwrap();

    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Failed,
        check_payment_state: MeltQuoteState::Unknown,
        pay_err: true,
        check_err: false,
    };

    let invoice = create_fake_invoice(7000, serde_json::to_string(&fake_description).unwrap());

    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let prepared = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap();
    let outcome = prepared.confirm_prefer_async().await.unwrap();
    assert!(matches!(outcome, MeltOutcome::Pending(_)));

    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Unknown,
        check_payment_state: MeltQuoteState::Unknown,
        pay_err: true,
        check_err: false,
    };

    let invoice = create_fake_invoice(7000, serde_json::to_string(&fake_description).unwrap());

    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let prepared = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap();
    let outcome = prepared.confirm_prefer_async().await.unwrap();
    assert!(matches!(outcome, MeltOutcome::Pending(_)));

    assert!(!wallet
        .localstore
        .get_proofs(None, None, Some(vec![State::Pending]), None)
        .await
        .unwrap()
        .is_empty());
}

/// Tests that when the payment backend returns an error but the second check returns paid,
/// the melt recovers to Paid and leaves no pending proofs.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_melt_payment_err_paid() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("Failed to create new wallet");

    harness.fund_wallet(&wallet, 100, None).await.unwrap();

    let old_balance = wallet.total_balance().await.expect("balance");

    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Failed,
        check_payment_state: MeltQuoteState::Paid,
        pay_err: true,
        check_err: false,
    };

    let invoice = create_fake_invoice(7000, serde_json::to_string(&fake_description).unwrap());

    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let prepared = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap();
    let melt = prepared.confirm().await.unwrap();

    assert!(melt.fee_paid() == Amount::ZERO);
    assert!(melt.amount() == Amount::from(7));

    assert_eq!(
        old_balance - melt.amount(),
        wallet.total_balance().await.expect("new balance")
    );

    assert!(wallet
        .localstore
        .get_proofs(None, None, Some(vec![State::Pending]), None)
        .await
        .unwrap()
        .is_empty());
}

/// Tests minting tokens with a valid witness signature and verifying the
/// recorded incoming mint transaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_with_witness() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();

    let mut proof_streams = wallet.proof_stream(mint_quote, SplitTarget::default(), None);

    let proofs = proof_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let mint_amount = proofs.total_amount().unwrap();
    assert_eq!(mint_amount, 100.into());

    let transaction = wallet
        .list_transactions(Some(TransactionDirection::Incoming))
        .await
        .unwrap()
        .pop()
        .expect("No transaction found");
    assert_eq!(wallet.mint_url, transaction.mint_url);
    assert_eq!(TransactionDirection::Incoming, transaction.direction);
    assert_eq!(Amount::from(100), transaction.amount);
    assert_eq!(Amount::from(0), transaction.fee);
    assert_eq!(CurrencyUnit::Sat, transaction.unit);
}

/// Tests that minting without a witness signature fails with the correct error
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_without_witness() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();

    let mut payment_streams = wallet.payment_stream(&mint_quote);
    payment_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let http_client = harness.http_client();
    let active_keyset_id = wallet.active_keyset().await.unwrap().id;
    let fee_and_amounts = standard_fee_and_amounts(0);

    let premint_secrets = PreMintSecrets::random(
        active_keyset_id,
        100.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let request = MintRequest {
        quote: mint_quote.id,
        outputs: premint_secrets.blinded_messages(),
        signature: None,
    };

    let response = http_client
        .post_mint(&PaymentMethod::Known(KnownMethod::Bolt11), request)
        .await;

    match response {
        Err(cdk::error::Error::SignatureMissingOrInvalid) => {}
        Err(err) => panic!("Wrong mint response for minting without witness: {}", err),
        Ok(_) => panic!("Minting should not have succeeded without a witness"),
    }
}

/// Tests that minting with an incorrect witness signature fails with the correct error
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_with_wrong_witness() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();

    let mut payment_streams = wallet.payment_stream(&mint_quote);
    payment_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let http_client = harness.http_client();
    let active_keyset_id = wallet.active_keyset().await.unwrap().id;
    let fee_and_amounts = standard_fee_and_amounts(0);

    let premint_secrets = PreMintSecrets::random(
        active_keyset_id,
        100.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let mut request = MintRequest {
        quote: mint_quote.id,
        outputs: premint_secrets.blinded_messages(),
        signature: None,
    };

    let secret_key = SecretKey::generate();
    request
        .sign(&secret_key)
        .expect("failed to sign the mint request");

    let response = http_client
        .post_mint(&PaymentMethod::Known(KnownMethod::Bolt11), request)
        .await;

    match response {
        Err(cdk::error::Error::SignatureMissingOrInvalid) => {}
        Err(err) => panic!(
            "Wrong mint response for minting with wrong witness: {}",
            err
        ),
        Ok(_) => panic!("Minting should not have succeeded with wrong witness"),
    }
}

/// Tests that attempting to mint more tokens than allowed by the quote fails
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_inflated() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();

    let mut payment_streams = wallet.payment_stream(&mint_quote);
    payment_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let active_keyset_id = wallet.active_keyset().await.unwrap().id;
    let fee_and_amounts = standard_fee_and_amounts(0);

    let pre_mint = PreMintSecrets::random(
        active_keyset_id,
        500.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();

    let quote_info = wallet
        .localstore
        .get_mint_quote(&mint_quote.id)
        .await
        .unwrap()
        .expect("there is a quote");

    let mut mint_request = MintRequest {
        quote: mint_quote.id,
        outputs: pre_mint.blinded_messages(),
        signature: None,
    };

    if let Some(secret_key) = quote_info.secret_key {
        mint_request
            .sign(&secret_key)
            .expect("failed to sign the mint request");
    }
    let http_client = harness.http_client();

    let response = http_client
        .post_mint(&PaymentMethod::Known(KnownMethod::Bolt11), mint_request)
        .await;

    match response {
        Err(cdk::Error::TransactionUnbalanced(_, _, _)) => {}
        Err(err) => panic!("Wrong mint error returned: {}", err),
        Ok(_) => panic!("Should not have allowed inflated mint"),
    }
}

/// Tests that a failed inflated mint attempt does not consume the quote
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_inflated_does_not_consume_quote() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();

    let mut payment_streams = wallet.payment_stream(&mint_quote);
    payment_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let active_keyset_id = wallet.active_keyset().await.unwrap().id;
    let fee_and_amounts = standard_fee_and_amounts(0);
    let quote_info = wallet
        .localstore
        .get_mint_quote(&mint_quote.id)
        .await
        .unwrap()
        .expect("there is a quote");
    let secret_key = quote_info.secret_key.expect("Secret key on quote");

    let inflated_pre_mint = PreMintSecrets::random(
        active_keyset_id,
        500.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();

    let mut inflated_request = MintRequest {
        quote: mint_quote.id.clone(),
        outputs: inflated_pre_mint.blinded_messages(),
        signature: None,
    };
    inflated_request
        .sign(&secret_key)
        .expect("failed to sign inflated mint request");

    let http_client = harness.http_client();
    let inflated_response = http_client
        .post_mint(&PaymentMethod::Known(KnownMethod::Bolt11), inflated_request)
        .await;

    assert!(matches!(
        inflated_response,
        Err(cdk::Error::TransactionUnbalanced(_, _, _))
    ));

    let valid_pre_mint = PreMintSecrets::random(
        active_keyset_id,
        100.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();
    let mut valid_request = MintRequest {
        quote: mint_quote.id.clone(),
        outputs: valid_pre_mint.blinded_messages(),
        signature: None,
    };
    valid_request
        .sign(&secret_key)
        .expect("failed to sign valid mint request");

    let valid_response = http_client
        .post_mint(&PaymentMethod::Known(KnownMethod::Bolt11), valid_request)
        .await
        .expect("valid mint request should succeed");
    let total_issued: u64 = valid_response
        .signatures
        .iter()
        .map(|sig| sig.amount.to_u64())
        .sum();
    assert_eq!(total_issued, 100);

    let second_valid_pre_mint = PreMintSecrets::random(
        active_keyset_id,
        100.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();
    let mut second_valid_request = MintRequest {
        quote: mint_quote.id,
        outputs: second_valid_pre_mint.blinded_messages(),
        signature: None,
    };
    second_valid_request
        .sign(&secret_key)
        .expect("failed to sign second valid mint request");

    let second_response = http_client
        .post_mint(
            &PaymentMethod::Known(KnownMethod::Bolt11),
            second_valid_request,
        )
        .await;

    assert!(matches!(
        second_response,
        Err(cdk::Error::IssuedQuote) | Err(cdk::Error::TransactionUnbalanced(_, _, _))
    ));
}

/// Tests concurrent mint attempts with different outputs for the same quote
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_fake_mint_concurrent_same_quote_different_outputs() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();

    let mut payment_streams = wallet.payment_stream(&mint_quote);
    payment_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let active_keyset_id = wallet.active_keyset().await.unwrap().id;
    let fee_and_amounts = standard_fee_and_amounts(0);
    let quote_info = wallet
        .localstore
        .get_mint_quote(&mint_quote.id)
        .await
        .unwrap()
        .expect("there is a quote");
    let secret_key = quote_info.secret_key.expect("Secret key on quote");

    let pre_mint_one = PreMintSecrets::random(
        active_keyset_id,
        100.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();
    let pre_mint_two = PreMintSecrets::random(
        active_keyset_id,
        100.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();

    let mut request_one = MintRequest {
        quote: mint_quote.id.clone(),
        outputs: pre_mint_one.blinded_messages(),
        signature: None,
    };
    request_one
        .sign(&secret_key)
        .expect("failed to sign first request");

    let mut request_two = MintRequest {
        quote: mint_quote.id,
        outputs: pre_mint_two.blinded_messages(),
        signature: None,
    };
    request_two
        .sign(&secret_key)
        .expect("failed to sign second request");

    let client_one = harness.http_client();
    let client_two = harness.http_client();
    let (result_one, result_two) = tokio::join!(
        client_one.post_mint(&PaymentMethod::Known(KnownMethod::Bolt11), request_one),
        client_two.post_mint(&PaymentMethod::Known(KnownMethod::Bolt11), request_two),
    );

    let results = [result_one, result_two];
    let success_count = results.iter().filter(|res| res.is_ok()).count();
    assert_eq!(
        success_count, 1,
        "exactly one concurrent mint should succeed"
    );

    let failure = results
        .into_iter()
        .find_map(Result::err)
        .expect("one concurrent mint should fail");
    assert!(matches!(
        failure,
        cdk::Error::IssuedQuote | cdk::Error::TransactionUnbalanced(_, _, _)
    ));
}

/// Tests that attempting to mint with multiple currency units in the same request fails
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_multiple_units() {
    let harness = start_multi_unit_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();

    let mut payment_streams = wallet.payment_stream(&mint_quote);
    payment_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let active_keyset_id = wallet.active_keyset().await.unwrap().id;
    let fee_and_amounts = standard_fee_and_amounts(0);

    let pre_mint = PreMintSecrets::random(
        active_keyset_id,
        50.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();

    let wallet_usd = harness
        .create_wallet_for_unit(CurrencyUnit::Usd)
        .await
        .expect("failed to create usd wallet");

    let usd_active_keyset_id = wallet_usd.active_keyset().await.unwrap().id;
    let usd_pre_mint = PreMintSecrets::random(
        usd_active_keyset_id,
        50.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();

    let quote_info = wallet
        .localstore
        .get_mint_quote(&mint_quote.id)
        .await
        .unwrap()
        .expect("there is a quote");

    let mut sat_outputs = pre_mint.blinded_messages();
    let mut usd_outputs = usd_pre_mint.blinded_messages();
    sat_outputs.append(&mut usd_outputs);

    let mut mint_request = MintRequest {
        quote: mint_quote.id,
        outputs: sat_outputs,
        signature: None,
    };

    if let Some(secret_key) = quote_info.secret_key {
        mint_request
            .sign(&secret_key)
            .expect("failed to sign the mint request");
    }
    let http_client = harness.http_client();

    let response = http_client
        .post_mint(&PaymentMethod::Known(KnownMethod::Bolt11), mint_request)
        .await;

    match response {
        Err(cdk::Error::MultipleUnits) => {}
        Err(err) => panic!("Wrong mint error returned: {}", err),
        Ok(_) => panic!("Should not have allowed to mint with multiple units"),
    }
}

/// Tests that attempting to swap tokens with multiple currency units fails
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_multiple_unit_swap() {
    let harness = start_multi_unit_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");
    wallet.keysets(Default::default()).await.unwrap();

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let mut proof_streams = wallet.proof_stream(mint_quote, SplitTarget::default(), None);
    let proofs = proof_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let wallet_usd = harness
        .create_wallet_for_unit(CurrencyUnit::Usd)
        .await
        .expect("failed to create usd wallet");
    wallet_usd.keysets(Default::default()).await.unwrap();

    let mint_quote = wallet_usd
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let usd_proofs = wallet_usd
        .wait_and_mint_quote(
            mint_quote,
            SplitTarget::default(),
            None,
            Duration::from_secs(30),
        )
        .await
        .unwrap();

    let active_keyset_id = wallet.active_keyset().await.unwrap().id;
    let fee_and_amounts = standard_fee_and_amounts(0);
    let http_client = harness.http_client();

    {
        let inputs: Proofs = vec![
            proofs.first().expect("There is a proof").clone(),
            usd_proofs.first().expect("There is a proof").clone(),
        ];

        let pre_mint = PreMintSecrets::random(
            active_keyset_id,
            inputs.total_amount().unwrap(),
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();

        let swap_request = SwapRequest::new(inputs, pre_mint.blinded_messages());
        let response = http_client.post_swap(swap_request).await;

        match response {
            Err(cdk::Error::MultipleUnits) => {}
            Err(err) => panic!("Wrong mint error returned: {}", err),
            Ok(_) => panic!("Should not have allowed swap with multiple units"),
        }
    }

    {
        let usd_active_keyset_id = wallet_usd.active_keyset().await.unwrap().id;
        let inputs: Proofs = proofs.into_iter().take(2).collect();

        let total_inputs = inputs.total_amount().unwrap();
        let half = total_inputs / 2.into();
        let usd_pre_mint = PreMintSecrets::random(
            usd_active_keyset_id,
            half,
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();
        let pre_mint = PreMintSecrets::random(
            active_keyset_id,
            total_inputs - half,
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();

        let mut usd_outputs = usd_pre_mint.blinded_messages();
        let mut sat_outputs = pre_mint.blinded_messages();
        usd_outputs.append(&mut sat_outputs);

        let swap_request = SwapRequest::new(inputs, usd_outputs);
        let response = http_client.post_swap(swap_request).await;

        match response {
            Err(cdk::Error::MultipleUnits) => {}
            Err(err) => panic!("Wrong mint error returned: {}", err),
            Ok(_) => panic!("Should not have allowed swap with multiple units"),
        }
    }
}

/// Tests that attempting to melt tokens with multiple currency units fails
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_multiple_unit_melt() {
    let harness = start_multi_unit_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let mut proof_streams = wallet.proof_stream(mint_quote, SplitTarget::default(), None);
    let mut proofs = proof_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let wallet_usd = harness
        .create_wallet_for_unit(CurrencyUnit::Usd)
        .await
        .expect("failed to create usd wallet");

    let mint_quote = wallet_usd
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let mut proof_streams = wallet_usd.proof_stream(mint_quote, SplitTarget::default(), None);
    let mut usd_proofs = proof_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    usd_proofs.reverse();
    proofs.reverse();

    let http_client = harness.http_client();

    {
        let inputs: Proofs = vec![
            proofs.first().expect("There is a proof").clone(),
            usd_proofs.first().expect("There is a proof").clone(),
        ];

        let input_amount: u64 = inputs.total_amount().unwrap().into();
        let invoice = create_fake_invoice((input_amount - 1) * 1000, "".to_string());
        let melt_quote = wallet
            .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
            .await
            .unwrap();

        let melt_request = MeltRequest::new(melt_quote.id, inputs, None);
        let response = http_client
            .post_melt(&PaymentMethod::Known(KnownMethod::Bolt11), melt_request)
            .await;

        match response {
            Err(cdk::Error::MultipleUnits) => {}
            Err(err) => panic!("Wrong mint error returned: {}", err),
            Ok(_) => panic!("Should not have allowed to melt with multiple units"),
        }
    }

    {
        let fee_and_amounts = standard_fee_and_amounts(0);
        let inputs: Proofs = vec![proofs.first().expect("There is a proof").clone()];
        let input_amount: u64 = inputs.total_amount().unwrap().into();

        let invoice = create_fake_invoice((input_amount - 1) * 1000, "".to_string());
        let active_keyset_id = wallet.active_keyset().await.unwrap().id;
        let usd_active_keyset_id = wallet_usd.active_keyset().await.unwrap().id;

        let usd_pre_mint = PreMintSecrets::random(
            usd_active_keyset_id,
            inputs.total_amount().unwrap() + 100.into(),
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();
        let pre_mint = PreMintSecrets::random(
            active_keyset_id,
            100.into(),
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();

        let mut usd_outputs = usd_pre_mint.blinded_messages();
        let mut sat_outputs = pre_mint.blinded_messages();
        usd_outputs.append(&mut sat_outputs);

        let quote = wallet
            .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
            .await
            .unwrap();

        let melt_request = MeltRequest::new(quote.id, inputs, Some(usd_outputs));
        let response = http_client
            .post_melt(&PaymentMethod::Known(KnownMethod::Bolt11), melt_request)
            .await;

        match response {
            Err(cdk::Error::MultipleUnits) => {}
            Err(err) => panic!("Wrong mint error returned: {}", err),
            Ok(_) => panic!("Should not have allowed to melt with multiple units"),
        }
    }
}

/// Tests that swapping tokens where input unit doesn't match output unit fails
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_input_output_mismatch() {
    let harness = start_multi_unit_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let mut proof_streams = wallet.proof_stream(mint_quote, SplitTarget::default(), None);
    let proofs = proof_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let wallet_usd = harness
        .create_wallet_for_unit(CurrencyUnit::Usd)
        .await
        .expect("failed to create new usd wallet");
    let usd_active_keyset_id = wallet_usd.active_keyset().await.unwrap().id;
    let fee_and_amounts = standard_fee_and_amounts(0);

    let pre_mint = PreMintSecrets::random(
        usd_active_keyset_id,
        proofs.total_amount().unwrap(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(proofs, pre_mint.blinded_messages());
    let response = harness.http_client().post_swap(swap_request).await;

    match response {
        Err(cdk::Error::UnitMismatch) => {}
        Err(err) => panic!("Wrong error returned: {}", err),
        Ok(_) => panic!("Should not have allowed swap with mismatched units"),
    }
}

/// Tests that swapping tokens where output amount is greater than input amount fails
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_swap_inflated() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let mut proof_streams = wallet.proof_stream(mint_quote, SplitTarget::default(), None);
    let proofs = proof_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let fee_and_amounts = standard_fee_and_amounts(0);
    let active_keyset_id = wallet.active_keyset().await.unwrap().id;
    let pre_mint = PreMintSecrets::random(
        active_keyset_id,
        101.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(proofs, pre_mint.blinded_messages());
    let response = harness.http_client().post_swap(swap_request).await;

    match response {
        Err(cdk::Error::TransactionUnbalanced(_, _, _)) => {}
        Err(err) => panic!("Wrong mint error returned: {}", err),
        Ok(_) => panic!("Should not have allowed inflated swap"),
    }
}

/// Tests that tokens cannot be spent again after a failed swap attempt
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_swap_spend_after_fail() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let mut proof_streams = wallet.proof_stream(mint_quote, SplitTarget::default(), None);
    let proofs = proof_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let active_keyset_id = wallet.active_keyset().await.unwrap().id;
    let fee_and_amounts = standard_fee_and_amounts(0);
    let http_client = harness.http_client();

    let pre_mint = PreMintSecrets::random(
        active_keyset_id,
        100.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();
    let swap_request = SwapRequest::new(proofs.clone(), pre_mint.blinded_messages());
    assert!(http_client.post_swap(swap_request).await.is_ok());

    let pre_mint = PreMintSecrets::random(
        active_keyset_id,
        101.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();
    let swap_request = SwapRequest::new(proofs.clone(), pre_mint.blinded_messages());
    match http_client.post_swap(swap_request).await {
        Err(cdk::Error::TransactionUnbalanced(_, _, _)) => {}
        Err(err) => panic!("Wrong mint error returned expected TransactionUnbalanced, got: {err}"),
        Ok(_) => panic!("Should not have allowed swap with unbalanced"),
    }

    let pre_mint = PreMintSecrets::random(
        active_keyset_id,
        100.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();
    let swap_request = SwapRequest::new(proofs, pre_mint.blinded_messages());
    match http_client.post_swap(swap_request).await {
        Err(cdk::Error::TokenAlreadySpent) => {}
        Err(err) => panic!("Wrong mint error returned: {}", err),
        Ok(_) => panic!("Should not have allowed spending already-spent proofs"),
    }
}

/// Tests that tokens cannot be melted after a failed swap attempt
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_melt_spend_after_fail() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let mut proof_streams = wallet.proof_stream(mint_quote, SplitTarget::default(), None);
    let proofs = proof_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let active_keyset_id = wallet.active_keyset().await.unwrap().id;
    let fee_and_amounts = standard_fee_and_amounts(0);
    let http_client = harness.http_client();

    let pre_mint = PreMintSecrets::random(
        active_keyset_id,
        100.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();
    let swap_request = SwapRequest::new(proofs.clone(), pre_mint.blinded_messages());
    assert!(http_client.post_swap(swap_request).await.is_ok());

    let pre_mint = PreMintSecrets::random(
        active_keyset_id,
        101.into(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();
    let swap_request = SwapRequest::new(proofs.clone(), pre_mint.blinded_messages());
    match http_client.post_swap(swap_request).await {
        Err(cdk::Error::TransactionUnbalanced(_, _, _)) => {}
        Err(err) => panic!("Wrong mint error returned expected TransactionUnbalanced, got: {err}"),
        Ok(_) => panic!("Should not have allowed swap with unbalanced"),
    }

    let input_amount: u64 = proofs.total_amount().unwrap().into();
    let invoice = create_fake_invoice((input_amount - 1) * 1000, "".to_string());
    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let melt_request = MeltRequest::new(melt_quote.id, proofs, None);
    match http_client
        .post_melt(&PaymentMethod::Known(KnownMethod::Bolt11), melt_request)
        .await
    {
        Err(cdk::Error::TokenAlreadySpent) => {}
        Err(err) => panic!("Wrong mint error returned: {}", err),
        Ok(_) => panic!("Should not have allowed melting already-spent proofs"),
    }
}

/// Tests that attempting to swap with duplicate proofs or duplicate outputs fails
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_duplicate_proofs_swap() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let mut proof_streams = wallet.proof_stream(mint_quote, SplitTarget::default(), None);
    let proofs = proof_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let active_keyset_id = wallet.active_keyset().await.unwrap().id;
    let fee_and_amounts = standard_fee_and_amounts(0);
    let http_client = harness.http_client();

    let inputs = vec![proofs[0].clone(), proofs[0].clone()];
    let pre_mint = PreMintSecrets::random(
        active_keyset_id,
        inputs.total_amount().unwrap(),
        &SplitTarget::None,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(inputs, pre_mint.blinded_messages());
    match http_client.post_swap(swap_request).await {
        Err(cdk::Error::DuplicateInputs) => {}
        Err(err) => panic!(
            "Wrong mint error returned, expected duplicate inputs: {}",
            err
        ),
        Ok(_) => panic!("Should not have allowed duplicate inputs"),
    }

    let blinded_message = pre_mint.blinded_messages();
    let inputs = vec![proofs[0].clone()];
    let outputs = vec![blinded_message[0].clone(), blinded_message[0].clone()];

    let swap_request = SwapRequest::new(inputs, outputs);
    match http_client.post_swap(swap_request).await {
        Err(cdk::Error::DuplicateOutputs) => {}
        Err(err) => panic!(
            "Wrong mint error returned, expected duplicate outputs: {}",
            err
        ),
        Ok(_) => panic!("Should not have allowed duplicate outputs"),
    }
}

/// Tests that attempting to melt with duplicate proofs fails
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_fake_mint_duplicate_proofs_melt() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let mut proof_streams = wallet.proof_stream(mint_quote, SplitTarget::default(), None);
    let proofs = proof_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let inputs = vec![proofs[0].clone(), proofs[0].clone()];
    let invoice = create_fake_invoice(7000, "".to_string());
    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let melt_request = MeltRequest::new(melt_quote.id, inputs, None);
    let response = harness
        .http_client()
        .post_melt(&PaymentMethod::Known(KnownMethod::Bolt11), melt_request)
        .await;

    match response {
        Err(cdk::Error::DuplicateInputs) => {}
        Err(err) => panic!("Wrong mint error returned: {}", err),
        Ok(_) => panic!("Should not have allowed duplicate inputs"),
    }
}

/// Tests that wallet automatically recovers proofs after a failed melt operation,
/// preventing loss of funds
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_proof_recovery_after_failed_melt() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let _proofs = wallet
        .wait_and_mint_quote(
            mint_quote,
            SplitTarget::default(),
            None,
            Duration::from_secs(60),
        )
        .await
        .unwrap();

    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(100));

    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Failed,
        check_payment_state: MeltQuoteState::Failed,
        pay_err: false,
        check_err: false,
    };

    let invoice = create_fake_invoice(1000, serde_json::to_string(&fake_description).unwrap());
    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let melt_result = tokio::time::timeout(Duration::from_secs(15), async {
        let prepared = wallet
            .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
            .await?;
        prepared.confirm().await
    })
    .await
    .expect("authoritative failure should not remain pending");
    assert!(melt_result.is_err(), "Melt should have failed");

    assert_eq!(
        wallet.total_balance().await.unwrap(),
        Amount::from(100),
        "Balance should be recovered"
    );

    let valid_invoice = create_fake_invoice(7000, "".to_string());
    let valid_melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, valid_invoice.to_string(), None, None)
        .await
        .unwrap();

    let successful_melt = async {
        let prepared = wallet
            .prepare_melt(&valid_melt_quote.id, std::collections::HashMap::new())
            .await?;
        prepared.confirm().await
    }
    .await;
    assert!(
        successful_melt.is_ok(),
        "Should be able to spend recovered proofs"
    );
}

/// Regression test for cashubtc/cdk#1891.
///
/// Exercises the chained `prepare_melt(...).await?.confirm().await?` pattern
/// where `PreparedMelt` is consumed on failure. The wallet should recover via
/// the persisted melt saga without requiring `check_all_pending_proofs()`.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_chained_confirm_auto_releases_proofs_on_failure() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    harness.fund_wallet(&wallet, 100, None).await.unwrap();
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(100));

    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Failed,
        check_payment_state: MeltQuoteState::Failed,
        pay_err: false,
        check_err: false,
    };
    let invoice = create_fake_invoice(1000, serde_json::to_string(&fake_description).unwrap());
    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let melt_result = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap()
        .confirm()
        .await;
    assert!(melt_result.is_err(), "Melt should fail on Failed state");

    let pending = wallet
        .localstore
        .get_proofs(None, None, Some(vec![State::Pending]), None)
        .await
        .unwrap();
    assert!(
        pending.is_empty(),
        "no proofs should remain Pending after automatic saga recovery"
    );

    assert_eq!(
        wallet.total_balance().await.unwrap(),
        Amount::from(100),
        "balance should be fully recovered without explicit recovery calls"
    );
}

/// Regression test for the recovered-paid confirm path.
///
/// If the initial melt request errors locally but recovery sees the quote as
/// `Paid`, chained `prepare_melt(...).confirm()` should still return success.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_chained_confirm_recovers_paid_melt() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("Failed to create new wallet");

    harness.fund_wallet(&wallet, 100, None).await.unwrap();
    let old_balance = wallet.total_balance().await.expect("balance");

    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Failed,
        check_payment_state: MeltQuoteState::Paid,
        pay_err: true,
        check_err: false,
    };
    let invoice = create_fake_invoice(7000, serde_json::to_string(&fake_description).unwrap());
    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let melt = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap()
        .confirm()
        .await
        .expect("confirm should recover to Paid");

    assert_eq!(melt.fee_paid(), Amount::ZERO);
    assert_eq!(melt.amount(), Amount::from(7));
    assert_eq!(
        old_balance - melt.amount(),
        wallet.total_balance().await.expect("new balance")
    );

    let pending = wallet
        .localstore
        .get_proofs(None, None, Some(vec![State::Pending]), None)
        .await
        .unwrap();
    assert!(
        pending.is_empty(),
        "paid recovery should not leave pending proofs"
    );
}

/// Tests that concurrent melt attempts for the same invoice result in exactly one success.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_melt_same_invoice() {
    const NUM_WALLETS: usize = 4;

    let harness = TestHarness::builder()
        .transport(Transport::Http)
        .payment_delay(1)
        .build()
        .await
        .expect("failed to start HTTP test harness");

    let mut wallets = Vec::with_capacity(NUM_WALLETS);
    for i in 0..NUM_WALLETS {
        let wallet = Arc::new(
            harness
                .create_wallet()
                .await
                .unwrap_or_else(|_| panic!("failed to create wallet {}", i)),
        );
        wallets.push(wallet);
    }

    for (i, wallet) in wallets.iter().enumerate() {
        harness
            .fund_wallet(wallet, 100, None)
            .await
            .unwrap_or_else(|err| panic!("funding wallet {} failed: {err}", i));
    }

    let fake_description = FakeInvoiceDescription::default();
    let invoice = create_fake_invoice(9000, serde_json::to_string(&fake_description).unwrap());

    let mut melt_quotes = Vec::with_capacity(NUM_WALLETS);
    for wallet in &wallets {
        let melt_quote = wallet
            .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
            .await
            .unwrap();
        melt_quotes.push(melt_quote);
    }

    for quote in &melt_quotes[1..] {
        assert_eq!(
            melt_quotes[0].request, quote.request,
            "All quotes should be for the same invoice"
        );
    }

    let mut handles = Vec::with_capacity(NUM_WALLETS);
    for (wallet, quote) in wallets.iter().zip(melt_quotes.iter()) {
        let wallet_clone = Arc::clone(wallet);
        let quote_id = quote.id.clone();
        handles.push(tokio::spawn(async move {
            let prepared = wallet_clone
                .prepare_melt(&quote_id, std::collections::HashMap::new())
                .await?;
            prepared.confirm().await
        }));
    }

    let mut results = Vec::with_capacity(NUM_WALLETS);
    for handle in handles {
        results.push(handle.await.expect("task panicked"));
    }

    let success_count = results.iter().filter(|r| r.is_ok()).count();
    let failure_count = results.iter().filter(|r| r.is_err()).count();

    assert_eq!(
        success_count, 1,
        "Expected exactly one successful melt, got {}. Results: {:?}",
        success_count, results
    );
    assert_eq!(
        failure_count,
        NUM_WALLETS - 1,
        "Expected {} failed melts, got {}",
        NUM_WALLETS - 1,
        failure_count
    );

    for result in &results {
        if let Err(err) = result {
            let err_str = err.to_string().to_lowercase();
            assert!(
                err_str.contains("duplicate")
                    || err_str.contains("already paid")
                    || err_str.contains("pending")
                    || err_str.contains("payment failed"),
                "Expected duplicate/already paid/pending/payment failed error, got: {}",
                err
            );
        }
    }
}

/// Tests that wallet proofs remain spendable after a failed swap operation
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_proof_recovery_after_failed_swap() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let mut proof_streams = wallet.proof_stream(mint_quote, SplitTarget::default(), None);
    let initial_proofs = proof_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let initial_ys: Vec<_> = initial_proofs.iter().map(|p| p.y().unwrap()).collect();
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(100));

    let unspent_proofs = wallet.get_unspent_proofs().await.unwrap();
    let active_keyset_id = wallet.active_keyset().await.unwrap().id;
    let fee_and_amounts = standard_fee_and_amounts(0);

    let preswap = PreMintSecrets::random(
        active_keyset_id,
        1000.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(unspent_proofs.clone(), preswap.blinded_messages());
    let response = harness.http_client().post_swap(swap_request).await;
    assert!(response.is_err(), "Swap should have failed");

    assert_eq!(
        wallet.total_balance().await.unwrap(),
        Amount::from(100),
        "Balance should still be available"
    );

    let successful_swap = wallet
        .swap(None, SplitTarget::None, unspent_proofs, None, false, false)
        .await;
    assert!(
        successful_swap.is_ok(),
        "Should be able to swap after failed operation"
    );

    let final_proofs = wallet.get_unspent_proofs().await.unwrap();
    let final_ys: Vec<_> = final_proofs.iter().map(|p| p.y().unwrap()).collect();
    assert!(
        initial_ys.iter().any(|y| !final_ys.contains(y)),
        "Proofs should have been swapped to new ones"
    );
}

/// Tests that `prepare_melt_proofs` works correctly with external proofs not in the melter's DB
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_melt_proofs_external() {
    let harness = start_http_harness().await;
    let wallet_sender = harness
        .create_wallet()
        .await
        .expect("failed to create sender wallet");

    let mint_quote = wallet_sender
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let mut proof_streams = wallet_sender.proof_stream(mint_quote, SplitTarget::default(), None);
    let proofs = proof_streams
        .next()
        .await
        .expect("payment")
        .expect("no error");
    assert_eq!(proofs.total_amount().unwrap(), Amount::from(100));

    let wallet_melter = harness
        .create_wallet()
        .await
        .expect("failed to create melter wallet");

    let melter_proofs = wallet_melter.get_unspent_proofs().await.unwrap();
    assert!(
        melter_proofs.is_empty(),
        "Melter wallet should have no proofs initially"
    );

    let fake_description = FakeInvoiceDescription::default();
    let invoice = create_fake_invoice(9000, serde_json::to_string(&fake_description).unwrap());
    let melt_quote = wallet_melter
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let prepared = wallet_melter
        .prepare_melt_proofs(&melt_quote.id, proofs, std::collections::HashMap::new())
        .await
        .unwrap();
    let melted = prepared.confirm().await.unwrap();

    assert_eq!(melted.amount(), Amount::from(9));
    assert_eq!(melted.fee_paid(), 1.into());

    assert!(melted.change().is_some());
    let change_amount = melted.change().unwrap().total_amount().unwrap();
    assert!(change_amount > Amount::ZERO, "Should have received change");

    let melter_balance = wallet_melter.total_balance().await.unwrap();
    assert_eq!(melter_balance, change_amount);

    let transactions = wallet_melter
        .list_transactions(Some(TransactionDirection::Outgoing))
        .await
        .unwrap();
    assert_eq!(transactions.len(), 1);
    assert_eq!(transactions[0].amount, Amount::from(9));
}

/// Tests that melt automatically performs a swap when proofs don't exactly match
/// the required amount (quote + fee_reserve + input_fee).
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_melt_with_swap_for_exact_amount() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    harness.fund_wallet(&wallet, 100, None).await.unwrap();

    let initial_balance = wallet.total_balance().await.unwrap();
    assert_eq!(initial_balance, Amount::from(100));

    let fake_description = FakeInvoiceDescription::default();
    let invoice = create_fake_invoice(7000, serde_json::to_string(&fake_description).unwrap());
    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let prepared = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap();
    let melted = prepared.confirm().await.unwrap();

    assert_eq!(melted.amount(), Amount::from(7));

    let final_balance = wallet.total_balance().await.unwrap();
    assert!(
        final_balance < initial_balance,
        "Balance should have decreased after melt"
    );
    assert_eq!(
        final_balance,
        initial_balance - melted.amount() - melted.fee_paid(),
        "Final balance should be initial - amount - fees"
    );
}

/// Tests that melt works correctly when proofs already match the required amount.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_melt_exact_proofs_no_swap_needed() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    harness.fund_wallet(&wallet, 1000, None).await.unwrap();
    let initial_balance = wallet.total_balance().await.unwrap();
    assert_eq!(initial_balance, Amount::from(1000));

    let fake_description = FakeInvoiceDescription::default();
    let invoice = create_fake_invoice(64_000, serde_json::to_string(&fake_description).unwrap());
    let melt_quote = wallet
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();

    let prepared = wallet
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .unwrap();
    let melted = prepared.confirm().await.unwrap();

    assert_eq!(melted.amount(), Amount::from(64));

    let final_balance = wallet.total_balance().await.unwrap();
    assert_eq!(
        final_balance,
        initial_balance - melted.amount() - melted.fee_paid()
    );
}

/// Tests `mint_unissued_quotes` for multiple paid Bolt11 quotes
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_check_all_mint_quotes_bolt11() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote_1 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();
    let mut payment_stream_1 = wallet.payment_stream(&mint_quote_1);
    payment_stream_1
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let mint_quote_2 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(50.into()), None, None)
        .await
        .unwrap();
    let mut payment_stream_2 = wallet.payment_stream(&mint_quote_2);
    payment_stream_2
        .next()
        .await
        .expect("payment")
        .expect("no error");

    assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);

    let total_minted = wallet.mint_unissued_quotes().await.unwrap();
    assert_eq!(total_minted, Amount::from(150));
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(150));

    let second_check = wallet.mint_unissued_quotes().await.unwrap();
    assert_eq!(second_check, Amount::ZERO);
}

/// Tests the `get_unissued_mint_quotes` wallet method
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_get_unissued_mint_quotes_wallet() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    // Create a quote without checking/minting it
    let unpaid_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(100.into()), None, None)
        .await
        .unwrap();

    // Create another quote and wait for payment without minting
    let paid_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(50.into()), None, None)
        .await
        .unwrap();
    let mut payment_stream = wallet.payment_stream(&paid_quote);
    payment_stream
        .next()
        .await
        .expect("payment")
        .expect("no error");

    // Create a third quote and fully mint it
    let minted_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(25.into()), None, None)
        .await
        .unwrap();
    let mut proof_stream = wallet.proof_stream(minted_quote.clone(), SplitTarget::default(), None);
    proof_stream
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let unissued_quotes = wallet.get_unissued_mint_quotes().await.unwrap();
    assert_eq!(
        unissued_quotes.len(),
        2,
        "Should have 2 unissued quotes (unpaid and paid-not-issued)"
    );

    let quote_ids: Vec<&str> = unissued_quotes.iter().map(|q| q.id.as_str()).collect();
    assert!(
        quote_ids.contains(&unpaid_quote.id.as_str()),
        "Unpaid quote should be included"
    );
    assert!(
        quote_ids.contains(&paid_quote.id.as_str()),
        "Paid but not issued quote should be included"
    );
    assert!(
        !quote_ids.contains(&minted_quote.id.as_str()),
        "Fully minted quote should NOT be included"
    );
}

/// Tests that mint quote state is properly updated after minting
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_check_mint_quote_status_updates_after_minting() {
    let harness = start_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_amount = Amount::from(100);
    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(mint_amount), None, None)
        .await
        .unwrap();

    let quote_before = wallet
        .localstore
        .get_mint_quote(&mint_quote.id)
        .await
        .unwrap()
        .expect("Quote should exist");
    assert_eq!(quote_before.amount_issued, Amount::ZERO);

    let proofs = wallet
        .wait_and_mint_quote(
            mint_quote.clone(),
            SplitTarget::default(),
            None,
            Duration::from_secs(60),
        )
        .await
        .expect("minting should succeed");

    let minted_amount = proofs.total_amount().unwrap();
    assert_eq!(minted_amount, mint_amount);

    let quote_after = wallet
        .localstore
        .get_mint_quote(&mint_quote.id)
        .await
        .unwrap();

    if let Some(quote) = quote_after {
        assert_eq!(
            quote.amount_issued, minted_amount,
            "amount_issued should be updated after minting"
        );
    }

    let unissued = wallet.get_unissued_mint_quotes().await.unwrap();
    let unissued_ids: Vec<&str> = unissued.iter().map(|q| q.id.as_str()).collect();
    assert!(
        !unissued_ids.contains(&mint_quote.id.as_str()),
        "Fully minted quote should not appear in unissued quotes"
    );
}

/// Tests that Bolt12 payment notifications persist `amount_issued` updates.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_check_mint_quote_status_updates_amount_issued_for_bolt12() {
    let harness = start_bolt12_http_harness().await;
    let wallet = harness
        .create_wallet()
        .await
        .expect("failed to create new wallet");

    let mint_quote = wallet
        .mint_quote(PaymentMethod::BOLT12, Some(Amount::from(100)), None, None)
        .await
        .expect("failed to create Bolt12 quote");

    let mut payment_stream = wallet.payment_stream(&mint_quote);
    let paid_amount = payment_stream
        .next()
        .await
        .expect("payment event")
        .expect("no payment stream error")
        .1
        .expect("Bolt12 payment stream should return remaining amount to mint");

    let quote_after_notification = wallet
        .localstore
        .get_mint_quote(&mint_quote.id)
        .await
        .expect("quote lookup should succeed")
        .expect("quote should remain in localstore after notification");

    assert_eq!(quote_after_notification.amount_paid, Amount::from(100));
    assert_eq!(
        quote_after_notification.amount_issued,
        Amount::ZERO,
        "payment notification should not mark funds as issued before minting"
    );

    let proofs = wallet
        .mint(&mint_quote.id, SplitTarget::default(), None)
        .await
        .expect("minting should succeed");
    let minted_amount = proofs.total_amount().expect("proofs should total");
    assert_eq!(minted_amount, paid_amount);

    let quote_after_mint = wallet
        .check_mint_quote_status(&mint_quote.id)
        .await
        .expect("quote status check should succeed");

    assert_eq!(quote_after_mint.payment_method, PaymentMethod::BOLT12);
    assert_eq!(quote_after_mint.amount_paid, minted_amount);
    assert_eq!(
        quote_after_mint.amount_issued, minted_amount,
        "amount_issued should match the issued amount after Bolt12 minting"
    );
    assert_eq!(
        quote_after_mint.state,
        MintQuoteState::Issued,
        "quote should be fully issued after minting"
    );

    let mint_response = harness
        .http_client()
        .get_mint_quote_status(PaymentMethod::BOLT12, &mint_quote.id)
        .await
        .expect("mint quote status request should succeed");

    match mint_response {
        cdk_common::MintQuoteResponse::Bolt12(response) => {
            assert_eq!(response.amount_paid, minted_amount);
            assert_eq!(response.amount_issued, minted_amount);
        }
        response => panic!("expected Bolt12 quote response, got {response:?}"),
    }
}
