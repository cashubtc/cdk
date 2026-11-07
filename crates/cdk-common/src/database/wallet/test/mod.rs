//! Wallet Database Tests
//!
//! This module contains generic tests for wallet database implementations.
//! These tests can be used to verify any wallet database implementation
//! by using the `wallet_db_test!` macro.
#![allow(clippy::unwrap_used, clippy::missing_panics_doc)]

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

use bitcoin::bip32::DerivationPath;
use cashu::nut00::KnownMethod;
use cashu::secret::Secret;
use cashu::{Amount, CurrencyUnit, MeltQuoteState, MintQuoteState, SecretKey};

use super::*;
use crate::mint_url::MintUrl;
use crate::nuts::{
    Id, KeySetInfo, Keys, MintInfo, P2PKWitness, Proof, ProofDleq, SpendingConditions, State,
    Witness,
};
use crate::wallet::{
    MeltQuote, MintQuote, OperationData, ProofInfo, SwapOperationData, SwapSagaState, Transaction,
    TransactionDirection, TransactionStatus, WalletSaga, WalletSagaState,
};

/// Generate a unique test ID
fn unique_id() -> String {
    format!("test-{}", uuid::Uuid::now_v7())
}

/// Generate valid test keys and return both the keys and the matching keyset ID.
/// The keyset ID is derived from the keys using the v1 algorithm:
fn test_keys_with_id() -> (Keys, Id) {
    // Generate deterministic keys for amounts 1, 2, 4, 8
    let mut keys_map = BTreeMap::new();

    // Use deterministic secret keys for reproducibility
    let secret_bytes: [[u8; 32]; 4] = [[1u8; 32], [2u8; 32], [4u8; 32], [8u8; 32]];

    for (i, amount) in [1u64, 2, 4, 8].iter().enumerate() {
        let sk = SecretKey::from_slice(&secret_bytes[i]).expect("valid secret key");
        let pk = sk.public_key();
        keys_map.insert(Amount::from(*amount), pk);
    }

    let keys = Keys::new(keys_map);
    let id = Id::v1_from_keys(&keys);

    (keys, id)
}

/// Generate a unique test keyset ID
fn test_keyset_id() -> Id {
    Id::from_str("00916bbf7ef91a36").unwrap()
}

/// Generate a second test keyset ID
fn test_keyset_id_2() -> Id {
    Id::from_str("00916bbf7ef91a37").unwrap()
}

/// Create a test mint URL
fn test_mint_url() -> MintUrl {
    MintUrl::from_str("https://test-mint.example.com").unwrap()
}

/// Create a second test mint URL
fn test_mint_url_2() -> MintUrl {
    MintUrl::from_str("https://test-mint-2.example.com").unwrap()
}

/// Create test keyset info
fn test_keyset_info(keyset_id: Id, _mint_url: &MintUrl) -> KeySetInfo {
    KeySetInfo {
        id: keyset_id,
        unit: CurrencyUnit::Sat,
        active: true,
        input_fee_ppk: 0,
        final_expiry: None,
    }
}

/// Create a test proof
fn test_proof(keyset_id: Id, amount: u64) -> Proof {
    Proof {
        amount: Amount::from(amount),
        keyset_id,
        secret: Secret::generate(),
        c: SecretKey::generate().public_key(),
        witness: None,
        dleq: None,
        p2pk_e: None,
    }
}

/// Create test proof info
fn test_proof_info(keyset_id: Id, amount: u64, mint_url: MintUrl) -> ProofInfo {
    let proof = test_proof(keyset_id, amount);
    ProofInfo::new(proof, mint_url, State::Unspent, CurrencyUnit::Sat).unwrap()
}

/// Create a test mint quote
fn test_mint_quote(mint_url: MintUrl) -> MintQuote {
    MintQuote::new(
        unique_id(),
        mint_url,
        cashu::PaymentMethod::Known(KnownMethod::Bolt11),
        Some(Amount::from(1000)),
        CurrencyUnit::Sat,
        "lnbc1000...".to_string(),
        2000000000,
        None,
    )
}

/// Create a test melt quote
fn test_melt_quote() -> MeltQuote {
    MeltQuote {
        id: unique_id(),
        mint_url: Some(test_mint_url()),
        unit: CurrencyUnit::Sat,
        amount: Amount::from(1000),
        request: "lnbc1000...".to_string(),
        fee_reserve: Amount::from(10),
        state: cashu::MeltQuoteState::Unpaid,
        expiry: 2000000000,
        payment_proof: None,
        estimated_blocks: None,
        fee_index: None,
        payment_method: cashu::PaymentMethod::Known(KnownMethod::Bolt11),
        used_by_operation: None,
        version: 0,
    }
}

/// Create a test transaction
fn test_transaction(mint_url: MintUrl, direction: TransactionDirection) -> Transaction {
    let ys = vec![SecretKey::generate().public_key()];
    Transaction {
        mint_url,
        direction,
        amount: Amount::from(100),
        fee: Amount::from(1),
        unit: CurrencyUnit::Sat,
        ys,
        timestamp: 1234567890,
        memo: Some("test transaction".to_string()),
        metadata: HashMap::new(),
        quote_id: None,
        payment_request: None,
        payment_proof: None,
        payment_method: None,
        saga_id: None,
        status: TransactionStatus::Completed,
    }
}

/// Create a test wallet saga
fn test_wallet_saga(mint_url: MintUrl) -> WalletSaga {
    WalletSaga::new(
        uuid::Uuid::new_v4(),
        WalletSagaState::Swap(SwapSagaState::ProofsReserved),
        Amount::from(1000),
        mint_url,
        CurrencyUnit::Sat,
        OperationData::Swap(SwapOperationData {
            input_amount: Amount::from(1000),
            output_amount: Amount::from(990),
            counter_start: Some(0),
            counter_end: Some(10),
            blinded_messages: None,
        }),
    )
}

// =============================================================================
// Mint Management Tests
// =============================================================================

/// Test adding and retrieving a mint
pub async fn add_and_get_mint<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let pubkey = crate::nuts::PublicKey::from_hex(
        "02836c831cfff541ba17fbca32dd0f6a54d06305893cbcb2af0d7143e66a609147",
    )
    .unwrap();
    let mint_info = MintInfo {
        pubkey: Some(pubkey),
        ..MintInfo::default()
    };

    // Add mint
    db.add_mint(mint_url.clone(), Some(mint_info.clone()))
        .await
        .unwrap();

    // Get mint
    let retrieved = db.get_mint(mint_url.clone()).await.unwrap();
    let retrieved = retrieved.expect("mint info should be stored");
    assert_eq!(
        retrieved.pubkey,
        Some(pubkey),
        "the stored pubkey must survive the database round trip"
    );

    // Get all mints
    let mints = db.get_mints().await.unwrap();
    assert!(mints.contains_key(&mint_url));
}

/// Test adding mint without info
pub async fn add_mint_without_info<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();

    db.add_mint(mint_url.clone(), None).await.unwrap();

    // Verify mint exists in the database
    let mints = db.get_mints().await.unwrap();
    assert!(mints.contains_key(&mint_url));
}

/// Test removing a mint
pub async fn remove_mint<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();

    // Add mint
    db.add_mint(mint_url.clone(), None).await.unwrap();

    // Remove mint
    db.remove_mint(mint_url.clone()).await.unwrap();

    let result = db.get_mint(mint_url).await.unwrap();
    assert!(result.is_none());
}

/// Test updating mint URL
pub async fn update_mint_url<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let old_url = test_mint_url();
    let new_url = test_mint_url_2();

    // Add mint with old URL
    db.add_mint(old_url.clone(), None).await.unwrap();

    // Update URL
    db.update_mint_url(old_url.clone(), new_url.clone())
        .await
        .unwrap();
}

/// Test that renaming a mint carries every table that references it
pub async fn update_mint_url_renames_all_tables<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let old_url = test_mint_url();
    let new_url = test_mint_url_2();
    let keyset_id = test_keyset_id();

    db.add_mint(old_url.clone(), None).await.unwrap();
    db.add_mint_keysets(old_url.clone(), vec![test_keyset_info(keyset_id, &old_url)])
        .await
        .unwrap();

    let proof_info = test_proof_info(keyset_id, 100, old_url.clone());
    db.update_proofs(vec![proof_info.clone()], vec![])
        .await
        .unwrap();

    let mint_quote = test_mint_quote(old_url.clone());
    db.add_mint_quote(mint_quote.clone()).await.unwrap();

    let mut melt_quote = test_melt_quote();
    melt_quote.mint_url = Some(old_url.clone());
    db.add_melt_quote(melt_quote.clone()).await.unwrap();

    let transaction = test_transaction(old_url.clone(), TransactionDirection::Incoming);
    let transaction_id = transaction.id();
    db.add_transaction(transaction).await.unwrap();

    let saga = test_wallet_saga(old_url.clone());
    db.add_saga(saga.clone()).await.unwrap();

    db.update_mint_url(old_url.clone(), new_url.clone())
        .await
        .unwrap();

    assert!(db.get_mint(new_url.clone()).await.unwrap().is_some());
    assert!(db.get_mint(old_url.clone()).await.unwrap().is_none());

    let mints = db.get_mints().await.unwrap();
    assert!(mints.contains_key(&new_url));
    assert!(!mints.contains_key(&old_url));

    assert!(db
        .get_mint_keysets(new_url.clone())
        .await
        .unwrap()
        .is_some_and(|keysets| !keysets.is_empty()));
    assert!(db
        .get_mint_keysets(old_url.clone())
        .await
        .unwrap()
        .is_none());

    let proofs = db
        .get_proofs(Some(new_url.clone()), None, None, None)
        .await
        .unwrap();
    assert_eq!(proofs.len(), 1);
    assert!(db
        .get_proofs(Some(old_url.clone()), None, None, None)
        .await
        .unwrap()
        .is_empty());

    assert_eq!(
        db.get_balance(Some(new_url.clone()), None, None, None)
            .await
            .unwrap(),
        100
    );
    assert_eq!(
        db.get_balance(Some(old_url.clone()), None, None, None)
            .await
            .unwrap(),
        0
    );

    let stored_mint_quote = db.get_mint_quote(&mint_quote.id).await.unwrap().unwrap();
    assert_eq!(stored_mint_quote.mint_url, new_url);

    let stored_melt_quote = db.get_melt_quote(&melt_quote.id).await.unwrap().unwrap();
    assert_eq!(stored_melt_quote.mint_url, Some(new_url.clone()));

    assert!(!db
        .list_transactions(Some(new_url.clone()), None, None)
        .await
        .unwrap()
        .is_empty());
    assert!(db
        .list_transactions(Some(old_url.clone()), None, None)
        .await
        .unwrap()
        .is_empty());

    let stored_transaction = db.get_transaction(transaction_id).await.unwrap().unwrap();
    assert_eq!(stored_transaction.mint_url, new_url);

    let stored_saga = db.get_saga(&saga.id).await.unwrap().unwrap();
    assert_eq!(stored_saga.mint_url, new_url);
}

/// Test that renaming onto an already stored URL merges the two mints into one
pub async fn update_mint_url_merges_colliding_mint<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let old_url = test_mint_url();
    let new_url = test_mint_url_2();
    let keyset_id = test_keyset_id();

    db.add_mint(old_url.clone(), None).await.unwrap();
    db.add_mint(new_url.clone(), None).await.unwrap();

    let before = db.get_mints().await.unwrap().len();

    db.update_proofs(
        vec![
            test_proof_info(keyset_id, 100, old_url.clone()),
            test_proof_info(keyset_id, 200, new_url.clone()),
        ],
        vec![],
    )
    .await
    .unwrap();

    db.update_mint_url(old_url.clone(), new_url.clone())
        .await
        .unwrap();

    let mints = db.get_mints().await.unwrap();
    assert!(mints.contains_key(&new_url));
    assert!(!mints.contains_key(&old_url));
    assert_eq!(mints.len(), before - 1);

    let proofs = db
        .get_proofs(Some(new_url.clone()), None, None, None)
        .await
        .unwrap();
    assert_eq!(proofs.len(), 2);
    assert!(db
        .get_proofs(Some(old_url.clone()), None, None, None)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        db.get_balance(Some(new_url), None, None, None)
            .await
            .unwrap(),
        300
    );
}

/// Test that renaming a mint that was never stored changes nothing
pub async fn update_mint_url_unknown_mint_is_noop<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    db.update_mint_url(test_mint_url(), test_mint_url_2())
        .await
        .unwrap();

    assert!(db.get_mints().await.unwrap().is_empty());
}

/// Test that removing a mint hides it without discarding its recorded value
pub async fn remove_mint_keeps_proofs<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();

    db.add_mint(mint_url.clone(), None).await.unwrap();
    db.update_proofs(
        vec![test_proof_info(keyset_id, 100, mint_url.clone())],
        vec![],
    )
    .await
    .unwrap();

    db.remove_mint(mint_url.clone()).await.unwrap();

    assert!(db.get_mint(mint_url.clone()).await.unwrap().is_none());
    assert!(!db.get_mints().await.unwrap().contains_key(&mint_url));

    let proofs = db
        .get_proofs(Some(mint_url.clone()), None, None, None)
        .await
        .unwrap();
    assert_eq!(proofs.len(), 1);
    assert_eq!(
        db.get_balance(Some(mint_url.clone()), None, None, None)
            .await
            .unwrap(),
        100
    );

    db.add_mint(mint_url.clone(), None).await.unwrap();
    assert!(db.get_mint(mint_url.clone()).await.unwrap().is_some());
    assert_eq!(
        db.get_proofs(Some(mint_url), None, None, None)
            .await
            .unwrap()
            .len(),
        1
    );
}

/// Test that a merge carries every mint-scoped table, not only the proofs
pub async fn update_mint_url_merge_carries_every_table<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let old_url = test_mint_url();
    let new_url = test_mint_url_2();

    db.add_mint(old_url.clone(), None).await.unwrap();
    db.add_mint(new_url.clone(), None).await.unwrap();

    let before = db.get_mints().await.unwrap().len();

    for (url, keyset_id, amount) in [
        (old_url.clone(), test_keyset_id(), 100),
        (new_url.clone(), test_keyset_id_2(), 200),
    ] {
        db.add_mint_keysets(url.clone(), vec![test_keyset_info(keyset_id, &url)])
            .await
            .unwrap();
        db.update_proofs(
            vec![test_proof_info(keyset_id, amount, url.clone())],
            vec![],
        )
        .await
        .unwrap();
    }

    let mut mint_quotes = Vec::new();
    let mut melt_quotes = Vec::new();
    let mut transactions = Vec::new();
    let mut sagas = Vec::new();

    for url in [old_url.clone(), new_url.clone()] {
        let mint_quote = test_mint_quote(url.clone());
        mint_quotes.push(mint_quote.id.clone());
        db.add_mint_quote(mint_quote).await.unwrap();

        let mut melt_quote = test_melt_quote();
        melt_quote.mint_url = Some(url.clone());
        melt_quotes.push(melt_quote.id.clone());
        db.add_melt_quote(melt_quote).await.unwrap();

        let transaction = test_transaction(url.clone(), TransactionDirection::Incoming);
        transactions.push(transaction.id());
        db.add_transaction(transaction).await.unwrap();

        let saga = test_wallet_saga(url.clone());
        sagas.push(saga.id);
        db.add_saga(saga).await.unwrap();
    }

    db.update_mint_url(old_url.clone(), new_url.clone())
        .await
        .unwrap();

    assert_eq!(db.get_mints().await.unwrap().len(), before - 1);
    assert_eq!(
        db.get_mint_keysets(new_url.clone())
            .await
            .unwrap()
            .map(|keysets| keysets.len()),
        Some(2)
    );
    assert_eq!(
        db.get_balance(Some(new_url.clone()), None, None, None)
            .await
            .unwrap(),
        300
    );
    assert_eq!(
        db.list_transactions(Some(new_url.clone()), None, None)
            .await
            .unwrap()
            .len(),
        2
    );

    for id in mint_quotes {
        assert_eq!(
            db.get_mint_quote(&id).await.unwrap().unwrap().mint_url,
            new_url
        );
    }
    for id in melt_quotes {
        assert_eq!(
            db.get_melt_quote(&id).await.unwrap().unwrap().mint_url,
            Some(new_url.clone())
        );
    }
    for id in transactions {
        assert_eq!(
            db.get_transaction(id).await.unwrap().unwrap().mint_url,
            new_url
        );
    }
    for id in sagas {
        assert_eq!(db.get_saga(&id).await.unwrap().unwrap().mint_url, new_url);
    }

    assert!(db
        .get_mint_keysets(old_url.clone())
        .await
        .unwrap()
        .is_none());
    assert!(db
        .list_transactions(Some(old_url), None, None)
        .await
        .unwrap()
        .is_empty());
}

/// Test that rows written for a URL the wallet never added stay readable
pub async fn unregistered_mint_rows_stay_readable<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();

    db.update_proofs(
        vec![test_proof_info(keyset_id, 100, mint_url.clone())],
        vec![],
    )
    .await
    .unwrap();

    let transaction = test_transaction(mint_url.clone(), TransactionDirection::Incoming);
    let transaction_id = transaction.id();
    db.add_transaction(transaction).await.unwrap();

    assert!(db.get_mints().await.unwrap().is_empty());
    assert!(db.get_mint(mint_url.clone()).await.unwrap().is_none());

    assert_eq!(
        db.get_proofs(Some(mint_url.clone()), None, None, None)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        db.get_balance(Some(mint_url.clone()), None, None, None)
            .await
            .unwrap(),
        100
    );
    assert_eq!(
        db.list_transactions(Some(mint_url.clone()), None, None)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        db.get_transaction(transaction_id)
            .await
            .unwrap()
            .unwrap()
            .mint_url,
        mint_url
    );

    db.add_mint(mint_url.clone(), None).await.unwrap();

    assert!(db.get_mints().await.unwrap().contains_key(&mint_url));
    assert_eq!(
        db.get_proofs(Some(mint_url), None, None, None)
            .await
            .unwrap()
            .len(),
        1
    );
}

/// Test that removing a mint discards the metadata that a later add does not set
pub async fn remove_mint_clears_metadata<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let pubkey = crate::nuts::PublicKey::from_hex(
        "02836c831cfff541ba17fbca32dd0f6a54d06305893cbcb2af0d7143e66a609147",
    )
    .unwrap();
    let mint_info = MintInfo {
        pubkey: Some(pubkey),
        name: Some("before removal".to_string()),
        ..MintInfo::default()
    };

    db.add_mint(mint_url.clone(), Some(mint_info))
        .await
        .unwrap();
    db.update_proofs(
        vec![test_proof_info(test_keyset_id(), 100, mint_url.clone())],
        vec![],
    )
    .await
    .unwrap();

    db.remove_mint(mint_url.clone()).await.unwrap();
    db.add_mint(mint_url.clone(), None).await.unwrap();

    let stored = db.get_mint(mint_url.clone()).await.unwrap().unwrap();
    assert_eq!(stored.pubkey, None);
    assert_eq!(stored.name, None);
    assert_eq!(
        db.get_proofs(Some(mint_url), None, None, None)
            .await
            .unwrap()
            .len(),
        1
    );
}

/// Test that a merge keeps the registration and the metadata of the row it removes
pub async fn update_mint_url_merge_keeps_registration<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let old_url = test_mint_url();
    let new_url = test_mint_url_2();
    let pubkey = crate::nuts::PublicKey::from_hex(
        "02836c831cfff541ba17fbca32dd0f6a54d06305893cbcb2af0d7143e66a609147",
    )
    .unwrap();
    let mint_info = MintInfo {
        name: Some("destination".to_string()),
        pubkey: Some(pubkey),
        ..MintInfo::default()
    };

    db.update_proofs(
        vec![test_proof_info(test_keyset_id(), 100, old_url.clone())],
        vec![],
    )
    .await
    .unwrap();
    db.add_mint(new_url.clone(), Some(mint_info)).await.unwrap();

    assert!(!db.get_mints().await.unwrap().contains_key(&old_url));

    db.update_mint_url(old_url.clone(), new_url.clone())
        .await
        .unwrap();

    let mints = db.get_mints().await.unwrap();
    assert_eq!(mints.len(), 1);
    assert!(mints.contains_key(&new_url));
    assert_eq!(
        db.get_balance(Some(new_url.clone()), None, None, None)
            .await
            .unwrap(),
        100
    );

    let stored = db.get_mint(new_url).await.unwrap().unwrap();
    assert_eq!(stored.name, Some("destination".to_string()));
    assert_eq!(stored.pubkey, Some(pubkey));
}

/// Test that a merge of two described mints keeps every field of both descriptions
pub async fn update_mint_url_merge_folds_mint_info<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let old_url = test_mint_url();
    let new_url = test_mint_url_2();
    let pubkey = crate::nuts::PublicKey::from_hex(
        "02836c831cfff541ba17fbca32dd0f6a54d06305893cbcb2af0d7143e66a609147",
    )
    .unwrap();

    db.add_mint(
        old_url.clone(),
        Some(MintInfo {
            name: Some("source".to_string()),
            description: Some("only the source knows this".to_string()),
            ..MintInfo::default()
        }),
    )
    .await
    .unwrap();
    db.add_mint(
        new_url.clone(),
        Some(MintInfo {
            name: Some("destination".to_string()),
            pubkey: Some(pubkey),
            ..MintInfo::default()
        }),
    )
    .await
    .unwrap();

    db.update_mint_url(old_url, new_url.clone()).await.unwrap();

    let stored = db.get_mint(new_url).await.unwrap().unwrap();
    assert_eq!(stored.name, Some("destination".to_string()));
    assert_eq!(stored.pubkey, Some(pubkey));
    assert_eq!(
        stored.description,
        Some("only the source knows this".to_string())
    );
}

// =============================================================================
// Keyset Management Tests
// =============================================================================

/// Test adding and retrieving keysets
pub async fn add_and_get_keysets<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let keyset_info = test_keyset_info(keyset_id, &mint_url);

    // Add mint first
    db.add_mint(mint_url.clone(), None).await.unwrap();
    db.add_mint_keysets(mint_url.clone(), vec![keyset_info.clone()])
        .await
        .unwrap();

    // Get keyset by ID
    let retrieved = db.get_keyset_by_id(&keyset_id).await.unwrap();
    assert!(retrieved.is_some());
    assert_eq!(retrieved.unwrap().id, keyset_id);

    // Get keysets for mint
    let keysets = db.get_mint_keysets(mint_url).await.unwrap();
    assert!(keysets.is_some());
    assert!(!keysets.unwrap().is_empty());
}

/// Test that adding a stored keyset again replaces its metadata
pub async fn add_keysets_replaces_stored_metadata<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let keyset_info = test_keyset_info(keyset_id, &mint_url);

    db.add_mint(mint_url.clone(), None).await.unwrap();
    db.add_mint_keysets(mint_url.clone(), vec![keyset_info])
        .await
        .unwrap();

    let updated = KeySetInfo {
        id: keyset_id,
        unit: CurrencyUnit::Msat,
        active: false,
        input_fee_ppk: 100,
        // Past 2038 (> i32::MAX) to verify 64-bit storage on all backends.
        final_expiry: Some(4_000_000_000),
    };
    db.add_mint_keysets(mint_url.clone(), vec![updated.clone()])
        .await
        .unwrap();

    let retrieved = db.get_keyset_by_id(&keyset_id).await.unwrap();
    assert_eq!(retrieved, Some(updated.clone()));

    let keysets = db.get_mint_keysets(mint_url).await.unwrap();
    assert_eq!(keysets, Some(vec![updated]));
}

/// Test getting keyset by ID in transaction
pub async fn get_keyset_by_id_in_transaction<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let keyset_info = test_keyset_info(keyset_id, &mint_url);

    // Add keyset
    db.add_mint(mint_url.clone(), None).await.unwrap();
    db.add_mint_keysets(mint_url.clone(), vec![keyset_info])
        .await
        .unwrap();

    // Get in transaction
    let retrieved = db.get_keyset_by_id(&keyset_id).await.unwrap();
    assert!(retrieved.is_some());
}

/// Test adding and retrieving keys
pub async fn add_and_get_keys<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    // Generate valid keys with matching keyset ID
    let (keys, keyset_id) = test_keys_with_id();
    let keyset = cashu::KeySet {
        id: keyset_id,
        unit: CurrencyUnit::Sat,
        active: None,
        keys: keys.clone(),
        input_fee_ppk: 0,
        final_expiry: None,
    };

    // Add keys
    db.add_keys(keyset).await.unwrap();

    // Get keys
    let retrieved = db.get_keys(&keyset_id).await.unwrap();
    assert!(retrieved.is_some());
    let retrieved_keys = retrieved.unwrap();
    assert_eq!(retrieved_keys.len(), keys.len());
}

/// Test getting keys in transaction
pub async fn get_keys_in_transaction<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    // Generate valid keys with matching keyset ID
    let (keys, keyset_id) = test_keys_with_id();
    let keyset = cashu::KeySet {
        id: keyset_id,
        unit: CurrencyUnit::Sat,
        active: None,
        keys: keys.clone(),
        input_fee_ppk: 0,
        final_expiry: None,
    };

    // Add keys
    db.add_keys(keyset).await.unwrap();

    // Get in transaction
    let retrieved = db.get_keys(&keyset_id).await.unwrap();
    assert!(retrieved.is_some());
    let retrieved_keys = retrieved.unwrap();
    assert_eq!(retrieved_keys.len(), keys.len());
}

/// Test removing keys
pub async fn remove_keys<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    // Generate valid keys with matching keyset ID
    let (keys, keyset_id) = test_keys_with_id();
    let keyset = cashu::KeySet {
        id: keyset_id,
        unit: CurrencyUnit::Sat,
        active: None,
        keys,
        input_fee_ppk: 0,
        final_expiry: None,
    };

    // Add keys
    db.add_keys(keyset).await.unwrap();

    // Verify keys were added
    let retrieved = db.get_keys(&keyset_id).await.unwrap();
    assert!(retrieved.is_some());

    // Remove keys
    db.remove_keys(&keyset_id).await.unwrap();

    let retrieved = db.get_keys(&keyset_id).await.unwrap();
    assert!(retrieved.is_none());
}

// =============================================================================
// Mint Quote Tests
// =============================================================================

/// Test adding and retrieving mint quotes
pub async fn add_and_get_mint_quote<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let quote = test_mint_quote(mint_url);

    // Add quote
    db.add_mint_quote(quote.clone()).await.unwrap();

    // Get quote
    let retrieved = db.get_mint_quote(&quote.id).await.unwrap();
    assert!(retrieved.is_some());
    assert_eq!(retrieved.unwrap().id, quote.id);

    // Get all quotes
    let quotes = db.get_mint_quotes().await.unwrap();
    assert!(!quotes.is_empty());
}

/// Unissued mint quotes include every quote that can be paid more than once
///
/// Bolt12, onchain (NUT-30) and custom methods can receive further payments
/// after a first mint, so they must stay in the list for the wallet to pick up
/// the new amount. A bolt11 quote stays in the list while part of what was paid
/// is still to issue, and is done once it has been issued in full.
pub async fn get_unissued_mint_quotes_includes_reusable_methods<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();

    let reusable_quote = |payment_method: cashu::PaymentMethod| {
        let mut quote = test_mint_quote(mint_url.clone());
        quote.payment_method = payment_method;
        quote.amount = None;
        quote.state = MintQuoteState::Paid;
        quote.amount_paid = Amount::from(15);
        quote.amount_issued = Amount::from(10);
        quote
    };

    let bolt12 = reusable_quote(cashu::PaymentMethod::Known(KnownMethod::Bolt12));
    let onchain = reusable_quote(cashu::PaymentMethod::Known(KnownMethod::Onchain));
    let custom = reusable_quote(cashu::PaymentMethod::Custom("paypal".to_string()));

    let mut unpaid_bolt11 = test_mint_quote(mint_url.clone());
    unpaid_bolt11.state = MintQuoteState::Unpaid;

    // Paid in full but only partly issued: the rest is still to mint
    let mut partially_issued_bolt11 = test_mint_quote(mint_url.clone());
    partially_issued_bolt11.state = MintQuoteState::Paid;
    partially_issued_bolt11.amount_paid = Amount::from(100);
    partially_issued_bolt11.amount_issued = Amount::from(40);

    let mut issued_bolt11 = test_mint_quote(mint_url);
    issued_bolt11.state = MintQuoteState::Issued;
    issued_bolt11.amount_paid = Amount::from(1000);
    issued_bolt11.amount_issued = Amount::from(1000);

    for quote in [
        &bolt12,
        &onchain,
        &custom,
        &unpaid_bolt11,
        &partially_issued_bolt11,
        &issued_bolt11,
    ] {
        db.add_mint_quote(quote.clone()).await.unwrap();
    }

    let unissued: Vec<String> = db
        .get_unissued_mint_quotes()
        .await
        .unwrap()
        .into_iter()
        .map(|quote| quote.id)
        .collect();

    for quote in [&bolt12, &onchain, &custom, &unpaid_bolt11] {
        assert!(
            unissued.contains(&quote.id),
            "{} quote should be unissued",
            quote.payment_method
        );
    }
    assert!(
        unissued.contains(&partially_issued_bolt11.id),
        "partially issued bolt11 quote should be unissued"
    );
    assert!(
        !unissued.contains(&issued_bolt11.id),
        "issued bolt11 quote should not be unissued"
    );
}

/// Test getting mint quote in transaction
pub async fn get_mint_quote_in_transaction<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let quote = test_mint_quote(mint_url);

    // Add quote
    db.add_mint_quote(quote.clone()).await.unwrap();

    // Get in transaction
    let retrieved = db.get_mint_quote(&quote.id).await.unwrap();
    assert!(retrieved.is_some());
}

/// Test removing mint quote
pub async fn remove_mint_quote<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let quote = test_mint_quote(mint_url);

    // Add quote
    db.add_mint_quote(quote.clone()).await.unwrap();

    // Remove quote
    db.remove_mint_quote(&quote.id).await.unwrap();

    let retrieved = db.get_mint_quote(&quote.id).await.unwrap();
    assert!(retrieved.is_none());
}

// =============================================================================
// Melt Quote Tests
// =============================================================================

/// Test adding and retrieving melt quotes
pub async fn add_and_get_melt_quote<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let quote = test_melt_quote();

    // Add quote
    db.add_melt_quote(quote.clone()).await.unwrap();

    // Get quote
    let retrieved = db.get_melt_quote(&quote.id).await.unwrap();
    assert!(retrieved.is_some());
    assert_eq!(retrieved.unwrap().id, quote.id);

    // Get all quotes
    let quotes = db.get_melt_quotes().await.unwrap();
    assert!(!quotes.is_empty());
}

/// Test getting melt quote in transaction
pub async fn get_melt_quote_in_transaction<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let quote = test_melt_quote();

    // Add quote
    db.add_melt_quote(quote.clone()).await.unwrap();

    // Get in transaction
    let retrieved = db.get_melt_quote(&quote.id).await.unwrap();
    assert!(retrieved.is_some());
}

/// Test removing melt quote
pub async fn remove_melt_quote<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let quote = test_melt_quote();

    // Add quote
    db.add_melt_quote(quote.clone()).await.unwrap();

    // Remove quote
    db.remove_melt_quote(&quote.id).await.unwrap();

    let retrieved = db.get_melt_quote(&quote.id).await.unwrap();
    assert!(retrieved.is_none());
}

/// Test mint quote optimistic locking
pub async fn add_mint_quote_optimistic_locking<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let quote = test_mint_quote(mint_url);

    // 1. Initial add (insert)
    db.add_mint_quote(quote.clone()).await.unwrap();

    let retrieved = db.get_mint_quote(&quote.id).await.unwrap().unwrap();
    assert_eq!(retrieved.version, 0);

    // 2. Update (version 0 -> 1)
    let mut quote_update_1 = quote.clone();
    quote_update_1.state = MintQuoteState::Issued; // Change something
    db.add_mint_quote(quote_update_1.clone()).await.unwrap();

    let retrieved = db.get_mint_quote(&quote.id).await.unwrap().unwrap();
    assert_eq!(retrieved.version, 1);
    assert_eq!(retrieved.state, MintQuoteState::Issued);

    // 3. Stale update (using version 0) - should fail
    // quote_update_1 still has version 0
    let mut stale_quote = quote_update_1.clone();
    stale_quote.amount = Some(Amount::from(999));

    let result = db.add_mint_quote(stale_quote).await;
    assert!(matches!(
        result,
        Err(crate::database::Error::ConcurrentUpdate)
    ));

    // Verify DB wasn't changed
    let retrieved = db.get_mint_quote(&quote.id).await.unwrap().unwrap();
    assert_eq!(retrieved.version, 1);
    assert_eq!(retrieved.state, MintQuoteState::Issued);
    assert_ne!(retrieved.amount, Some(Amount::from(999)));
}

/// Test melt quote optimistic locking
pub async fn add_melt_quote_optimistic_locking<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let quote = test_melt_quote();

    // 1. Initial add (insert)
    db.add_melt_quote(quote.clone()).await.unwrap();

    let retrieved = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
    assert_eq!(retrieved.version, 0);

    // 2. Update (version 0 -> 1)
    let mut quote_update_1 = quote.clone();
    quote_update_1.state = MeltQuoteState::Paid;
    db.add_melt_quote(quote_update_1.clone()).await.unwrap();

    let retrieved = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
    assert_eq!(retrieved.version, 1);
    assert_eq!(retrieved.state, MeltQuoteState::Paid);

    // 3. Stale update (using version 0) - should fail
    let mut stale_quote = quote_update_1.clone();
    stale_quote.amount = Amount::from(999);

    let result = db.add_melt_quote(stale_quote).await;
    assert!(matches!(
        result,
        Err(crate::database::Error::ConcurrentUpdate)
    ));

    // Verify DB wasn't changed
    let retrieved = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
    assert_eq!(retrieved.version, 1);
    assert_eq!(retrieved.state, MeltQuoteState::Paid);
    assert_ne!(retrieved.amount, Amount::from(999));
}

/// Test that updating a melt quote without a payment proof keeps the stored one
pub async fn add_melt_quote_keeps_payment_proof<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mut quote = test_melt_quote();
    quote.state = MeltQuoteState::Paid;
    quote.payment_proof = Some("preimage".to_string());
    db.add_melt_quote(quote.clone()).await.unwrap();

    // A later status update that does not carry the payment proof
    let mut update = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
    update.payment_proof = None;
    db.add_melt_quote(update).await.unwrap();

    let retrieved = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
    assert_eq!(retrieved.payment_proof, Some("preimage".to_string()));
    assert_eq!(retrieved.state, MeltQuoteState::Paid);
    assert_eq!(retrieved.version, 1);

    // A new payment proof still replaces the stored one
    let mut update = retrieved;
    update.payment_proof = Some("other".to_string());
    db.add_melt_quote(update).await.unwrap();

    let retrieved = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
    assert_eq!(retrieved.payment_proof, Some("other".to_string()));
}

// =============================================================================
// Proof Management Tests
// =============================================================================

/// Test adding and retrieving proofs
pub async fn add_and_get_proofs<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let mut proof_info = test_proof_info(keyset_id, 100, mint_url.clone());
    proof_info.derivation_index = Some(42);

    // Add proof
    db.update_proofs(vec![proof_info.clone()], vec![])
        .await
        .unwrap();

    // Get proofs
    let proofs = db.get_proofs(None, None, None, None).await.unwrap();
    assert!(!proofs.is_empty());

    // Get proofs by mint URL
    let proofs = db
        .get_proofs(Some(mint_url.clone()), None, None, None)
        .await
        .unwrap();
    assert!(!proofs.is_empty());

    // Get proofs by Y
    let ys = vec![proof_info.y];
    let proofs = db.get_proofs_by_ys(ys).await.unwrap();
    assert!(!proofs.is_empty());
    assert_eq!(proofs[0].derivation_index, Some(42));

    // Upserting legacy or reconstructed proof metadata must not erase the
    // immutable derivation index.
    let mut proof_without_index = proof_info.clone();
    proof_without_index.derivation_index = None;
    db.update_proofs(vec![proof_without_index], vec![])
        .await
        .unwrap();
    let proofs = db.get_proofs_by_ys(vec![proof_info.y]).await.unwrap();
    assert_eq!(proofs[0].derivation_index, Some(42));
}

/// Test getting proofs in transaction
pub async fn get_proofs_in_transaction<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());

    // Add proof
    db.update_proofs(vec![proof_info.clone()], vec![])
        .await
        .unwrap();

    // Get proofs in transaction
    let proofs = db.get_proofs(None, None, None, None).await.unwrap();
    assert!(!proofs.is_empty());
}

/// Test updating proofs (add and remove)
pub async fn update_proofs<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info_1 = test_proof_info(keyset_id, 100, mint_url.clone());
    let proof_info_2 = test_proof_info(keyset_id, 200, mint_url.clone());

    // Add first proof
    db.update_proofs(vec![proof_info_1.clone()], vec![])
        .await
        .unwrap();

    // Add second, remove first
    db.update_proofs(vec![proof_info_2.clone()], vec![proof_info_1.y])
        .await
        .unwrap();

    // Verify
    let proofs = db.get_proofs(None, None, None, None).await.unwrap();
    assert_eq!(proofs.len(), 1);
    assert_eq!(proofs[0].y, proof_info_2.y);
}

/// Test updating proofs state
pub async fn update_proofs_state<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());

    // Add proof
    db.update_proofs(vec![proof_info.clone()], vec![])
        .await
        .unwrap();

    // Update state
    db.update_proofs_state(vec![proof_info.y], State::Pending)
        .await
        .unwrap();

    // Verify
    let proofs = db
        .get_proofs(None, None, Some(vec![State::Pending]), None)
        .await
        .unwrap();
    assert!(!proofs.is_empty());
}

/// Test filtering proofs by unit
pub async fn filter_proofs_by_unit<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());

    // Add proof
    db.update_proofs(vec![proof_info.clone()], vec![])
        .await
        .unwrap();

    // Filter by unit
    let proofs = db
        .get_proofs(None, Some(CurrencyUnit::Sat), None, None)
        .await
        .unwrap();
    assert!(!proofs.is_empty());

    // Filter by different unit
    let proofs = db
        .get_proofs(None, Some(CurrencyUnit::Msat), None, None)
        .await
        .unwrap();
    assert!(proofs.is_empty());
}

/// Test filtering proofs by state
pub async fn filter_proofs_by_state<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());

    // Add proof
    db.update_proofs(vec![proof_info.clone()], vec![])
        .await
        .unwrap();

    // Filter by state
    let proofs = db
        .get_proofs(None, None, Some(vec![State::Unspent]), None)
        .await
        .unwrap();
    assert!(!proofs.is_empty());

    // Filter by different state
    let proofs = db
        .get_proofs(None, None, Some(vec![State::Spent]), None)
        .await
        .unwrap();
    assert!(proofs.is_empty());
}

/// Test upserting a batch larger than SQLWalletDatabase's multi-row insert batch size
pub async fn update_proofs_large_batch<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let p2pk = SpendingConditions::new_p2pk(SecretKey::generate().public_key(), None);
    let op_created = uuid::Uuid::new_v4();
    let op_used = uuid::Uuid::new_v4();

    // 130 proofs crosses 3 SQL insert batches (58 + 58 + 14), including a partial final batch.
    let mut proofs = Vec::with_capacity(130);
    for idx in 0..130_u32 {
        let mut proof_info = test_proof_info(keyset_id, u64::from(idx) + 1, mint_url.clone());
        proof_info.state = match idx % 3 {
            0 => State::Unspent,
            1 => State::Pending,
            _ => State::Spent,
        };
        if idx % 2 == 0 {
            proof_info.derivation_index = Some(idx);
        }
        if idx % 5 == 0 {
            proof_info.spending_condition = Some(p2pk.clone());
            proof_info.proof.witness = Some(Witness::P2PKWitness(P2PKWitness {
                signatures: vec![format!("sig-{idx}")],
            }));
            proof_info.proof.p2pk_e = Some(SecretKey::generate().public_key());
        }
        if idx % 7 == 0 {
            proof_info.proof.dleq = Some(ProofDleq::new(
                SecretKey::generate(),
                SecretKey::generate(),
                SecretKey::generate(),
            ));
            proof_info.created_by_operation = Some(op_created);
            proof_info.used_by_operation = Some(op_used);
        }
        proofs.push(proof_info);
    }

    db.update_proofs(proofs.clone(), vec![]).await.unwrap();

    let stored = db.get_proofs(None, None, None, None).await.unwrap();
    assert_eq!(stored.len(), proofs.len());

    let stored_by_y: HashMap<_, _> = stored.into_iter().map(|p| (p.y, p)).collect();
    for expected in &proofs {
        let actual = stored_by_y
            .get(&expected.y)
            .expect("all proofs in large batch should be stored");
        assert_eq!(actual.proof.amount, expected.proof.amount);
        assert_eq!(actual.state, expected.state);
        assert_eq!(actual.derivation_index, expected.derivation_index);
        assert_eq!(actual.spending_condition, expected.spending_condition);
        assert_eq!(actual.proof.witness, expected.proof.witness);
        assert_eq!(actual.proof.p2pk_e, expected.proof.p2pk_e);
        assert_eq!(actual.proof.dleq.is_some(), expected.proof.dleq.is_some());
        assert_eq!(actual.created_by_operation, expected.created_by_operation);
        assert_eq!(actual.used_by_operation, expected.used_by_operation);
    }

    // Update a slice spanning across batch boundaries and remove another disjoint slice.
    let mut updated: Vec<ProofInfo> = proofs[50..70].to_vec();
    for proof in &mut updated {
        proof.state = State::Spent;
        proof.derivation_index = None;
    }
    let removed_ys: Vec<_> = proofs[0..10].iter().map(|p| p.y).collect();

    db.update_proofs(updated, removed_ys).await.unwrap();

    let remaining = db.get_proofs(None, None, None, None).await.unwrap();
    assert_eq!(remaining.len(), 120);
    let remaining_by_y: HashMap<_, _> = remaining.into_iter().map(|p| (p.y, p)).collect();
    for removed in &proofs[0..10] {
        assert!(!remaining_by_y.contains_key(&removed.y));
    }
    for original in &proofs[50..70] {
        let after = remaining_by_y
            .get(&original.y)
            .expect("updated proof should remain stored");
        assert_eq!(after.state, State::Spent);
        // Upserting `None` must preserve any previously stored `derivation_index`.
        assert_eq!(after.derivation_index, original.derivation_index);
    }
}

/// Test duplicate `y` entries within a single `update_proofs` call, including
/// `derivation_index` preservation and duplicates spanning across insert batches.
pub async fn update_proofs_duplicate_y<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();

    // Case 1: New row with `[Some(5), None]` keeps last state and carries index 5.
    let mut dup1_first = test_proof_info(keyset_id, 10, mint_url.clone());
    dup1_first.state = State::Unspent;
    dup1_first.derivation_index = Some(5);
    let mut dup1_last = dup1_first.clone();
    dup1_last.state = State::Pending;
    dup1_last.derivation_index = None;

    // Case 2: New row with `[Some(1), Some(9), None]` keeps last state and carries index 9.
    let mut dup2_first = test_proof_info(keyset_id, 20, mint_url.clone());
    dup2_first.state = State::Unspent;
    dup2_first.derivation_index = Some(1);
    let mut dup2_mid = dup2_first.clone();
    dup2_mid.state = State::Reserved;
    dup2_mid.derivation_index = Some(9);
    let mut dup2_last = dup2_first.clone();
    dup2_last.state = State::Spent;
    dup2_last.derivation_index = None;

    // Case 3: Existing row with `Some(7)` updated by `[None, None]` preserves index 7.
    let mut existing = test_proof_info(keyset_id, 30, mint_url.clone());
    existing.state = State::Unspent;
    existing.derivation_index = Some(7);
    db.update_proofs(vec![existing.clone()], vec![])
        .await
        .unwrap();
    let mut existing_upd1 = existing.clone();
    existing_upd1.state = State::Pending;
    existing_upd1.derivation_index = None;
    let mut existing_upd2 = existing.clone();
    existing_upd2.state = State::Spent;
    existing_upd2.derivation_index = None;

    // Case 4: Duplicate spanning past `INSERT_BATCH_SIZE` (58).
    let mut cross_first = test_proof_info(keyset_id, 40, mint_url.clone());
    cross_first.state = State::Unspent;
    cross_first.derivation_index = Some(42);
    let mut cross_last = cross_first.clone();
    cross_last.state = State::PendingSpent;
    cross_last.derivation_index = None;

    let mut batch = vec![
        cross_first.clone(),
        dup1_first.clone(),
        dup1_last.clone(),
        dup2_first.clone(),
        dup2_mid,
        dup2_last.clone(),
        existing_upd1,
        existing_upd2,
    ];
    for idx in 0..65 {
        batch.push(test_proof_info(keyset_id, idx + 100, mint_url.clone()));
    }
    batch.push(cross_last.clone());

    db.update_proofs(batch, vec![]).await.unwrap();

    let fetched = db
        .get_proofs_by_ys(vec![dup1_first.y, dup2_first.y, existing.y, cross_first.y])
        .await
        .unwrap();
    assert_eq!(fetched.len(), 4);
    let by_y: HashMap<_, _> = fetched.into_iter().map(|p| (p.y, p)).collect();

    assert_eq!(by_y[&dup1_first.y].state, State::Pending);
    assert_eq!(by_y[&dup1_first.y].derivation_index, Some(5));

    assert_eq!(by_y[&dup2_first.y].state, State::Spent);
    assert_eq!(by_y[&dup2_first.y].derivation_index, Some(9));

    assert_eq!(by_y[&existing.y].state, State::Spent);
    assert_eq!(by_y[&existing.y].derivation_index, Some(7));

    assert_eq!(by_y[&cross_first.y].state, State::PendingSpent);
    assert_eq!(by_y[&cross_first.y].derivation_index, Some(42));
}

/// Test combined proof filters across `mint_url`, `unit`, `state`, and `spending_conditions`.
pub async fn filter_proofs_combined<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint1 = test_mint_url();
    let mint2 = test_mint_url_2();
    let keyset_id = test_keyset_id();
    let cond1 = SpendingConditions::new_p2pk(SecretKey::generate().public_key(), None);
    let cond2 = SpendingConditions::new_p2pk(SecretKey::generate().public_key(), None);

    let make =
        |mint: &MintUrl, unit: CurrencyUnit, state: State, cond: Option<SpendingConditions>| {
            let mut p =
                ProofInfo::new(test_proof(keyset_id, 10), mint.clone(), state, unit).unwrap();
            p.spending_condition = cond;
            p
        };

    let p_m1_sat_unspent_none = make(&mint1, CurrencyUnit::Sat, State::Unspent, None);
    let p_m1_sat_unspent_c1 = make(
        &mint1,
        CurrencyUnit::Sat,
        State::Unspent,
        Some(cond1.clone()),
    );
    let p_m1_sat_pending_c2 = make(
        &mint1,
        CurrencyUnit::Sat,
        State::Pending,
        Some(cond2.clone()),
    );
    let p_m1_sat_spent_none = make(&mint1, CurrencyUnit::Sat, State::Spent, None);
    let p_m1_msat_unspent_none = make(&mint1, CurrencyUnit::Msat, State::Unspent, None);
    let p_m2_sat_unspent_c1 = make(
        &mint2,
        CurrencyUnit::Sat,
        State::Unspent,
        Some(cond1.clone()),
    );

    db.update_proofs(
        vec![
            p_m1_sat_unspent_none.clone(),
            p_m1_sat_unspent_c1.clone(),
            p_m1_sat_pending_c2.clone(),
            p_m1_sat_spent_none.clone(),
            p_m1_msat_unspent_none.clone(),
            p_m2_sat_unspent_c1.clone(),
        ],
        vec![],
    )
    .await
    .unwrap();

    // mint1 + Sat + [Unspent, Pending] + None (any spending condition) -> 3 proofs
    let res = db
        .get_proofs(
            Some(mint1.clone()),
            Some(CurrencyUnit::Sat),
            Some(vec![State::Unspent, State::Pending]),
            None,
        )
        .await
        .unwrap();
    let ys: Vec<_> = res.iter().map(|p| p.y).collect();
    assert_eq!(ys.len(), 3);
    assert!(ys.contains(&p_m1_sat_unspent_none.y));
    assert!(ys.contains(&p_m1_sat_unspent_c1.y));
    assert!(ys.contains(&p_m1_sat_pending_c2.y));

    // mint1 + Sat + [Unspent] + Some(vec![]) (unconditioned only) -> 1 proof
    let res = db
        .get_proofs(
            Some(mint1.clone()),
            Some(CurrencyUnit::Sat),
            Some(vec![State::Unspent]),
            Some(vec![]),
        )
        .await
        .unwrap();
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].y, p_m1_sat_unspent_none.y);

    // mint1 + Sat + [Unspent] + Some(vec![cond1]) -> 1 proof
    let res = db
        .get_proofs(
            Some(mint1.clone()),
            Some(CurrencyUnit::Sat),
            Some(vec![State::Unspent]),
            Some(vec![cond1.clone()]),
        )
        .await
        .unwrap();
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].y, p_m1_sat_unspent_c1.y);

    // All mints + Sat + [Unspent, Pending] + Some(vec![cond1, cond2]) -> 3 conditioned proofs
    let res = db
        .get_proofs(
            None,
            Some(CurrencyUnit::Sat),
            Some(vec![State::Unspent, State::Pending]),
            Some(vec![cond1.clone(), cond2.clone()]),
        )
        .await
        .unwrap();
    let ys: Vec<_> = res.iter().map(|p| p.y).collect();
    assert_eq!(ys.len(), 3);
    assert!(ys.contains(&p_m1_sat_unspent_c1.y));
    assert!(ys.contains(&p_m1_sat_pending_c2.y));
    assert!(ys.contains(&p_m2_sat_unspent_c1.y));

    // mint1 + Msat + [Unspent] + Some(vec![]) -> 1 proof
    let res = db
        .get_proofs(
            Some(mint1.clone()),
            Some(CurrencyUnit::Msat),
            Some(vec![State::Unspent]),
            Some(vec![]),
        )
        .await
        .unwrap();
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].y, p_m1_msat_unspent_none.y);

    // Non-matching combination
    let res = db
        .get_proofs(
            Some(mint2),
            Some(CurrencyUnit::Msat),
            Some(vec![State::Unspent]),
            Some(vec![cond2]),
        )
        .await
        .unwrap();
    assert!(res.is_empty());
}

/// Test that `get_proofs` returns an empty result when `state` is `Some(vec![])`.
pub async fn filter_proofs_empty_state<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());

    db.update_proofs(vec![proof_info], vec![]).await.unwrap();

    let empty = db.get_proofs(None, None, Some(vec![]), None).await.unwrap();
    assert!(empty.is_empty());

    let empty_combined = db
        .get_proofs(
            Some(mint_url),
            Some(CurrencyUnit::Sat),
            Some(vec![]),
            Some(vec![]),
        )
        .await
        .unwrap();
    assert!(empty_combined.is_empty());
}

// =============================================================================
// Balance Tests
// =============================================================================

/// Test getting balance
pub async fn get_balance<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info_1 = test_proof_info(keyset_id, 100, mint_url.clone());
    let proof_info_2 = test_proof_info(keyset_id, 200, mint_url.clone());

    // Add proofs
    db.update_proofs(vec![proof_info_1, proof_info_2], vec![])
        .await
        .unwrap();

    // Get total balance
    let balance = db.get_balance(None, None, None, None).await.unwrap();
    assert_eq!(balance, 300);

    // Get balance by mint
    let balance = db
        .get_balance(Some(mint_url), None, None, None)
        .await
        .unwrap();
    assert_eq!(balance, 300);
}

/// Test getting balance by state
pub async fn get_balance_by_state<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());

    // Add proof
    db.update_proofs(vec![proof_info.clone()], vec![])
        .await
        .unwrap();

    // Get balance by state
    let balance = db
        .get_balance(None, None, Some(vec![State::Unspent]), None)
        .await
        .unwrap();
    assert_eq!(balance, 100);

    // Get balance by different state
    let balance = db
        .get_balance(None, None, Some(vec![State::Spent]), None)
        .await
        .unwrap();
    assert_eq!(balance, 0);
}

/// Test filtering balance aggregation by included or excluded keyset IDs
pub async fn get_balance_with_keyset_filter<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    use crate::database::BalanceKeysetFilter;

    let mint_url = test_mint_url();
    let kept = test_keyset_id();
    let excluded = test_keyset_id_2();

    db.update_proofs(
        vec![
            test_proof_info(kept, 100, mint_url.clone()),
            test_proof_info(excluded, 200, mint_url.clone()),
        ],
        vec![],
    )
    .await
    .unwrap();

    // Exclude one keyset
    let balance = db
        .get_balance(
            None,
            None,
            None,
            Some(BalanceKeysetFilter::Exclude(vec![excluded])),
        )
        .await
        .unwrap();
    assert_eq!(balance, 100);

    // Exclude all keysets
    let balance = db
        .get_balance(
            None,
            None,
            None,
            Some(BalanceKeysetFilter::Exclude(vec![kept, excluded])),
        )
        .await
        .unwrap();
    assert_eq!(balance, 0);

    // Empty exclude list leaves everything included
    let balance = db
        .get_balance(None, None, None, Some(BalanceKeysetFilter::Exclude(vec![])))
        .await
        .unwrap();
    assert_eq!(balance, 300);

    // Include one keyset (with duplicate ID to ensure no double counting)
    let balance = db
        .get_balance(
            None,
            None,
            None,
            Some(BalanceKeysetFilter::Include(vec![excluded, excluded])),
        )
        .await
        .unwrap();
    assert_eq!(balance, 200);

    // Empty include list matches nothing
    let balance = db
        .get_balance(None, None, None, Some(BalanceKeysetFilter::Include(vec![])))
        .await
        .unwrap();
    assert_eq!(balance, 0);

    // Combined with state filter
    let balance = db
        .get_balance(
            None,
            None,
            Some(vec![State::Unspent]),
            Some(BalanceKeysetFilter::Exclude(vec![excluded])),
        )
        .await
        .unwrap();
    assert_eq!(balance, 100);

    // A filter above SQLite's bind-parameter limit still composes with other filters.
    let mut many_ids: Vec<Id> = (0..1200u32)
        .map(|i| Id::from_str(&format!("00ffffffffff{i:04x}")).unwrap())
        .collect();
    many_ids.extend([excluded, excluded]);

    let balance = db
        .get_balance(
            Some(mint_url.clone()),
            Some(CurrencyUnit::Sat),
            Some(vec![State::Unspent]),
            Some(BalanceKeysetFilter::Include(many_ids.clone())),
        )
        .await
        .unwrap();
    assert_eq!(balance, 200);

    let balance = db
        .get_balance(
            Some(mint_url),
            Some(CurrencyUnit::Sat),
            Some(vec![State::Unspent]),
            Some(BalanceKeysetFilter::Exclude(many_ids)),
        )
        .await
        .unwrap();
    assert_eq!(balance, 100);
}

// =============================================================================
// Keyset Counter Tests
// =============================================================================

/// Test incrementing keyset counter
pub async fn increment_keyset_counter<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let keyset_id = test_keyset_id();

    // Increment counter
    let counter1 = db.increment_keyset_counter(&keyset_id, 5).await.unwrap();

    assert_eq!(counter1, 5);

    // Increment again
    let counter2 = db.increment_keyset_counter(&keyset_id, 10).await.unwrap();

    assert_eq!(counter2, 15);
}

/// Test keyset counter isolation between keysets
pub async fn keyset_counter_isolation<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let keyset_id_1 = test_keyset_id();
    let keyset_id_2 = test_keyset_id_2();

    // Increment first keyset
    db.increment_keyset_counter(&keyset_id_1, 5).await.unwrap();

    // Increment second keyset
    let counter2 = db.increment_keyset_counter(&keyset_id_2, 10).await.unwrap();

    // Second keyset should start from 0
    assert_eq!(counter2, 10);

    // First keyset should still be at 5
    let counter1 = db.increment_keyset_counter(&keyset_id_1, 0).await.unwrap();

    assert_eq!(counter1, 5);
}

/// Test reading keyset counter with zero increment on missing and existing keysets.
pub async fn increment_keyset_counter_zero<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let keyset_id = test_keyset_id();

    assert_eq!(db.increment_keyset_counter(&keyset_id, 0).await.unwrap(), 0);
    assert_eq!(db.increment_keyset_counter(&keyset_id, 4).await.unwrap(), 4);
    assert_eq!(db.increment_keyset_counter(&keyset_id, 0).await.unwrap(), 4);
}

/// Test that advancing a keyset counter is monotonic, isolated, and atomic.
pub async fn advance_keyset_counter_is_monotonic_and_atomic<DB>(db: DB)
where
    DB: Database<crate::database::Error> + Sync,
{
    let keyset_id_1 = test_keyset_id();
    let keyset_id_2 = test_keyset_id_2();

    assert_eq!(db.advance_keyset_counter(&keyset_id_1, 5).await.unwrap(), 5);
    assert_eq!(db.advance_keyset_counter(&keyset_id_1, 3).await.unwrap(), 5);
    assert_eq!(db.advance_keyset_counter(&keyset_id_1, 5).await.unwrap(), 5);
    assert_eq!(
        db.advance_keyset_counter(&keyset_id_1, 20).await.unwrap(),
        20
    );

    // Concurrent advances to the same floor must not over-increment.
    let (a, b, c, d, e, f, g, h) = tokio::join!(
        db.advance_keyset_counter(&keyset_id_1, 50),
        db.advance_keyset_counter(&keyset_id_1, 50),
        db.advance_keyset_counter(&keyset_id_1, 50),
        db.advance_keyset_counter(&keyset_id_1, 50),
        db.advance_keyset_counter(&keyset_id_1, 50),
        db.advance_keyset_counter(&keyset_id_1, 50),
        db.advance_keyset_counter(&keyset_id_1, 50),
        db.advance_keyset_counter(&keyset_id_1, 50),
    );
    for value in [a, b, c, d, e, f, g, h] {
        assert_eq!(value.unwrap(), 50);
    }
    assert_eq!(
        db.increment_keyset_counter(&keyset_id_1, 0).await.unwrap(),
        50
    );

    // Other keysets stay independent, and full u32 values are accepted.
    assert_eq!(
        db.increment_keyset_counter(&keyset_id_2, 0).await.unwrap(),
        0
    );
    assert_eq!(
        db.advance_keyset_counter(&keyset_id_2, u32::MAX)
            .await
            .unwrap(),
        u32::MAX
    );
    assert_eq!(
        db.advance_keyset_counter(&keyset_id_2, 10).await.unwrap(),
        u32::MAX
    );
}

/// Test incrementing a derivation counter.
pub async fn increment_derivation_counter<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let counter1 = db.increment_derivation_counter("test", 1).await.unwrap();
    assert_eq!(counter1, 1);

    let counter2 = db.increment_derivation_counter("test", 4).await.unwrap();
    assert_eq!(counter2, 5);
}

/// Test that derivation namespaces and NUT-13 keyset counters are independent.
pub async fn derivation_counters_are_independent<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let keyset_id = test_keyset_id();

    db.increment_keyset_counter(&keyset_id, 7).await.unwrap();
    db.increment_derivation_counter("first", 3).await.unwrap();
    db.increment_derivation_counter("second", 5).await.unwrap();

    assert_eq!(db.increment_keyset_counter(&keyset_id, 0).await.unwrap(), 7);
    assert_eq!(
        db.increment_derivation_counter("first", 0).await.unwrap(),
        3
    );
    assert_eq!(
        db.increment_derivation_counter("second", 0).await.unwrap(),
        5
    );
}

/// Test that concurrent derivation counter reservations return unique indexes.
pub async fn derivation_counter_is_atomic<DB>(db: DB)
where
    DB: Database<crate::database::Error> + Sync,
{
    let (a, b, c, d, e, f, g, h) = tokio::join!(
        db.increment_derivation_counter("test", 1),
        db.increment_derivation_counter("test", 1),
        db.increment_derivation_counter("test", 1),
        db.increment_derivation_counter("test", 1),
        db.increment_derivation_counter("test", 1),
        db.increment_derivation_counter("test", 1),
        db.increment_derivation_counter("test", 1),
        db.increment_derivation_counter("test", 1),
    );
    let mut counters = vec![
        a.unwrap(),
        b.unwrap(),
        c.unwrap(),
        d.unwrap(),
        e.unwrap(),
        f.unwrap(),
        g.unwrap(),
        h.unwrap(),
    ];
    counters.sort_unstable();

    assert_eq!(counters, (1..=8).collect::<Vec<_>>());
}

/// Catch-up and reservation are a single atomic operation, without skipped indexes.
pub async fn reserve_derivation_index_is_atomic<DB>(db: DB)
where
    DB: Database<crate::database::Error> + Sync,
{
    let (a, b, c, d, e, f, g, h) = tokio::join!(
        db.reserve_derivation_index("p2pk", 6),
        db.reserve_derivation_index("p2pk", 6),
        db.reserve_derivation_index("p2pk", 6),
        db.reserve_derivation_index("p2pk", 6),
        db.reserve_derivation_index("p2pk", 6),
        db.reserve_derivation_index("p2pk", 6),
        db.reserve_derivation_index("p2pk", 6),
        db.reserve_derivation_index("p2pk", 6),
    );
    let mut indexes = [a, b, c, d, e, f, g, h].map(Result::unwrap);
    indexes.sort_unstable();
    assert_eq!(indexes, [6, 7, 8, 9, 10, 11, 12, 13]);
    assert_eq!(db.reserve_derivation_index("p2pk", 6).await.unwrap(), 14);
    assert_eq!(db.reserve_derivation_index("p2pk", 30).await.unwrap(), 30);
    assert_eq!(db.reserve_derivation_index("p2pk", 0).await.unwrap(), 31);
    assert_eq!(db.reserve_derivation_index("other", 0).await.unwrap(), 0);
}

/// Exhaustion must fail without advancing or wrapping the persisted counter.
pub async fn derivation_reservation_exhaustion_preserves_counter<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    use crate::database::Error;
    assert!(matches!(
        db.reserve_derivation_index("test", u32::MAX).await,
        Err(Error::AmountOverflow)
    ));
    assert_eq!(db.increment_derivation_counter("test", 0).await.unwrap(), 0);
    assert_eq!(
        db.reserve_derivation_index("test", u32::MAX - 1)
            .await
            .unwrap(),
        u32::MAX - 1
    );
    assert!(matches!(
        db.reserve_derivation_index("test", 0).await,
        Err(Error::AmountOverflow)
    ));
    assert_eq!(
        db.increment_derivation_counter("test", 0).await.unwrap(),
        u32::MAX
    );
}

// =============================================================================
// Transaction Tests
// =============================================================================

/// Test adding and retrieving transactions
pub async fn add_and_get_transaction<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let transaction = test_transaction(mint_url.clone(), TransactionDirection::Incoming);
    let tx_id = transaction.id();

    // Add transaction
    db.add_transaction(transaction.clone()).await.unwrap();

    // Get transaction
    let retrieved = db.get_transaction(tx_id).await.unwrap();
    assert!(retrieved.is_some());
    assert_eq!(retrieved.unwrap().id(), tx_id);
}

/// Preserve duplicates and ordering in transaction history.
pub async fn transaction_proof_identifiers<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let secp = SecretKey::generate().public_key();
    let second = SecretKey::generate().public_key();
    // Cross multiple SQL insert batches, including a partial final batch.
    let many = (0..601)
        .map(|index| if index % 2 == 0 { second } else { secp })
        .collect();
    let cases = [
        vec![],
        vec![secp],
        vec![second],
        vec![second, secp, second],
        many,
    ];
    let mut expected = Vec::new();
    for ys in cases {
        let mut transaction = test_transaction(test_mint_url(), TransactionDirection::Incoming);
        transaction.saga_id = Some(uuid::Uuid::new_v4());
        transaction.ys = ys;
        db.add_transaction(transaction.clone()).await.unwrap();
        let stored = db.get_transaction(transaction.id()).await.unwrap().unwrap();
        assert_eq!(stored.ys, transaction.ys);
        expected.push(transaction);
    }
    let listed = db.list_transactions(None, None, None).await.unwrap();
    assert_eq!(listed.len(), expected.len());
    for transaction in &expected {
        assert_eq!(
            listed
                .iter()
                .find(|stored| stored.id() == transaction.id())
                .unwrap()
                .ys,
            transaction.ys
        );
    }

    let mut updated = expected.pop().unwrap();
    let id = updated.id();
    updated.ys = vec![secp, second];
    db.add_transaction(updated.clone()).await.unwrap();
    assert_eq!(
        db.get_transaction(id).await.unwrap().unwrap().ys,
        updated.ys
    );
    updated.ys.clear();
    db.add_transaction(updated).await.unwrap();
    assert!(db.get_transaction(id).await.unwrap().unwrap().ys.is_empty());
    db.remove_transaction(id).await.unwrap();
    assert!(db.get_transaction(id).await.unwrap().is_none());
    assert_eq!(
        db.list_transactions(None, None, None).await.unwrap().len(),
        expected.len()
    );
}

/// Test updating a transaction's status through the idempotent add operation.
pub async fn update_transaction_status<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mut transaction = test_transaction(test_mint_url(), TransactionDirection::Outgoing);
    transaction.status = TransactionStatus::Pending;
    let tx_id = transaction.id();

    db.add_transaction(transaction.clone()).await.unwrap();
    transaction.status = TransactionStatus::Completed;
    db.add_transaction(transaction).await.unwrap();

    let retrieved = db
        .get_transaction(tx_id)
        .await
        .unwrap()
        .expect("transaction exists");
    assert_eq!(retrieved.status, TransactionStatus::Completed);
}

/// Test that separate saga operations using the same proofs remain distinct.
pub async fn same_proofs_in_different_sagas<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mut outgoing = test_transaction(test_mint_url(), TransactionDirection::Outgoing);
    outgoing.saga_id = Some(uuid::Uuid::new_v4());
    outgoing.status = TransactionStatus::Pending;

    let mut incoming = outgoing.clone();
    incoming.direction = TransactionDirection::Incoming;
    incoming.saga_id = Some(uuid::Uuid::new_v4());
    incoming.status = TransactionStatus::Completed;

    let outgoing_id = outgoing.id();
    let incoming_id = incoming.id();
    assert_ne!(outgoing_id, incoming_id);

    db.add_transaction(outgoing).await.unwrap();
    db.add_transaction(incoming).await.unwrap();

    let outgoing = db
        .get_transaction(outgoing_id)
        .await
        .unwrap()
        .expect("outgoing transaction exists");
    let incoming = db
        .get_transaction(incoming_id)
        .await
        .unwrap()
        .expect("incoming transaction exists");

    assert_eq!(outgoing.direction, TransactionDirection::Outgoing);
    assert_eq!(outgoing.status, TransactionStatus::Pending);
    assert_eq!(incoming.direction, TransactionDirection::Incoming);
    assert_eq!(incoming.status, TransactionStatus::Completed);
}

/// Test listing transactions
pub async fn list_transactions<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let tx_incoming = test_transaction(mint_url.clone(), TransactionDirection::Incoming);
    let tx_outgoing = test_transaction(mint_url.clone(), TransactionDirection::Outgoing);

    // Add transactions
    db.add_transaction(tx_incoming).await.unwrap();
    db.add_transaction(tx_outgoing).await.unwrap();

    // List all
    let transactions = db.list_transactions(None, None, None).await.unwrap();
    assert_eq!(transactions.len(), 2);

    // List by direction
    let incoming = db
        .list_transactions(None, Some(TransactionDirection::Incoming), None)
        .await
        .unwrap();
    assert_eq!(incoming.len(), 1);

    let outgoing = db
        .list_transactions(None, Some(TransactionDirection::Outgoing), None)
        .await
        .unwrap();
    assert_eq!(outgoing.len(), 1);
}

/// Test filtering transactions by mint
pub async fn filter_transactions_by_mint<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url_1 = test_mint_url();
    let mint_url_2 = test_mint_url_2();
    let tx_1 = test_transaction(mint_url_1.clone(), TransactionDirection::Incoming);
    let tx_2 = test_transaction(mint_url_2.clone(), TransactionDirection::Incoming);

    // Add transactions
    db.add_transaction(tx_1).await.unwrap();
    db.add_transaction(tx_2).await.unwrap();

    // Filter by mint
    let transactions = db
        .list_transactions(Some(mint_url_1), None, None)
        .await
        .unwrap();
    assert_eq!(transactions.len(), 1);
}

/// Test filtering transactions across `mint_url`, `direction`, and `unit` combinations.
pub async fn filter_transactions_combined<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint1 = test_mint_url();
    let mint2 = test_mint_url_2();

    let make = |mint: &MintUrl, direction: TransactionDirection, unit: CurrencyUnit| {
        let mut tx = test_transaction(mint.clone(), direction);
        tx.unit = unit;
        tx.ys = vec![
            SecretKey::generate().public_key(),
            SecretKey::generate().public_key(),
        ];
        tx
    };

    let tx_m1_in_sat = make(&mint1, TransactionDirection::Incoming, CurrencyUnit::Sat);
    let tx_m1_out_sat = make(&mint1, TransactionDirection::Outgoing, CurrencyUnit::Sat);
    let tx_m1_in_msat = make(&mint1, TransactionDirection::Incoming, CurrencyUnit::Msat);
    let tx_m2_out_msat = make(&mint2, TransactionDirection::Outgoing, CurrencyUnit::Msat);

    for tx in [
        &tx_m1_in_sat,
        &tx_m1_out_sat,
        &tx_m1_in_msat,
        &tx_m2_out_msat,
    ] {
        db.add_transaction(tx.clone()).await.unwrap();
    }

    // Filter by unit alone
    let msat = db
        .list_transactions(None, None, Some(CurrencyUnit::Msat))
        .await
        .unwrap();
    let msat_ids: Vec<_> = msat.iter().map(Transaction::id).collect();
    assert_eq!(msat_ids.len(), 2);
    assert!(msat_ids.contains(&tx_m1_in_msat.id()));
    assert!(msat_ids.contains(&tx_m2_out_msat.id()));

    // Filter by mint + direction
    let m1_in = db
        .list_transactions(
            Some(mint1.clone()),
            Some(TransactionDirection::Incoming),
            None,
        )
        .await
        .unwrap();
    let m1_in_ids: Vec<_> = m1_in.iter().map(Transaction::id).collect();
    assert_eq!(m1_in_ids.len(), 2);
    assert!(m1_in_ids.contains(&tx_m1_in_sat.id()));
    assert!(m1_in_ids.contains(&tx_m1_in_msat.id()));

    // Filter by direction + unit
    let out_msat = db
        .list_transactions(
            None,
            Some(TransactionDirection::Outgoing),
            Some(CurrencyUnit::Msat),
        )
        .await
        .unwrap();
    assert_eq!(out_msat.len(), 1);
    assert_eq!(out_msat[0].id(), tx_m2_out_msat.id());
    assert_eq!(out_msat[0].ys, tx_m2_out_msat.ys);

    // Filter by all three: mint + direction + unit
    let exact = db
        .list_transactions(
            Some(mint1.clone()),
            Some(TransactionDirection::Outgoing),
            Some(CurrencyUnit::Sat),
        )
        .await
        .unwrap();
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0].id(), tx_m1_out_sat.id());
    assert_eq!(exact[0].ys, tx_m1_out_sat.ys);

    // Non-matching combination
    let none = db
        .list_transactions(
            Some(mint2),
            Some(TransactionDirection::Incoming),
            Some(CurrencyUnit::Sat),
        )
        .await
        .unwrap();
    assert!(none.is_empty());
}

/// Test removing transaction
pub async fn remove_transaction<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let transaction = test_transaction(mint_url, TransactionDirection::Incoming);
    let tx_id = transaction.id();

    // Add transaction
    db.add_transaction(transaction).await.unwrap();

    // Remove transaction
    db.remove_transaction(tx_id).await.unwrap();

    let retrieved = db.get_transaction(tx_id).await.unwrap();
    assert!(retrieved.is_none());
}

// KV Store Tests
// =============================================================================

/// Test KV store write and read operations
pub async fn kvstore_write_and_read<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    // Write some test data
    db.kv_write("test_namespace", "sub_namespace", "key1", b"value1")
        .await
        .unwrap();
    db.kv_write("test_namespace", "sub_namespace", "key2", b"value2")
        .await
        .unwrap();
    db.kv_write("test_namespace", "other_sub", "key3", b"value3")
        .await
        .unwrap();

    // Read back the data
    let value1 = db
        .kv_read("test_namespace", "sub_namespace", "key1")
        .await
        .unwrap();
    assert_eq!(value1, Some(b"value1".to_vec()));

    let value2 = db
        .kv_read("test_namespace", "sub_namespace", "key2")
        .await
        .unwrap();
    assert_eq!(value2, Some(b"value2".to_vec()));

    let value3 = db
        .kv_read("test_namespace", "other_sub", "key3")
        .await
        .unwrap();
    assert_eq!(value3, Some(b"value3".to_vec()));

    // Read non-existent key
    let missing = db
        .kv_read("test_namespace", "sub_namespace", "missing")
        .await
        .unwrap();
    assert_eq!(missing, None);
}

/// Test KV store list operation
pub async fn kvstore_list<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    // Write some test data
    db.kv_write("test_namespace", "sub_namespace", "key1", b"value1")
        .await
        .unwrap();
    db.kv_write("test_namespace", "sub_namespace", "key2", b"value2")
        .await
        .unwrap();
    db.kv_write("test_namespace", "other_sub", "key3", b"value3")
        .await
        .unwrap();

    // List keys in namespace
    let mut keys = db.kv_list("test_namespace", "sub_namespace").await.unwrap();
    keys.sort();
    assert_eq!(keys, vec!["key1", "key2"]);

    // List keys in other namespace
    let other_keys = db.kv_list("test_namespace", "other_sub").await.unwrap();
    assert_eq!(other_keys, vec!["key3"]);

    // List keys in empty namespace
    let empty_keys = db.kv_list("test_namespace", "empty_sub").await.unwrap();
    assert!(empty_keys.is_empty());
}

/// Test KV store update operation
pub async fn kvstore_update<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    // Write initial value
    db.kv_write("test_namespace", "sub_namespace", "key1", b"value1")
        .await
        .unwrap();

    // Verify initial value
    let value = db
        .kv_read("test_namespace", "sub_namespace", "key1")
        .await
        .unwrap();
    assert_eq!(value, Some(b"value1".to_vec()));

    // Update value
    db.kv_write("test_namespace", "sub_namespace", "key1", b"updated_value1")
        .await
        .unwrap();

    // Verify updated value
    let value = db
        .kv_read("test_namespace", "sub_namespace", "key1")
        .await
        .unwrap();
    assert_eq!(value, Some(b"updated_value1".to_vec()));
}

/// Test KV store remove operation
pub async fn kvstore_remove<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    // Write some test data
    db.kv_write("test_namespace", "sub_namespace", "key1", b"value1")
        .await
        .unwrap();
    db.kv_write("test_namespace", "sub_namespace", "key2", b"value2")
        .await
        .unwrap();

    // Verify data exists
    let keys = db.kv_list("test_namespace", "sub_namespace").await.unwrap();
    assert_eq!(keys.len(), 2);

    // Remove one key
    db.kv_remove("test_namespace", "sub_namespace", "key1")
        .await
        .unwrap();

    // Verify key is removed
    let value = db
        .kv_read("test_namespace", "sub_namespace", "key1")
        .await
        .unwrap();
    assert_eq!(value, None);

    // Verify other key still exists
    let value = db
        .kv_read("test_namespace", "sub_namespace", "key2")
        .await
        .unwrap();
    assert_eq!(value, Some(b"value2".to_vec()));

    // Verify list is updated
    let keys = db.kv_list("test_namespace", "sub_namespace").await.unwrap();
    assert_eq!(keys, vec!["key2"]);
}

/// Test KV store namespace isolation
pub async fn kvstore_namespace_isolation<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    // Write same key to different namespaces
    db.kv_write("ns1", "sub", "key", b"value_ns1")
        .await
        .unwrap();
    db.kv_write("ns2", "sub", "key", b"value_ns2")
        .await
        .unwrap();
    db.kv_write("ns1", "sub2", "key", b"value_sub2")
        .await
        .unwrap();

    // Verify isolation by primary namespace
    let value1 = db.kv_read("ns1", "sub", "key").await.unwrap();
    assert_eq!(value1, Some(b"value_ns1".to_vec()));

    let value2 = db.kv_read("ns2", "sub", "key").await.unwrap();
    assert_eq!(value2, Some(b"value_ns2".to_vec()));

    // Verify isolation by secondary namespace
    let value3 = db.kv_read("ns1", "sub2", "key").await.unwrap();
    assert_eq!(value3, Some(b"value_sub2".to_vec()));

    // Remove from one namespace shouldn't affect others
    db.kv_remove("ns1", "sub", "key").await.unwrap();

    let value1 = db.kv_read("ns1", "sub", "key").await.unwrap();
    assert_eq!(value1, None);

    let value2 = db.kv_read("ns2", "sub", "key").await.unwrap();
    assert_eq!(value2, Some(b"value_ns2".to_vec()));

    let value3 = db.kv_read("ns1", "sub2", "key").await.unwrap();
    assert_eq!(value3, Some(b"value_sub2".to_vec()));
}
/// Test adding and retrieving a P2PK signing key
pub async fn add_and_get_p2pk_key<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let pubkey = SecretKey::generate().public_key();
    let derivation_path = DerivationPath::from_str("m/0'/0'/0'").unwrap();
    let derivation_index = 0u32;

    // Add P2PK key
    db.add_p2pk_key(&pubkey, derivation_path.clone(), derivation_index)
        .await
        .unwrap();

    // Retrieve the key
    let retrieved = db.get_p2pk_key(&pubkey).await.unwrap();
    assert!(retrieved.is_some());
    let retrieved_key = retrieved.unwrap();
    assert_eq!(retrieved_key.pubkey, pubkey);
    assert_eq!(retrieved_key.derivation_path, derivation_path);
    assert_eq!(retrieved_key.derivation_index, derivation_index);

    // Test getting a non-existent key
    let non_existent_pubkey = SecretKey::generate().public_key();
    let result = db.get_p2pk_key(&non_existent_pubkey).await.unwrap();
    assert!(result.is_none());
}

/// Test that list_p2pk_keys returns empty vector on fresh database
pub async fn list_p2pk_keys_empty<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let keys = db.list_p2pk_keys().await.unwrap();
    assert!(keys.is_empty());
}

/// Test listing multiple P2PK signing keys
pub async fn list_p2pk_keys_multiple<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    // Add multiple keys with different derivation indices
    let pubkey1 = SecretKey::generate().public_key();
    let pubkey2 = SecretKey::generate().public_key();
    let pubkey3 = SecretKey::generate().public_key();

    db.add_p2pk_key(&pubkey1, DerivationPath::from_str("m/0'/0'/0'").unwrap(), 0)
        .await
        .unwrap();

    db.add_p2pk_key(&pubkey2, DerivationPath::from_str("m/0'/0'/1'").unwrap(), 1)
        .await
        .unwrap();

    db.add_p2pk_key(&pubkey3, DerivationPath::from_str("m/0'/0'/2'").unwrap(), 2)
        .await
        .unwrap();

    // List all keys
    let keys = db.list_p2pk_keys().await.unwrap();
    assert_eq!(keys.len(), 3);

    // Verify all keys are present
    let pubkeys: Vec<_> = keys.iter().map(|k| k.pubkey).collect();
    assert!(pubkeys.contains(&pubkey1));
    assert!(pubkeys.contains(&pubkey2));
    assert!(pubkeys.contains(&pubkey3));

    // Verify derivation indices are correct
    let derivation_indices: Vec<_> = keys.iter().map(|k| k.derivation_index).collect();
    assert!(derivation_indices.contains(&0));
    assert!(derivation_indices.contains(&1));
    assert!(derivation_indices.contains(&2));
}

/// Test that latest_p2pk returns None on fresh database
pub async fn latest_p2pk_empty<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let latest = db.latest_p2pk().await.unwrap();
    assert!(latest.is_none());
}

/// Test getting the latest P2PK signing key
pub async fn latest_p2pk_with_keys<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    // Add multiple keys with delays to ensure different timestamps
    let pubkey1 = SecretKey::generate().public_key();
    let pubkey2 = SecretKey::generate().public_key();
    let pubkey3 = SecretKey::generate().public_key();

    db.add_p2pk_key(&pubkey1, DerivationPath::from_str("m/0'/0'/0'").unwrap(), 0)
        .await
        .unwrap();

    db.add_p2pk_key(&pubkey2, DerivationPath::from_str("m/0'/0'/1'").unwrap(), 1)
        .await
        .unwrap();

    // Wait 1 second to ensure the last key has a different (newer) timestamp
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

    db.add_p2pk_key(&pubkey3, DerivationPath::from_str("m/0'/0'/2'").unwrap(), 2)
        .await
        .unwrap();

    // Get latest key - should be the most recently created (pubkey3)
    let latest = db.latest_p2pk().await.unwrap();
    assert!(latest.is_some());
    let latest_key = latest.unwrap();
    assert_eq!(latest_key.pubkey, pubkey3);
    assert_eq!(latest_key.derivation_index, 2);
}

// =============================================================================
// Wallet Saga Tests
// =============================================================================

/// Test adding and retrieving a saga
pub async fn add_and_get_saga<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let saga = test_wallet_saga(mint_url);
    let saga_id = saga.id;

    // Add saga
    db.add_saga(saga.clone()).await.unwrap();

    // Get saga
    let retrieved = db.get_saga(&saga_id).await.unwrap();
    assert!(retrieved.is_some());
    let retrieved = retrieved.unwrap();
    assert_eq!(retrieved.id, saga_id);
    assert_eq!(retrieved.version, 0);
    assert_eq!(retrieved.amount, Amount::from(1000));
}

/// Test saga optimistic locking
pub async fn update_saga_optimistic_locking<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let saga = test_wallet_saga(mint_url);
    let saga_id = saga.id;

    // Add saga
    db.add_saga(saga).await.unwrap();

    // Get saga and update state
    let mut saga = db.get_saga(&saga_id).await.unwrap().unwrap();
    assert_eq!(saga.version, 0);

    saga.update_state(WalletSagaState::Swap(SwapSagaState::SwapRequested));
    assert_eq!(saga.version, 1);

    // Update should succeed
    let success = db.update_saga(saga.clone()).await.unwrap();
    assert!(success);

    // Verify updated state
    let retrieved = db.get_saga(&saga_id).await.unwrap().unwrap();
    assert_eq!(retrieved.version, 1);
    assert!(matches!(
        retrieved.state,
        WalletSagaState::Swap(SwapSagaState::SwapRequested)
    ));

    // Try to update with stale version (simulating concurrent access)
    let mut stale_saga = saga.clone();
    stale_saga.version = 0; // Reset to old version
    stale_saga.update_state(WalletSagaState::Swap(SwapSagaState::ProofsReserved));
    // Now version is 1, but DB has version 1, so expected_version would be 0

    // This should fail due to version mismatch
    let success = db.update_saga(stale_saga).await.unwrap();
    assert!(!success);

    // Original state should be unchanged
    let retrieved = db.get_saga(&saga_id).await.unwrap().unwrap();
    assert_eq!(retrieved.version, 1);
    assert!(matches!(
        retrieved.state,
        WalletSagaState::Swap(SwapSagaState::SwapRequested)
    ));
}

/// Test deleting a saga
pub async fn delete_saga<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let saga = test_wallet_saga(mint_url);
    let saga_id = saga.id;

    // Add saga
    db.add_saga(saga).await.unwrap();

    // Verify it exists
    let retrieved = db.get_saga(&saga_id).await.unwrap();
    assert!(retrieved.is_some());

    // Delete saga
    db.delete_saga(&saga_id).await.unwrap();

    // Verify it's gone
    let retrieved = db.get_saga(&saga_id).await.unwrap();
    assert!(retrieved.is_none());
}

/// Test getting incomplete sagas
pub async fn get_incomplete_sagas<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();

    // Add multiple sagas
    let saga1 = test_wallet_saga(mint_url.clone());
    let saga2 = test_wallet_saga(mint_url.clone());
    let saga3 = test_wallet_saga(mint_url);
    let saga1_id = saga1.id;
    let saga3_id = saga3.id;

    db.add_saga(saga1).await.unwrap();
    db.add_saga(saga2.clone()).await.unwrap();
    db.add_saga(saga3).await.unwrap();

    // Get all incomplete sagas
    let incomplete = db.get_incomplete_sagas().await.unwrap();
    assert_eq!(incomplete.len(), 3);

    // Delete one saga (simulating completion)
    db.delete_saga(&saga2.id).await.unwrap();

    // Should now have 2 incomplete
    let incomplete = db.get_incomplete_sagas().await.unwrap();
    assert_eq!(incomplete.len(), 2);

    // Verify the correct ones remain
    let ids: Vec<_> = incomplete.iter().map(|s| s.id).collect();
    assert!(ids.contains(&saga1_id));
    assert!(ids.contains(&saga3_id));
}

// =============================================================================
// Proof Reservation Tests
// =============================================================================

/// Test reserving proofs for an operation
pub async fn reserve_proofs<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info_1 = test_proof_info(keyset_id, 100, mint_url.clone());
    let proof_info_2 = test_proof_info(keyset_id, 200, mint_url.clone());

    // Add proofs
    db.update_proofs(vec![proof_info_1.clone(), proof_info_2.clone()], vec![])
        .await
        .unwrap();

    // Reserve proofs for an operation
    let operation_id = uuid::Uuid::new_v4();
    db.reserve_proofs(vec![proof_info_1.y, proof_info_2.y], &operation_id)
        .await
        .unwrap();

    // Verify proofs are now reserved
    let proofs = db
        .get_proofs(None, None, Some(vec![State::Reserved]), None)
        .await
        .unwrap();
    assert_eq!(proofs.len(), 2);
}

/// Test releasing reserved proofs
pub async fn release_proofs<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info_1 = test_proof_info(keyset_id, 100, mint_url.clone());
    let proof_info_2 = test_proof_info(keyset_id, 200, mint_url.clone());

    // Add proofs
    db.update_proofs(vec![proof_info_1.clone(), proof_info_2.clone()], vec![])
        .await
        .unwrap();

    // Reserve proofs
    let operation_id = uuid::Uuid::new_v4();
    db.reserve_proofs(vec![proof_info_1.y, proof_info_2.y], &operation_id)
        .await
        .unwrap();

    // Verify they're reserved
    let reserved = db
        .get_proofs(None, None, Some(vec![State::Reserved]), None)
        .await
        .unwrap();
    assert_eq!(reserved.len(), 2);

    // Release proofs
    db.release_proofs(&operation_id).await.unwrap();

    // Verify proofs are back to unspent
    let unspent = db
        .get_proofs(None, None, Some(vec![State::Unspent]), None)
        .await
        .unwrap();
    assert_eq!(unspent.len(), 2);

    let reserved = db
        .get_proofs(None, None, Some(vec![State::Reserved]), None)
        .await
        .unwrap();
    assert!(reserved.is_empty());
}

/// Test that releasing an operation never resurrects proofs already marked spent.
pub async fn release_proofs_preserves_spent<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info = test_proof_info(keyset_id, 100, mint_url);
    let proof_y = proof_info.y;

    db.update_proofs(vec![proof_info], vec![]).await.unwrap();

    let operation_id = uuid::Uuid::new_v4();
    db.reserve_proofs(vec![proof_y], &operation_id)
        .await
        .unwrap();
    db.update_proofs_state(vec![proof_y], State::Spent)
        .await
        .unwrap();

    db.release_proofs(&operation_id).await.unwrap();

    let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].state, State::Spent);
    assert_eq!(stored[0].used_by_operation, Some(operation_id));
}

/// Test getting proofs reserved by an operation
pub async fn get_reserved_proofs<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info_1 = test_proof_info(keyset_id, 100, mint_url.clone());
    let proof_info_2 = test_proof_info(keyset_id, 200, mint_url.clone());
    let proof_info_3 = test_proof_info(keyset_id, 300, mint_url.clone());

    // Add proofs
    db.update_proofs(
        vec![
            proof_info_1.clone(),
            proof_info_2.clone(),
            proof_info_3.clone(),
        ],
        vec![],
    )
    .await
    .unwrap();

    // Reserve some proofs for operation 1
    let operation_id_1 = uuid::Uuid::new_v4();
    db.reserve_proofs(vec![proof_info_1.y, proof_info_2.y], &operation_id_1)
        .await
        .unwrap();

    // Reserve other proofs for operation 2
    let operation_id_2 = uuid::Uuid::new_v4();
    db.reserve_proofs(vec![proof_info_3.y], &operation_id_2)
        .await
        .unwrap();

    // Get proofs for operation 1
    let reserved_1 = db.get_reserved_proofs(&operation_id_1).await.unwrap();
    assert_eq!(reserved_1.len(), 2);
    let ys_1: Vec<_> = reserved_1.iter().map(|p| p.y).collect();
    assert!(ys_1.contains(&proof_info_1.y));
    assert!(ys_1.contains(&proof_info_2.y));

    // Get proofs for operation 2
    let reserved_2 = db.get_reserved_proofs(&operation_id_2).await.unwrap();
    assert_eq!(reserved_2.len(), 1);
    assert_eq!(reserved_2[0].y, proof_info_3.y);

    // Get proofs for non-existent operation
    let empty = db.get_reserved_proofs(&uuid::Uuid::new_v4()).await.unwrap();
    assert!(empty.is_empty());
}

/// Test that reserving already reserved proofs fails
pub async fn reserve_proofs_already_reserved<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info = test_proof_info(keyset_id, 100, mint_url.clone());

    // Add proof
    db.update_proofs(vec![proof_info.clone()], vec![])
        .await
        .unwrap();

    // Reserve proof
    let operation_id_1 = uuid::Uuid::new_v4();
    db.reserve_proofs(vec![proof_info.y], &operation_id_1)
        .await
        .unwrap();

    // Try to reserve the same proof for another operation - should fail
    let operation_id_2 = uuid::Uuid::new_v4();
    let result = db.reserve_proofs(vec![proof_info.y], &operation_id_2).await;
    assert!(result.is_err());
}

/// Test that a failed reservation leaves no proof reserved
pub async fn reserve_proofs_is_atomic<DB>(db: DB)
where
    DB: Database<crate::database::Error>,
{
    let mint_url = test_mint_url();
    let keyset_id = test_keyset_id();
    let proof_info_1 = test_proof_info(keyset_id, 100, mint_url.clone());
    let proof_info_2 = test_proof_info(keyset_id, 200, mint_url.clone());

    db.update_proofs(vec![proof_info_1.clone(), proof_info_2.clone()], vec![])
        .await
        .unwrap();

    let operation_id_1 = uuid::Uuid::new_v4();
    db.reserve_proofs(vec![proof_info_1.y], &operation_id_1)
        .await
        .unwrap();

    // The unspent proof comes first so a non-atomic implementation reserves it
    // before hitting the already-reserved one.
    let operation_id_2 = uuid::Uuid::new_v4();
    let result = db
        .reserve_proofs(vec![proof_info_2.y, proof_info_1.y], &operation_id_2)
        .await;
    assert!(result.is_err());

    assert!(db
        .get_reserved_proofs(&operation_id_2)
        .await
        .unwrap()
        .is_empty());

    let unspent = db
        .get_proofs(None, None, Some(vec![State::Unspent]), None)
        .await
        .unwrap();
    assert_eq!(unspent.len(), 1);
    assert_eq!(unspent[0].y, proof_info_2.y);
}

/// Unit test that is expected to be passed for a correct wallet database implementation
#[macro_export]
macro_rules! wallet_db_test {
    ($make_db_fn:ident) => {
        wallet_db_test!(
            mod wallet_db_tests,
            $make_db_fn,
            add_and_get_mint,
            add_mint_without_info,
            remove_mint,
            update_mint_url,
            add_and_get_keysets,
            add_keysets_replaces_stored_metadata,
            get_keyset_by_id_in_transaction,
            add_and_get_keys,
            get_keys_in_transaction,
            remove_keys,
            add_and_get_mint_quote,
            get_unissued_mint_quotes_includes_reusable_methods,
            get_mint_quote_in_transaction,
            remove_mint_quote,
            add_and_get_melt_quote,
            get_melt_quote_in_transaction,
            remove_melt_quote,
            add_mint_quote_optimistic_locking,
            add_melt_quote_optimistic_locking,
            add_melt_quote_keeps_payment_proof,
            add_and_get_proofs,
            get_proofs_in_transaction,
            update_proofs,
            update_proofs_duplicate_y,
            update_proofs_state,
            filter_proofs_by_unit,
            filter_proofs_by_state,
            filter_proofs_combined,
            filter_proofs_empty_state,
            update_proofs_large_batch,
            get_balance,
            get_balance_by_state,
            get_balance_with_keyset_filter,
            increment_keyset_counter,
            keyset_counter_isolation,
            increment_keyset_counter_zero,
            advance_keyset_counter_is_monotonic_and_atomic,
            increment_derivation_counter,
            derivation_counters_are_independent,
            derivation_counter_is_atomic,
            reserve_derivation_index_is_atomic,
            derivation_reservation_exhaustion_preserves_counter,
            add_and_get_transaction,
            transaction_proof_identifiers,
            update_transaction_status,
            same_proofs_in_different_sagas,
            list_transactions,
            filter_transactions_by_mint,
            filter_transactions_combined,
            remove_transaction,
            kvstore_write_and_read,
            kvstore_list,
            kvstore_update,
            kvstore_remove,
            kvstore_namespace_isolation,
            add_and_get_saga,
            update_saga_optimistic_locking,
            delete_saga,
            get_incomplete_sagas,
            reserve_proofs,
            release_proofs,
            release_proofs_preserves_spent,
            get_reserved_proofs,
            reserve_proofs_already_reserved,
            reserve_proofs_is_atomic
        );
    };
    ($make_db_fn:ident, $($name:ident),+ $(,)?) => {
        wallet_db_test!(mod wallet_db_tests, $make_db_fn, $($name),+);
    };
    (mod $mod_name:ident, $make_db_fn:ident, $($name:ident),+ $(,)?) => {
        /// Generated wallet database conformance tests
        mod $mod_name {
            $(
                #[tokio::test]
                async fn $name() {
                    use std::time::{SystemTime, UNIX_EPOCH};
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .expect("Time went backwards");

                    cdk_common::database::wallet::test::$name(super::$make_db_fn(format!("test_{}_{}", now.as_nanos(), stringify!($name))).await).await;
                }
            )+
        }
    };
}
