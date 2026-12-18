//! Delegate mirror transactions on both mint databases.

use cdk::nuts::nutxx::ProofStateEvent;
use cdk::nuts::State;
use cdk_common::database::mint::{Database, DelegationDatabase, MirrorApply};
use cdk_common::database::Error;
use cdk_common::mint_url::MintUrl;
use cdk_sqlite::mint::MintSqliteDatabase;

fn event(seq: i64, proof_hash: &str, state: State) -> ProofStateEvent {
    ProofStateEvent {
        seq,
        proof_hash: proof_hash.repeat(32),
        state,
    }
}

async fn exercise_redemptions(db: &(dyn Database<Error> + Send + Sync)) {
    use cdk::nuts::nut01::{BlsSecretKey, MintPublicKey};
    use cdk::nuts::{CurrencyUnit, Id, KeySet, Keys};
    use cdk_common::database::mint::RedemptionInput;

    let issuer: MintUrl = "https://recover.example".parse().unwrap();
    let make_keyset = |unit| {
        let key = MintPublicKey::Bls(BlsSecretKey::generate().unwrap().public_key_g2());
        let keys = Keys::new([(1.into(), key)].into());
        KeySet {
            id: Id::v3_from_data(&keys, &unit, 0),
            unit,
            active: None,
            keys,
            input_fee_ppk: 0,
            final_expiry: None,
        }
    };
    let sat = make_keyset(CurrencyUnit::Sat);
    let msat = make_keyset(CurrencyUnit::Msat);
    assert!(db
        .enroll_source(&issuer, "reserve", None, &[sat.clone(), msat.clone()])
        .await
        .unwrap());
    db.apply_mirror_events(&issuer, "reserve", &[], true)
        .await
        .unwrap();
    let sat_input = RedemptionInput {
        keyset_id: sat.id,
        proof_hash: "ab".repeat(32),
        amount_msat: 1_000,
        input_fee_ppk: 0,
    };
    let msat_input = RedemptionInput {
        keyset_id: msat.id,
        proof_hash: "ac".repeat(32),
        amount_msat: 1,
        input_fee_ppk: 0,
    };
    let op1 = uuid::Uuid::now_v7();
    let op2 = uuid::Uuid::now_v7();
    let asset = "original-funding-outpoint";
    let reserve = |id, input: RedemptionInput| {
        let issuer = &issuer;
        async move {
            let mut tx = db.begin_transaction().await.unwrap();
            let result = tx
                .reserve_redemption(&id, issuer, asset, 1_000, &[input])
                .await;
            if result.is_ok() {
                tx.commit().await.unwrap();
            } else {
                tx.rollback().await.unwrap();
            }
            result
        }
    };

    reserve(op1, sat_input.clone()).await.unwrap();
    let hashes = [
        sat_input.proof_hash.clone(),
        msat_input.proof_hash.clone(),
        sat_input.proof_hash.clone(),
    ];
    assert_eq!(
        db.delegated_states(&issuer, &hashes).await.unwrap(),
        [State::Pending, State::Unspent, State::Pending]
    );
    assert!(matches!(
        reserve(op2, msat_input.clone()).await,
        Err(cdk::Error::DelegationReserveExhausted)
    ));
    assert!(matches!(
        reserve(op2, sat_input.clone()).await,
        Err(cdk::Error::TokenPending)
    ));

    let mut tx = db.begin_transaction().await.unwrap();
    tx.release_redemption(&op1).await.unwrap();
    tx.release_redemption(&op1).await.unwrap();
    tx.commit().await.unwrap();
    reserve(op2, msat_input.clone()).await.unwrap();
    let mut tx = db.begin_transaction().await.unwrap();
    tx.complete_redemption(&op2).await.unwrap();
    tx.release_redemption(&op2).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        db.delegated_states(&issuer, &hashes).await.unwrap(),
        [State::Unspent, State::Spent, State::Unspent]
    );

    // Re-enrollment and a second claim identity cannot restore allocated value.
    assert!(db
        .enroll_source(&issuer, "new", Some("reserve"), &[sat, msat])
        .await
        .unwrap());
    db.apply_mirror_events(&issuer, "new", &[], true)
        .await
        .unwrap();
    assert!(matches!(
        reserve(op1, sat_input.clone()).await,
        Err(cdk::Error::DelegationReserveExhausted)
    ));
    let mut tx = db.begin_transaction().await.unwrap();
    assert!(matches!(
        tx.reserve_redemption(&op1, &issuer, "replacement-claim", 1_000, &[sat_input])
            .await,
        Err(cdk::Error::DelegationReserveExhausted)
    ));
    tx.rollback().await.unwrap();
}

async fn exercise(db: &(dyn Database<Error> + Send + Sync)) {
    let bob: MintUrl = "https://bob.example".parse().unwrap();
    let carol: MintUrl = "https://carol.example".parse().unwrap();
    assert!(db.enroll_source(&bob, "bob", None, &[]).await.unwrap());
    assert!(db.enroll_source(&carol, "carol", None, &[]).await.unwrap());
    let pending = event(0, "fe", State::Pending);
    let spent = event(1, "fe", State::Spent);

    let (left, right) = tokio::join!(
        db.apply_mirror_events(&bob, "bob", std::slice::from_ref(&pending), true),
        db.apply_mirror_events(&bob, "bob", std::slice::from_ref(&pending), true),
    );
    assert_eq!(left.unwrap(), right.unwrap());
    assert!(db
        .enroll_source(&bob, "new", Some("bob"), &[])
        .await
        .unwrap());
    assert!(!db
        .enroll_source(&bob, "other", Some("bob"), &[])
        .await
        .unwrap());
    let initial = db.mirror_cursor(&bob).await.unwrap();
    assert_eq!(initial.seq, 0);
    assert!(!initial.bootstrapped);
    assert_eq!(
        db.apply_mirror_events(&bob, "bob", std::slice::from_ref(&spent), true)
            .await
            .unwrap(),
        MirrorApply::RegistrationChanged
    );

    // No prefix of a batch is committed if a subsequent event has a gap.
    assert_eq!(
        db.apply_mirror_events(
            &bob,
            "new",
            &[spent.clone(), event(3, "aa", State::Spent)],
            true
        )
        .await
        .unwrap(),
        MirrorApply::Gap
    );
    assert_eq!(db.mirror_cursor(&bob).await.unwrap(), initial);
    assert_eq!(
        db.mirrored_state(&bob, &pending.proof_hash).await.unwrap(),
        Some(State::Pending)
    );

    db.apply_mirror_events(&bob, "new", &[pending.clone(), spent.clone()], true)
        .await
        .unwrap();
    db.apply_mirror_events(&carol, "carol", std::slice::from_ref(&pending), true)
        .await
        .unwrap();

    // A later event may never undo spent state. The conflict suspends Bob only.
    assert_eq!(
        db.apply_mirror_events(&bob, "new", &[event(2, "fe", State::Unspent)], false)
            .await
            .unwrap(),
        MirrorApply::Suspended
    );
    assert!(db.mirror_cursor(&bob).await.unwrap().suspended);
    assert_eq!(db.mirror_cursor(&bob).await.unwrap().seq, 1);
    assert_eq!(
        db.mirrored_state(&bob, &spent.proof_hash).await.unwrap(),
        Some(State::Spent)
    );
    assert_eq!(
        db.mirrored_state(&carol, &spent.proof_hash).await.unwrap(),
        Some(State::Pending)
    );

    assert_eq!(
        db.apply_mirror_events(&carol, "carol", &[event(0, "fe", State::Spent)], false)
            .await
            .unwrap(),
        MirrorApply::Suspended
    );
    assert!(db.mirror_cursor(&carol).await.unwrap().suspended);
}

#[tokio::test]
async fn sqlite_delegate_cursor_and_suspension_survive_restart() {
    let path = std::env::temp_dir().join(format!("delegation-{}.sqlite", uuid::Uuid::new_v4()));
    let db = MintSqliteDatabase::new(path.to_str().unwrap())
        .await
        .unwrap();
    exercise(&db).await;
    exercise_redemptions(&db).await;
    db.close().await.unwrap();
    let reopened = MintSqliteDatabase::new(path.to_str().unwrap())
        .await
        .unwrap();
    let bob: MintUrl = "https://bob.example".parse().unwrap();
    let cursor = reopened.mirror_cursor(&bob).await.unwrap();
    assert_eq!(cursor.seq, 1);
    assert!(cursor.suspended);
    assert_eq!(
        reopened
            .mirrored_state(&bob, &"fe".repeat(32))
            .await
            .unwrap(),
        Some(State::Spent)
    );
    reopened.close().await.unwrap();
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
#[ignore = "requires CDK_MINTD_DATABASE_URL pointing at a PostgreSQL test server"]
async fn postgres_delegate_cursor_and_suspension() {
    use cdk_postgres::{MintPgDatabase, PgConfig};
    let url = std::env::var("CDK_MINTD_DATABASE_URL").unwrap();
    let schema = format!("delegation_{}", uuid::Uuid::new_v4().simple());
    let config = PgConfig::from(format!("{url} schema={schema}").as_str());
    let db = MintPgDatabase::new(config).await.unwrap();
    exercise(&db).await;
    exercise_redemptions(&db).await;
    db.close().await.unwrap();
}
