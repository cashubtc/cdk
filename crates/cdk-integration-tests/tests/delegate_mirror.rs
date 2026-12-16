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
    db.apply_mirror_events(&carol, "carol", &[pending.clone()], true)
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
    db.close().await.unwrap();
}
