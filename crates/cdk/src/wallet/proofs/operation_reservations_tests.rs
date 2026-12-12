use std::collections::HashSet;
use std::sync::Arc;

use cdk_common::database::WalletDatabase;
use cdk_common::wallet::ProofInfo;

use crate::nuts::{CurrencyUnit, PublicKey, State};
use crate::wallet::test_utils::{
    create_test_db, create_test_wallet, test_keyset_id, test_mint_url, test_proof_info,
};
use crate::Error;

fn linked_proof(state: State, operation_id: uuid::Uuid) -> ProofInfo {
    let mut proof = test_proof_info(test_keyset_id(), 8, test_mint_url());
    proof.state = state;
    proof.used_by_operation = Some(operation_id);
    proof
}

fn ys(proofs: &[ProofInfo]) -> HashSet<PublicKey> {
    proofs.iter().map(|proof| proof.y).collect()
}

#[tokio::test]
async fn returns_held_proofs_and_excludes_spent_history() {
    let db = create_test_db().await;
    let wallet = create_test_wallet(db.clone()).await;
    let operation_id = uuid::Uuid::new_v4();

    let held: Vec<_> = [State::Reserved, State::Pending, State::PendingSpent]
        .into_iter()
        .map(|state| linked_proof(state, operation_id))
        .collect();
    let spent = linked_proof(State::Spent, operation_id);
    let other_operation = linked_proof(State::Reserved, uuid::Uuid::new_v4());
    let mut other_mint = test_proof_info(
        test_keyset_id(),
        8,
        "https://other-mint.example.com".parse().unwrap(),
    );
    other_mint.state = State::Reserved;
    other_mint.used_by_operation = Some(operation_id);
    let mut other_unit = linked_proof(State::Reserved, operation_id);
    other_unit.unit = CurrencyUnit::Msat;
    let mut stored = held.clone();
    stored.extend([spent.clone(), other_operation, other_mint, other_unit]);
    db.update_proofs(stored, vec![]).await.unwrap();
    let linked_before = db.get_reserved_proofs(&operation_id).await.unwrap();

    let returned = wallet
        .get_operation_reservations(operation_id)
        .await
        .unwrap();
    assert_eq!(returned.len(), held.len());
    assert_eq!(ys(&returned), ys(&held));

    // The database lookup still returns the spent input, and the query changed nothing.
    let linked_after = db.get_reserved_proofs(&operation_id).await.unwrap();
    assert!(ys(&linked_after).contains(&spent.y));
    assert_eq!(linked_after.len(), linked_before.len());
    for before in &linked_before {
        assert!(linked_after.contains(before));
    }
}

#[tokio::test]
async fn propagates_storage_errors() {
    let path = std::env::temp_dir().join(format!(
        "cdk-operation-reservations-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    let db = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(&path).await.unwrap());
    let wallet = create_test_wallet(db.clone()).await;
    let operation_id = uuid::Uuid::new_v4();
    db.update_proofs(vec![linked_proof(State::Reserved, operation_id)], vec![])
        .await
        .unwrap();

    // Store a keyset ID the database cannot decode, so the read itself fails.
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch("UPDATE proof SET keyset_id = 'invalid-keyset'")
        .unwrap();

    let result = wallet.get_operation_reservations(operation_id).await;
    assert!(matches!(result, Err(Error::Database(_))), "{result:?}");

    drop(connection);
    drop(wallet);
    drop(db);
    std::fs::remove_file(path).unwrap();
}
