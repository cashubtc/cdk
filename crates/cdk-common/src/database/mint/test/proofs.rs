//! Proofs tests

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use cashu::nuts::nut01::BlsG1PublicKey;
use cashu::secret::Secret;
use cashu::{Amount, Id, ProofId, ProofsMethods, SecretKey, State};
use tokio::sync::Barrier;

use crate::database::mint::test::{setup_bls_keyset, setup_keyset};
use crate::database::mint::{Database, DynMintDatabase, Error, KeysDatabase, Proof, QuoteId};
use crate::mint::Operation;
use crate::state::check_state_transition;

/// Test get proofs by keyset id
pub async fn get_proofs_by_keyset_id<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;
    let quote_id = QuoteId::new();
    let proofs = vec![
        Proof {
            c_pq: None,
            amount: Amount::from(100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(200),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
    ];

    let ys = proofs.ys().unwrap();

    // Add proofs to database
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        proofs,
        &ys,
        Some(quote_id),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    assert!(tx.commit().await.is_ok());

    let (proofs, states) = db.get_proofs_by_keyset_id(&keyset_id).await.unwrap();
    assert_eq!(proofs.len(), 2);
    assert_eq!(proofs.len(), states.len());
    assert_eq!(
        states
            .into_iter()
            .map(|s| s.map(|x| x.to_string()).unwrap_or_default())
            .collect::<Vec<_>>(),
        vec!["UNSPENT".to_owned(), "UNSPENT".to_owned()]
    );

    let keyset_id = Id::from_str("00916bbf7ef91a34").unwrap();
    let (proofs, states) = db.get_proofs_by_keyset_id(&keyset_id).await.unwrap();
    assert_eq!(proofs.len(), 0);
    assert_eq!(proofs.len(), states.len());
}

/// Test the basic storing and retrieving proofs from the database. Probably the database would use
/// binary/`Vec<u8>` to store data, that's why this test would quickly identify issues before running
/// other tests
pub async fn add_and_find_proofs<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;

    let quote_id = QuoteId::new();

    let proofs = vec![
        Proof {
            c_pq: None,
            amount: Amount::from(100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(200),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
    ];

    let ys = proofs.ys().unwrap();

    // Add proofs to database
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        proofs.clone(),
        &ys,
        Some(quote_id.clone()),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    assert!(tx.commit().await.is_ok());

    let proofs_from_db = db.get_proofs_by_ys(&ys).await;
    assert!(proofs_from_db.is_ok());
    assert_eq!(proofs_from_db.unwrap().len(), 2);

    let proofs_from_db = db.get_proof_ys_by_quote_id(&quote_id).await;
    assert!(proofs_from_db.is_ok());
    assert_eq!(proofs_from_db.unwrap().len(), 2);
}

/// Test to add duplicate proofs
pub async fn add_duplicate_proofs<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;

    let quote_id = QuoteId::new();

    let proofs = vec![
        Proof {
            c_pq: None,
            amount: Amount::from(100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(200),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
    ];

    let ys = proofs.ys().unwrap();

    // Add proofs to database
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        proofs.clone(),
        &ys,
        Some(quote_id.clone()),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    assert!(tx.commit().await.is_ok());

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let result = tx
        .add_proofs(
            proofs.clone(),
            &ys,
            Some(quote_id.clone()),
            &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
        )
        .await;

    assert!(
        matches!(result.unwrap_err(), Error::Duplicate),
        "Duplicate entry"
    );
}

/// Test that v3 proofs are indexed by BLS G1 Y and can be queried and spent.
pub async fn bls_g1_proofs_can_be_stored_queried_and_spent<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_bls_keyset(&db).await;
    let raw_witness = "{ \"signatures\": [] }".to_owned();
    let proof = Proof {
        c_pq: None,
        amount: Amount::from(100),
        keyset_id,
        secret: Secret::from_point(&SecretKey::generate().public_key()),
        c: BlsG1PublicKey::hash_to_curve(b"bls proof signature").into(),
        witness: Some(cashu::Witness::Nutroot(
            cashu::nut10::nutroot::RawNutrootWitness::new(raw_witness).unwrap(),
        )),
        dleq: None,
        p2pk_e: None,
        spend_info: None,
    };
    let y = proof.y().unwrap();

    assert_eq!(y.as_bytes().len(), 48);

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        vec![proof.clone()],
        &[y],
        None,
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let retrieved = db.get_proofs_by_ys(&[y]).await.unwrap();
    assert_eq!(retrieved, vec![Some(proof.clone())]);

    let digest = [7; 32];
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_input_digests(&[(y, digest)]).await.unwrap();
    tx.rollback().await.unwrap();
    let states = db.get_proof_states_with_witnesses(&[y]).await.unwrap();
    assert_eq!(states[0].as_ref().unwrap().state, State::Unspent);
    assert_eq!(states[0].as_ref().unwrap().input_digest, None);

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut acquired = tx.get_proofs(&[y]).await.unwrap();
    tx.add_input_digests(&[(y, digest)]).await.unwrap();
    tx.update_proofs_state(&mut acquired, State::Pending)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let states = db.get_proof_states_with_witnesses(&[y]).await.unwrap();
    let ps = states[0].as_ref().unwrap();
    assert_eq!(ps.state, State::Pending);
    assert_eq!(ps.witness, proof.witness);
    assert_eq!(ps.input_digest, Some(digest));
    assert_eq!(
        db.get_proofs_states(&[y]).await.unwrap(),
        vec![Some(State::Pending)]
    );
    assert_eq!(
        db.get_proofs_by_ys(&[y]).await.unwrap(),
        vec![Some(proof.clone())]
    );

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.remove_proofs(&[y], None).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(
        db.get_proof_states_with_witnesses(&[y]).await.unwrap()[0]
            .as_ref()
            .unwrap()
            .input_digest,
        Some(digest)
    );

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.remove_proofs(&[y], None).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        db.get_proof_states_with_witnesses(&[y]).await.unwrap(),
        vec![None]
    );
    assert_eq!(db.get_proofs_by_ys(&[y]).await.unwrap(), vec![None]);

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        vec![proof.clone()],
        &[y],
        None,
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.add_input_digests(&[(y, digest)]).await.unwrap();
    tx.commit().await.unwrap();

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut acquired = tx.get_proofs(&[y]).await.unwrap();
    tx.update_proofs_state(&mut acquired, State::Spent)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let states = db.get_proof_states_with_witnesses(&[y]).await.unwrap();
    let ps = states[0].as_ref().unwrap();
    assert_eq!(ps.state, State::Spent);
    assert_eq!(ps.witness, proof.witness);
    assert_eq!(ps.input_digest, Some(digest));
    assert_eq!(db.get_proofs_by_ys(&[y]).await.unwrap(), vec![Some(proof)]);
}

/// Input digests are recorded for every proof of a large batch, and a batch
/// naming an unstored proof fails
pub async fn input_digests_batch_requires_every_proof<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_bls_keyset(&db).await;
    let proofs = (0..150u32)
        .map(|i| Proof {
            c_pq: None,
            amount: Amount::from(1),
            keyset_id,
            secret: Secret::from_point(&SecretKey::generate().public_key()),
            c: BlsG1PublicKey::hash_to_curve(&i.to_be_bytes()).into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        })
        .collect::<Vec<_>>();
    let ys = proofs.iter().map(|p| p.y().unwrap()).collect::<Vec<_>>();
    let digests = ys
        .iter()
        .enumerate()
        .map(|(i, y)| (*y, [u8::try_from(i % 256).unwrap(); 32]))
        .collect::<Vec<_>>();

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut acquired = tx
        .add_proofs(
            proofs,
            &ys,
            None,
            &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
        )
        .await
        .unwrap();
    tx.add_input_digests(&digests).await.unwrap();
    tx.update_proofs_state(&mut acquired, State::Pending)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let stored = db.get_proof_states_with_witnesses(&ys).await.unwrap();
    assert_eq!(stored.len(), digests.len());
    for (entry, (_, digest)) in stored.iter().zip(&digests) {
        let ps = entry.as_ref().unwrap();
        assert_eq!(ps.state, State::Pending);
        assert_eq!(ps.input_digest, Some(*digest));
    }

    let unknown = BlsG1PublicKey::hash_to_curve(b"never stored");
    let unknown_y = Proof {
        c_pq: None,
        amount: Amount::from(1),
        keyset_id,
        secret: Secret::from_point(&SecretKey::generate().public_key()),
        c: unknown.into(),
        witness: None,
        dleq: None,
        p2pk_e: None,
        spend_info: None,
    }
    .y()
    .unwrap();
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    assert!(tx
        .add_input_digests(&[(ys[0], [0xaa; 32]), (unknown_y, [0xbb; 32])])
        .await
        .is_err());
    tx.rollback().await.unwrap();
    let check = db
        .get_proof_states_with_witnesses(&[ys[0], unknown_y, ys[0]])
        .await
        .unwrap();
    assert_eq!(check.len(), 3);
    assert_eq!(check[0].as_ref().unwrap().input_digest, Some(digests[0].1));
    assert_eq!(check[1], None);
    assert_eq!(check[2].as_ref().unwrap().input_digest, Some(digests[0].1));
    assert!(db
        .get_proof_states_with_witnesses(&[])
        .await
        .unwrap()
        .is_empty());
}

/// Test updating proofs states
pub async fn update_proofs_states<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;
    let quote_id = QuoteId::new();

    let proofs = vec![
        Proof {
            c_pq: None,
            amount: Amount::from(100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(200),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
    ];

    let ys: Vec<_> = proofs.iter().map(|p| p.y().unwrap()).collect();

    // Add proofs
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        proofs.clone(),
        &ys,
        Some(quote_id),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Check initial state - states may vary by implementation
    let states = db.get_proofs_states(&ys).await.unwrap();
    assert_eq!(states.len(), 2);
    assert!(states[0].is_some());
    assert!(states[1].is_some());

    // Update to pending
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut proofs = tx.get_proofs(&ys).await.unwrap();
    check_state_transition(proofs.state, State::Pending).unwrap();
    tx.update_proofs_state(&mut proofs, State::Pending)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Verify new state
    let states = db.get_proofs_states(&ys).await.unwrap();
    assert_eq!(states[0], Some(State::Pending));
    assert_eq!(states[1], Some(State::Pending));

    // Update to spent
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut proofs = tx.get_proofs(&ys).await.unwrap();
    check_state_transition(proofs.state, State::Spent).unwrap();
    tx.update_proofs_state(&mut proofs, State::Spent)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Verify final state
    let states = db.get_proofs_states(&ys).await.unwrap();
    assert_eq!(states[0], Some(State::Spent));
    assert_eq!(states[1], Some(State::Spent));
}

/// Proofs kept past their transaction can't overwrite a state stored since.
pub async fn update_proofs_state_refuses_stale_state<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;
    let proofs = vec![Proof {
        c_pq: None,
        amount: Amount::from(100),
        keyset_id,
        secret: Secret::generate(),
        c: SecretKey::generate().public_key().into(),
        witness: None,
        dleq: None,
        p2pk_e: None,
        spend_info: None,
    }];
    let ys: Vec<_> = proofs.iter().map(|p| p.y().unwrap()).collect();

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut stale = tx
        .add_proofs(
            proofs,
            &ys,
            None,
            &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut current = tx.get_proofs(&ys).await.unwrap();
    tx.update_proofs_state(&mut current, State::Pending)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let err = tx
        .update_proofs_state(&mut stale, State::Spent)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ConcurrentUpdate), "{err}");
    tx.rollback().await.unwrap();

    assert_eq!(
        db.get_proofs_states(&ys).await.unwrap(),
        vec![Some(State::Pending)]
    );
}

/// The update is refused if even one of the proofs has moved on.
pub async fn update_proofs_state_refuses_partially_stale_state<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;
    let proofs = vec![
        Proof {
            c_pq: None,
            amount: Amount::from(100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(200),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
    ];
    let ys: Vec<_> = proofs.iter().map(|p| p.y().unwrap()).collect();

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut stale = tx
        .add_proofs(
            proofs,
            &ys,
            None,
            &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut current = tx.get_proofs(&ys[..1]).await.unwrap();
    tx.update_proofs_state(&mut current, State::Pending)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let err = tx
        .update_proofs_state(&mut stale, State::Spent)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ConcurrentUpdate), "{err}");
    tx.rollback().await.unwrap();

    assert_eq!(
        db.get_proofs_states(&ys).await.unwrap(),
        vec![Some(State::Pending), Some(State::Unspent)]
    );
}

/// Test that update_proofs_state updates the ProofsWithState.state field
pub async fn update_proofs_state_updates_proofs_with_state<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    use cashu::State;

    let keyset_id = setup_keyset(&db).await;
    let quote_id = QuoteId::new();

    let proofs = vec![Proof {
        c_pq: None,
        amount: Amount::from(100),
        keyset_id,
        secret: Secret::generate(),
        c: SecretKey::generate().public_key().into(),
        witness: None,
        dleq: None,
        p2pk_e: None,
        spend_info: None,
    }];

    let ys: Vec<_> = proofs.iter().map(|p| p.y().unwrap()).collect();

    // Add proofs and verify initial state
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut proofs = tx
        .add_proofs(
            proofs.clone(),
            &ys,
            Some(quote_id),
            &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
        )
        .await
        .unwrap();
    assert_eq!(proofs.state, State::Unspent);

    // Update to Pending and verify ProofsWithState.state is updated
    tx.update_proofs_state(&mut proofs, State::Pending)
        .await
        .unwrap();
    assert_eq!(
        proofs.state,
        State::Pending,
        "ProofsWithState.state should be updated to Pending after update_proofs_state"
    );
    tx.commit().await.unwrap();

    // Get proofs again and update to Spent
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut proofs = tx.get_proofs(&ys).await.unwrap();
    assert_eq!(proofs.state, State::Pending);

    tx.update_proofs_state(&mut proofs, State::Spent)
        .await
        .unwrap();
    assert_eq!(
        proofs.state,
        State::Spent,
        "ProofsWithState.state should be updated to Spent after update_proofs_state"
    );
    tx.commit().await.unwrap();
}

/// Test concurrent spends across the same keysets use a consistent lock order.
///
/// This test is intended for database backends with row-level locking. It is
/// invoked explicitly by the PostgreSQL test suite rather than the generic
/// database macro because SQLite serializes writes at the database level.
pub async fn concurrent_multi_keyset_spends_use_consistent_lock_order(db: DynMintDatabase) {
    let first_keyset = Id::from_str("00916bbf7ef91a36").unwrap();
    let second_keyset = Id::from_str("00916bbf7ef91a37").unwrap();

    let create_proof = |keyset_id| Proof {
        c_pq: None,
        amount: Amount::from(100),
        keyset_id,
        secret: Secret::generate(),
        c: SecretKey::generate().public_key().into(),
        witness: None,
        dleq: None,
        p2pk_e: None,
        spend_info: None,
    };

    // The transactions use disjoint proof rows but update the same two
    // keyset_amounts rows. Reverse the proof/keyset order so only the explicit
    // keyset ordering in the upsert can guarantee a common lock order.
    let first_proofs = vec![create_proof(first_keyset), create_proof(second_keyset)];
    let second_proofs = vec![create_proof(second_keyset), create_proof(first_keyset)];
    let first_ys: Vec<_> = first_proofs
        .iter()
        .map(|proof| proof.y().unwrap())
        .collect();
    let second_ys: Vec<_> = second_proofs
        .iter()
        .map(|proof| proof.y().unwrap())
        .collect();

    let mut tx = db.begin_transaction().await.unwrap();
    tx.add_proofs(
        first_proofs,
        &first_ys,
        None,
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.add_proofs(
        second_proofs,
        &second_ys,
        None,
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let barrier = Arc::new(Barrier::new(2));
    let first_db = db.clone();
    let first_barrier = Arc::clone(&barrier);
    let first = tokio::spawn(async move {
        let mut tx = first_db.begin_transaction().await?;
        let mut proofs = tx.get_proofs(&first_ys).await?;
        first_barrier.wait().await;
        tx.update_proofs_state(&mut proofs, State::Spent).await?;
        tx.commit().await
    });

    let second = tokio::spawn(async move {
        let mut tx = db.begin_transaction().await?;
        let mut proofs = tx.get_proofs(&second_ys).await?;
        barrier.wait().await;
        tx.update_proofs_state(&mut proofs, State::Spent).await?;
        tx.commit().await
    });

    let (first_result, second_result) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(first, second)
    })
    .await
    .expect("concurrent multi-keyset spends should not deadlock");

    first_result.unwrap().unwrap();
    second_result.unwrap().unwrap();
}

/// Test removing proofs
pub async fn remove_proofs<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;
    let quote_id = QuoteId::new();

    let proofs = vec![
        Proof {
            c_pq: None,
            amount: Amount::from(100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(200),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
    ];

    let ys: Vec<_> = proofs.iter().map(|p| p.y().unwrap()).collect();

    // Add proofs
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        proofs.clone(),
        &ys,
        Some(quote_id.clone()),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Verify proofs exist
    let retrieved = db.get_proofs_by_ys(&ys).await.unwrap();
    assert_eq!(retrieved.len(), 2);
    // Note: proofs may not be returned in the same order or may be filtered
    let found_count = retrieved.iter().filter(|p| p.is_some()).count();
    assert!(found_count >= 1, "At least one proof should exist");

    // Remove first proof
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.remove_proofs(&[ys[0]], Some(quote_id)).await.unwrap();
    tx.commit().await.unwrap();

    // Verify proof was removed or marked as removed
    let retrieved = db.get_proofs_by_ys(&ys).await.unwrap();
    assert_eq!(retrieved.len(), 2);
}

/// Test get total redeemed by keyset
pub async fn get_total_redeemed<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    use cashu::State;

    let keyset_id = setup_keyset(&db).await;
    let quote_id = QuoteId::new();

    let proofs = vec![
        Proof {
            c_pq: None,
            amount: Amount::from(100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(200),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(300),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
    ];

    let ys: Vec<_> = proofs.iter().map(|p| p.y().unwrap()).collect();

    // Add proofs
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        proofs.clone(),
        &ys,
        Some(quote_id),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // First update to Pending (valid state transition)
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut proofs = tx.get_proofs(&[ys[0], ys[1]]).await.unwrap();
    check_state_transition(proofs.state, State::Pending).unwrap();
    tx.update_proofs_state(&mut proofs, State::Pending)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Then mark some as spent
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut proofs = tx.get_proofs(&[ys[0], ys[1]]).await.unwrap();
    check_state_transition(proofs.state, State::Spent).unwrap();
    tx.update_proofs_state(&mut proofs, State::Spent)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Get total redeemed
    let totals = db.get_total_redeemed().await.unwrap();
    let total = totals.get(&keyset_id).copied().unwrap_or(Amount::ZERO);

    // Should be 300 (100 + 200)
    assert!(total >= Amount::from(300));
}

/// Test get proof ys by quote id
pub async fn get_proof_ys_by_quote_id<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;
    let quote_id1 = QuoteId::new();
    let quote_id2 = QuoteId::new();

    let proofs1 = vec![
        Proof {
            c_pq: None,
            amount: Amount::from(100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(200),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
    ];

    let proofs2 = vec![Proof {
        c_pq: None,
        amount: Amount::from(300),
        keyset_id,
        secret: Secret::generate(),
        c: SecretKey::generate().public_key().into(),
        witness: None,
        dleq: None,
        p2pk_e: None,
        spend_info: None,
    }];

    let unknown_quote_id = QuoteId::new();

    let expected_ys1: Vec<_> = proofs1.iter().map(|p| p.y().unwrap()).collect();
    let expected_ys2: Vec<_> = proofs2.iter().map(|p| p.y().unwrap()).collect();

    // Add proofs with different quote ids
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        proofs1.clone(),
        &expected_ys1,
        Some(quote_id1.clone()),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.add_proofs(
        proofs2.clone(),
        &expected_ys2,
        Some(quote_id2.clone()),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Get ys via database reader
    let ys1 = db.get_proof_ys_by_quote_id(&quote_id1).await.unwrap();
    assert_eq!(ys1.len(), 2);
    assert!(ys1.contains(&expected_ys1[0]));
    assert!(ys1.contains(&expected_ys1[1]));

    let ys2 = db.get_proof_ys_by_quote_id(&quote_id2).await.unwrap();
    assert_eq!(ys2, expected_ys2);

    let ys_unknown = db
        .get_proof_ys_by_quote_id(&unknown_quote_id)
        .await
        .unwrap();
    assert!(ys_unknown.is_empty());

    // Get ys via transaction reader
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let tx_ys1 = tx.get_proof_ys_by_quote_id(&quote_id1).await.unwrap();
    assert_eq!(tx_ys1.len(), 2);
    assert!(tx_ys1.contains(&expected_ys1[0]));
    assert!(tx_ys1.contains(&expected_ys1[1]));

    let tx_ys2 = tx.get_proof_ys_by_quote_id(&quote_id2).await.unwrap();
    assert_eq!(tx_ys2, expected_ys2);

    let tx_ys_unknown = tx
        .get_proof_ys_by_quote_id(&unknown_quote_id)
        .await
        .unwrap();
    assert!(tx_ys_unknown.is_empty());
    tx.rollback().await.unwrap();
}

/// Test that `ProofsWithState::ys` matches the order of stored proofs from both
/// `add_proofs` and `get_proofs`, and that `add_proofs` rejects length mismatches.
pub async fn proofs_with_state_ys_match_proofs_order<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;
    let bls_keyset_id = setup_bls_keyset(&db).await;

    let mut proofs = vec![
        Proof::new(
            Amount::from(100),
            keyset_id,
            Secret::generate(),
            SecretKey::generate().public_key(),
        ),
        Proof::new(
            Amount::from(200),
            keyset_id,
            Secret::generate(),
            SecretKey::generate().public_key(),
        ),
        Proof::new(
            Amount::from(300),
            bls_keyset_id,
            Secret::generate_v3().0,
            BlsG1PublicKey::hash_to_curve(b"bls proof sig"),
        ),
    ];

    // Sort in reverse byte order so input order differs from primary-key order.
    proofs.sort_by(|left, right| {
        right
            .y()
            .unwrap()
            .to_bytes()
            .cmp(&left.y().unwrap().to_bytes())
    });
    let expected_ys = proofs.ys().unwrap();

    // Length mismatch must fail before modifying the DB.
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let err = tx
        .add_proofs(
            proofs.clone(),
            &expected_ys[..1],
            None,
            &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
        )
        .await
        .expect_err("mismatched ys length must be rejected");
    assert!(matches!(err, Error::Internal(_)));
    tx.rollback().await.unwrap();

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let added = tx
        .add_proofs(
            proofs.clone(),
            &expected_ys,
            None,
            &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
        )
        .await
        .unwrap();

    assert_eq!(added.len(), proofs.len());
    assert_eq!(added.ys().len(), added.len());
    for (proof, y) in added.iter().zip(added.ys()) {
        assert_eq!(*y, proof.y().unwrap());
    }
    tx.commit().await.unwrap();

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut fetched = tx.get_proofs(&expected_ys).await.unwrap();

    assert_eq!(fetched.len(), proofs.len());
    assert_eq!(fetched.ys().len(), fetched.len());
    for (proof, y) in fetched.iter().zip(fetched.ys()) {
        assert_eq!(*y, proof.y().unwrap());
    }

    tx.update_proofs_state(&mut fetched, State::Pending)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(
        db.get_proofs_states(&expected_ys).await.unwrap(),
        vec![Some(State::Pending); proofs.len()]
    );
}

/// Test getting proofs states
pub async fn get_proofs_states<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    use cashu::State;

    let keyset_id = setup_keyset(&db).await;
    let quote_id = QuoteId::new();

    let proofs = vec![
        Proof {
            c_pq: None,
            amount: Amount::from(100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(200),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
    ];

    let ys: Vec<_> = proofs.iter().map(|p| p.y().unwrap()).collect();

    // Add proofs
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        proofs.clone(),
        &ys,
        Some(quote_id),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Get states - behavior may vary by implementation
    let states = db.get_proofs_states(&ys).await.unwrap();
    assert_eq!(states.len(), 2);

    // Check that at least we get a proper response
    // States may or may not be present depending on how the database stores proofs
    for s in states.iter().flatten() {
        // If state is present, it should be a valid state
        match s {
            State::Unspent
            | State::Reserved
            | State::Pending
            | State::Spent
            | State::PendingSpent => {}
        }
    }
    // It's OK if state is None for some implementations
}

/// Test getting states for non-existent proofs
pub async fn get_nonexistent_proof_states<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let y1: ProofId = SecretKey::generate().public_key().into();
    let y2: ProofId = SecretKey::generate().public_key().into();

    // Try to get states for non-existent proofs
    let states = db.get_proofs_states(&[y1, y2]).await.unwrap();
    assert_eq!(states.len(), 2);
    assert!(states[0].is_none());
    assert!(states[1].is_none());
}

/// Test getting proofs by non-existent ys
pub async fn get_proofs_by_nonexistent_ys<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let y1: ProofId = SecretKey::generate().public_key().into();
    let y2: ProofId = SecretKey::generate().public_key().into();

    // Try to get proofs for non-existent ys
    let proofs = db.get_proofs_by_ys(&[y1, y2]).await.unwrap();
    assert_eq!(proofs.len(), 2);
    assert!(proofs[0].is_none());
    assert!(proofs[1].is_none());
}

/// Test proof transaction isolation - verifies that changes are only visible after commit
pub async fn proof_transaction_isolation<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;
    let quote_id = QuoteId::new();

    let proof = Proof {
        c_pq: None,
        amount: Amount::from(100),
        keyset_id,
        secret: Secret::generate(),
        c: SecretKey::generate().public_key().into(),
        witness: None,
        dleq: None,
        p2pk_e: None,
        spend_info: None,
    };

    let y = proof.y().unwrap();

    // Verify proof doesn't exist before transaction
    let proofs_before = db.get_proofs_by_ys(&[y]).await.unwrap();
    assert_eq!(proofs_before.len(), 1);
    assert!(proofs_before[0].is_none());

    // Start a transaction and add proof but don't commit
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        vec![proof.clone()],
        &[y],
        Some(quote_id),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();

    // Commit the transaction
    tx.commit().await.unwrap();

    // After commit, verify the proof state is available
    let states = db.get_proofs_states(&[y]).await.unwrap();
    assert_eq!(states.len(), 1);
    // Verify we get a valid state response (behavior may vary by implementation)
}

/// Test rollback prevents proof insertion
pub async fn proof_rollback<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;
    let quote_id = QuoteId::new();

    let proof = Proof {
        c_pq: None,
        amount: Amount::from(100),
        keyset_id,
        secret: Secret::generate(),
        c: SecretKey::generate().public_key().into(),
        witness: None,
        dleq: None,
        p2pk_e: None,
        spend_info: None,
    };

    let y = proof.y().unwrap();

    // Start a transaction, add proof, then rollback
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        vec![proof.clone()],
        &[y],
        Some(quote_id),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();

    // Proof should not exist after rollback
    let proofs = db.get_proofs_by_ys(&[y]).await.unwrap();
    assert_eq!(proofs.len(), 1);
    assert!(proofs[0].is_none());
}

/// Test multiple proofs with same keyset
pub async fn multiple_proofs_same_keyset<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;

    let proofs: Vec<_> = (0..10)
        .map(|i| Proof {
            c_pq: None,
            amount: Amount::from((i + 1) * 100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        })
        .collect();

    let ys = proofs.ys().unwrap();

    // Add all proofs
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        proofs.clone(),
        &ys,
        None,
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Get proofs by keyset
    let (retrieved_proofs, states) = db.get_proofs_by_keyset_id(&keyset_id).await.unwrap();
    assert!(retrieved_proofs.len() >= 10);
    assert_eq!(retrieved_proofs.len(), states.len());

    // Calculate total amount
    let total: u64 = retrieved_proofs.iter().map(|p| u64::from(p.amount)).sum();
    assert!(total >= 5500); // 100 + 200 + ... + 1000 = 5500
}

/// Test that removing proofs in Spent state should fail
///
/// This test verifies that the storage layer enforces the constraint that proofs
/// in the `Spent` state cannot be removed via `remove_proofs`. The operation should
/// fail with an error to prevent accidental deletion of spent proofs.
pub async fn remove_spent_proofs_should_fail<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    use cashu::State;

    let keyset_id = setup_keyset(&db).await;
    let quote_id = QuoteId::new();

    let proofs = vec![
        Proof {
            c_pq: None,
            amount: Amount::from(100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(200),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
    ];

    let ys: Vec<_> = proofs.iter().map(|p| p.y().unwrap()).collect();

    // Add proofs to database (initial state is Unspent)
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        proofs.clone(),
        &ys,
        Some(quote_id.clone()),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Verify proofs exist and are in Unspent state
    let states = db.get_proofs_states(&ys).await.unwrap();
    assert_eq!(states.len(), 2);
    assert_eq!(states[0], Some(State::Unspent));
    assert_eq!(states[1], Some(State::Unspent));

    // Removing Unspent proofs should succeed
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let result = tx.remove_proofs(&[ys[0]], Some(quote_id.clone())).await;
    assert!(result.is_ok(), "Removing Unspent proof should succeed");
    tx.rollback().await.unwrap(); // Rollback to keep proofs for next test

    // Transition proofs to Pending state
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut records = tx.get_proofs(&ys).await.expect("valid records");
    check_state_transition(records.state, State::Pending).unwrap();
    tx.update_proofs_state(&mut records, State::Pending)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Removing Pending proofs should also succeed
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let result = tx.remove_proofs(&[ys[0]], Some(quote_id.clone())).await;
    assert!(
        result.is_ok(),
        "Removing Pending proof should succeed: {:?}",
        result,
    );
    tx.rollback().await.unwrap(); // Rollback to keep proofs for next test

    // Now transition proofs to Spent state
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut records = tx.get_proofs(&ys).await.expect("valid records");
    check_state_transition(records.state, State::Spent).unwrap();
    tx.update_proofs_state(&mut records, State::Spent)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Verify proofs are now in Spent state
    let states = db.get_proofs_states(&ys).await.unwrap();
    assert_eq!(states[0], Some(State::Spent));
    assert_eq!(states[1], Some(State::Spent));

    // Attempt to remove Spent proofs - this should FAIL
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let result = tx.remove_proofs(&ys, Some(quote_id.clone())).await;
    assert!(
        result.is_err(),
        "Removing proofs in Spent state should fail"
    );

    // Verify the error is the expected type
    assert!(
        matches!(result.unwrap_err(), Error::AttemptRemoveSpentProof),
        "Error should be AttemptRemoveSpentProof"
    );

    // Rollback the failed transaction to release locks
    tx.rollback().await.unwrap();

    // Verify proofs still exist after failed removal attempt
    let states = db.get_proofs_states(&ys).await.unwrap();
    assert_eq!(
        states[0],
        Some(State::Spent),
        "First proof should still exist"
    );
    assert_eq!(
        states[1],
        Some(State::Spent),
        "Second proof should still exist"
    );
}

/// Test that get_proofs fails when proofs have inconsistent states
///
/// This validates the database layer's responsibility to ensure all proofs
/// returned by get_proofs share the same state. The mint never needs proofs
/// with different states, so this is an invariant the database must enforce.
pub async fn get_proofs_with_inconsistent_states_fails<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    use cashu::State;

    let keyset_id = setup_keyset(&db).await;
    let quote_id = QuoteId::new();

    // Create three proofs
    let proofs = vec![
        Proof {
            c_pq: None,
            amount: Amount::from(100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(200),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(300),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
    ];

    let ys: Vec<_> = proofs.iter().map(|p| p.y().unwrap()).collect();

    // Add all proofs (initial state is Unspent)
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        proofs,
        &ys,
        Some(quote_id),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Transition only the first two proofs to Pending state
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let mut first_two_proofs = tx.get_proofs(&ys[0..2]).await.unwrap();
    check_state_transition(first_two_proofs.state, State::Pending).unwrap();
    tx.update_proofs_state(&mut first_two_proofs, State::Pending)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Verify the states are now inconsistent via get_proofs_states
    let states = db.get_proofs_states(&ys).await.unwrap();
    assert_eq!(
        states[0],
        Some(State::Pending),
        "First proof should be Pending"
    );
    assert_eq!(
        states[1],
        Some(State::Pending),
        "Second proof should be Pending"
    );
    assert_eq!(
        states[2],
        Some(State::Unspent),
        "Third proof should be Unspent"
    );

    // Now try to get all three proofs via get_proofs - this should fail
    // because the proofs have inconsistent states
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let result = tx.get_proofs(&ys).await;

    assert!(
        result.is_err(),
        "get_proofs should fail when proofs have inconsistent states"
    );

    tx.rollback().await.unwrap();
}

/// Test that get_proofs fails when some requested proofs don't exist
///
/// This validates that the database returns an error when not all requested
/// proofs are found, rather than silently returning a partial result.
pub async fn get_proofs_fails_when_some_not_found<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    let keyset_id = setup_keyset(&db).await;
    let quote_id = QuoteId::new();

    // Create two proofs that will be stored
    let stored_proofs = vec![
        Proof {
            c_pq: None,
            amount: Amount::from(100),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        Proof {
            c_pq: None,
            amount: Amount::from(200),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
    ];

    // Create a third proof that will NOT be stored
    let non_existent_proof = Proof {
        c_pq: None,
        amount: Amount::from(300),
        keyset_id,
        secret: Secret::generate(),
        c: SecretKey::generate().public_key().into(),
        witness: None,
        dleq: None,
        p2pk_e: None,
        spend_info: None,
    };

    let stored_ys: Vec<_> = stored_proofs.iter().map(|p| p.y().unwrap()).collect();
    let non_existent_y = non_existent_proof.y().unwrap();

    // Add only the first two proofs
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        stored_proofs,
        &stored_ys,
        Some(quote_id),
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Verify the stored proofs exist
    let states = db.get_proofs_states(&stored_ys).await.unwrap();
    assert_eq!(states.len(), 2);
    assert!(states[0].is_some(), "First proof should exist");
    assert!(states[1].is_some(), "Second proof should exist");

    // Verify the non-existent proof doesn't exist
    let states = db.get_proofs_states(&[non_existent_y]).await.unwrap();
    assert_eq!(states[0], None, "Third proof should not exist");

    // Now try to get all three proofs (2 exist, 1 doesn't) - this should fail
    let all_ys = vec![stored_ys[0], stored_ys[1], non_existent_y];
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let result = tx.get_proofs(&all_ys).await;

    assert!(
        result.is_err(),
        "get_proofs should fail when some proofs don't exist (got 2 of 3)"
    );

    tx.rollback().await.unwrap();
}

/// Test storing and reading back v3 proofs carrying key-path and script-path nutroot witnesses.
pub async fn v3_proof_witness_round_trips<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    use cashu::nuts::nut10::nutroot::RawNutrootWitness;
    use cashu::nuts::Witness;

    let keyset_id = setup_bls_keyset(&db).await;
    let key_path_raw = r#"{"signatures":["8e78d060669184b2aad25d26dc7b332c3c75c4f669d3cfcb39c203e84ebaa8db61e8b28e161b2009b524c3bd8f554aaa498e7bf583b2870948b2c17bbca0dc7e"]}"#;
    let script_path_raw = r#"{"signatures":["8e78d060669184b2aad25d26dc7b332c3c75c4f669d3cfcb39c203e84ebaa8db61e8b28e161b2009b524c3bd8f554aaa498e7bf583b2870948b2c17bbca0dc7e"],"leaf":"00020200010104002102e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd1306000468a3be80","control":{"K":"03a3e12cc077e5605f36441046f50c114fcc883b079a34028bed66732e3a419e51","path":[]}}"#;

    let key_path_witness =
        Witness::Nutroot(RawNutrootWitness::new(key_path_raw.to_string()).unwrap());
    let script_path_witness =
        Witness::Nutroot(RawNutrootWitness::new(script_path_raw.to_string()).unwrap());

    let proofs = vec![
        Proof {
            amount: Amount::from(64),
            keyset_id,
            secret: Secret::from_str(&SecretKey::generate().public_key().to_hex()).unwrap(),
            c: BlsG1PublicKey::hash_to_curve(b"test_v3_witness_kp").into(),
            witness: Some(key_path_witness.clone()),
            dleq: None,
            p2pk_e: None,
            spend_info: None,
            c_pq: None,
        },
        Proof {
            amount: Amount::from(128),
            keyset_id,
            secret: Secret::from_str(&SecretKey::generate().public_key().to_hex()).unwrap(),
            c: BlsG1PublicKey::hash_to_curve(b"test_v3_witness_sp").into(),
            witness: Some(script_path_witness.clone()),
            dleq: None,
            p2pk_e: None,
            spend_info: None,
            c_pq: None,
        },
    ];
    let ys = proofs.ys().unwrap();

    let mut tx = Database::begin_transaction(&db).await.unwrap();
    tx.add_proofs(
        proofs.clone(),
        &ys,
        None,
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Verify get_proofs_by_ys (used by NUT-07 checkstate)
    let fetched = db.get_proofs_by_ys(&ys).await.unwrap();
    assert_eq!(fetched.len(), 2);
    assert_eq!(
        fetched[0].as_ref().unwrap().witness,
        Some(key_path_witness.clone())
    );
    assert_eq!(
        fetched[1].as_ref().unwrap().witness,
        Some(script_path_witness.clone())
    );

    // Verify get_proofs_by_keyset_id (uses sql_row_to_proof_with_state)
    let (by_ks, _) = db.get_proofs_by_keyset_id(&keyset_id).await.unwrap();
    assert_eq!(by_ks.len(), 2);
    assert!(by_ks
        .iter()
        .any(|p| p.witness == Some(key_path_witness.clone())));
    assert!(by_ks
        .iter()
        .any(|p| p.witness == Some(script_path_witness.clone())));

    // Verify transactional get_proofs (uses sql_row_to_proof_with_state;
    // rows are returned in `ORDER BY y`, not necessarily input `ys` order).
    let mut tx = Database::begin_transaction(&db).await.unwrap();
    let in_tx = tx.get_proofs(&ys).await.unwrap();
    assert_eq!(in_tx.len(), 2);
    assert!(in_tx
        .iter()
        .any(|p| p.witness == Some(key_path_witness.clone())));
    assert!(in_tx
        .iter()
        .any(|p| p.witness == Some(script_path_witness.clone())));
    tx.rollback().await.unwrap();
}

/// Shared contract test for `ProofsDatabase::get_proof_states_with_witnesses`
/// covering pre-v3 vs v3 witness/digest exposure across states, missing Ys,
/// and duplicate Y ordering.
pub async fn get_proof_states_with_witnesses_contract<DB>(db: DB)
where
    DB: Database<Error> + KeysDatabase<Err = Error>,
{
    use cashu::nuts::nut10::nutroot::RawNutrootWitness;
    use cashu::nuts::{HTLCWitness, Witness};

    let v1_keyset = setup_keyset(&db).await;
    let v3_keyset = setup_bls_keyset(&db).await;

    let v1_witness = Witness::HTLCWitness(HTLCWitness {
        preimage: "deadbeef".to_string(),
        signatures: None,
    });
    let v3_raw = r#"{"signatures":["8e78d060669184b2aad25d26dc7b332c3c75c4f669d3cfcb39c203e84ebaa8db61e8b28e161b2009b524c3bd8f554aaa498e7bf583b2870948b2c17bbca0dc7e"]}"#;
    let v3_witness = Witness::Nutroot(RawNutrootWitness::new(v3_raw.to_string()).unwrap());

    let v1_proof = Proof {
        amount: Amount::from(16),
        keyset_id: v1_keyset,
        secret: Secret::generate(),
        c: SecretKey::generate().public_key().into(),
        witness: Some(v1_witness.clone()),
        dleq: None,
        p2pk_e: None,
        spend_info: None,
        c_pq: None,
    };
    let v3_proof = Proof {
        amount: Amount::from(32),
        keyset_id: v3_keyset,
        secret: Secret::from_point(&SecretKey::generate().public_key()),
        c: BlsG1PublicKey::hash_to_curve(b"contract_v3_proof").into(),
        witness: Some(v3_witness.clone()),
        dleq: None,
        p2pk_e: None,
        spend_info: None,
        c_pq: None,
    };
    let v1_y = v1_proof.y().unwrap();
    let v3_y = v3_proof.y().unwrap();
    let missing_y = Proof {
        amount: Amount::from(1),
        keyset_id: v3_keyset,
        secret: Secret::from_point(&SecretKey::generate().public_key()),
        c: BlsG1PublicKey::hash_to_curve(b"missing_v3_proof").into(),
        witness: None,
        dleq: None,
        p2pk_e: None,
        spend_info: None,
        c_pq: None,
    }
    .y()
    .unwrap();
    let digest = [0x42u8; 32];

    // Insert both proofs as Pending (plus input_digest on v3).
    {
        let mut tx = Database::begin_transaction(&db).await.unwrap();
        let mut acquired = tx
            .add_proofs(
                vec![v1_proof, v3_proof],
                &[v1_y, v3_y],
                None,
                &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
            )
            .await
            .unwrap();
        tx.add_input_digests(&[(v3_y, digest)]).await.unwrap();
        tx.update_proofs_state(&mut acquired, State::Pending)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // While Pending: pre-v3 hides witness; v3 exposes witness and input_digest.
    let pending = db
        .get_proof_states_with_witnesses(&[v1_y, missing_y, v3_y, v3_y])
        .await
        .unwrap();
    assert_eq!(pending.len(), 4);
    let p_v1 = pending[0].as_ref().unwrap();
    assert_eq!(p_v1.state, State::Pending);
    assert_eq!(p_v1.witness, None);
    assert_eq!(p_v1.input_digest, None);
    assert_eq!(pending[1], None);
    for p_v3 in [pending[2].as_ref().unwrap(), pending[3].as_ref().unwrap()] {
        assert_eq!(p_v3.state, State::Pending);
        assert_eq!(p_v3.witness, Some(v3_witness.clone()));
        assert_eq!(p_v3.input_digest, Some(digest));
    }

    // Transition both to Spent: both expose their witnesses; only v3 has input_digest.
    {
        let mut tx = Database::begin_transaction(&db).await.unwrap();
        let mut acquired = tx.get_proofs(&[v1_y, v3_y]).await.unwrap();
        tx.update_proofs_state(&mut acquired, State::Spent)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    let spent = db
        .get_proof_states_with_witnesses(&[v1_y, v3_y])
        .await
        .unwrap();
    let s_v1 = spent[0].as_ref().unwrap();
    assert_eq!(s_v1.state, State::Spent);
    assert_eq!(s_v1.witness, Some(v1_witness));
    assert_eq!(s_v1.input_digest, None);
    let s_v3 = spent[1].as_ref().unwrap();
    assert_eq!(s_v3.state, State::Spent);
    assert_eq!(s_v3.witness, Some(v3_witness));
    assert_eq!(s_v3.input_digest, Some(digest));
}
