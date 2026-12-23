//! SQLite accounting upgrade, restart and atomicity coverage.

use std::str::FromStr;

use cdk_common::database::{MintDatabase, MintSignaturesDatabase};
use cdk_common::{Amount, BlindSignature, Id, SecretKey};
use cdk_sql_common::pool::Pool;
use cdk_sql_common::stmt::{query, Column};

use super::MintSqliteDatabase;
use crate::common::{Config, SqliteConnectionManager};

#[tokio::test]
async fn accounting_upgrade_restart_and_overflow_retry() {
    let path = std::env::temp_dir().join(format!("cdk-accounting-{}.sqlite", uuid::Uuid::new_v4()));
    #[cfg(not(feature = "sqlcipher"))]
    let config: Config = (&path).into();
    #[cfg(feature = "sqlcipher")]
    let config: Config = (path.clone(), "test".parse().expect("non-empty key")).into();
    let db = MintSqliteDatabase::new(config.clone()).await.unwrap();
    let pool = Pool::<SqliteConnectionManager>::new(config.clone());
    let conn = pool.get().await.unwrap();
    query(
        "DROP VIEW keyset_accounting_totals; DROP TABLE keyset_accounting;
        INSERT INTO keyset_amounts (keyset_id, total_issued, total_redeemed, fee_collected)
        VALUES ('00916bbf7ef91a36', 1099511627776, 100, 3)",
    )
    .unwrap()
    .batch(&*conn)
    .await
    .unwrap();
    query(include_str!("../../../../cdk-sql-common/src/mint/migrations/sqlite/20261118000000_add_keyset_accounting.sql"))
        .unwrap().batch(&*conn).await.unwrap();
    let id = Id::from_str("00916bbf7ef91a36").unwrap();
    let mut tx = db.begin_transaction().await.unwrap();
    tx.add_blind_signatures(
        &[SecretKey::generate().public_key()],
        &[BlindSignature {
            amount: Amount::from(128),
            keyset_id: id,
            c: SecretKey::generate().public_key(),
            dleq: None,
        }],
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    db.close().await.unwrap();
    let db = MintSqliteDatabase::new(config).await.unwrap();
    assert_eq!(
        db.get_total_issued().await.unwrap()[&id],
        Amount::from((1_u64 << 40) + 128)
    );
    assert_eq!(db.flush_keyset_accounting(10).await.unwrap(), 1);
    assert_eq!(
        query("SELECT fee_collected FROM keyset_accounting_totals")
            .unwrap()
            .pluck(&*conn)
            .await
            .unwrap(),
        Some(Column::Integer(3))
    );

    query("INSERT INTO keyset_amounts (keyset_id, total_issued) VALUES ('a', 10), ('z', 9223372036854775807);
        INSERT INTO keyset_accounting (event_id, keyset_id, total_issued) VALUES ('0', 'z', 1), ('a', 'a', 1)")
        .unwrap().batch(&*conn).await.unwrap();
    // An overflowing keyset with an earlier event_id must not block healthy keysets, even at batch_size = 1.
    assert_eq!(db.flush_keyset_accounting(1).await.unwrap(), 1);
    assert_eq!(
        query("SELECT total_issued FROM keyset_amounts WHERE keyset_id = 'a'")
            .unwrap()
            .pluck(&*conn)
            .await
            .unwrap(),
        Some(Column::Integer(11))
    );
    assert_eq!(
        query("SELECT COUNT(*) FROM keyset_accounting")
            .unwrap()
            .pluck(&*conn)
            .await
            .unwrap(),
        Some(Column::Integer(1))
    );
    // When only overflowing events remain, flush reports an error and retains them.
    assert!(db.flush_keyset_accounting(10).await.is_err());

    // Partial headroom: apply what fits for 'z' and healthy 'a', retaining only the overflowing event.
    query("UPDATE keyset_amounts SET total_issued = 9223372036854775802 WHERE keyset_id = 'z';
        DELETE FROM keyset_accounting WHERE event_id = '0';
        INSERT INTO keyset_accounting (event_id, keyset_id, total_issued) VALUES ('1', 'z', 3), ('2', 'z', 4), ('3', 'a', 2)")
        .unwrap().batch(&*conn).await.unwrap();
    assert_eq!(db.flush_keyset_accounting(10).await.unwrap(), 2);
    assert_eq!(
        query("SELECT total_issued FROM keyset_amounts WHERE keyset_id = 'a'")
            .unwrap()
            .pluck(&*conn)
            .await
            .unwrap(),
        Some(Column::Integer(13))
    );
    assert_eq!(
        query("SELECT total_issued FROM keyset_amounts WHERE keyset_id = 'z'")
            .unwrap()
            .pluck(&*conn)
            .await
            .unwrap(),
        Some(Column::Integer(9_223_372_036_854_775_805))
    );
    assert_eq!(
        query("SELECT COUNT(*) FROM keyset_accounting")
            .unwrap()
            .pluck(&*conn)
            .await
            .unwrap(),
        Some(Column::Integer(1))
    );
    assert!(db.flush_keyset_accounting(10).await.is_err());

    // Once headroom is restored, the retained event flushes cleanly.
    query("UPDATE keyset_amounts SET total_issued = 0 WHERE keyset_id = 'z'")
        .unwrap()
        .execute(&*conn)
        .await
        .unwrap();
    assert_eq!(db.flush_keyset_accounting(10).await.unwrap(), 1);
    assert_eq!(
        query("SELECT total_issued FROM keyset_amounts WHERE keyset_id = 'z'")
            .unwrap()
            .pluck(&*conn)
            .await
            .unwrap(),
        Some(Column::Integer(4))
    );
    assert!(db.flush_keyset_accounting(0).await.is_err());
    db.close().await.unwrap();
    drop(conn);
    pool.close().await.unwrap();
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn spent_proof_accounting_rejects_overflow_without_float_promotion() {
    use cdk_common::mint::Operation;
    use cdk_common::secret::Secret;
    use cdk_common::{Proof, State};

    let path = std::env::temp_dir().join(format!(
        "cdk-accounting-proof-overflow-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    #[cfg(not(feature = "sqlcipher"))]
    let config: Config = (&path).into();
    #[cfg(feature = "sqlcipher")]
    let config: Config = (path.clone(), "test".parse().expect("non-empty key")).into();
    let db = MintSqliteDatabase::new(config).await.unwrap();
    let id = Id::from_str("00916bbf7ef91a36").unwrap();
    let proofs = vec![
        Proof {
            amount: Amount::from(i64::MAX as u64 - 1),
            keyset_id: id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key(),
            witness: None,
            dleq: None,
            p2pk_e: None,
        },
        Proof {
            amount: Amount::from(10),
            keyset_id: id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key(),
            witness: None,
            dleq: None,
            p2pk_e: None,
        },
    ];
    let operation = Operation::new_swap(Amount::from(1), Amount::from(1), Amount::ZERO);
    let mut tx = db.begin_transaction().await.unwrap();
    let mut acquired = tx.add_proofs(proofs, None, &operation).await.unwrap();
    let err = tx
        .update_proofs_state(&mut acquired, State::Spent)
        .await
        .expect_err("redeemed sum exceeding i64::MAX must fail instead of promoting to REAL");
    assert!(err.to_string().contains("overflow"), "{err}");
    tx.rollback().await.unwrap();
    assert_eq!(db.flush_keyset_accounting(10).await.unwrap(), 0);
    db.close().await.unwrap();
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn accounting_batch_exceeds_sqlite_parameter_limit() {
    const EVENTS: usize = 32_767;

    let path = std::env::temp_dir().join(format!(
        "cdk-accounting-large-batch-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    #[cfg(not(feature = "sqlcipher"))]
    let config: Config = (&path).into();
    #[cfg(feature = "sqlcipher")]
    let config: Config = (path.clone(), "test".parse().expect("non-empty key")).into();
    let db = MintSqliteDatabase::new(config.clone()).await.unwrap();
    let pool = Pool::<SqliteConnectionManager>::new(config);
    let conn = pool.get().await.unwrap();
    query(
        "WITH RECURSIVE events(n) AS (
        SELECT 1 UNION ALL SELECT n + 1 FROM events WHERE n < :events
    ) INSERT INTO keyset_accounting (event_id, keyset_id, total_issued)
      SELECT CAST(n AS TEXT), '00916bbf7ef91a36', 1 FROM events",
    )
    .unwrap()
    .bind("events", i64::try_from(EVENTS).unwrap())
    .execute(&*conn)
    .await
    .unwrap();

    // Fail late in the ordered event batch, after earlier deletes can succeed.
    query(
        "CREATE TRIGGER reject_accounting_delete BEFORE DELETE ON keyset_accounting
        WHEN OLD.event_id = '999' BEGIN SELECT RAISE(ABORT, 'accounting deletion failed'); END",
    )
    .unwrap()
    .batch(&*conn)
    .await
    .unwrap();
    let error = db
        .flush_keyset_accounting(EVENTS)
        .await
        .expect_err("deletion must fail");
    assert!(error.to_string().contains("accounting deletion failed"));
    // This write waits for rollback of every earlier delete and totals update.
    query("DROP TRIGGER reject_accounting_delete")
        .unwrap()
        .execute(&*conn)
        .await
        .unwrap();
    assert_eq!(
        query("SELECT COUNT(*) FROM keyset_accounting")
            .unwrap()
            .pluck(&*conn)
            .await
            .unwrap(),
        Some(Column::Integer(EVENTS as i64))
    );
    assert_eq!(
        query("SELECT COUNT(*) FROM keyset_amounts")
            .unwrap()
            .pluck(&*conn)
            .await
            .unwrap(),
        Some(Column::Integer(0))
    );

    assert_eq!(db.flush_keyset_accounting(EVENTS).await.unwrap(), EVENTS);
    assert_eq!(
        query("SELECT COUNT(*) FROM keyset_accounting")
            .unwrap()
            .pluck(&*conn)
            .await
            .unwrap(),
        Some(Column::Integer(0))
    );
    assert_eq!(
        db.get_total_issued().await.unwrap()[&Id::from_str("00916bbf7ef91a36").unwrap()],
        Amount::from(EVENTS as u64)
    );
    assert_eq!(db.flush_keyset_accounting(EVENTS).await.unwrap(), 0);

    db.close().await.unwrap();
    drop(conn);
    pool.close().await.unwrap();
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn overflowing_keyset_does_not_fail_totals_reads_for_healthy_keysets() {
    use cdk_common::database::MintProofsDatabase;

    let path = std::env::temp_dir().join(format!(
        "cdk-accounting-overflow-read-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    #[cfg(not(feature = "sqlcipher"))]
    let config: Config = (&path).into();
    #[cfg(feature = "sqlcipher")]
    let config: Config = (path.clone(), "test".parse().expect("non-empty key")).into();
    let db = MintSqliteDatabase::new(config.clone()).await.unwrap();
    let pool = Pool::<SqliteConnectionManager>::new(config);
    let conn = pool.get().await.unwrap();

    let healthy = Id::from_str("00916bbf7ef91a36").unwrap();
    let over_i64 = Id::from_str("00916bbf7ef91a37").unwrap();
    let over_u64 = Id::from_str("00916bbf7ef91a38").unwrap();
    query(
        "INSERT INTO keyset_amounts (keyset_id, total_issued, total_redeemed, fee_collected) VALUES
            ('00916bbf7ef91a36', 10, 4, 1),
            ('00916bbf7ef91a37', 9223372036854775807, 5, 2),
            ('00916bbf7ef91a38', 9223372036854775807, 6, 3);
         INSERT INTO keyset_accounting (event_id, keyset_id, total_issued, total_redeemed, fee_collected) VALUES
            ('e1', '00916bbf7ef91a36', 3, 2, 1),
            ('e2', '00916bbf7ef91a37', 1, 0, 0),
            ('e3', '00916bbf7ef91a38', 9223372036854775807, 0, 0),
            ('e4', '00916bbf7ef91a38', 9223372036854775807, 0, 0);",
    )
    .unwrap()
    .batch(&*conn)
    .await
    .unwrap();

    // Direct view reads must succeed for healthy keysets and report NULL on overflowing columns.
    let rows = query(
        "SELECT keyset_id, total_issued, total_redeemed, fee_collected
         FROM keyset_accounting_totals
         ORDER BY keyset_id",
    )
    .unwrap()
    .fetch_all(&*conn)
    .await
    .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0],
        vec![
            Column::Text(healthy.to_string()),
            Column::Integer(13),
            Column::Integer(6),
            Column::Integer(2),
        ]
    );
    assert_eq!(
        rows[1],
        vec![
            Column::Text(over_i64.to_string()),
            Column::Null,
            Column::Integer(5),
            Column::Integer(2),
        ]
    );
    assert_eq!(
        rows[2],
        vec![
            Column::Text(over_u64.to_string()),
            Column::Null,
            Column::Integer(6),
            Column::Integer(3),
        ]
    );

    // Rust APIs stay readable for healthy keysets, report exact u64 totals up
    // to u64::MAX, and omit only entries whose sum exceeds u64::MAX.
    let issued = db.get_total_issued().await.unwrap();
    assert_eq!(issued.get(&healthy), Some(&Amount::from(13)));
    assert_eq!(
        issued.get(&over_i64),
        Some(&Amount::from(i64::MAX as u64 + 1))
    );
    assert_eq!(issued.get(&over_u64), None);

    let redeemed = db.get_total_redeemed().await.unwrap();
    assert_eq!(redeemed.get(&healthy), Some(&Amount::from(6)));
    assert_eq!(redeemed.get(&over_i64), Some(&Amount::from(5)));
    assert_eq!(redeemed.get(&over_u64), Some(&Amount::from(6)));

    db.close().await.unwrap();
    drop(conn);
    pool.close().await.unwrap();
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn idle_sqlite_flush_does_not_take_write_lock() {
    use std::time::Duration;

    let path = std::env::temp_dir().join(format!(
        "cdk-accounting-idle-lock-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    #[cfg(not(feature = "sqlcipher"))]
    let config: Config = (&path).into();
    #[cfg(feature = "sqlcipher")]
    let config: Config = (path.clone(), "test".parse().expect("non-empty key")).into();
    let db = MintSqliteDatabase::new(config.clone()).await.unwrap();
    let pool = Pool::<SqliteConnectionManager>::new(config);
    let holder = pool.get().await.unwrap();

    query("BEGIN IMMEDIATE")
        .unwrap()
        .execute(&*holder)
        .await
        .unwrap();
    let flushed = tokio::time::timeout(Duration::from_secs(1), db.flush_keyset_accounting(10))
        .await
        .expect("idle flush must not wait for SQLite write lock")
        .unwrap();
    assert_eq!(flushed, 0);
    query("ROLLBACK").unwrap().execute(&*holder).await.unwrap();

    db.close().await.unwrap();
    drop(holder);
    pool.close().await.unwrap();
    std::fs::remove_file(path).unwrap();
}
