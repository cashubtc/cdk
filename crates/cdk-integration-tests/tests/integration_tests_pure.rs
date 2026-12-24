//! This file contains integration tests for the Cashu Development Kit (CDK)
//!
//! These tests verify the interaction between mint and wallet components, simulating real-world usage scenarios.
//! They test the complete flow of operations including wallet funding, token swapping, sending tokens between wallets,
//! and other operations that require client-mint interaction.
//!
//! Test Environment:
//! - Uses pure in-memory mint instances for fast execution
//! - Tests run concurrently with multi-threaded tokio runtime
//! - No external dependencies (Lightning nodes, databases) required

use std::assert_eq;
use std::collections::{HashMap, HashSet};
use std::hash::RandomState;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use bip39::Mnemonic;
use cashu::amount::SplitTarget;
use cashu::dhke::construct_proofs;
use cashu::mint_url::MintUrl;
use cashu::nuts::nut10::Conditions;
use cashu::nuts::SigFlag;
use cashu::{
    BlindedMessage, CurrencyUnit, Id, KeySet, KeySetInfo, MeltRequest, NotificationPayload,
    PaymentMethod, PreMintSecrets, ProofState, SecretKey, SpendingConditions, State, SwapRequest,
};
use cdk::mint::{Admission, Mint};
use cdk::nuts::nut00::ProofsMethods;
use cdk::subscription::Params;
use cdk::types::QuoteTTL;
use cdk::wallet::types::{TransactionDirection, TransactionId, TransactionStatus};
use cdk::wallet::{MintConnector, P2PKLockedProofSendMode, ReceiveOptions, SendMemo, SendOptions};
use cdk::{Amount, StreamExt};
use cdk_common::mint::{Operation, OperationKind};
use cdk_common::payment::{
    MintPayment, OutgoingPaymentOptions, PaymentIdentifier, PaymentQuoteResponse,
};
use cdk_common::wallet::ProofInfo;
use cdk_common::{MeltQuoteCreateResponse, MeltQuoteRequest, MeltQuoteResponse};
use cdk_fake_wallet::create_fake_invoice;
use cdk_integration_tests::init_pure_tests::*;
use futures::Stream;
use tokio::time::sleep;

fn to_keyset_infos(keysets: &[KeySet]) -> Vec<KeySetInfo> {
    keysets
        .iter()
        .map(|ks| KeySetInfo {
            id: ks.id,
            unit: ks.unit.clone(),
            active: ks.active.unwrap_or(true),
            input_fee_ppk: ks.input_fee_ppk,
            final_expiry: ks.final_expiry,
        })
        .collect()
}

/// Tests the token swap and send functionality:
/// 1. Alice gets funded with 64 sats
/// 2. Alice prepares to send 40 sats (which requires internal swapping)
/// 3. Alice sends the token
/// 4. Carol receives the token and has the correct balance
#[tokio::test]
async fn test_swap_to_send() {
    setup_tracing();
    let mint_bob = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 64 sats
    fund_wallet(&wallet_alice, 64, None)
        .await
        .expect("Failed to fund wallet");
    let balance_alice = wallet_alice
        .total_balance()
        .await
        .expect("Failed to get balance");
    assert_eq!(Amount::from(64), balance_alice);

    // Alice wants to send 40 sats, which internally swaps
    let prepared_send = wallet_alice
        .prepare_send(Amount::from(40), SendOptions::default())
        .await
        .expect("Failed to prepare send");
    assert_eq!(
        HashSet::<_, RandomState>::from_iter(
            prepared_send.proofs().ys().expect("Failed to get ys")
        ),
        HashSet::from_iter(
            wallet_alice
                .get_reserved_proofs()
                .await
                .expect("Failed to get reserved proofs")
                .ys()
                .expect("Failed to get ys")
        )
    );
    let send_transaction_id = TransactionId::from_saga_id(prepared_send.operation_id());
    let token = prepared_send
        .confirm(Some(SendMemo::for_token("test_swapt_to_send")))
        .await
        .expect("Failed to send token");
    let keysets_info = to_keyset_infos(&wallet_alice.keysets(Default::default()).await.unwrap());
    let token_proofs = token.proofs(&keysets_info).unwrap();
    assert_eq!(
        Amount::from(40),
        token_proofs
            .total_amount()
            .expect("Failed to get total amount")
    );
    assert_eq!(
        Amount::from(24),
        wallet_alice
            .total_balance()
            .await
            .expect("Failed to get balance")
    );
    assert_eq!(
        HashSet::<_, RandomState>::from_iter(token_proofs.ys().expect("Failed to get ys")),
        HashSet::from_iter(
            wallet_alice
                .get_pending_spent_proofs()
                .await
                .expect("Failed to get pending spent proofs")
                .ys()
                .expect("Failed to get ys")
        )
    );

    let transaction = wallet_alice
        .get_transaction(send_transaction_id)
        .await
        .expect("Failed to get transaction")
        .expect("Transaction not found");
    assert_eq!(wallet_alice.mint_url, transaction.mint_url);
    assert_eq!(TransactionDirection::Outgoing, transaction.direction);
    assert_eq!(Amount::from(40), transaction.amount);
    assert_eq!(Amount::from(0), transaction.fee);
    assert_eq!(CurrencyUnit::Sat, transaction.unit);
    assert_eq!(token_proofs.ys().unwrap(), transaction.ys);
    assert_eq!(TransactionStatus::Pending, transaction.status);

    // Alice sends cashu, Carol receives
    let wallet_carol = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create Carol's wallet");
    let received_amount = wallet_carol
        .receive_proofs(
            token_proofs.clone(),
            ReceiveOptions::default(),
            token.memo().clone(),
            Some(token.to_string()),
        )
        .await
        .expect("Failed to receive proofs");

    assert_eq!(Amount::from(40), received_amount);
    assert_eq!(
        Amount::from(40),
        wallet_carol
            .total_balance()
            .await
            .expect("Failed to get Carol's balance")
    );

    let transaction = wallet_carol
        .list_transactions(Some(TransactionDirection::Incoming))
        .await
        .expect("Failed to list transactions")
        .into_iter()
        .find(|transaction| {
            transaction.ys == token_proofs.ys().expect("Failed to get transaction ys")
        })
        .expect("Transaction not found");
    assert_ne!(send_transaction_id, transaction.id());
    assert_eq!(wallet_carol.mint_url, transaction.mint_url);
    assert_eq!(TransactionDirection::Incoming, transaction.direction);
    assert_eq!(Amount::from(40), transaction.amount);
    assert_eq!(Amount::from(0), transaction.fee);
    assert_eq!(CurrencyUnit::Sat, transaction.unit);
    assert_eq!(token_proofs.ys().unwrap(), transaction.ys);
    assert_eq!(token.memo().clone(), transaction.memo);
    assert_eq!(TransactionStatus::Completed, transaction.status);
}

/// Sending and receiving the same token in one wallet must create two history entries.
#[tokio::test]
async fn test_send_to_same_wallet_preserves_transaction_history() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint)
        .await
        .expect("Failed to create test wallet");

    fund_wallet(&wallet, 64, None)
        .await
        .expect("Failed to fund wallet");

    let prepared_send = wallet
        .prepare_send(Amount::from(40), SendOptions::default())
        .await
        .expect("Failed to prepare send");
    let outgoing_id = TransactionId::from_saga_id(prepared_send.operation_id());
    let token = prepared_send
        .confirm(Some(SendMemo::for_token("self-send")))
        .await
        .expect("Failed to send token");
    let keysets_info = to_keyset_infos(&wallet.keysets(Default::default()).await.unwrap());
    let token_proofs = token.proofs(&keysets_info).unwrap();
    let token_ys = token_proofs.ys().expect("Failed to get token ys");

    wallet
        .receive_proofs(
            token_proofs,
            ReceiveOptions::default(),
            token.memo().clone(),
            Some(token.to_string()),
        )
        .await
        .expect("Failed to receive token");

    let outgoing = wallet
        .get_transaction(outgoing_id)
        .await
        .expect("Failed to get outgoing transaction")
        .expect("Outgoing transaction not found");
    assert_eq!(outgoing.direction, TransactionDirection::Outgoing);
    assert_eq!(outgoing.status, TransactionStatus::Pending);
    assert_eq!(outgoing.ys, token_ys);

    let incoming = wallet
        .list_transactions(Some(TransactionDirection::Incoming))
        .await
        .expect("Failed to list incoming transactions")
        .into_iter()
        .find(|transaction| transaction.ys == token_ys)
        .expect("Incoming transaction not found");
    assert_eq!(incoming.status, TransactionStatus::Completed);
    assert_ne!(incoming.id(), outgoing_id);
}

/// Tests the NUT-06 functionality (mint discovery):
/// 1. Alice gets funded with 64 sats
/// 2. Verifies the initial mint URL is in the mint info
/// 3. Updates the mint URL to a new value
/// 4. Verifies the wallet balance is maintained after changing the mint URL
#[tokio::test]
async fn test_mint_nut06() {
    setup_tracing();
    let mint_bob = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let mut wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 64 sats
    fund_wallet(&wallet_alice, 64, None)
        .await
        .expect("Failed to fund wallet");
    let balance_alice = wallet_alice
        .total_balance()
        .await
        .expect("Failed to get balance");
    assert_eq!(Amount::from(64), balance_alice);

    // Verify keyset amounts after minting
    let keyset_id = mint_bob.pubkeys().keysets.first().unwrap().id;
    let total_issued = mint_bob.total_issued().await.unwrap();
    let issued_amount = total_issued
        .get(&keyset_id)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert_eq!(
        issued_amount,
        Amount::from(64),
        "Should have issued 64 sats"
    );

    let transaction = wallet_alice
        .list_transactions(None)
        .await
        .expect("Failed to list transactions")
        .pop()
        .expect("No transactions found");
    assert_eq!(wallet_alice.mint_url, transaction.mint_url);
    assert_eq!(TransactionDirection::Incoming, transaction.direction);
    assert_eq!(Amount::from(64), transaction.amount);
    assert_eq!(Amount::from(0), transaction.fee);
    assert_eq!(CurrencyUnit::Sat, transaction.unit);
    assert_eq!(TransactionStatus::Completed, transaction.status);

    let initial_mint_url = wallet_alice.mint_url.clone();
    let mint_info_before = wallet_alice
        .fetch_mint_info()
        .await
        .expect("Failed to get mint info")
        .unwrap();
    assert!(mint_info_before
        .urls
        .unwrap()
        .contains(&initial_mint_url.to_string()));

    // Wallet updates mint URL
    let new_mint_url = MintUrl::from_str("https://new-mint-url").expect("Failed to parse mint URL");
    wallet_alice
        .update_mint_url(new_mint_url.clone())
        .await
        .expect("Failed to update mint URL");

    // Check balance after mint URL was updated
    let balance_alice_after = wallet_alice
        .total_balance()
        .await
        .expect("Failed to get balance after URL update");
    assert_eq!(Amount::from(64), balance_alice_after);
}

/// Attempt to double spend proofs on swap
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_mint_double_spend() {
    setup_tracing();
    let mint_bob = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 64 sats
    fund_wallet(&wallet_alice, 64, None)
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let keys = mint_bob.pubkeys().keysets.first().unwrap().clone();
    let keyset_id = keys.id;
    let fee_and_amounts = (0, ((0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>())).into();

    let preswap = PreMintSecrets::random(
        keyset_id,
        proofs.total_amount().unwrap(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(proofs.clone(), preswap.blinded_messages());

    let swap = mint_bob.process_swap_request(swap_request).await;
    assert!(swap.is_ok());

    let preswap_two = PreMintSecrets::random(
        keyset_id,
        proofs.total_amount().unwrap(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let swap_two_request = SwapRequest::new(proofs, preswap_two.blinded_messages());

    match mint_bob.process_swap_request(swap_two_request).await {
        Ok(_) => panic!("Proofs double spent"),
        Err(err) => match err {
            cdk::Error::TokenAlreadySpent => (),
            _ => panic!("Wrong error returned"),
        },
    }
}

/// This attempts to swap for more outputs then inputs.
/// This will work if the mint does not check for outputs amounts overflowing
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_attempt_to_swap_by_overflowing() {
    setup_tracing();
    let mint_bob = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 64 sats
    fund_wallet(&wallet_alice, 64, None)
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let amount = 2_u64.pow(63);

    let keys = mint_bob.pubkeys().keysets.first().unwrap().clone();
    let keyset_id = keys.id;

    let pre_mint_amount = PreMintSecrets::from_secrets(
        keyset_id,
        vec![amount.into()],
        vec![cashu::secret::Secret::generate()],
    )
    .unwrap();
    let pre_mint_amount_two = PreMintSecrets::from_secrets(
        keyset_id,
        vec![amount.into()],
        vec![cashu::secret::Secret::generate()],
    )
    .unwrap();

    let mut pre_mint = PreMintSecrets::from_secrets(
        keyset_id,
        vec![1.into()],
        vec![cashu::secret::Secret::generate()],
    )
    .unwrap();

    pre_mint.combine(pre_mint_amount);
    pre_mint.combine(pre_mint_amount_two);

    let swap_request = SwapRequest::new(proofs.clone(), pre_mint.blinded_messages());

    match mint_bob.process_swap_request(swap_request).await {
        Ok(_) => panic!("Swap occurred with overflow"),
        Err(err) => match err {
            cdk::Error::NUT03(cdk::nuts::nut03::Error::Amount(_)) => (),
            cdk::Error::AmountOverflow => (),
            cdk::Error::AmountError(_) => (),
            cdk::Error::TransactionUnbalanced(_, _, _) => (),
            _ => {
                panic!("Wrong error returned in swap overflow {:?}", err);
            }
        },
    }
}

/// Tests that the mint correctly rejects unbalanced swap requests:
/// 1. Attempts to swap for less than the input amount (95 < 100)
/// 2. Attempts to swap for more than the input amount (101 > 100)
/// 3. Both should fail with TransactionUnbalanced error
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_swap_unbalanced() {
    setup_tracing();
    let mint_bob = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 100 sats
    fund_wallet(&wallet_alice, 100, None)
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let keyset_id = get_keyset_id(&mint_bob).await;

    let fee_and_amounts = (0, ((0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>())).into();

    // Try to swap for less than the input amount (95 < 100)
    let preswap = PreMintSecrets::random(
        keyset_id,
        95.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .expect("Failed to create preswap");

    let swap_request = SwapRequest::new(proofs.clone(), preswap.blinded_messages());

    match mint_bob.process_swap_request(swap_request).await {
        Ok(_) => panic!("Swap was allowed unbalanced"),
        Err(err) => match err {
            cdk::Error::TransactionUnbalanced(_, _, _) => (),
            _ => panic!("Wrong error returned"),
        },
    }

    // Try to swap for more than the input amount (101 > 100)
    let preswap = PreMintSecrets::random(
        keyset_id,
        101.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .expect("Failed to create preswap");

    let swap_request = SwapRequest::new(proofs.clone(), preswap.blinded_messages());

    match mint_bob.process_swap_request(swap_request).await {
        Ok(_) => panic!("Swap was allowed unbalanced"),
        Err(err) => match err {
            cdk::Error::TransactionUnbalanced(_, _, _) => (),
            _ => panic!("Wrong error returned"),
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
pub async fn test_p2pk_swap() {
    setup_tracing();
    let mint_bob = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 100 sats
    fund_wallet(&wallet_alice, 100, None)
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let keyset_id = get_keyset_id(&mint_bob).await;

    let secret = SecretKey::generate();

    let spending_conditions = SpendingConditions::new_p2pk(secret.public_key(), None);
    let fee_and_amounts = (0, ((0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>())).into();

    let pre_swap = PreMintSecrets::with_conditions(
        keyset_id,
        100.into(),
        &SplitTarget::default(),
        &spending_conditions,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(proofs.clone(), pre_swap.blinded_messages());

    let keys = mint_bob.pubkeys().keysets.first().cloned().unwrap().keys;

    let post_swap = mint_bob.process_swap_request(swap_request).await.unwrap();

    let mut proofs = construct_proofs(
        post_swap.signatures,
        pre_swap.rs(),
        pre_swap.secrets(),
        &keys,
    )
    .unwrap();

    let pre_swap = PreMintSecrets::random(
        keyset_id,
        100.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(proofs.clone(), pre_swap.blinded_messages());

    // Listen for status updates on all input proof pks
    let public_keys_to_listen: Vec<_> = swap_request
        .inputs()
        .ys()
        .unwrap()
        .iter()
        .map(|pk| pk.to_string())
        .collect();

    let mut listener = mint_bob
        .pubsub_manager()
        .subscribe(Params {
            kind: cdk::nuts::nut17::Kind::ProofState,
            filters: public_keys_to_listen.clone(),
            id: Arc::new("test".into()),
        })
        .expect("valid subscription");

    // Consume the initial UNSPENT state for every input before any transition
    let mut initial: HashSet<String> = public_keys_to_listen.iter().cloned().collect();
    while !initial.is_empty() {
        let msg = tokio::time::timeout(Duration::from_secs(5), listener.recv())
            .await
            .expect("initial proof state")
            .expect("subscription closed");
        match msg.into_inner() {
            NotificationPayload::ProofState(ProofState { y, state, .. }) => {
                assert_eq!(state, State::Unspent, "unexpected initial state");
                assert!(initial.remove(&y.to_string()), "duplicate initial state");
            }
            _ => panic!("Wrong message received"),
        }
    }

    match mint_bob.process_swap_request(swap_request).await {
        Ok(_) => panic!("Proofs spent without sig"),
        Err(err) => match err {
            cdk::Error::NUT11(cdk::nuts::nut11::Error::SignaturesNotProvided) => (),
            _ => {
                println!("{:?}", err);
                panic!("Wrong error returned")
            }
        },
    }

    for proof in &mut proofs {
        proof.sign_p2pk(secret.clone()).unwrap();
    }

    let swap_request = SwapRequest::new(proofs.clone(), pre_swap.blinded_messages());

    let attempt_swap = mint_bob.process_swap_request(swap_request).await;

    assert!(attempt_swap.is_ok());

    sleep(Duration::from_secs(1)).await;

    let mut msgs = HashMap::new();
    while let Some(msg) = listener.try_recv() {
        match msg.into_inner() {
            NotificationPayload::ProofState(ProofState { y, state, .. }) => {
                msgs.entry(y.to_string())
                    .or_insert_with(Vec::new)
                    .push(state);
            }
            _ => panic!("Wrong message received"),
        }
    }

    for (i, key) in public_keys_to_listen.into_iter().enumerate() {
        let statuses = msgs.remove(&key).expect("some events");
        // Every input pk receives two state updates, as there are only two state transitions
        assert_eq!(
            statuses,
            vec![State::Pending, State::Spent],
            "failed to test key {:?} (pos {})",
            key,
            i,
        );
    }

    assert!(listener.try_recv().is_none(), "no other event is happening");
    assert!(msgs.is_empty(), "Only expected key events are received");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_swap_overpay_underpay_fee() {
    setup_tracing();
    let mint_bob = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");

    mint_bob
        .rotate_keyset(
            CurrencyUnit::Sat,
            cdk_integration_tests::standard_keyset_amounts(32),
            1,
            true,
            None,
        )
        .await
        .unwrap();

    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 100 sats
    fund_wallet(&wallet_alice, 1000, None)
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let keyset_id = mint_bob.pubkeys().keysets.first().unwrap().id;
    let fee_and_amounts = (0, ((0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>())).into();

    let preswap = PreMintSecrets::random(
        keyset_id,
        9998.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(proofs.clone(), preswap.blinded_messages());

    // Attempt to swap overpaying fee
    match mint_bob.process_swap_request(swap_request).await {
        Ok(_) => panic!("Swap was allowed unbalanced"),
        Err(err) => match err {
            cdk::Error::TransactionUnbalanced(_, _, _) => (),
            _ => {
                println!("{:?}", err);
                panic!("Wrong error returned")
            }
        },
    }

    let preswap = PreMintSecrets::random(
        keyset_id,
        1000.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(proofs.clone(), preswap.blinded_messages());

    // Attempt to swap underpaying fee
    match mint_bob.process_swap_request(swap_request).await {
        Ok(_) => panic!("Swap was allowed unbalanced"),
        Err(err) => match err {
            cdk::Error::TransactionUnbalanced(_, _, _) => (),
            _ => {
                println!("{:?}", err);
                panic!("Wrong error returned")
            }
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_mint_enforce_fee() {
    setup_tracing();
    let mint_bob = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");

    mint_bob
        .rotate_keyset(
            CurrencyUnit::Sat,
            cdk_integration_tests::standard_keyset_amounts(32),
            1,
            true,
            None,
        )
        .await
        .unwrap();

    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 100 sats
    fund_wallet(&wallet_alice, 1010, Some(SplitTarget::Value(Amount::ONE)))
        .await
        .expect("Failed to fund wallet");

    let mut proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let keys = mint_bob.pubkeys().keysets.first().unwrap().clone();
    let keyset_id = keys.id;
    let fee_and_amounts = (0, ((0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>())).into();

    let five_proofs: Vec<_> = proofs.drain(..5).collect();

    let preswap = PreMintSecrets::random(
        keyset_id,
        5.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(five_proofs.clone(), preswap.blinded_messages());

    // Attempt to swap underpaying fee
    match mint_bob.process_swap_request(swap_request).await {
        Ok(_) => panic!("Swap was allowed unbalanced"),
        Err(err) => match err {
            cdk::Error::TransactionUnbalanced(_, _, _) => (),
            _ => {
                println!("{:?}", err);
                panic!("Wrong error returned")
            }
        },
    }

    let preswap = PreMintSecrets::random(
        keyset_id,
        4.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(five_proofs.clone(), preswap.blinded_messages());

    let res = mint_bob.process_swap_request(swap_request).await;

    assert!(res.is_ok());

    let thousnad_proofs: Vec<_> = proofs.drain(..1001).collect();

    let preswap = PreMintSecrets::random(
        keyset_id,
        1000.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(thousnad_proofs.clone(), preswap.blinded_messages());

    // Attempt to swap underpaying fee
    match mint_bob.process_swap_request(swap_request).await {
        Ok(_) => panic!("Swap was allowed unbalanced"),
        Err(err) => match err {
            cdk::Error::TransactionUnbalanced(_, _, _) => (),
            _ => {
                println!("{:?}", err);
                panic!("Wrong error returned")
            }
        },
    }

    let preswap = PreMintSecrets::random(
        keyset_id,
        999.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(thousnad_proofs.clone(), preswap.blinded_messages());

    let _ = mint_bob.process_swap_request(swap_request).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_mint_max_outputs_exceeded_mint() {
    setup_tracing();
    // Set max outputs to 5
    let mint_bob = create_mint_with_limits(Some((100, 5)))
        .await
        .expect("Failed to create test mint");

    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice tries to mint 10 sats with split target 1 (requesting 10 outputs)
    // This should fail because max_outputs is 5
    let result = fund_wallet(&wallet_alice, 10, Some(SplitTarget::Value(Amount::ONE))).await;

    match result {
        Ok(_) => panic!("Mint allowed exceeding max outputs"),
        Err(err) => {
            if let Some(cdk::Error::MaxOutputsExceeded { actual, max }) =
                err.downcast_ref::<cdk::Error>()
            {
                // actual might be more than 10 depending on internal splitting logic, but certainly > 5
                assert!(*actual >= 10);
                assert_eq!(*max, 5);
            } else {
                panic!("Wrong error returned: {:?}", err);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_mint_max_inputs_exceeded_melt() {
    setup_tracing();
    // Set max inputs to 5
    let mint_bob = create_mint_with_limits(Some((5, 100)))
        .await
        .expect("Failed to create test mint");

    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 10 sats with small outputs to have enough proofs
    fund_wallet(&wallet_alice, 10, Some(SplitTarget::Value(Amount::ONE)))
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    // Use 6 proofs (limit is 5)
    let six_proofs: Vec<_> = proofs.iter().take(6).cloned().collect();
    assert_eq!(six_proofs.len(), 6);

    let fake_invoice = create_fake_invoice(1000, "".to_string());
    let melt_quote = wallet_alice
        .melt_quote(PaymentMethod::BOLT11, fake_invoice.to_string(), None, None)
        .await
        .expect("Failed to create melt quote");

    let melt_request = MeltRequest::new(melt_quote.id.parse().unwrap(), six_proofs, None);

    match mint_bob.melt(&melt_request).await {
        Ok(_) => panic!("Melt allowed exceeding max inputs"),
        Err(err) => match err {
            cdk::Error::MaxInputsExceeded { actual, max } => {
                assert_eq!(actual, 6);
                assert_eq!(max, 5);
            }
            _ => panic!("Wrong error returned: {:?}", err),
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_mint_max_outputs_exceeded_melt() {
    setup_tracing();
    // Set max outputs to 20
    let mint_bob = create_mint_with_limits(Some((100, 20)))
        .await
        .expect("Failed to create test mint");

    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 100 sats
    fund_wallet(&wallet_alice, 100, None)
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let fake_invoice = create_fake_invoice(1000, "".to_string()); // 1000 msat = 1 sat
    let melt_quote = wallet_alice
        .melt_quote(PaymentMethod::BOLT11, fake_invoice.to_string(), None, None)
        .await
        .expect("Failed to create melt quote");

    let keys = mint_bob.pubkeys().keysets.first().unwrap().clone();
    let keyset_id = keys.id;
    let fee_and_amounts = (0, ((0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>())).into();

    // Create 21 blinded messages for change (limit is 20)
    let preswap = PreMintSecrets::random(
        keyset_id,
        21.into(),
        &SplitTarget::Value(Amount::ONE),
        &fee_and_amounts,
    )
    .unwrap();

    let change_messages = preswap.blinded_messages();
    assert!(change_messages.len() >= 21);
    let excessive_change: Vec<_> = change_messages.into_iter().take(21).collect();

    let melt_request = MeltRequest::new(
        melt_quote.id.parse().unwrap(),
        proofs,
        Some(excessive_change),
    );

    match mint_bob.melt(&melt_request).await {
        Ok(_) => panic!("Melt allowed exceeding max outputs"),
        Err(err) => match err {
            cdk::Error::MaxOutputsExceeded { actual, max } => {
                assert_eq!(actual, 21);
                assert_eq!(max, 20);
            }
            _ => panic!("Wrong error returned: {:?}", err),
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_mint_max_inputs_exceeded() {
    setup_tracing();
    let mint_bob = create_mint_with_limits(Some((5, 100)))
        .await
        .expect("Failed to create test mint");

    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 100 sats with small outputs to have enough proofs
    fund_wallet(&wallet_alice, 100, Some(SplitTarget::Value(Amount::ONE)))
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let keys = mint_bob.pubkeys().keysets.first().unwrap().clone();
    let keyset_id = keys.id;
    let fee_and_amounts = (0, ((0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>())).into();

    // Use 6 proofs (limit is 5)
    let six_proofs: Vec<_> = proofs.iter().take(6).cloned().collect();
    assert_eq!(six_proofs.len(), 6);

    let preswap = PreMintSecrets::random(
        keyset_id,
        6.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(six_proofs, preswap.blinded_messages());

    match mint_bob.process_swap_request(swap_request).await {
        Ok(_) => panic!("Swap allowed exceeding max inputs"),
        Err(err) => match err {
            cdk::Error::MaxInputsExceeded { actual, max } => {
                assert_eq!(actual, 6);
                assert_eq!(max, 5);
            }
            _ => panic!("Wrong error returned: {:?}", err),
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_mint_max_outputs_exceeded() {
    setup_tracing();
    // Set max outputs to 20
    let mint_bob = create_mint_with_limits(Some((100, 20)))
        .await
        .expect("Failed to create test mint");

    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 50 sats
    fund_wallet(&wallet_alice, 50, None)
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let keys = mint_bob.pubkeys().keysets.first().unwrap().clone();
    let keyset_id = keys.id;
    let fee_and_amounts = (0, ((0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>())).into();

    // Try to split into 21 outputs (limit is 20)
    let preswap = PreMintSecrets::random(
        keyset_id,
        21.into(),
        &SplitTarget::Value(Amount::ONE),
        &fee_and_amounts,
    )
    .unwrap();

    // Verify we generated enough messages
    let messages = preswap.blinded_messages();
    // We expect 21 messages because we asked for split target of 1 sat for 21 sats total.
    assert!(messages.len() >= 21);

    // Just take 21 messages to trigger the limit
    let excessive_messages: Vec<_> = messages.into_iter().take(21).collect();

    let swap_request = SwapRequest::new(proofs, excessive_messages);

    match mint_bob.process_swap_request(swap_request).await {
        Ok(_) => panic!("Swap allowed exceeding max outputs"),
        Err(err) => match err {
            cdk::Error::MaxOutputsExceeded { actual, max } => {
                assert_eq!(actual, 21);
                assert_eq!(max, 20);
            }
            _ => panic!("Wrong error returned: {:?}", err),
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_mint_change_with_fee_melt() {
    setup_tracing();
    let mint_bob = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");

    mint_bob
        .rotate_keyset(
            CurrencyUnit::Sat,
            cdk_integration_tests::standard_keyset_amounts(32),
            1,
            true,
            None,
        )
        .await
        .unwrap();

    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 100 sats
    fund_wallet(&wallet_alice, 100, Some(SplitTarget::Value(Amount::ONE)))
        .await
        .expect("Failed to fund wallet");

    let keyset_id = mint_bob.pubkeys().keysets.first().unwrap().id;

    // Check amounts after minting
    let total_issued = mint_bob.total_issued().await.unwrap();
    let total_redeemed = mint_bob.total_redeemed().await.unwrap();
    let initial_issued = total_issued.get(&keyset_id).copied().unwrap_or_default();
    let initial_redeemed = total_redeemed
        .get(&keyset_id)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert_eq!(
        initial_issued,
        Amount::from(100),
        "Should have issued 100 sats, got {:?}",
        total_issued
    );
    assert_eq!(
        initial_redeemed,
        Amount::ZERO,
        "Should have redeemed 0 sats initially, "
    );

    let proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let fake_invoice = create_fake_invoice(1000, "".to_string());

    let melt_quote = wallet_alice
        .melt_quote(PaymentMethod::BOLT11, fake_invoice.to_string(), None, None)
        .await
        .unwrap();

    let prepared = wallet_alice
        .prepare_melt_proofs(&melt_quote.id, proofs, std::collections::HashMap::new())
        .await
        .unwrap();
    let w = prepared.confirm().await.unwrap();

    assert_eq!(w.change().unwrap().total_amount().unwrap(), 97.into());

    // Check amounts after melting
    // Melting redeems 100 sats and issues 97 sats as change
    let total_issued = mint_bob.total_issued().await.unwrap();
    let total_redeemed = mint_bob.total_redeemed().await.unwrap();
    let after_issued = total_issued
        .get(&keyset_id)
        .copied()
        .unwrap_or(Amount::ZERO);
    let after_redeemed = total_redeemed
        .get(&keyset_id)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert_eq!(
        after_issued,
        Amount::from(197),
        "Should have issued 197 sats total (100 initial + 97 change)"
    );
    assert_eq!(
        after_redeemed,
        Amount::from(100),
        "Should have redeemed 100 sats from the melt"
    );
}
/// Tests concurrent double-spending attempts by trying to use the same proofs
/// in 3 swap transactions simultaneously using tokio tasks
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn test_concurrent_double_spend_swap() {
    setup_tracing();
    let mint_bob = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 100 sats
    fund_wallet(&wallet_alice, 100, None)
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let keyset_id = get_keyset_id(&mint_bob).await;
    let fee_and_amounts = (0, ((0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>())).into();

    // Create 3 identical swap requests with the same proofs
    let preswap1 = PreMintSecrets::random(
        keyset_id,
        100.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .expect("Failed to create preswap");
    let swap_request1 = SwapRequest::new(proofs.clone(), preswap1.blinded_messages());

    let preswap2 = PreMintSecrets::random(
        keyset_id,
        100.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .expect("Failed to create preswap");
    let swap_request2 = SwapRequest::new(proofs.clone(), preswap2.blinded_messages());

    let preswap3 = PreMintSecrets::random(
        keyset_id,
        100.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .expect("Failed to create preswap");
    let swap_request3 = SwapRequest::new(proofs.clone(), preswap3.blinded_messages());

    // Spawn 3 concurrent tasks to process the swap requests
    let mint_clone1 = mint_bob.clone();
    let mint_clone2 = mint_bob.clone();
    let mint_clone3 = mint_bob.clone();

    let task1 = tokio::spawn(async move { mint_clone1.process_swap_request(swap_request1).await });

    let task2 = tokio::spawn(async move { mint_clone2.process_swap_request(swap_request2).await });

    let task3 = tokio::spawn(async move { mint_clone3.process_swap_request(swap_request3).await });

    // Wait for all tasks to complete
    let results = tokio::try_join!(task1, task2, task3).expect("Tasks failed to complete");

    // Count successes and failures
    let mut success_count = 0;
    let mut token_already_spent_count = 0;

    for result in [results.0, results.1, results.2] {
        match result {
            Ok(_) => success_count += 1,
            Err(err) => match err {
                cdk::Error::TokenAlreadySpent | cdk::Error::TokenPending => {
                    token_already_spent_count += 1
                }
                other_err => panic!("Unexpected error: {:?}", other_err),
            },
        }
    }

    // Only one swap should succeed, the other two should fail with TokenAlreadySpent
    assert_eq!(1, success_count, "Expected exactly one successful swap");
    assert_eq!(
        2, token_already_spent_count,
        "Expected exactly two TokenAlreadySpent errors"
    );

    // Verify that all proofs are marked as spent in the mint
    let states = mint_bob
        .localstore()
        .get_proofs_states(&proofs.iter().map(|p| p.y().unwrap()).collect::<Vec<_>>())
        .await
        .expect("Failed to get proof state");

    for state in states {
        assert_eq!(
            State::Spent,
            state.expect("Known state"),
            "Expected proof to be marked as spent, but got {:?}",
            state
        );
    }
}

/// Tests concurrent double-spending attempts by trying to use the same proofs
/// in 3 melt transactions simultaneously using tokio tasks
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn test_concurrent_double_spend_melt() {
    setup_tracing();
    let mint_bob = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint_bob.clone())
        .await
        .expect("Failed to create test wallet");

    // Alice gets 100 sats
    fund_wallet(&wallet_alice, 100, None)
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    // Create a Lightning invoice for the melt
    let invoice = create_fake_invoice(1000, "".to_string());

    // Create a melt quote
    let melt_quote = wallet_alice
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .expect("Failed to create melt quote");

    // Get the quote ID and payment request
    let quote_id = melt_quote.id.clone();

    // Create 3 identical melt requests with the same proofs
    let mint_clone1 = mint_bob.clone();
    let mint_clone2 = mint_bob.clone();
    let mint_clone3 = mint_bob.clone();

    let melt_request = MeltRequest::new(quote_id.parse().unwrap(), proofs.clone(), None);
    let melt_request2 = melt_request.clone();
    let melt_request3 = melt_request.clone();

    // Spawn 3 concurrent tasks to process the melt requests
    let task1 = tokio::spawn(async move {
        let pending = mint_clone1.melt(&melt_request).await?;
        pending.await
    });

    let task2 = tokio::spawn(async move {
        let pending = mint_clone2.melt(&melt_request2).await?;
        pending.await
    });

    let task3 = tokio::spawn(async move {
        let pending = mint_clone3.melt(&melt_request3).await?;
        pending.await
    });

    // Wait for all tasks to complete
    let results = tokio::try_join!(task1, task2, task3).expect("Tasks failed to complete");

    // Count successes and failures
    let mut success_count = 0;
    let mut token_already_spent_count = 0;

    for result in [results.0, results.1, results.2] {
        match result {
            Ok(_) => success_count += 1,
            Err(err) => match err {
                cdk::Error::TokenAlreadySpent | cdk::Error::TokenPending => {
                    token_already_spent_count += 1;
                    println!("Got expected error: {:?}", err);
                }
                other_err => {
                    println!("Got unexpected error: {:?}", other_err);
                    token_already_spent_count += 1;
                }
            },
        }
    }

    // Only one melt should succeed, the other two should fail
    assert_eq!(1, success_count, "Expected exactly one successful melt");
    assert_eq!(
        2, token_already_spent_count,
        "Expected exactly two TokenAlreadySpent errors"
    );

    // Verify that all proofs are marked as spent in the mint
    let states = mint_bob
        .localstore()
        .get_proofs_states(&proofs.iter().map(|p| p.y().unwrap()).collect::<Vec<_>>())
        .await
        .expect("Failed to get proof state");

    for state in states {
        assert_eq!(
            State::Spent,
            state.expect("Known state"),
            "Expected proof to be marked as spent, but got {:?}",
            state
        );
    }
}

/// Tests that P2PK send with force_swap works when the mint charges fees.
///
/// When a wallet has no proofs matching the P2PK spending conditions,
/// `prepare_send` sets `force_swap=true` and re-selects from all proofs.
/// All selected proofs are routed through a swap (which costs a fee).
///
/// Bug: `select_proofs` was called with `include_fees=opts.include_fee`
/// instead of `include_fees=opts.include_fee || force_swap`, so with the
/// default `include_fee=false`, proofs were selected without accounting
/// for the swap fee. The swap then couldn't produce enough output,
/// causing `InsufficientFunds` during confirm.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2pk_send_force_swap_with_fees() {
    setup_tracing();

    // Create a mint with fee_ppk=1000 (1 sat per input proof)
    let mint = create_mint_with_fee(1000)
        .await
        .expect("Failed to create test mint with fees");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create test wallet");

    // Fund wallet with 64 sats (normal proofs, no P2PK conditions)
    fund_wallet(&wallet, 64, None)
        .await
        .expect("Failed to fund wallet");
    assert_eq!(
        Amount::from(64),
        wallet.total_balance().await.expect("Failed to get balance")
    );

    // Generate P2PK spending conditions
    let secret = SecretKey::generate();
    let spending_conditions = SpendingConditions::new_p2pk(secret.public_key(), None);

    let send_amount = Amount::from(10);

    // Attempt to send with P2PK conditions (triggers force_swap since no proofs match)
    let prepared = wallet
        .prepare_send(
            send_amount,
            SendOptions {
                conditions: Some(spending_conditions),
                ..Default::default() // include_fee: false
            },
        )
        .await
        .expect("prepare_send should select enough proofs to cover amount + swap fee");

    let swap_fee = prepared.swap_fee();
    assert!(
        swap_fee > Amount::ZERO,
        "Expected non-zero swap fee for force_swap with fee_ppk=1000"
    );

    // All proofs should be routed through swap (force_swap=true)
    assert!(
        !prepared.proofs_to_swap().is_empty(),
        "Expected proofs_to_swap to be non-empty for force_swap"
    );
    assert!(
        prepared.proofs_to_send().is_empty(),
        "Expected proofs_to_send to be empty for force_swap"
    );

    // Confirm the send — this is where the bug manifests: the swap can't
    // produce enough output because the selected proofs don't cover the fee
    let token = prepared
        .confirm(None)
        .await
        .expect("confirm should succeed — swap should produce enough output");

    // Verify token contains exactly the requested amount
    let keysets_info = to_keyset_infos(&wallet.keysets(Default::default()).await.unwrap());
    let token_proofs = token.proofs(&keysets_info).unwrap();
    assert_eq!(
        send_amount,
        token_proofs.total_amount().unwrap(),
        "Token should contain exactly the send amount"
    );

    // Verify wallet balance decreased by amount + swap_fee
    let expected_balance = Amount::from(64) - send_amount - swap_fee;
    assert_eq!(
        expected_balance,
        wallet.total_balance().await.unwrap(),
        "Wallet balance should be reduced by send amount + swap fee"
    );
}

/// Tests that P2PK send with force_swap and include_fee=true works when the
/// mint charges fees.
///
/// Same scenario as above, but with `include_fee: true` so the token includes
/// enough value for the recipient to pay the redemption fee and receive the
/// full requested amount.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2pk_send_force_swap_with_fees_include_fee() {
    setup_tracing();

    // Create a mint with fee_ppk=1000 (1 sat per input proof)
    let mint = create_mint_with_fee(1000)
        .await
        .expect("Failed to create test mint with fees");
    let wallet_sender = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create sender wallet");
    let wallet_receiver = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create receiver wallet");

    // Fund sender with 64 sats
    fund_wallet(&wallet_sender, 64, None)
        .await
        .expect("Failed to fund wallet");

    // Generate P2PK spending conditions
    let secret = SecretKey::generate();
    let spending_conditions = SpendingConditions::new_p2pk(secret.public_key(), None);

    let send_amount = Amount::from(10);

    // Send with include_fee=true so token covers the redemption fee
    let prepared = wallet_sender
        .prepare_send(
            send_amount,
            SendOptions {
                conditions: Some(spending_conditions),
                include_fee: true,
                ..Default::default()
            },
        )
        .await
        .expect("prepare_send should succeed with include_fee and force_swap");

    let swap_fee = prepared.swap_fee();
    let send_fee = prepared.send_fee();
    assert!(
        swap_fee > Amount::ZERO,
        "Expected non-zero swap fee for force_swap with fee_ppk=1000"
    );
    assert!(
        send_fee > Amount::ZERO,
        "Expected non-zero send fee with include_fee=true and fee_ppk=1000"
    );

    let token = prepared
        .confirm(None)
        .await
        .expect("confirm should succeed");

    // Token should include amount + send_fee (so recipient can pay the redemption fee)
    let keysets_info = to_keyset_infos(&wallet_sender.keysets(Default::default()).await.unwrap());
    let token_proofs = token.proofs(&keysets_info).unwrap();
    assert_eq!(
        send_amount + send_fee,
        token_proofs.total_amount().unwrap(),
        "Token should contain send amount + redemption fee"
    );

    // Receiver redeems the token using the P2PK signing key
    let received_amount = wallet_receiver
        .receive(
            &token.to_string(),
            ReceiveOptions {
                p2pk_signing_keys: vec![secret],
                ..Default::default()
            },
        )
        .await
        .expect("Receiver should be able to redeem P2PK token");

    // Receiver should get exactly the send_amount after the redemption fee is deducted
    assert_eq!(
        send_amount, received_amount,
        "Receiver should get exactly the requested amount after fees"
    );

    // Verify sender balance
    let expected_sender_balance = Amount::from(64) - send_amount - swap_fee - send_fee;
    assert_eq!(
        expected_sender_balance,
        wallet_sender.total_balance().await.unwrap(),
        "Sender balance should be reduced by amount + swap_fee + send_fee"
    );
}

/// Tests that an `include_fee` send quotes the fee its token actually costs the
/// receiver rather than the initial over-estimate from `split_with_fee`.
///
/// At 1000 ppk, `15.split_with_fee` returns `[1, 2, 16]` (3 proofs -> fee 3).
/// An 18-sat token splits into `[2, 16]` and only costs 2 to redeem, which would
/// overpay by 1 sat. A 16-sat token is a single proof whose redemption fee is 1,
/// so the receiver nets exactly 15 for the lowest fee.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_send_include_fee_quotes_the_fee_the_token_costs() {
    setup_tracing();

    let mint = create_mint_with_fee(1000)
        .await
        .expect("Failed to create test mint with fees");
    let wallet_sender = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create sender wallet");
    let wallet_receiver = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create receiver wallet");

    fund_wallet(&wallet_sender, 64, None)
        .await
        .expect("Failed to fund wallet");

    let send_amount = Amount::from(15);
    let prepared = wallet_sender
        .prepare_send(
            send_amount,
            SendOptions {
                include_fee: true,
                ..Default::default()
            },
        )
        .await
        .expect("prepare_send should succeed with include_fee");

    let swap_fee = prepared.swap_fee();
    let send_fee = prepared.send_fee();
    assert_eq!(
        Amount::from(1),
        send_fee,
        "A 16-sat token holds one proof, which costs the receiver 1 to redeem"
    );

    let token = prepared
        .confirm(None)
        .await
        .expect("confirm should succeed");

    let keysets_info = to_keyset_infos(&wallet_sender.keysets(Default::default()).await.unwrap());
    let token_proofs = token.proofs(&keysets_info).unwrap();
    assert_eq!(
        send_amount + send_fee,
        token_proofs.total_amount().unwrap(),
        "Token should contain send amount + redemption fee"
    );

    let received_amount = wallet_receiver
        .receive(&token.to_string(), ReceiveOptions::default())
        .await
        .expect("Receiver should be able to redeem the token");
    assert_eq!(
        send_amount, received_amount,
        "Receiver should get exactly the requested amount after fees"
    );

    let expected_sender_balance = Amount::from(64) - send_amount - swap_fee - send_fee;
    assert_eq!(
        expected_sender_balance,
        wallet_sender.total_balance().await.unwrap(),
        "Sender balance should be reduced by amount + swap_fee + send_fee"
    );
}

#[tokio::test]
async fn test_batch_mint_two_quotes() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create test wallet");

    let quote1 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(32)), None, None)
        .await
        .expect("Failed to create quote1");
    let quote2 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(32)), None, None)
        .await
        .expect("Failed to create quote2");

    wallet
        .payment_stream(&quote1)
        .next()
        .await
        .expect("payment")
        .expect("no error");
    wallet
        .payment_stream(&quote2)
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let proofs = wallet
        .batch_mint(
            &[&quote1.id, &quote2.id],
            SplitTarget::default(),
            None,
            None,
        )
        .await
        .expect("Failed to batch mint");

    let issued_quote1 = wallet
        .check_mint_quote_status(&quote1.id)
        .await
        .expect("Failed to check quote1");
    let issued_quote2 = wallet
        .check_mint_quote_status(&quote2.id)
        .await
        .expect("Failed to check quote2");
    assert_eq!(issued_quote1.amount_issued, Amount::from(32));
    assert_eq!(issued_quote2.amount_issued, Amount::from(32));

    let total = proofs.total_amount().expect("Failed to get total amount");
    assert_eq!(total, Amount::from(64), "Total minted should be 64 sats");

    let balance = wallet.total_balance().await.expect("Failed to get balance");
    assert_eq!(
        balance,
        Amount::from(64),
        "Wallet balance should be 64 sats"
    );
}

#[tokio::test]
async fn test_batch_mint_single_quote() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create test wallet");

    let quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(64)), None, None)
        .await
        .expect("Failed to create quote");

    wallet
        .payment_stream(&quote)
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let proofs = wallet
        .batch_mint(&[&quote.id], SplitTarget::default(), None, None)
        .await
        .expect("Failed to batch mint with single quote");

    let total = proofs.total_amount().expect("Failed to get total amount");
    assert_eq!(total, Amount::from(64), "Total minted should be 64 sats");

    let balance = wallet.total_balance().await.expect("Failed to get balance");
    assert_eq!(
        balance,
        Amount::from(64),
        "Wallet balance should be 64 sats"
    );
}

#[tokio::test]
async fn test_batch_mint_three_quotes_different_amounts() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create test wallet");

    let quote1 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(10)), None, None)
        .await
        .expect("Failed to create quote1");
    let quote2 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(20)), None, None)
        .await
        .expect("Failed to create quote2");
    let quote3 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(34)), None, None)
        .await
        .expect("Failed to create quote3");

    wallet
        .payment_stream(&quote1)
        .next()
        .await
        .expect("payment")
        .expect("no error");
    wallet
        .payment_stream(&quote2)
        .next()
        .await
        .expect("payment")
        .expect("no error");
    wallet
        .payment_stream(&quote3)
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let proofs = wallet
        .batch_mint(
            &[&quote1.id, &quote2.id, &quote3.id],
            SplitTarget::default(),
            None,
            None,
        )
        .await
        .expect("Failed to batch mint");

    let total = proofs.total_amount().expect("Failed to get total amount");
    assert_eq!(total, Amount::from(64), "Total minted should be 64 sats");

    let balance = wallet.total_balance().await.expect("Failed to get balance");
    assert_eq!(
        balance,
        Amount::from(64),
        "Wallet balance should be 64 sats"
    );
}

#[tokio::test]
async fn test_batch_mint_duplicate_quote_ids() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create test wallet");

    let quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(32)), None, None)
        .await
        .expect("Failed to create quote");

    wallet
        .payment_stream(&quote)
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let result = wallet
        .batch_mint(&[&quote.id, &quote.id], SplitTarget::default(), None, None)
        .await;

    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), cdk::Error::DuplicateInputs));
}

#[tokio::test]
async fn test_batch_mint_empty_quotes() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create test wallet");

    let result = wallet
        .batch_mint(&[], SplitTarget::default(), None, None)
        .await;

    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), cdk::Error::UnknownQuote));
}

#[tokio::test]
async fn test_direct_connector_custom_melt_enum_roundtrip() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let connector = DirectMintConnection::new(mint.clone());

    let request = MeltQuoteRequest::Custom(cdk::nuts::MeltQuoteCustomRequest {
        method: "paypal".to_string(),
        request: "invoice-123".to_string(),
        unit: CurrencyUnit::Sat,
        amount: None,
        extra: serde_json::Value::Null,
    });

    let quote = connector
        .post_melt_quote(request)
        .await
        .expect("Failed to create custom melt quote");

    let (method, quote_response) = match quote {
        MeltQuoteCreateResponse::Custom((method, response)) => (method, response),
        other => panic!("Expected custom melt quote create response, got {other:?}"),
    };

    assert_eq!(method, PaymentMethod::Custom("paypal".to_string()));
    assert!(quote_response.extra.is_null());

    let status = connector
        .get_melt_quote_status(method.clone(), &quote_response.quote)
        .await
        .expect("Failed to check custom melt quote status");

    let quote_status = match status {
        MeltQuoteResponse::Custom((status_method, response)) => {
            assert_eq!(status_method, method);
            response
        }
        other => panic!("Expected custom melt status response, got {other:?}"),
    };

    assert_eq!(quote_status.quote, quote_response.quote);

    assert_eq!(quote_status.request.as_deref(), Some("invoice-123"));
    assert_eq!(quote_status.extra, quote_response.extra);
}

#[tokio::test]
async fn test_fake_wallet_custom_mint_and_melt_flow() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint)
        .await
        .expect("Failed to create test wallet");
    let method = PaymentMethod::Custom("paypal".to_string());

    let mint_quote = wallet
        .mint_quote(method.clone(), Some(Amount::from(64)), None, None)
        .await
        .expect("Failed to create custom mint quote");

    assert_eq!(mint_quote.payment_method, method);
    assert!(mint_quote.request.starts_with("paypal:"));

    let proofs = wallet
        .wait_and_mint_quote(
            mint_quote,
            SplitTarget::default(),
            None,
            Duration::from_secs(10),
        )
        .await
        .expect("Failed to mint custom quote");

    assert_eq!(
        Amount::from(64),
        proofs.total_amount().expect("Failed to total proofs")
    );
    assert_eq!(
        Amount::from(64),
        wallet.total_balance().await.expect("Failed to get balance")
    );

    let melt_quote = wallet
        .melt_quote(
            method.clone(),
            "paypal:merchant-request",
            None,
            Some(r#"{"amount":20}"#.to_string()),
        )
        .await
        .expect("Failed to create custom melt quote");

    assert_eq!(melt_quote.payment_method, method);
    assert_eq!(Amount::from(20), melt_quote.amount);

    let finalized = wallet
        .prepare_melt(&melt_quote.id, HashMap::new())
        .await
        .expect("Failed to prepare custom melt")
        .confirm()
        .await
        .expect("Failed to confirm custom melt");

    assert_eq!(cdk_common::nuts::MeltQuoteState::Paid, finalized.state());
    assert_eq!(Amount::from(20), finalized.amount());
    assert_eq!(Some("paypal:merchant-request"), finalized.payment_proof());
}

/// A paid custom-method melt quote reports its change when its status is
/// checked, like bolt11, bolt12 and onchain quotes do.
#[tokio::test]
async fn test_fake_wallet_custom_melt_quote_status_includes_change() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create test wallet");
    let method = PaymentMethod::Custom("paypal".to_string());

    let mint_quote = wallet
        .mint_quote(method.clone(), Some(Amount::from(64)), None, None)
        .await
        .expect("Failed to create custom mint quote");
    wallet
        .wait_and_mint_quote(
            mint_quote,
            SplitTarget::default(),
            None,
            Duration::from_secs(10),
        )
        .await
        .expect("Failed to mint custom quote");

    let melt_quote = wallet
        .melt_quote(
            method.clone(),
            "paypal:merchant-request",
            None,
            Some(r#"{"amount":20}"#.to_string()),
        )
        .await
        .expect("Failed to create custom melt quote");
    let quote_id = cdk_common::QuoteId::from_str(&melt_quote.id).expect("valid quote id");

    // Melt with all 64 sat and blank outputs so the mint owes change.
    let proofs = wallet
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");
    assert_eq!(proofs.total_amount().unwrap(), Amount::from(64));
    let keyset_id = mint.pubkeys().keysets.first().unwrap().id;
    let blank_outputs = PreMintSecrets::blank(keyset_id, Amount::from(64))
        .expect("Failed to create blank outputs")
        .blinded_messages();
    let melt_request = MeltRequest::new(quote_id.clone(), proofs, Some(blank_outputs));

    let melt_response = mint
        .melt(&melt_request)
        .await
        .expect("Failed to start melt")
        .await
        .expect("Failed to melt");
    assert_eq!(
        cdk_common::nuts::MeltQuoteState::Paid,
        melt_response.state()
    );
    let melt_change = melt_response
        .change()
        .expect("the melt response should carry change")
        .clone();
    assert!(!melt_change.is_empty());

    let status = mint
        .check_melt_quote(&quote_id, Some(&method))
        .await
        .expect("Failed to check custom melt quote");

    assert_eq!(cdk_common::nuts::MeltQuoteState::Paid, status.state());
    assert_eq!(
        status.change(),
        Some(&melt_change),
        "a paid custom melt quote should report the change it was settled with"
    );
}

#[tokio::test]
async fn test_batch_mint_unknown_quote() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create test wallet");

    let quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(32)), None, None)
        .await
        .expect("Failed to create quote");

    wallet
        .payment_stream(&quote)
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let result = wallet
        .batch_mint(
            &[&quote.id, "non-existent-quote-id"],
            SplitTarget::default(),
            None,
            None,
        )
        .await;

    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), cdk::Error::UnknownQuote));
}

#[tokio::test]
async fn test_batch_mint_already_issued_quote() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create test wallet");

    // First, mint normally
    let quote1 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(32)), None, None)
        .await
        .expect("Failed to create quote1");

    wallet
        .payment_stream(&quote1)
        .next()
        .await
        .expect("payment")
        .expect("no error");

    // Normal mint
    let mut stream = wallet.proof_stream(quote1.clone(), SplitTarget::default(), None);
    stream.next().await.expect("proofs").expect("mint error");

    // Now create a second quote and try to batch with the already-issued one
    let quote2 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(32)), None, None)
        .await
        .expect("Failed to create quote2");

    wallet
        .payment_stream(&quote2)
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let result = wallet
        .batch_mint(
            &[&quote1.id, &quote2.id],
            SplitTarget::default(),
            None,
            None,
        )
        .await;

    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), cdk::Error::IssuedQuote));
}

#[tokio::test]
async fn test_batch_mint_then_spend() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create test wallet");

    let quote1 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(32)), None, None)
        .await
        .expect("Failed to create quote1");
    let quote2 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(32)), None, None)
        .await
        .expect("Failed to create quote2");

    wallet
        .payment_stream(&quote1)
        .next()
        .await
        .expect("payment")
        .expect("no error");
    wallet
        .payment_stream(&quote2)
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let proofs = wallet
        .batch_mint(
            &[&quote1.id, &quote2.id],
            SplitTarget::default(),
            None,
            None,
        )
        .await
        .expect("Failed to batch mint");

    let total = proofs.total_amount().expect("Failed to get total amount");
    assert_eq!(total, Amount::from(64));

    let balance_before = wallet.total_balance().await.expect("Failed to get balance");
    assert_eq!(balance_before, Amount::from(64));

    let prepared_send = wallet
        .prepare_send(Amount::from(40), SendOptions::default())
        .await
        .expect("Failed to prepare send");

    let token = prepared_send
        .confirm(Some(SendMemo::for_token("test_batch_mint_then_spend")))
        .await
        .expect("Failed to send token");

    let balance_after = wallet.total_balance().await.expect("Failed to get balance");

    // Original 64 - 40 sent = 24 remaining (minus fees)
    assert!(
        balance_after < Amount::from(64),
        "Balance should decrease after send"
    );

    let keysets_info = to_keyset_infos(&wallet.keysets(Default::default()).await.unwrap());
    let token_proofs = token.proofs(&keysets_info).unwrap();
    let token_amount = token_proofs
        .total_amount()
        .expect("Failed to get total amount");
    assert_eq!(
        token_amount,
        Amount::from(40),
        "Token should contain 40 sats"
    );
}

#[tokio::test]
async fn test_batch_mint_completed_operation_integrity() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create test wallet");

    let quote1 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(32)), None, None)
        .await
        .expect("Failed to create quote1");
    let quote2 = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(32)), None, None)
        .await
        .expect("Failed to create quote2");

    wallet
        .payment_stream(&quote1)
        .next()
        .await
        .expect("payment")
        .expect("no error");
    wallet
        .payment_stream(&quote2)
        .next()
        .await
        .expect("payment")
        .expect("no error");

    let _proofs = wallet
        .batch_mint(
            &[&quote1.id, &quote2.id],
            SplitTarget::default(),
            None,
            None,
        )
        .await
        .expect("Failed to batch mint");

    let db = mint.localstore();

    let operations = db
        .get_completed_operations_by_kind(OperationKind::BatchMint)
        .await
        .expect("Failed to get completed operations");

    assert_eq!(
        operations.len(),
        1,
        "Expected 1 completed mint operation (batch), found {}. Operations: {:?}",
        operations.len(),
        operations
            .iter()
            .map(|op| (op.id(), op.total_issued()))
            .collect::<Vec<_>>()
    );

    if let Some(op) = operations.first() {
        assert_eq!(
            op.total_issued(),
            Amount::from(64),
            "Batch operation should have total_issued = 64 sats"
        );
    } else {
        panic!("No operations found");
    }
}

async fn get_keyset_id(mint: &Mint) -> Id {
    let keys = mint.pubkeys().keysets.first().unwrap().clone();
    keys.verify_id()
        .expect("Keyset ID generation is successful");
    keys.id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2bk_send_and_receive() {
    setup_tracing();

    let mint = create_mint_with_fee(1000)
        .await
        .expect("Failed to create test mint with fees");
    let wallet_sender = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create sender wallet");
    let wallet_receiver = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create receiver wallet");

    // Fund sender with 64 sats
    fund_wallet(&wallet_sender, 64, None)
        .await
        .expect("Failed to fund wallet");

    // Generate P2PK spending conditions
    let secret = SecretKey::generate();
    let spending_conditions = SpendingConditions::new_p2pk(secret.public_key(), None);

    let send_amount = Amount::from(10);

    // Send with include_fee=true and use_p2bk=true so token uses NUT-28 P2BK privacy
    let prepared = wallet_sender
        .prepare_send(
            send_amount,
            SendOptions {
                conditions: Some(spending_conditions),
                include_fee: true,
                use_p2bk: true,
                ..Default::default()
            },
        )
        .await
        .expect("Failed to prepare send");

    let token = prepared
        .confirm(None)
        .await
        .expect("Failed to confirm send");

    // Check if the proofs have p2pk_e
    let keysets_info = to_keyset_infos(&wallet_sender.keysets(Default::default()).await.unwrap());
    let token_proofs = token.proofs(&keysets_info).unwrap();
    for proof in &token_proofs {
        assert!(proof.p2pk_e.is_some(), "Proof should have p2pk_e set");
    }
    // Check if the proofs have p2pk_e
    let keysets_info = to_keyset_infos(&wallet_sender.keysets(Default::default()).await.unwrap());
    let token_proofs = token.proofs(&keysets_info).unwrap();
    for proof in &token_proofs {
        assert!(proof.p2pk_e.is_some(), "Proof should have p2pk_e set");
    }

    // Receiver redeems the token using the P2PK signing key
    let received_amount = wallet_receiver
        .receive(
            &token.to_string(),
            ReceiveOptions {
                p2pk_signing_keys: vec![secret],
                ..Default::default()
            },
        )
        .await
        .expect("Receiver should be able to redeem P2BK token");

    assert_eq!(
        send_amount, received_amount,
        "Receiver should get exactly the requested amount after fees"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2bk_multi_key_receive() {
    setup_tracing();

    let mint = create_mint_with_fee(1000)
        .await
        .expect("Failed to create test mint with fees");
    let wallet_sender = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create sender wallet");
    let wallet_receiver = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create receiver wallet");

    // Fund sender with 64 sats
    fund_wallet(&wallet_sender, 64, None)
        .await
        .expect("Failed to fund wallet");

    let secret1 = SecretKey::generate();
    let secret2 = SecretKey::generate();

    // Multisig 1-of-2 (data key + 1 pubkey in tags)
    let conds = cashu::nuts::Conditions::new(
        None,
        Some(vec![secret2.public_key()]),
        None,
        Some(1),
        None,
        None,
    )
    .unwrap();
    let spending_conditions = SpendingConditions::P2PKConditions {
        data: secret1.public_key(),
        conditions: Some(conds),
    };

    let send_amount = Amount::from(10);

    let prepared = wallet_sender
        .prepare_send(
            send_amount,
            SendOptions {
                conditions: Some(spending_conditions),
                include_fee: true,
                use_p2bk: true,
                ..Default::default()
            },
        )
        .await
        .expect("Failed to prepare send");

    let token = prepared
        .confirm(None)
        .await
        .expect("Failed to confirm send");

    // Try to receive with ONLY the second key
    let received_amount = wallet_receiver
        .receive(
            &token.to_string(),
            ReceiveOptions {
                p2pk_signing_keys: vec![secret2.clone()],
                ..Default::default()
            },
        )
        .await
        .expect("Receiver should be able to redeem P2PK token with second key");

    assert_eq!(send_amount, received_amount);
}

/// Tests that wallet restore recovers proofs from both active and inactive (rotated) keysets
///
/// This test verifies the fix for #1752:
/// 1. Creates a wallet and mints tokens under the initial keyset
/// 2. Rotates the mint's keyset (making the original keyset inactive)
/// 3. Mints more tokens under the new active keyset
/// 4. Creates a new wallet with the same seed but empty storage
/// 5. Restores and verifies that proofs from BOTH keysets are recovered
/// 6. Resumes recovery of newly minted proofs
/// 7. Rescans without duplicating balance
#[tokio::test]
async fn test_restore_after_keyset_rotation() {
    setup_tracing();

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");

    let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");

    let wallet = create_test_wallet_for_mint_with_seed(mint.clone(), seed)
        .await
        .expect("Failed to create test wallet");

    // Mint 100 sats under the initial keyset
    let amount_before_rotation = 100;
    fund_wallet(&wallet, amount_before_rotation, None)
        .await
        .expect("Failed to fund wallet before rotation");

    assert_eq!(
        wallet.total_balance().await.unwrap(),
        Amount::from(amount_before_rotation)
    );

    // Rotate the keyset — the original keyset becomes inactive
    let amounts: Vec<u64> = (0..32).map(|i| 2u64.pow(i)).collect();

    mint.rotate_keyset(CurrencyUnit::Sat, amounts.clone(), 0, true, None)
        .await
        .expect("Failed to rotate keyset");

    // Mint 50 sats under the new active keyset
    let amount_after_rotation = 50;
    fund_wallet(&wallet, amount_after_rotation, None)
        .await
        .expect("Failed to fund wallet after rotation");

    let total = amount_before_rotation + amount_after_rotation;
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(total));

    // Create a fresh wallet with the same seed — simulates restore from backup
    let wallet_restored = create_test_wallet_for_mint_with_seed(mint.clone(), seed)
        .await
        .expect("Failed to create restore wallet");

    assert_eq!(wallet_restored.total_balance().await.unwrap(), Amount::ZERO);

    let restored = wallet_restored.restore().await.expect("Restore failed");

    // All proofs (from both keysets) should be recovered
    assert_eq!(
        restored.unspent,
        Amount::from(total),
        "Restore should recover proofs from both active and inactive keysets"
    );
    assert_eq!(restored.next_keyset_indices.len(), 2);
    assert!(restored
        .next_keyset_indices
        .values()
        .all(|&next_index| next_index > 0));

    // Starting at the reported per-keyset positions finds only subsequently minted proofs.
    fund_wallet(&wallet, 4, None)
        .await
        .expect("Failed to fund wallet after restore");
    let continued = wallet_restored
        .restore_with_opts(cdk::wallet::NUT13Options::default().with_start(
            cdk::wallet::RestoreStart::KeysetIndices(restored.next_keyset_indices),
        ))
        .await
        .expect("Restore from reported keyset indices failed");
    assert_eq!(continued.unspent, Amount::from(4));
    assert_eq!(
        wallet_restored.total_balance().await.unwrap(),
        Amount::from(total + 4)
    );

    // Starting at the stored counters finds only subsequently minted proofs.
    fund_wallet(&wallet, 8, None)
        .await
        .expect("Failed to fund wallet after restore");
    let resumed = wallet_restored
        .restore_with_opts(
            cdk::wallet::NUT13Options::default().with_start(cdk::wallet::RestoreStart::Lookback(0)),
        )
        .await
        .expect("Restore from stored counters failed");
    assert_eq!(resumed.unspent, Amount::from(8));
    assert_eq!(
        wallet_restored.total_balance().await.unwrap(),
        Amount::from(total + 12)
    );

    // Looking back across both keysets recovers the same proofs idempotently.
    let rescanned = wallet_restored
        .restore_with_opts(
            cdk::wallet::NUT13Options::new(10, 1)
                .unwrap()
                .with_start(cdk::wallet::RestoreStart::Lookback(100)),
        )
        .await
        .expect("Restore with lookback failed");
    assert_eq!(rescanned.unspent, Amount::from(total + 12));
    assert_eq!(
        wallet_restored.total_balance().await.unwrap(),
        Amount::from(total + 12)
    );
}

#[tokio::test]
async fn test_restore_from_expired_keyset() {
    use cdk::mint::MintBuilder;
    use cdk_common::database::{MintDatabase, MintKeysDatabase};

    let store = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let mint = MintBuilder::new(store.clone())
        .build_with_seed(store.clone(), b"restore-expired-keyset-test")
        .await
        .unwrap();

    // A legacy keyset ID does not commit to expiry, so the fixture can expire it
    // after signing without changing its identity or waiting on the clock.
    let mut keyset = mint
        .rotate_keyset(CurrencyUnit::Sat, vec![1], 0, false, None)
        .await
        .expect("Failed to rotate keyset");

    let output = BlindedMessage::new(
        Amount::from(1),
        keyset.id,
        SecretKey::generate().public_key(),
    );
    let signatures = mint
        .blind_sign(vec![output.clone()], Admission::Unbounded)
        .await
        .unwrap();
    assert!(signatures[0].dleq.is_some());

    let mut tx = MintDatabase::begin_transaction(store.as_ref())
        .await
        .unwrap();
    tx.add_blind_signatures(&[output.blinded_secret], &signatures, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut tx = MintKeysDatabase::begin_transaction(store.as_ref())
        .await
        .unwrap();
    keyset.final_expiry = Some(1);
    tx.add_keyset_info(keyset.clone()).await.unwrap();
    tx.commit().await.unwrap();

    // Rotation reloads the updated keyset info in both the signatory and mint.
    mint.rotate_keyset(CurrencyUnit::Sat, vec![1], 0, true, None)
        .await
        .unwrap();
    assert!(mint
        .get_keyset_info(&keyset.id)
        .expect("Expired keyset should be known to the mint")
        .is_expired());

    let response = mint
        .restore(cashu::RestoreRequest {
            outputs: vec![output.clone()],
        })
        .await
        .expect("Mint restore failed for expired keyset");

    assert_eq!(response.outputs, vec![output]);
    assert_eq!(response.signatures, signatures);
}

/// Restoring into a wallet in use must not hand back the proofs of a token
/// that was sent but not claimed yet
#[tokio::test]
async fn test_restore_keeps_pending_spent_proofs() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint)
        .await
        .expect("Failed to create test wallet");
    fund_wallet(&wallet, 100, None)
        .await
        .expect("Failed to fund wallet");

    let _token = wallet
        .prepare_send(Amount::from(40), SendOptions::default())
        .await
        .expect("Failed to prepare send")
        .confirm(None)
        .await
        .expect("Failed to confirm send");

    let balance_before = wallet.total_balance().await.unwrap();
    let pending_before: HashSet<_, RandomState> = HashSet::from_iter(
        wallet
            .get_pending_spent_proofs()
            .await
            .unwrap()
            .ys()
            .unwrap(),
    );
    assert!(!pending_before.is_empty());

    let restored = wallet.restore().await.expect("Restore failed");

    let pending_after: HashSet<_, RandomState> = HashSet::from_iter(
        wallet
            .get_pending_spent_proofs()
            .await
            .unwrap()
            .ys()
            .unwrap(),
    );
    assert_eq!(pending_after, pending_before);
    assert_eq!(wallet.total_balance().await.unwrap(), balance_before);
    // Scan totals still count the proofs the wallet already stores
    assert_eq!(restored.unspent, Amount::from(100));
}

/// Restoring while a send is prepared must leave its proofs reserved
#[tokio::test]
async fn test_restore_keeps_reserved_proofs() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint)
        .await
        .expect("Failed to create test wallet");
    fund_wallet(&wallet, 100, None)
        .await
        .expect("Failed to fund wallet");

    let prepared = wallet
        .prepare_send(Amount::from(40), SendOptions::default())
        .await
        .expect("Failed to prepare send");

    let balance_before = wallet.total_balance().await.unwrap();
    let reserved_before: HashSet<_, RandomState> =
        HashSet::from_iter(wallet.get_reserved_proofs().await.unwrap().ys().unwrap());
    assert!(!reserved_before.is_empty());

    let restored = wallet.restore().await.expect("Restore failed");

    let reserved_after: HashSet<_, RandomState> =
        HashSet::from_iter(wallet.get_reserved_proofs().await.unwrap().ys().unwrap());
    assert_eq!(reserved_after, reserved_before);
    assert_eq!(wallet.total_balance().await.unwrap(), balance_before);
    // Scan totals still count the proofs the wallet already stores
    assert_eq!(restored.unspent, Amount::from(100));

    // The send still owns its proofs, so cancelling releases them as usual
    prepared.cancel().await.expect("Failed to cancel send");
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(100));
}

/// Restoring into a wallet in use still adds the proofs it is missing
#[tokio::test]
async fn test_restore_adds_only_missing_proofs() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint)
        .await
        .expect("Failed to create test wallet");
    fund_wallet(&wallet, 100, None)
        .await
        .expect("Failed to fund wallet");

    let dropped = wallet
        .get_unspent_proofs()
        .await
        .unwrap()
        .first()
        .cloned()
        .expect("Wallet should hold a proof");
    wallet
        .localstore
        .update_proofs(vec![], vec![dropped.y().unwrap()])
        .await
        .unwrap();
    assert_eq!(
        wallet.total_balance().await.unwrap(),
        Amount::from(100).checked_sub(dropped.amount).unwrap()
    );

    let restored = wallet.restore().await.expect("Restore failed");

    // The scan reports everything it found, not only the proof it added back
    assert_eq!(restored.unspent, Amount::from(100));
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(100));
}

/// Restore stores a proof the mint reports pending as `Pending` with no
/// operation owner. Once the mint releases it, the next restore must make it
/// spendable again and keep its other metadata.
#[tokio::test]
async fn test_restore_releases_unowned_pending_proofs() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create test wallet");
    fund_wallet(&wallet, 100, None)
        .await
        .expect("Failed to fund wallet");

    // The wallet loses a proof the mint holds as pending, as it does for the
    // inputs of a melt in flight.
    let proof = wallet
        .get_unspent_proofs()
        .await
        .unwrap()
        .first()
        .cloned()
        .expect("Wallet should hold a proof");
    let y = proof.y().unwrap();
    wallet
        .localstore
        .update_proofs(vec![], vec![y])
        .await
        .unwrap();

    let store = mint.localstore();
    let mut tx = store.begin_transaction().await.unwrap();
    let mut pending = tx
        .add_proofs(
            vec![proof.clone()],
            None,
            &Operation::new_swap(Amount::ZERO, proof.amount, Amount::ZERO),
        )
        .await
        .unwrap();
    tx.update_proofs_state(&mut pending, State::Pending)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let restored = wallet.restore().await.expect("First restore failed");
    assert_eq!(restored.pending, proof.amount);
    let stored = wallet.localstore.get_proofs_by_ys(vec![y]).await.unwrap();
    assert_eq!(stored[0].state, State::Pending);
    assert_eq!(stored[0].used_by_operation, None);
    let derivation_index = stored[0].derivation_index;
    assert!(derivation_index.is_some());
    assert_eq!(
        wallet.total_balance().await.unwrap(),
        Amount::from(100).checked_sub(proof.amount).unwrap()
    );

    // The mint releases the proof, as when the melt is rolled back
    let mut tx = store.begin_transaction().await.unwrap();
    tx.remove_proofs(&[y], None).await.unwrap();
    tx.commit().await.unwrap();

    let restored = wallet.restore().await.expect("Second restore failed");
    assert_eq!(restored.unspent, Amount::from(100));
    let stored = wallet.localstore.get_proofs_by_ys(vec![y]).await.unwrap();
    assert_eq!(stored[0].state, State::Unspent);
    assert_eq!(stored[0].derivation_index, derivation_index);
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(100));
}

/// A pending proof owned by an operation is left to that operation's
/// recovery, even when the mint reports it unspent
#[tokio::test]
async fn test_restore_keeps_operation_owned_pending_proofs() {
    setup_tracing();
    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint)
        .await
        .expect("Failed to create test wallet");
    fund_wallet(&wallet, 100, None)
        .await
        .expect("Failed to fund wallet");

    let y = wallet
        .get_unspent_proofs()
        .await
        .unwrap()
        .first()
        .expect("Wallet should hold a proof")
        .y()
        .unwrap();
    let mut proof_info = wallet.localstore.get_proofs_by_ys(vec![y]).await.unwrap()[0].clone();
    let operation_id = uuid::Uuid::new_v4();
    proof_info.state = State::Pending;
    proof_info.used_by_operation = Some(operation_id);
    let amount = proof_info.proof.amount;
    wallet
        .localstore
        .update_proofs(vec![proof_info], vec![])
        .await
        .unwrap();

    let restored = wallet.restore().await.expect("Restore failed");

    let stored = wallet.localstore.get_proofs_by_ys(vec![y]).await.unwrap();
    assert_eq!(stored[0].state, State::Pending);
    assert_eq!(stored[0].used_by_operation, Some(operation_id));
    assert_eq!(
        wallet.total_balance().await.unwrap(),
        Amount::from(100).checked_sub(amount).unwrap()
    );
    // Scan totals still count the proofs the wallet already stores
    assert_eq!(restored.unspent, Amount::from(100));
}

#[derive(Debug, Default)]
struct CustomPaymentProcessor {
    /// Captures the quote_id seen by `get_payment_quote` so tests can assert
    /// the mint propagates it correctly.
    last_quote_id: std::sync::Mutex<Option<cdk_common::QuoteId>>,
    /// Captures the (quote_id, pubkey) seen by `create_incoming_payment_request`
    /// so tests can assert the mint propagates them correctly.
    last_incoming: std::sync::Mutex<Option<(cdk_common::QuoteId, Option<cashu::PublicKey>)>>,
}

impl CustomPaymentProcessor {
    fn last_quote_id(&self) -> Option<cdk_common::QuoteId> {
        self.last_quote_id.lock().expect("poisoned").clone()
    }

    fn last_incoming(&self) -> Option<(cdk_common::QuoteId, Option<cashu::PublicKey>)> {
        self.last_incoming.lock().expect("poisoned").clone()
    }
}

#[async_trait::async_trait]
impl MintPayment for CustomPaymentProcessor {
    type Err = cdk_common::payment::Error;

    async fn get_settings(&self) -> Result<cdk_common::payment::SettingsResponse, Self::Err> {
        Ok(cdk_common::payment::SettingsResponse {
            unit: CurrencyUnit::Sat.to_string(),
            bolt11: None,
            bolt12: None,
            onchain: None,
            custom: HashMap::from([("test-custom".to_string(), "{}".to_string())]),
        })
    }

    async fn create_incoming_payment_request(
        &self,
        options: cdk_common::payment::IncomingPaymentOptions,
    ) -> Result<cdk_common::payment::CreateIncomingPaymentResponse, Self::Err> {
        match options {
            cdk_common::payment::IncomingPaymentOptions::Custom(custom) => {
                // Capture the mint-supplied quote_id and NUT-20 pubkey so the
                // regression test can assert both are propagated.
                *self.last_incoming.lock().expect("poisoned") =
                    Some((custom.quote_id.clone(), custom.pubkey));

                Ok(cdk_common::payment::CreateIncomingPaymentResponse {
                    request_lookup_id: PaymentIdentifier::CustomId(
                        "custom-incoming-lookup-id".to_string(),
                    ),
                    request: "custom-incoming-request".to_string(),
                    expiry: custom.unix_expiry,
                    extra_json: None,
                })
            }
            _ => Err(cdk_common::payment::Error::UnsupportedPaymentOption),
        }
    }

    async fn get_payment_quote(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<PaymentQuoteResponse, Self::Err> {
        match options {
            OutgoingPaymentOptions::Custom(custom) => {
                assert_eq!(custom.method, "test-custom");
                assert_eq!(custom.request, "custom-request");
                assert_eq!(
                    custom.extra_json,
                    Some("{\"request_metadata\":true}".to_string())
                );

                // Capture the mint-supplied quote_id; the new-in-3.0 protocol
                // field that lets backends correlate get_payment_quote with the
                // eventual make_payment.
                *self.last_quote_id.lock().expect("poisoned") = Some(custom.quote_id.clone());

                Ok(PaymentQuoteResponse {
                    request_lookup_id: Some(PaymentIdentifier::CustomId(
                        "custom-lookup-id".to_string(),
                    )),
                    amount: Amount::new(21, unit.clone()),
                    fee: Amount::new(3, unit.clone()),
                    state: cdk_common::nuts::MeltQuoteState::Unpaid,
                    estimated_blocks: None,
                    extra_json: Some(serde_json::json!({
                        "redirect_url": "https://example.com/pay/custom-lookup-id",
                        "status": "pending"
                    })),
                    fee_options: None,
                })
            }
            _ => Err(cdk_common::payment::Error::UnsupportedPaymentOption),
        }
    }

    async fn make_payment(
        &self,
        _unit: &CurrencyUnit,
        _options: OutgoingPaymentOptions,
    ) -> Result<cdk_common::payment::MakePaymentResponse, Self::Err> {
        Err(cdk_common::payment::Error::UnsupportedPaymentOption)
    }

    async fn wait_payment_event(
        &self,
    ) -> Result<Pin<Box<dyn Stream<Item = cdk_common::payment::Event> + Send>>, Self::Err> {
        Ok(Box::pin(futures::stream::empty()))
    }

    fn is_payment_event_stream_active(&self) -> bool {
        false
    }

    fn cancel_payment_event_stream(&self) {}

    async fn check_incoming_payment_status(
        &self,
        _payment_identifier: &PaymentIdentifier,
    ) -> Result<Vec<cdk_common::payment::WaitPaymentResponse>, Self::Err> {
        Ok(vec![])
    }

    async fn check_outgoing_payment(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<cdk_common::payment::MakePaymentResponse, Self::Err> {
        Ok(cdk_common::payment::MakePaymentResponse {
            payment_lookup_id: payment_identifier.clone(),
            payment_proof: Some("proof".to_string()),
            status: cdk_common::nuts::MeltQuoteState::Paid,
            total_spent: Amount::new(24, CurrencyUnit::Sat),
        })
    }
}

#[tokio::test]
async fn test_custom_melt_quote_status_preserves_extra_json() {
    setup_tracing();

    let db_type = std::env::var("CDK_TEST_DB_TYPE").unwrap_or_else(|_| "memory".to_string());
    let localstore = match db_type.to_lowercase().as_str() {
        "memory" => Arc::new(cdk_sqlite::mint::memory::empty().await.expect("memory db")),
        _ => {
            let temp_dir = std::env::temp_dir().join(format!(
                "cdk-test-custom-melt-extra-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&temp_dir).expect("temp dir");
            let path = temp_dir.join("mint.db");
            Arc::new(
                cdk_sqlite::MintSqliteDatabase::new(path.to_str().expect("db path"))
                    .await
                    .expect("sqlite db"),
            )
        }
    };

    let mut mint_builder = cdk::mint::MintBuilder::new(localstore.clone());
    let mnemonic = Mnemonic::generate(12).expect("mnemonic");
    mint_builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Custom("test-custom".to_string()),
            cdk::mint::MintMeltLimits::new(1, 10_000),
            Arc::new(CustomPaymentProcessor::default()),
        )
        .await
        .expect("custom payment processor");

    mint_builder = mint_builder
        .with_name("custom melt test mint".to_string())
        .with_description("custom melt test mint".to_string())
        .with_urls(vec!["https://example-mint".to_string()])
        .with_limits(2000, 2000)
        .with_batch_minting(Some(100), Some(vec!["bolt11".to_string()]));

    let mint = mint_builder
        .build_with_seed(localstore.clone(), &mnemonic.to_seed_normalized(""))
        .await
        .expect("mint build");

    mint.set_quote_ttl(QuoteTTL::new(10_000, 10_000))
        .await
        .expect("quote ttl");

    let response = mint
        .get_melt_quote(cdk_common::MeltQuoteRequest::Custom(
            cdk::nuts::MeltQuoteCustomRequest {
                method: "test-custom".to_string(),
                request: "custom-request".to_string(),
                unit: CurrencyUnit::Sat,
                amount: None,
                extra: serde_json::json!({ "request_metadata": true }),
            },
        ))
        .await
        .expect("custom melt quote");

    let stored_quote = mint
        .localstore()
        .get_melt_quote(response.quote().unwrap())
        .await
        .expect("db read")
        .expect("stored quote");

    assert_eq!(
        stored_quote.extra_json,
        Some(serde_json::json!({
            "redirect_url": "https://example.com/pay/custom-lookup-id",
            "status": "pending"
        }))
    );
}
#[tokio::test]
async fn test_custom_melt_quote_id_propagates_to_payment_processor() {
    setup_tracing();

    let localstore = Arc::new(cdk_sqlite::mint::memory::empty().await.expect("memory db"));
    let processor = Arc::new(CustomPaymentProcessor::default());

    let mut mint_builder = cdk::mint::MintBuilder::new(localstore.clone());
    let mnemonic = Mnemonic::generate(12).expect("mnemonic");
    mint_builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Custom("test-custom".to_string()),
            cdk::mint::MintMeltLimits::new(1, 10_000),
            processor.clone(),
        )
        .await
        .expect("custom payment processor");

    mint_builder = mint_builder
        .with_name("quote-id propagation test".to_string())
        .with_description("quote-id propagation test".to_string())
        .with_urls(vec!["https://example-mint".to_string()])
        .with_limits(2000, 2000);

    let mint = mint_builder
        .build_with_seed(localstore.clone(), &mnemonic.to_seed_normalized(""))
        .await
        .expect("mint build");

    mint.set_quote_ttl(QuoteTTL::new(10_000, 10_000))
        .await
        .expect("quote ttl");

    let response = mint
        .get_melt_quote(cdk_common::MeltQuoteRequest::Custom(
            cdk::nuts::MeltQuoteCustomRequest {
                method: "test-custom".to_string(),
                request: "custom-request".to_string(),
                unit: CurrencyUnit::Sat,
                amount: None,
                extra: serde_json::json!({ "request_metadata": true }),
            },
        ))
        .await
        .expect("custom melt quote");

    let response_quote_id = response
        .quote()
        .expect("custom melt quote response must include a quote_id")
        .clone();
    let seen_by_processor = processor
        .last_quote_id()
        .expect("processor must have received a quote_id in get_payment_quote");

    assert_eq!(
        seen_by_processor, response_quote_id,
        "the quote_id passed to get_payment_quote must equal the quote_id surfaced to the wallet",
    );
}

#[tokio::test]
async fn test_custom_mint_quote_id_and_pubkey_propagate_to_payment_processor() {
    setup_tracing();

    let localstore = Arc::new(cdk_sqlite::mint::memory::empty().await.expect("memory db"));
    let processor = Arc::new(CustomPaymentProcessor::default());

    let mut mint_builder = cdk::mint::MintBuilder::new(localstore.clone());
    let mnemonic = Mnemonic::generate(12).expect("mnemonic");
    mint_builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Custom("test-custom".to_string()),
            cdk::mint::MintMeltLimits::new(1, 10_000),
            processor.clone(),
        )
        .await
        .expect("custom payment processor");

    mint_builder = mint_builder
        .with_name("mint quote-id propagation test".to_string())
        .with_description("mint quote-id propagation test".to_string())
        .with_urls(vec!["https://example-mint".to_string()])
        .with_limits(2000, 2000);

    let mint = mint_builder
        .build_with_seed(localstore.clone(), &mnemonic.to_seed_normalized(""))
        .await
        .expect("mint build");

    mint.set_quote_ttl(QuoteTTL::new(10_000, 10_000))
        .await
        .expect("quote ttl");

    let secret_key = SecretKey::generate();
    let pubkey = secret_key.public_key();

    let response = mint
        .get_mint_quote(cdk::mint::MintQuoteRequest::Custom {
            method: PaymentMethod::Custom("test-custom".to_string()),
            request: cdk::nuts::MintQuoteCustomRequest {
                amount: Some(Amount::from(21)),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: Some(pubkey),
                extra: serde_json::Value::Null,
            },
        })
        .await
        .expect("custom mint quote");

    let response_quote_id = response.quote().clone();
    let (seen_quote_id, seen_pubkey) = processor
        .last_incoming()
        .expect("processor must have received the incoming payment options");

    assert_eq!(
        seen_quote_id, response_quote_id,
        "the quote_id passed to create_incoming_payment_request must equal the quote_id surfaced to the wallet",
    );
    assert_eq!(
        seen_pubkey,
        Some(pubkey),
        "the NUT-20 pubkey passed to create_incoming_payment_request must equal the one the wallet supplied",
    );
}

/// Test that a wallet holding P2PK-locked proofs can spend them via `prepare_send` / `confirm`
/// by providing `p2pk_signing_keys` in `SendOptions`.
///
/// The wallet signs the input proofs before the swap, so the mint accepts the spend and
/// returns fresh, unlocked proofs. Bob receives a clean token with no spending conditions.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2pk_send_options_signing_keys() {
    setup_tracing();

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create alice wallet");
    let wallet_bob = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create bob wallet");

    // Fund alice with 64 sats (plain proofs)
    fund_wallet(&wallet_alice, 64, None)
        .await
        .expect("Failed to fund alice");

    // Generate alice's P2PK key and spending conditions
    let alice_secret = SecretKey::generate();
    let spending_conditions = SpendingConditions::new_p2pk(alice_secret.public_key(), None);

    // Get alice's plain proofs so we can swap them for P2PK-locked proofs
    let plain_proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Failed to get alice's proofs");
    let plain_ys: Vec<_> = plain_proofs.iter().map(|p| p.y().unwrap()).collect();

    let keyset_id = get_keyset_id(&mint).await;
    let keys = mint.pubkeys().keysets.first().cloned().unwrap().keys;
    let fee_and_amounts = (0u64, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

    // Swap plain proofs → P2PK-locked proofs at the mint
    let pre_mint = PreMintSecrets::with_conditions(
        keyset_id,
        Amount::from(64),
        &SplitTarget::default(),
        &spending_conditions,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(plain_proofs, pre_mint.blinded_messages());
    let swap_response = mint.process_swap_request(swap_request).await.unwrap();
    let p2pk_proofs = construct_proofs(
        swap_response.signatures,
        pre_mint.rs(),
        pre_mint.secrets(),
        &keys,
    )
    .unwrap();

    // Replace alice's plain proofs in the wallet DB with the P2PK-locked proofs
    let p2pk_proof_infos: Vec<_> = p2pk_proofs
        .iter()
        .map(|p| {
            ProofInfo::new(
                p.clone(),
                wallet_alice.mint_url.clone(),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .unwrap()
        })
        .collect();
    wallet_alice
        .localstore
        .update_proofs(p2pk_proof_infos, plain_ys)
        .await
        .unwrap();

    assert_eq!(
        Amount::from(64),
        wallet_alice.total_balance().await.unwrap(),
        "Alice should have 64 sats of P2PK-locked proofs"
    );

    // Alice sends 10 sats; p2pk_signing_keys signs the input proofs before the swap
    let send_amount = Amount::from(10);
    let prepared = wallet_alice
        .prepare_send(
            send_amount,
            SendOptions {
                p2pk_signing_keys: vec![alice_secret],
                ..Default::default()
            },
        )
        .await
        .expect("prepare_send should succeed with P2PK-locked input proofs");

    let token = prepared
        .confirm(None)
        .await
        .expect("confirm should succeed — P2PK proofs signed before swap");

    // Bob receives the resulting clean token without needing any signing keys
    let received = wallet_bob
        .receive(&token.to_string(), ReceiveOptions::default())
        .await
        .expect("Bob should receive the token without signing keys");

    assert_eq!(
        send_amount, received,
        "Bob should receive exactly the send amount"
    );
}

/// Regression test for the exact-denomination short-circuit in `p2pk_signing_keys`.
///
/// When a wallet holds P2PK-locked proofs whose total exactly equals the requested send amount,
/// `prepare_send` would normally take a short-circuit path: all proofs go directly to
/// `proofs_to_send` (no swap), so signing is skipped and locked proofs end up in the token.
///
/// Fix: when `p2pk_signing_keys` is non-empty and locked proofs are swapped (the default),
/// force a swap so the token always contains fresh, unconditioned proofs.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2pk_signing_keys_exact_denomination_short_circuit() {
    setup_tracing();

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create alice wallet");
    let wallet_bob = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create bob wallet");

    // Fund alice with 8 sats (plain proofs)
    fund_wallet(&wallet_alice, 8, None)
        .await
        .expect("Failed to fund alice");

    let alice_secret = SecretKey::generate();
    let spending_conditions = SpendingConditions::new_p2pk(alice_secret.public_key(), None);

    // Replace alice's plain proofs with P2PK-locked proofs for the same total amount
    let plain_proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Failed to get alice's proofs");
    let plain_ys: Vec<_> = plain_proofs.iter().map(|p| p.y().unwrap()).collect();
    let total_amount = plain_proofs.total_amount().unwrap();

    let keyset_id = get_keyset_id(&mint).await;
    let keys = mint.pubkeys().keysets.first().cloned().unwrap().keys;
    let fee_and_amounts = (0u64, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

    let pre_mint = PreMintSecrets::with_conditions(
        keyset_id,
        total_amount,
        &SplitTarget::default(),
        &spending_conditions,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(plain_proofs, pre_mint.blinded_messages());
    let swap_response = mint.process_swap_request(swap_request).await.unwrap();
    let p2pk_proofs = construct_proofs(
        swap_response.signatures,
        pre_mint.rs(),
        pre_mint.secrets(),
        &keys,
    )
    .unwrap();

    let p2pk_proof_infos: Vec<_> = p2pk_proofs
        .iter()
        .map(|p| {
            ProofInfo::new(
                p.clone(),
                wallet_alice.mint_url.clone(),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .unwrap()
        })
        .collect();
    wallet_alice
        .localstore
        .update_proofs(p2pk_proof_infos, plain_ys)
        .await
        .unwrap();

    assert_eq!(
        total_amount,
        wallet_alice.total_balance().await.unwrap(),
        "Alice should have P2PK-locked proofs totalling the full amount"
    );

    // Send the EXACT total — without the force-swap fix this triggers the short-circuit:
    // proofs_to_swap is empty, signing is skipped, and locked proofs flow into the token.
    let prepared = wallet_alice
        .prepare_send(
            total_amount,
            SendOptions {
                p2pk_signing_keys: vec![alice_secret],
                ..Default::default()
            },
        )
        .await
        .expect("prepare_send should succeed");

    let token = prepared
        .confirm(None)
        .await
        .expect("confirm should succeed");

    // Bob must receive the token without any signing keys, proving the proofs were unlocked.
    let received = wallet_bob
        .receive(&token.to_string(), ReceiveOptions::default())
        .await
        .expect("Bob should receive the unlocked token without signing keys");

    assert_eq!(
        total_amount, received,
        "Bob should receive the full amount as unlocked proofs"
    );
}

/// Test that `SignAndSend` opts in to passing signed P2PK-locked proofs
/// directly in the token without a swap.
///
/// Bob must provide the corresponding signing key when receiving, since the proofs still
/// carry their spending conditions.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2pk_locked_proof_sign_and_send_passthrough() {
    setup_tracing();

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create alice wallet");
    let wallet_bob = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create bob wallet");

    // Fund alice with 8 sats (plain proofs)
    fund_wallet(&wallet_alice, 8, None)
        .await
        .expect("Failed to fund alice");

    // Lock the proofs to a shared key that both alice (sender) and bob (receiver) hold
    let shared_secret = SecretKey::generate();
    let spending_conditions = SpendingConditions::new_p2pk(shared_secret.public_key(), None);

    let plain_proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Failed to get alice's proofs");
    let plain_ys: Vec<_> = plain_proofs.iter().map(|p| p.y().unwrap()).collect();
    let total_amount = plain_proofs.total_amount().unwrap();

    let keyset_id = get_keyset_id(&mint).await;
    let keys = mint.pubkeys().keysets.first().cloned().unwrap().keys;
    let fee_and_amounts = (0u64, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

    let pre_mint = PreMintSecrets::with_conditions(
        keyset_id,
        total_amount,
        &SplitTarget::default(),
        &spending_conditions,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(plain_proofs, pre_mint.blinded_messages());
    let swap_response = mint.process_swap_request(swap_request).await.unwrap();
    let p2pk_proofs = construct_proofs(
        swap_response.signatures,
        pre_mint.rs(),
        pre_mint.secrets(),
        &keys,
    )
    .unwrap();

    let p2pk_proof_infos: Vec<_> = p2pk_proofs
        .iter()
        .map(|p| {
            ProofInfo::new(
                p.clone(),
                wallet_alice.mint_url.clone(),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .unwrap()
        })
        .collect();
    wallet_alice
        .localstore
        .update_proofs(p2pk_proof_infos, plain_ys)
        .await
        .unwrap();

    // Alice sends with SignAndSend: proofs are signed but not swapped.
    let prepared = wallet_alice
        .prepare_send(
            total_amount,
            SendOptions {
                p2pk_signing_keys: vec![shared_secret.clone()],
                p2pk_locked_proof_send_mode: P2PKLockedProofSendMode::SignAndSend,
                ..Default::default()
            },
        )
        .await
        .expect("prepare_send should succeed");

    let token = prepared
        .confirm(None)
        .await
        .expect("confirm should succeed with SignAndSend");

    // Alice pre-signed the proofs before sending, so the witness is already attached and the
    // proof is effectively bearer.  Bob does NOT need to provide the signing key — the mint
    // will verify Alice's existing witness signature and accept the swap.
    let received = wallet_bob
        .receive(&token.to_string(), ReceiveOptions::default())
        .await
        .expect("Bob should receive the token using the shared signing key");

    assert_eq!(total_amount, received, "Bob should receive the full amount");
}

/// Test that `SignAndSend` is rejected when any passthrough proof carries `SIG_ALL`.
///
/// A `SIG_ALL` signature must commit to the swap outputs, which do not exist at signing time.
/// The recipient cannot construct valid outputs for such a proof, so any redemption attempt
/// would be rejected by the mint. `confirm` should fail fast rather than silently producing
/// an unspendable token.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2pk_locked_proof_sign_and_send_rejects_sig_all() {
    setup_tracing();

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create alice wallet");

    fund_wallet(&wallet_alice, 8, None)
        .await
        .expect("Failed to fund alice");

    let alice_secret = SecretKey::generate();
    let sig_all_conditions = Conditions {
        sig_flag: SigFlag::SigAll,
        ..Default::default()
    };
    let spending_conditions =
        SpendingConditions::new_p2pk(alice_secret.public_key(), Some(sig_all_conditions));

    let plain_proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Failed to get alice's proofs");
    let plain_ys: Vec<_> = plain_proofs.iter().map(|p| p.y().unwrap()).collect();
    let total_amount = plain_proofs.total_amount().unwrap();

    let keyset_id = get_keyset_id(&mint).await;
    let keys = mint.pubkeys().keysets.first().cloned().unwrap().keys;
    let fee_and_amounts = (0u64, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

    let pre_mint = PreMintSecrets::with_conditions(
        keyset_id,
        total_amount,
        &SplitTarget::default(),
        &spending_conditions,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(plain_proofs, pre_mint.blinded_messages());
    let swap_response = mint.process_swap_request(swap_request).await.unwrap();
    let p2pk_proofs = construct_proofs(
        swap_response.signatures,
        pre_mint.rs(),
        pre_mint.secrets(),
        &keys,
    )
    .unwrap();

    let p2pk_proof_infos: Vec<_> = p2pk_proofs
        .iter()
        .map(|p| {
            ProofInfo::new(
                p.clone(),
                wallet_alice.mint_url.clone(),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .unwrap()
        })
        .collect();
    wallet_alice
        .localstore
        .update_proofs(p2pk_proof_infos, plain_ys)
        .await
        .unwrap();

    // prepare_send succeeds: SignAndSend skips the force-swap path.
    let prepared = wallet_alice
        .prepare_send(
            total_amount,
            SendOptions {
                p2pk_signing_keys: vec![alice_secret],
                p2pk_locked_proof_send_mode: P2PKLockedProofSendMode::SignAndSend,
                ..Default::default()
            },
        )
        .await
        .expect("prepare_send should succeed");

    // confirm must fail: SIG_ALL proofs cannot be pre-signed for passthrough
    let result = prepared.confirm(None).await;
    assert!(
        result.is_err(),
        "confirm should fail for SIG_ALL proofs in passthrough mode"
    );
}

/// The wallet's keyring automatically supplies signing keys at send time.
///
/// Alice generates a P2PK key via `generate_public_key()`, which stores the key in the wallet
/// keyring. She then receives P2PK-locked proofs for that key. When she sends without providing
/// any `p2pk_signing_keys` in `SendOptions`, the send saga must auto-detect the key from the
/// keyring, sign the proofs before the swap, and produce a clean, unlocked token that Bob can
/// receive without any signing keys.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2pk_send_keyring_auto_detection() {
    setup_tracing();

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create alice wallet");
    let wallet_bob = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create bob wallet");

    // Alice generates a P2PK key and stores it in her keyring.
    let alice_pubkey = wallet_alice
        .generate_public_key()
        .await
        .expect("generate_public_key should succeed");
    let spending_conditions = SpendingConditions::new_p2pk(alice_pubkey, None);

    // Fund alice with plain proofs, then swap them for P2PK-locked proofs.
    fund_wallet(&wallet_alice, 64, None)
        .await
        .expect("Failed to fund alice");

    let plain_proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Failed to get alice's proofs");
    let plain_ys: Vec<_> = plain_proofs.iter().map(|p| p.y().unwrap()).collect();

    let keyset_id = get_keyset_id(&mint).await;
    let keys = mint.pubkeys().keysets.first().cloned().unwrap().keys;
    let fee_and_amounts = (0u64, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

    let pre_mint = PreMintSecrets::with_conditions(
        keyset_id,
        Amount::from(64),
        &SplitTarget::default(),
        &spending_conditions,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(plain_proofs, pre_mint.blinded_messages());
    let swap_response = mint.process_swap_request(swap_request).await.unwrap();
    let p2pk_proofs = construct_proofs(
        swap_response.signatures,
        pre_mint.rs(),
        pre_mint.secrets(),
        &keys,
    )
    .unwrap();

    let p2pk_proof_infos: Vec<_> = p2pk_proofs
        .iter()
        .map(|p| {
            ProofInfo::new(
                p.clone(),
                wallet_alice.mint_url.clone(),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .unwrap()
        })
        .collect();
    wallet_alice
        .localstore
        .update_proofs(p2pk_proof_infos, plain_ys)
        .await
        .unwrap();

    assert_eq!(
        Amount::from(64),
        wallet_alice.total_balance().await.unwrap(),
        "Alice should have 64 sats of P2PK-locked proofs"
    );

    // Alice sends 10 sats without providing p2pk_signing_keys — keyring auto-detects the key.
    let send_amount = Amount::from(10);
    let prepared = wallet_alice
        .prepare_send(send_amount, SendOptions::default())
        .await
        .expect("prepare_send should succeed with keyring keys");

    let token = prepared
        .confirm(None)
        .await
        .expect("confirm should sign proofs from keyring and produce a clean token");

    // Bob receives the clean token without needing any signing keys.
    let received = wallet_bob
        .receive(&token.to_string(), ReceiveOptions::default())
        .await
        .expect("Bob should receive the token without signing keys");

    assert_eq!(
        send_amount, received,
        "Bob should receive exactly the send amount"
    );
}

/// When the wallet holds a mix of P2PK-locked proofs (unknown key) and bearer proofs,
/// `prepare_send` should exclude the locked proofs from selection and succeed using the
/// bearer proofs alone. The resulting token contains no spending conditions.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2pk_unsignable_proof_falls_back_to_bearer() {
    setup_tracing();

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create alice wallet");
    let wallet_bob = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create bob wallet");

    // Fund alice with 64 sats of plain bearer proofs.
    fund_wallet(&wallet_alice, 64, None)
        .await
        .expect("Failed to fund alice");

    // Lock 8 sats to a random key that alice does NOT have in her keyring.
    let unknown_key = SecretKey::generate();
    let spending_conditions = SpendingConditions::new_p2pk(unknown_key.public_key(), None);

    let plain_proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Failed to get alice's proofs");
    let proof_to_lock = plain_proofs
        .iter()
        .find(|p| p.amount == cashu::Amount::from(8))
        .cloned()
        .expect("Alice should have an 8-sat proof");
    let proof_to_lock_y = proof_to_lock.y().unwrap();

    let keyset_id = get_keyset_id(&mint).await;
    let keys = mint.pubkeys().keysets.first().cloned().unwrap().keys;
    let fee_and_amounts = (0u64, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

    let pre_mint = PreMintSecrets::with_conditions(
        keyset_id,
        cashu::Amount::from(8),
        &SplitTarget::default(),
        &spending_conditions,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(vec![proof_to_lock], pre_mint.blinded_messages());
    let swap_response = mint.process_swap_request(swap_request).await.unwrap();
    let locked_proofs = construct_proofs(
        swap_response.signatures,
        pre_mint.rs(),
        pre_mint.secrets(),
        &keys,
    )
    .unwrap();

    let locked_proof_infos: Vec<_> = locked_proofs
        .iter()
        .map(|p| {
            ProofInfo::new(
                p.clone(),
                wallet_alice.mint_url.clone(),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .unwrap()
        })
        .collect();
    wallet_alice
        .localstore
        .update_proofs(locked_proof_infos, vec![proof_to_lock_y])
        .await
        .unwrap();

    // Alice sends 4 sats — a small amount well within her bearer balance.
    // The selection algorithm must skip the locked 8-sat proof and use bearer proofs only.
    let send_amount = cashu::Amount::from(4);
    let token = wallet_alice
        .prepare_send(send_amount, SendOptions::default())
        .await
        .expect("prepare_send should succeed using only bearer proofs")
        .confirm(None)
        .await
        .expect("confirm should succeed");

    let received = wallet_bob
        .receive(&token.to_string(), ReceiveOptions::default())
        .await
        .expect("Bob should receive the clean token");

    assert_eq!(send_amount, received);
}

/// Malformed P2PK proofs should be excluded from selection just like well-formed proofs
/// locked to unknown keys. A bad locked proof must not block spending valid bearer proofs.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_malformed_p2pk_proof_falls_back_to_bearer() {
    setup_tracing();

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create alice wallet");
    let wallet_bob = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create bob wallet");

    fund_wallet(&wallet_alice, 64, None)
        .await
        .expect("Failed to fund alice");

    let unknown_key = SecretKey::generate();
    let spending_conditions = SpendingConditions::new_p2pk(unknown_key.public_key(), None);

    let plain_proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Failed to get alice's proofs");
    let proof_to_lock = plain_proofs
        .iter()
        .find(|p| p.amount == cashu::Amount::from(8))
        .cloned()
        .expect("Alice should have an 8-sat proof");
    let proof_to_lock_y = proof_to_lock.y().unwrap();

    let keyset_id = get_keyset_id(&mint).await;
    let keys = mint.pubkeys().keysets.first().cloned().unwrap().keys;
    let fee_and_amounts = (0u64, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

    let pre_mint = PreMintSecrets::with_conditions(
        keyset_id,
        cashu::Amount::from(8),
        &SplitTarget::default(),
        &spending_conditions,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(vec![proof_to_lock], pre_mint.blinded_messages());
    let swap_response = mint.process_swap_request(swap_request).await.unwrap();
    let mut locked_proofs = construct_proofs(
        swap_response.signatures,
        pre_mint.rs(),
        pre_mint.secrets(),
        &keys,
    )
    .unwrap();
    locked_proofs[0].secret =
        cdk::secret::Secret::new(r#"["P2PK",{"nonce":"bad","data":"not-a-public-key"}]"#);

    let locked_proof_infos: Vec<_> = locked_proofs
        .iter()
        .map(|p| {
            ProofInfo::new(
                p.clone(),
                wallet_alice.mint_url.clone(),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .unwrap()
        })
        .collect();
    wallet_alice
        .localstore
        .update_proofs(locked_proof_infos, vec![proof_to_lock_y])
        .await
        .unwrap();

    let send_amount = cashu::Amount::from(4);
    let token = wallet_alice
        .prepare_send(send_amount, SendOptions::default())
        .await
        .expect("prepare_send should succeed using only bearer proofs")
        .confirm(None)
        .await
        .expect("confirm should succeed");

    let received = wallet_bob
        .receive(&token.to_string(), ReceiveOptions::default())
        .await
        .expect("Bob should receive the clean token");

    assert_eq!(send_amount, received);
}

/// When the wallet holds ONLY P2PK-locked proofs for which it has no signing key,
/// `prepare_send` must return `InsufficientFunds` rather than propagating a confusing
/// mint-rejection error from confirm.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2pk_unsignable_proof_only_gives_insufficient_funds() {
    setup_tracing();

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create alice wallet");

    // Fund alice with 64 sats, then swap all of them for proofs locked to an unknown key.
    fund_wallet(&wallet_alice, 64, None)
        .await
        .expect("Failed to fund alice");

    let unknown_key = SecretKey::generate();
    let spending_conditions = SpendingConditions::new_p2pk(unknown_key.public_key(), None);

    let plain_proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Failed to get alice's proofs");
    let plain_ys: Vec<_> = plain_proofs.iter().map(|p| p.y().unwrap()).collect();

    let keyset_id = get_keyset_id(&mint).await;
    let keys = mint.pubkeys().keysets.first().cloned().unwrap().keys;
    let fee_and_amounts = (0u64, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

    let pre_mint = PreMintSecrets::with_conditions(
        keyset_id,
        Amount::from(64),
        &SplitTarget::default(),
        &spending_conditions,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(plain_proofs, pre_mint.blinded_messages());
    let swap_response = mint.process_swap_request(swap_request).await.unwrap();
    let locked_proofs = construct_proofs(
        swap_response.signatures,
        pre_mint.rs(),
        pre_mint.secrets(),
        &keys,
    )
    .unwrap();

    let locked_proof_infos: Vec<_> = locked_proofs
        .iter()
        .map(|p| {
            ProofInfo::new(
                p.clone(),
                wallet_alice.mint_url.clone(),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .unwrap()
        })
        .collect();
    wallet_alice
        .localstore
        .update_proofs(locked_proof_infos, plain_ys)
        .await
        .unwrap();

    // All proofs are locked to an unknown key. prepare_send must fail with InsufficientFunds.
    let err = wallet_alice
        .prepare_send(Amount::from(10), SendOptions::default())
        .await
        .expect_err("prepare_send should fail when no signable proofs exist");

    assert!(
        matches!(err, cdk::Error::InsufficientFunds),
        "expected InsufficientFunds, got: {err:?}"
    );
}

/// A proof is only selectable if all required P2PK signatures can be produced.
///
/// This catches multisig P2PK conditions where the wallet has the data key but not enough
/// additional `pubkeys` to satisfy `n_sigs`.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2pk_partially_signable_proof_only_gives_insufficient_funds() {
    setup_tracing();

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create alice wallet");

    let alice_pubkey = wallet_alice
        .generate_public_key()
        .await
        .expect("generate_public_key should succeed");
    let unknown_key = SecretKey::generate();
    let conditions = Conditions::new(
        None,
        Some(vec![unknown_key.public_key()]),
        None,
        Some(2),
        None,
        None,
    )
    .unwrap();
    let spending_conditions = SpendingConditions::new_p2pk(alice_pubkey, Some(conditions));

    fund_wallet(&wallet_alice, 8, None)
        .await
        .expect("Failed to fund alice");

    let plain_proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Failed to get alice's proofs");
    let plain_ys: Vec<_> = plain_proofs.iter().map(|p| p.y().unwrap()).collect();
    let total_amount = plain_proofs.total_amount().unwrap();

    let keyset_id = get_keyset_id(&mint).await;
    let keys = mint.pubkeys().keysets.first().cloned().unwrap().keys;
    let fee_and_amounts = (0u64, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

    let pre_mint = PreMintSecrets::with_conditions(
        keyset_id,
        total_amount,
        &SplitTarget::default(),
        &spending_conditions,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(plain_proofs, pre_mint.blinded_messages());
    let swap_response = mint.process_swap_request(swap_request).await.unwrap();
    let locked_proofs = construct_proofs(
        swap_response.signatures,
        pre_mint.rs(),
        pre_mint.secrets(),
        &keys,
    )
    .unwrap();

    let locked_proof_infos: Vec<_> = locked_proofs
        .iter()
        .map(|p| {
            ProofInfo::new(
                p.clone(),
                wallet_alice.mint_url.clone(),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .unwrap()
        })
        .collect();
    wallet_alice
        .localstore
        .update_proofs(locked_proof_infos, plain_ys)
        .await
        .unwrap();

    let err = wallet_alice
        .prepare_send(total_amount, SendOptions::default())
        .await
        .expect_err("prepare_send should fail when P2PK requirements cannot be satisfied");

    assert!(
        matches!(err, cdk::Error::InsufficientFunds),
        "expected InsufficientFunds, got: {err:?}"
    );
}

/// Passthrough mode must not create a token containing partially signed locked proofs.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2pk_locked_proof_sign_and_send_rejects_partial_signatures() {
    setup_tracing();

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create alice wallet");

    fund_wallet(&wallet_alice, 8, None)
        .await
        .expect("Failed to fund alice");

    let alice_secret = SecretKey::generate();
    let unknown_key = SecretKey::generate();
    let conditions = Conditions::new(
        None,
        Some(vec![unknown_key.public_key()]),
        None,
        Some(2),
        None,
        None,
    )
    .unwrap();
    let spending_conditions =
        SpendingConditions::new_p2pk(alice_secret.public_key(), Some(conditions));

    let plain_proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Failed to get alice's proofs");
    let plain_ys: Vec<_> = plain_proofs.iter().map(|p| p.y().unwrap()).collect();
    let total_amount = plain_proofs.total_amount().unwrap();

    let keyset_id = get_keyset_id(&mint).await;
    let keys = mint.pubkeys().keysets.first().cloned().unwrap().keys;
    let fee_and_amounts = (0u64, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

    let pre_mint = PreMintSecrets::with_conditions(
        keyset_id,
        total_amount,
        &SplitTarget::default(),
        &spending_conditions,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(plain_proofs, pre_mint.blinded_messages());
    let swap_response = mint.process_swap_request(swap_request).await.unwrap();
    let locked_proofs = construct_proofs(
        swap_response.signatures,
        pre_mint.rs(),
        pre_mint.secrets(),
        &keys,
    )
    .unwrap();

    let locked_proof_infos: Vec<_> = locked_proofs
        .iter()
        .map(|p| {
            ProofInfo::new(
                p.clone(),
                wallet_alice.mint_url.clone(),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .unwrap()
        })
        .collect();
    wallet_alice
        .localstore
        .update_proofs(locked_proof_infos, plain_ys)
        .await
        .unwrap();

    let prepared = wallet_alice
        .prepare_send(
            total_amount,
            SendOptions {
                p2pk_signing_keys: vec![alice_secret],
                p2pk_locked_proof_send_mode: P2PKLockedProofSendMode::SignAndSend,
                ..Default::default()
            },
        )
        .await
        .expect("prepare_send should succeed in passthrough mode");

    let result = prepared.confirm(None).await;
    assert!(
        matches!(
            result,
            Err(cdk::Error::NUT11(
                cdk::nuts::nut11::Error::SpendConditionsNotMet
            ))
        ),
        "expected SpendConditionsNotMet, got: {result:?}"
    );
}

/// Test that when a wallet holds a mix of P2PK-locked and plain unlocked proofs, sending with
/// `p2pk_signing_keys` only routes the locked proofs through the swap.
///
/// The plain proofs are already bearer and go directly to `proofs_to_send` without a swap.
/// Bob receives a clean token with no spending conditions and needs no signing key to redeem it.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_p2pk_signing_keys_mixed_locked_and_unlocked_proofs() {
    setup_tracing();

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet_alice = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create alice wallet");
    let wallet_bob = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create bob wallet");

    // Fund alice with 64 sats of plain (unlocked) proofs.
    fund_wallet(&wallet_alice, 64, None)
        .await
        .expect("Failed to fund alice");

    let alice_secret = SecretKey::generate();
    let spending_conditions = SpendingConditions::new_p2pk(alice_secret.public_key(), None);

    // Swap 8 sats of alice's plain proofs for P2PK-locked proofs at the mint,
    // then replace them in her wallet.  After this alice holds:
    //   - ~56 sats of plain unlocked proofs
    //   -   8 sats of P2PK-locked proofs
    let plain_proofs = wallet_alice
        .get_unspent_proofs()
        .await
        .expect("Failed to get alice's proofs");

    let keyset_id = get_keyset_id(&mint).await;
    let keys = mint.pubkeys().keysets.first().cloned().unwrap().keys;
    let fee_and_amounts = (0u64, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

    // Select only the 8-sat proof to lock.
    let proof_to_lock = plain_proofs
        .iter()
        .find(|p| p.amount == cashu::Amount::from(8))
        .cloned()
        .expect("Alice should have an 8-sat proof");
    let proof_to_lock_y = proof_to_lock.y().unwrap();

    let pre_mint = PreMintSecrets::with_conditions(
        keyset_id,
        cashu::Amount::from(8),
        &SplitTarget::default(),
        &spending_conditions,
        &fee_and_amounts,
    )
    .unwrap();

    let swap_request = SwapRequest::new(vec![proof_to_lock], pre_mint.blinded_messages());
    let swap_response = mint.process_swap_request(swap_request).await.unwrap();
    let locked_proofs = construct_proofs(
        swap_response.signatures,
        pre_mint.rs(),
        pre_mint.secrets(),
        &keys,
    )
    .unwrap();

    // Replace the plain 8-sat proof with the locked ones in alice's wallet.
    let locked_proof_infos: Vec<_> = locked_proofs
        .iter()
        .map(|p| {
            ProofInfo::new(
                p.clone(),
                wallet_alice.mint_url.clone(),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .unwrap()
        })
        .collect();
    wallet_alice
        .localstore
        .update_proofs(locked_proof_infos, vec![proof_to_lock_y])
        .await
        .unwrap();

    assert_eq!(
        cashu::Amount::from(64),
        wallet_alice.total_balance().await.unwrap(),
        "Alice should still have 64 sats total (56 unlocked + 8 locked)"
    );

    // Alice sends 10 sats.  The selection algorithm will pick a mix of proofs that
    // includes the locked 8-sat proof.  With the partition fix, only the locked proofs
    // are routed through the swap; the unlocked ones bypass it.
    let send_amount = cashu::Amount::from(10);
    let prepared = wallet_alice
        .prepare_send(
            send_amount,
            SendOptions {
                p2pk_signing_keys: vec![alice_secret],
                ..Default::default()
            },
        )
        .await
        .expect("prepare_send should succeed with a mixed wallet");

    let token = prepared
        .confirm(None)
        .await
        .expect("confirm should succeed");

    // Bob must be able to receive the token without any signing keys, proving that
    // the locked proofs were swapped to fresh, unconditioned ones.
    let received = wallet_bob
        .receive(&token.to_string(), ReceiveOptions::default())
        .await
        .expect("Bob should receive the token without signing keys");

    assert_eq!(
        send_amount, received,
        "Bob should receive exactly the send amount"
    );
}

/// An HTLC whose preimage was never revealed can be reclaimed through the
/// refund path once its locktime has passed, signed with the refund key only
#[tokio::test]
async fn test_receive_expired_htlc_through_refund_path() {
    use bitcoin::hashes::sha256::Hash as Sha256Hash;
    use bitcoin::hashes::Hash;

    let mint = create_and_start_test_mint()
        .await
        .expect("Failed to create test mint");
    let wallet = create_test_wallet_for_mint(mint.clone())
        .await
        .expect("Failed to create wallet");
    fund_wallet(&wallet, 64, None)
        .await
        .expect("Failed to fund wallet");

    // Lock to a receiver key with an unknown preimage, refundable to us
    let refund_key = SecretKey::generate();
    let hash = Sha256Hash::hash(&[7u8; 32]).to_string();
    let conditions = Conditions {
        locktime: Some(cdk_common::util::unix_time() + 2),
        pubkeys: Some(vec![SecretKey::generate().public_key()]),
        refund_keys: Some(vec![refund_key.public_key()]),
        ..Default::default()
    };
    let token = wallet
        .prepare_send(
            Amount::from(10),
            SendOptions {
                conditions: Some(
                    SpendingConditions::new_htlc_hash(&hash, Some(conditions)).unwrap(),
                ),
                ..Default::default()
            },
        )
        .await
        .expect("prepare_send should succeed")
        .confirm(None)
        .await
        .expect("confirm should succeed");
    let balance_after_send = wallet.total_balance().await.unwrap();

    let refund_options = ReceiveOptions {
        p2pk_signing_keys: vec![refund_key],
        ..Default::default()
    };

    // Before the locktime only the receiver path is open
    let early = wallet
        .receive(&token.to_string(), refund_options.clone())
        .await;
    assert!(
        matches!(early, Err(cdk::Error::PreimageNotProvided)),
        "{early:?}"
    );

    sleep(Duration::from_secs(3)).await;

    let received = wallet
        .receive(&token.to_string(), refund_options)
        .await
        .expect("expired HTLC should be reclaimed through the refund path");
    assert_eq!(received, Amount::from(10));
    assert_eq!(
        wallet.total_balance().await.unwrap(),
        balance_after_send + received
    );
}

/// Tests the complete happy path of a swap operation:
/// 1. Wallet is funded with tokens
/// 2. Outputs are signed by mint and saved
/// 3. Input proofs are marked as spent
/// 4. Keyset `total_issued` and `total_redeemed` counters reflect the swap
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_swap_happy_path() {
    setup_tracing();
    let harness = cdk_integration_tests::harness::TestHarness::start_direct()
        .await
        .expect("Failed to create test harness");
    let mint = harness.mint();
    let wallet = harness
        .create_wallet()
        .await
        .expect("Failed to create test wallet");

    harness
        .fund_wallet(&wallet, 100, None)
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let keyset_id = get_keyset_id(mint).await;

    let total_issued = mint.total_issued().await.unwrap();
    let total_redeemed = mint.total_redeemed().await.unwrap();
    let initial_issued = total_issued
        .get(&keyset_id)
        .copied()
        .unwrap_or(Amount::ZERO);
    let initial_redeemed = total_redeemed
        .get(&keyset_id)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert_eq!(
        initial_issued,
        Amount::from(100),
        "Should have issued 100 sats"
    );
    assert_eq!(
        initial_redeemed,
        Amount::ZERO,
        "Should have redeemed 0 sats initially"
    );

    let fee_and_amounts = cdk_integration_tests::harness::standard_fee_and_amounts(0);

    let preswap = PreMintSecrets::random(
        keyset_id,
        100.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .expect("Failed to create preswap");

    let swap_request = SwapRequest::new(proofs.clone(), preswap.blinded_messages());

    let swap_response = mint
        .process_swap_request(swap_request)
        .await
        .expect("Swap should succeed");

    assert_eq!(
        swap_response.signatures.len(),
        preswap.blinded_messages().len(),
        "Should receive signature for each blinded message"
    );

    let states = mint
        .localstore()
        .get_proofs_states(&proofs.iter().map(|p| p.y().unwrap()).collect::<Vec<_>>())
        .await
        .expect("Failed to get proof states");

    for state in states {
        assert_eq!(
            State::Spent,
            state.expect("State should be known"),
            "All input proofs should be marked as spent"
        );
    }

    let saved_signatures = mint
        .localstore()
        .get_blind_signatures(
            &preswap
                .blinded_messages()
                .iter()
                .map(|bm| bm.blinded_secret)
                .collect::<Vec<_>>(),
        )
        .await
        .expect("Failed to get blind signatures");

    assert_eq!(
        saved_signatures.len(),
        swap_response.signatures.len(),
        "All signatures should be saved"
    );

    let total_issued = mint.total_issued().await.unwrap();
    let total_redeemed = mint.total_redeemed().await.unwrap();
    let after_issued = total_issued
        .get(&keyset_id)
        .copied()
        .unwrap_or(Amount::ZERO);
    let after_redeemed = total_redeemed
        .get(&keyset_id)
        .copied()
        .unwrap_or(Amount::ZERO);
    assert_eq!(
        after_issued,
        Amount::from(200),
        "Should have issued 200 sats total (initial 100 + swap 100)"
    );
    assert_eq!(
        after_redeemed,
        Amount::from(100),
        "Should have redeemed 100 sats from the swap"
    );
}

/// Tests that swap requests with empty inputs or outputs are rejected.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_swap_empty_inputs_or_outputs() {
    setup_tracing();
    let harness = cdk_integration_tests::harness::TestHarness::start_direct()
        .await
        .expect("Failed to create test harness");
    let mint = harness.mint();
    let wallet = harness
        .create_wallet()
        .await
        .expect("Failed to create test wallet");

    harness
        .fund_wallet(&wallet, 100, None)
        .await
        .expect("Failed to fund wallet");

    let proofs = wallet
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    // Case 1: Swap request with inputs but empty outputs
    let swap_request_empty_outputs = SwapRequest::new(proofs.clone(), vec![]);
    match mint.process_swap_request(swap_request_empty_outputs).await {
        Err(cdk::Error::TransactionUnbalanced(_, _, _)) => {}
        Err(err) => panic!("Wrong error type for empty outputs: {:?}", err),
        Ok(_) => panic!("Swap with empty outputs should not succeed"),
    }

    // Case 2: Swap request with empty inputs but with outputs
    let keyset_id = get_keyset_id(mint).await;
    let fee_and_amounts = cdk_integration_tests::harness::standard_fee_and_amounts(0);

    let preswap = PreMintSecrets::random(
        keyset_id,
        100.into(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .expect("Failed to create preswap");

    let swap_request_empty_inputs = SwapRequest::new(vec![], preswap.blinded_messages());
    match mint.process_swap_request(swap_request_empty_inputs).await {
        Err(cdk::Error::TransactionUnbalanced(_, _, _)) => {}
        Err(err) => panic!("Wrong error type for empty inputs: {:?}", err),
        Ok(_) => panic!("Swap with empty inputs should not succeed"),
    }
}

/// Tests rollback behavior when duplicate blinded messages are reused in a swap:
/// the second swap must fail and leave the second set of input proofs unspent.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_swap_rollback_on_duplicate_blinded_message() {
    setup_tracing();
    let harness = cdk_integration_tests::harness::TestHarness::start_direct()
        .await
        .expect("Failed to create test harness");
    let mint = harness.mint();
    let wallet = harness
        .create_wallet()
        .await
        .expect("Failed to create test wallet");

    harness
        .fund_wallet(&wallet, 200, None)
        .await
        .expect("Failed to fund wallet");

    let all_proofs = wallet
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let mid = all_proofs.len() / 2;
    let proofs1: Vec<_> = all_proofs.iter().take(mid).cloned().collect();
    let proofs2: Vec<_> = all_proofs.iter().skip(mid).cloned().collect();

    let keyset_id = get_keyset_id(mint).await;
    let fee_and_amounts = cdk_integration_tests::harness::standard_fee_and_amounts(0);

    let preswap = PreMintSecrets::random(
        keyset_id,
        proofs1.total_amount().unwrap(),
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .expect("Failed to create preswap");

    let blinded_messages = preswap.blinded_messages();
    let proof2_ys: Vec<_> = proofs2.iter().map(|p| p.y().unwrap()).collect();

    let swap1 = SwapRequest::new(proofs1, blinded_messages.clone());
    mint.process_swap_request(swap1)
        .await
        .expect("First swap should succeed");

    let swap2 = SwapRequest::new(proofs2, blinded_messages);
    let result = mint.process_swap_request(swap2).await;
    assert!(
        result.is_err(),
        "Duplicate blinded messages should cause failure"
    );

    let states = mint
        .localstore()
        .get_proofs_states(&proof2_ys)
        .await
        .expect("Failed to get proof states");

    for state in states {
        assert!(
            state.is_none(),
            "Proofs from failed swap should not be marked as spent"
        );
    }
}

/// Tests that swapping proofs from multiple keysets into the active keyset
/// updates per-keyset `total_issued` and `total_redeemed` counters accurately.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_wallet_multi_keyset_counter_updates() {
    setup_tracing();
    let harness = cdk_integration_tests::harness::TestHarness::start_direct()
        .await
        .expect("Failed to create test harness");
    let mint = harness.mint();
    let wallet = harness
        .create_wallet()
        .await
        .expect("Failed to create test wallet");

    harness
        .fund_wallet(&wallet, 100, None)
        .await
        .expect("Failed to fund wallet");

    let first_keyset_id = get_keyset_id(mint).await;

    mint.rotate_keyset(
        CurrencyUnit::Sat,
        cdk_integration_tests::standard_keyset_amounts(32),
        0,
        true,
        None,
    )
    .await
    .expect("Failed to rotate keyset");

    tokio::time::sleep(Duration::from_millis(100)).await;

    wallet
        .keysets(Default::default())
        .await
        .expect("Failed to refresh wallet keysets");

    harness
        .fund_wallet(&wallet, 100, None)
        .await
        .expect("Failed to fund wallet with second keyset");

    let second_keyset_id = mint
        .pubkeys()
        .keysets
        .iter()
        .find(|k| k.id != first_keyset_id)
        .expect("Should have second keyset")
        .id;

    let all_proofs = wallet
        .get_unspent_proofs()
        .await
        .expect("Could not get proofs");

    let keysets_in_use: HashSet<_> = all_proofs.iter().map(|p| p.keyset_id).collect();
    assert_eq!(
        keysets_in_use.len(),
        2,
        "Should have proofs from 2 different keysets"
    );
    assert!(keysets_in_use.contains(&first_keyset_id));
    assert!(keysets_in_use.contains(&second_keyset_id));

    let total_issued_before = mint.total_issued().await.unwrap();
    let total_redeemed_before = mint.total_redeemed().await.unwrap();

    assert_eq!(
        total_issued_before
            .get(&first_keyset_id)
            .copied()
            .unwrap_or(Amount::ZERO),
        Amount::from(100)
    );
    assert_eq!(
        total_issued_before
            .get(&second_keyset_id)
            .copied()
            .unwrap_or(Amount::ZERO),
        Amount::from(100)
    );
    assert_eq!(
        total_redeemed_before
            .get(&first_keyset_id)
            .copied()
            .unwrap_or(Amount::ZERO),
        Amount::ZERO
    );
    assert_eq!(
        total_redeemed_before
            .get(&second_keyset_id)
            .copied()
            .unwrap_or(Amount::ZERO),
        Amount::ZERO
    );

    let fee_and_amounts = cdk_integration_tests::harness::standard_fee_and_amounts(0);
    let total_amount = all_proofs.total_amount().expect("Should get total amount");

    let preswap = PreMintSecrets::random(
        second_keyset_id,
        total_amount,
        &SplitTarget::default(),
        &fee_and_amounts,
    )
    .expect("Failed to create preswap");

    let swap_request = SwapRequest::new(all_proofs, preswap.blinded_messages());
    let swap_response = mint
        .process_swap_request(swap_request)
        .await
        .expect("Swap should succeed");

    assert_eq!(
        swap_response.signatures.len(),
        preswap.blinded_messages().len()
    );

    let keys = mint
        .pubkeys()
        .keysets
        .iter()
        .find(|k| k.id == second_keyset_id)
        .expect("Should find second keyset")
        .keys
        .clone();

    let new_proofs = construct_proofs(
        swap_response.signatures,
        preswap.rs(),
        preswap.secrets(),
        &keys,
    )
    .expect("Failed to construct proofs");

    for proof in &new_proofs {
        assert_eq!(proof.keyset_id, second_keyset_id);
    }

    let total_issued_after = mint.total_issued().await.unwrap();
    let total_redeemed_after = mint.total_redeemed().await.unwrap();

    assert_eq!(
        total_issued_after
            .get(&first_keyset_id)
            .copied()
            .unwrap_or(Amount::ZERO),
        Amount::from(100),
        "First keyset issued should stay 100 sats"
    );
    assert_eq!(
        total_redeemed_after
            .get(&first_keyset_id)
            .copied()
            .unwrap_or(Amount::ZERO),
        Amount::from(100),
        "First keyset should have redeemed 100 sats"
    );
    assert_eq!(
        total_issued_after
            .get(&second_keyset_id)
            .copied()
            .unwrap_or(Amount::ZERO),
        Amount::from(300),
        "Second keyset should have issued 300 sats total"
    );
    assert_eq!(
        total_redeemed_after
            .get(&second_keyset_id)
            .copied()
            .unwrap_or(Amount::ZERO),
        Amount::from(100),
        "Second keyset should have redeemed 100 sats"
    );
}
