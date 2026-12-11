use std::time::Duration;

use cdk_common::mint::MeltPaymentRequest;
use cdk_common::nut00::KnownMethod;
use cdk_common::payment::PaymentIdentifier;
use cdk_common::{
    Amount, CurrencyUnit, MeltQuoteBolt11Request, MeltQuoteRequest, MeltQuoteState, MeltRequest,
    PaymentMethod, ProofsMethods,
};
use cdk_fake_wallet::create_fake_invoice;

use super::*;
use crate::mint::melt::melt_saga::{MeltSaga, PaymentOutcome};
use crate::mint::melt::shared::rollback_melt_quote;
use crate::test_helpers::mint::{
    create_test_blinded_messages, create_test_mint, mint_test_proofs, set_fail_for, should_fail_for,
};

async fn pending_quote(db: &DynMintDatabase) -> MeltQuote {
    let invoice = create_fake_invoice(10_000, String::new());
    let mut quote = MeltQuote::new(
        None,
        MeltPaymentRequest::Bolt11 {
            bolt11: invoice.clone(),
        },
        CurrencyUnit::Sat,
        Amount::new(10, CurrencyUnit::Sat),
        Amount::new(1, CurrencyUnit::Sat),
        0,
        Some(PaymentIdentifier::PaymentHash(
            *invoice.payment_hash().as_ref(),
        )),
        None,
        PaymentMethod::Known(KnownMethod::Bolt11),
        None,
        None,
    );
    quote.state = MeltQuoteState::Pending;
    let mut tx = db.begin_transaction().await.unwrap();
    tx.add_melt_quote(quote.clone()).await.unwrap();
    tx.commit().await.unwrap();
    quote
}

#[tokio::test]
async fn expired_takeover_fences_old_owner() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let operations = crate::mint::tasks::Operations::new();
    let mut quote = pending_quote(&db).await;
    let mut owner = MeltLease::claim(&db, &mut quote, &operations)
        .await
        .unwrap()
        .unwrap();
    let stale = quote.clone();
    assert!(MeltLease::claim(&db, &mut quote, &operations)
        .await
        .unwrap()
        .is_none());
    let mut tx = db.begin_transaction().await.unwrap();
    assert!(tx
        .renew_melt_quote_lease(&quote.id, &quote.melt_lock, 0)
        .await
        .unwrap());
    tx.commit().await.unwrap();
    let mut replacement = MeltLease::claim(&db, &mut quote, &operations)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(quote.melt_lock, stale.melt_lock);
    let mut tx = db.begin_transaction().await.unwrap();
    let current = tx.get_melt_quote(&quote.id).await.unwrap().unwrap();
    assert!(matches!(
        check_melt_lease(&mut tx, &current, &stale.melt_lock).await,
        Err(Error::MeltQuoteLocked)
    ));
    tx.rollback().await.unwrap();
    owner.release().await;
    assert_eq!(
        db.get_melt_quote(&quote.id)
            .await
            .unwrap()
            .unwrap()
            .melt_lock,
        quote.melt_lock
    );
    replacement.release().await;
}

#[tokio::test]
async fn heartbeat_renews_and_release_stops_it() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let quote = pending_quote(&db).await;
    let mut tx = db.begin_transaction().await.unwrap();
    let quote = tx
        .claim_melt_quote_lease(&quote.id, "owner", 2)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    let mut lease = MeltLease::with_timing(
        db.clone(),
        &quote,
        tokio::time::Instant::now(),
        Duration::from_secs(MELT_LEASE_SECONDS),
        Duration::from_millis(10),
        Duration::from_secs(2),
        crate::mint::tasks::Operations::new(),
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let current = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
            if current.melt_lock_expires_at > quote.melt_lock_expires_at {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    lease.release().await;
    assert!(lease.is_heartbeat_finished());
    let current = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
    assert!(!current.is_locked());
    assert_eq!(current.state, MeltQuoteState::Pending);
}

#[tokio::test]
async fn transient_renewal_error_is_retried() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let quote = pending_quote(&db).await;
    let mut tx = db.begin_transaction().await.unwrap();
    let quote = tx
        .claim_melt_quote_lease(&quote.id, "owner", 2)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();

    set_fail_for("MELT_LEASE_RENEW");
    let mut lease = MeltLease::with_timing(
        db.clone(),
        &quote,
        tokio::time::Instant::now(),
        Duration::from_secs(MELT_LEASE_SECONDS),
        Duration::from_millis(10),
        Duration::from_secs(2),
        crate::mint::tasks::Operations::new(),
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let current = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
            if current.melt_lock_expires_at > quote.melt_lock_expires_at {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("renewal should succeed after the injected transient error");
    assert!(!should_fail_for("MELT_LEASE_RENEW"));
    assert!(!lease.lost.is_cancelled());
    lease.run(async { Ok(()) }).await.unwrap();
    lease.release().await;
}

#[tokio::test]
async fn budget_stops_renewal_and_times_out_work() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let operations = crate::mint::tasks::Operations::new();
    let mut quote = pending_quote(&db).await;
    let mut owner = MeltLease::claim(&db, &mut quote, &operations)
        .await
        .unwrap()
        .unwrap();
    owner.release().await;
    let mut tx = db.begin_transaction().await.unwrap();
    let quote = tx
        .claim_melt_quote_lease(&quote.id, "owner", 60)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    let mut lease = MeltLease::with_timing(
        db.clone(),
        &quote,
        tokio::time::Instant::now(),
        Duration::from_secs(MELT_LEASE_SECONDS),
        Duration::from_millis(10),
        Duration::from_millis(50),
        operations,
    );
    assert!(matches!(
        lease.run(std::future::pending::<Result<(), Error>>()).await,
        Err(Error::PendingMeltTimeout { .. })
    ));
    tokio::time::timeout(Duration::from_secs(1), async {
        while !lease.is_heartbeat_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    lease.release().await;
    assert!(!db
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap()
        .is_locked());
}

#[tokio::test]
async fn cancelled_executor_releases_its_owner() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let operations = crate::mint::tasks::Operations::new();
    let mut quote = pending_quote(&db).await;
    let lease = MeltLease::claim(&db, &mut quote, &operations)
        .await
        .unwrap()
        .unwrap();
    let task =
        tokio::spawn(async move { lease.run(std::future::pending::<Result<(), Error>>()).await });
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    // Waiting on the owner tracks both the aborted heartbeat and the unlock.
    tokio::time::timeout(Duration::from_secs(1), operations.wait_idle())
        .await
        .unwrap();
    let current = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
    assert!(!current.is_locked());
    assert_eq!(current.state, MeltQuoteState::Pending);
}

/// A lease dropped on a thread that is not inside the runtime is still
/// unlocked, on the runtime it was created on.
#[tokio::test]
async fn lease_dropped_outside_the_runtime_releases_its_owner() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let operations = crate::mint::tasks::Operations::new();
    let mut quote = pending_quote(&db).await;
    let lease = MeltLease::claim(&db, &mut quote, &operations)
        .await
        .unwrap()
        .unwrap();

    std::thread::spawn(move || {
        assert!(tokio::runtime::Handle::try_current().is_err());
        drop(lease);
    })
    .join()
    .unwrap();

    // The unlock is tracked from the moment the lease is dropped.
    assert_eq!(operations.active(), 1);
    tokio::time::timeout(Duration::from_secs(1), operations.wait_idle())
        .await
        .unwrap();
    let current = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
    assert!(!current.is_locked());
    assert_eq!(current.state, MeltQuoteState::Pending);
}

#[tokio::test]
async fn claim_cancelled_at_commit_acknowledgement_releases_the_lease() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let operations = crate::mint::tasks::Operations::new();
    let mut quote = pending_quote(&db).await;
    let quote_id = quote.id.clone();
    set_fail_for("MELT_LEASE_CLAIM_ACK");
    {
        // The flag is consumed once the commit has landed, and the claim
        // then parks. Dropping it there is a caller cancelled before the
        // database acknowledged the lease.
        let mut claim = Box::pin(MeltLease::claim(&db, &mut quote, &operations));
        tokio::time::timeout(Duration::from_secs(5), async {
            while should_fail_for("MELT_LEASE_CLAIM_ACK") {
                assert!(futures::poll!(&mut claim).is_pending());
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(1), operations.wait_idle())
        .await
        .unwrap();
    assert!(!db
        .get_melt_quote(&quote_id)
        .await
        .unwrap()
        .unwrap()
        .is_locked());
    // The quote is free for the next status check or recovery pass.
    let mut lease = MeltLease::claim(&db, &mut quote, &operations)
        .await
        .unwrap()
        .unwrap();
    lease.release().await;
}

#[tokio::test]
async fn release_cancelled_while_joining_keeps_the_heartbeat_owned() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let operations = crate::mint::tasks::Operations::new();
    let mut quote = pending_quote(&db).await;
    let mut lease = MeltLease::claim(&db, &mut quote, &operations)
        .await
        .unwrap()
        .unwrap();
    {
        // The aborted heartbeat has not run yet, so the first poll parks on
        // the join. Dropping the future there is a cancelled caller.
        let mut release = Box::pin(lease.release());
        assert!(futures::poll!(&mut release).is_pending());
    }
    assert!(lease.heartbeat.is_some());
    assert!(!lease.released);
    drop(lease);
    tokio::time::timeout(Duration::from_secs(1), operations.wait_idle())
        .await
        .unwrap();
    assert!(!db
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap()
        .is_locked());
}

#[tokio::test]
async fn lost_lease_stops_work() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let quote = pending_quote(&db).await;
    let mut tx = db.begin_transaction().await.unwrap();
    let quote = tx
        .claim_melt_quote_lease(&quote.id, "owner", 60)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    let mut lease = MeltLease::with_timing(
        db.clone(),
        &quote,
        tokio::time::Instant::now(),
        Duration::from_secs(MELT_LEASE_SECONDS),
        Duration::from_millis(10),
        Duration::from_secs(2),
        crate::mint::tasks::Operations::new(),
    );
    let mut tx = db.begin_transaction().await.unwrap();
    assert!(tx
        .renew_melt_quote_lease(&quote.id, "owner", 0)
        .await
        .unwrap());
    tx.commit().await.unwrap();
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(1),
            lease.run(std::future::pending::<Result<(), Error>>())
        )
        .await
        .unwrap(),
        Err(Error::MeltQuoteLocked)
    ));
    lease.release().await;
    assert_eq!(
        db.get_melt_quote(&quote.id).await.unwrap().unwrap().state,
        MeltQuoteState::Pending
    );
}

#[tokio::test]
async fn committed_completion_preserves_executor_result() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let response = mint
        .get_melt_quote(MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
            request: create_fake_invoice(100_000, String::new()),
            unit: CurrencyUnit::Sat,
            options: None,
        }))
        .await
        .unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(1_000)).await.unwrap();
    let (outputs, _) = create_test_blinded_messages(&mint, Amount::from(1_023))
        .await
        .unwrap();
    let request = MeltRequest::new(response.quote().unwrap().clone(), proofs, Some(outputs));
    let verification = mint.verify_inputs(request.inputs()).await.unwrap();
    let setup = MeltSaga::new(Arc::clone(&mint), db.clone(), mint.pubsub_manager())
        .setup_melt(
            &request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let quote = setup.lease_quote().clone();
    let mut lease = MeltLease::with_timing(
        db.clone(),
        &quote,
        tokio::time::Instant::now(),
        Duration::from_secs(MELT_LEASE_SECONDS),
        Duration::from_millis(10),
        Duration::from_secs(10),
        crate::mint::tasks::Operations::new(),
    );

    let response = lease
        .run(async {
            let (setup, settlement) = setup.attempt_internal_settlement(&request).await?;
            let PaymentOutcome::Confirmed(confirmed) = setup.make_payment(settlement).await? else {
                panic!("test payment should be confirmed");
            };
            let response = confirmed.finalize().await?;

            tokio::time::timeout(Duration::from_secs(1), async {
                while !lease.is_heartbeat_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            Ok(response)
        })
        .await
        .unwrap();

    assert_eq!(response.state(), MeltQuoteState::Paid);
    assert!(!response.change().unwrap().is_empty());
    assert!(*lease.committed.lock().await);
    assert!(!lease.lost.is_cancelled());
    lease.release().await;
    assert!(lease.released);
    let current = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
    assert_eq!(current.state, MeltQuoteState::Paid);
    assert!(!current.is_locked());
    assert_eq!(current.melt_lock_expires_at, 0);
}

#[tokio::test]
async fn another_owner_completing_recovery_stops_executor() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let quote = pending_quote(&db).await;
    let mut tx = db.begin_transaction().await.unwrap();
    let quote = tx
        .claim_melt_quote_lease(&quote.id, "owner", 60)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    let mut lease = MeltLease::with_timing(
        db.clone(),
        &quote,
        tokio::time::Instant::now(),
        Duration::from_secs(MELT_LEASE_SECONDS),
        Duration::from_millis(10),
        Duration::from_secs(2),
        crate::mint::tasks::Operations::new(),
    );

    let result = lease
        .run(async {
            let mut tx = db.begin_transaction().await?;
            assert!(
                tx.renew_melt_quote_lease(&quote.id, &quote.melt_lock, 0)
                    .await?
            );
            tx.claim_melt_quote_lease(&quote.id, "recovery-owner", 60)
                .await?
                .unwrap();
            let mut recovered = tx.get_melt_quote(&quote.id).await?.unwrap();
            tx.update_melt_quote_state(&mut recovered, MeltQuoteState::Paid, None)
                .await?;
            commit_melt_completion(tx, &quote.id, "recovery-owner").await?;
            std::future::pending::<Result<(), Error>>().await
        })
        .await;

    assert!(matches!(result, Err(Error::MeltQuoteLocked)));
    assert!(!*lease.committed.lock().await);
    let current = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
    assert_eq!(current.state, MeltQuoteState::Paid);
    assert!(!current.is_locked());
    lease.release().await;
}

#[tokio::test]
async fn release_failure_can_be_retried_without_replacing_work_error() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let operations = crate::mint::tasks::Operations::new();
    let mut quote = pending_quote(&db).await;
    let mut lease = MeltLease::claim(&db, &mut quote, &operations)
        .await
        .unwrap()
        .unwrap();
    let result = lease.run(async { Err::<(), _>(Error::UnknownQuote) }).await;

    set_fail_for("MELT_LEASE_RELEASE");
    lease.release().await;
    assert!(!should_fail_for("MELT_LEASE_RELEASE"));
    assert!(matches!(result, Err(Error::UnknownQuote)));
    assert!(!lease.released);
    lease.release().await;
    assert!(lease.released);
    assert!(!db
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap()
        .is_locked());
}

#[tokio::test]
async fn committed_rollback_unlocks_quote_after_release() {
    for pre_rollback_state in [MeltQuoteState::Pending, MeltQuoteState::Unpaid] {
        let mint = create_test_mint().await.unwrap();
        let db = mint.localstore();
        let operations = crate::mint::tasks::Operations::new();
        let response = mint
            .get_melt_quote(MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
                request: create_fake_invoice(100_000, String::new()),
                unit: CurrencyUnit::Sat,
                options: None,
            }))
            .await
            .unwrap();
        let proofs = mint_test_proofs(&mint, Amount::from(1_000)).await.unwrap();
        let input_ys = proofs.ys().unwrap();
        let request = MeltRequest::new(response.quote().unwrap().clone(), proofs, None);
        let verification = mint.verify_inputs(request.inputs()).await.unwrap();
        let setup = MeltSaga::new(Arc::clone(&mint), db.clone(), mint.pubsub_manager())
            .setup_melt(
                &request,
                verification,
                PaymentMethod::Known(KnownMethod::Bolt11),
            )
            .await
            .unwrap();
        let quote = setup.lease_quote().clone();
        let operation_id = uuid::Uuid::parse_str(&quote.melt_lock).unwrap();
        drop(setup);

        if pre_rollback_state != MeltQuoteState::Pending {
            let mut tx = db.begin_transaction().await.unwrap();
            let mut stored = tx.get_melt_quote(&quote.id).await.unwrap().unwrap();
            tx.update_melt_quote_state(&mut stored, pre_rollback_state, None)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }

        let mut lease =
            MeltLease::owned(db.clone(), &quote, tokio::time::Instant::now(), operations);
        lease
            .run(rollback_melt_quote(
                &db,
                &mint.pubsub_manager(),
                &quote.id,
                &input_ys,
                &[],
                &operation_id,
            ))
            .await
            .unwrap();

        assert!(*lease.committed.lock().await);
        lease.release().await;
        assert!(lease.released);

        let current = db.get_melt_quote(&quote.id).await.unwrap().unwrap();
        let expected_state = match pre_rollback_state {
            MeltQuoteState::Pending => MeltQuoteState::Unpaid,
            state => state,
        };
        assert_eq!(current.state, expected_state);
        assert!(!current.is_locked());
        assert_eq!(current.melt_lock_expires_at, 0);
        assert!(db
            .get_proofs_states(&input_ys)
            .await
            .unwrap()
            .iter()
            .all(Option::is_none));
    }
}

// Paused time keeps the deadline check independent of scheduler delays.
#[tokio::test(start_paused = true)]
async fn lease_is_given_up_before_it_can_lapse_in_the_database() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let quote = pending_quote(&db).await;
    let mut tx = db.begin_transaction().await.unwrap();
    let quote = tx
        .claim_melt_quote_lease(&quote.id, "owner", MELT_LEASE_SECONDS)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();

    // Every renewal fails, as if this replica had lost its database.
    for _ in 0..1_000 {
        set_fail_for("MELT_LEASE_RENEW");
    }
    let started = tokio::time::Instant::now();
    let lease_length = Duration::from_millis(600);
    let mut lease = MeltLease::with_timing(
        db.clone(),
        &quote,
        started,
        lease_length,
        Duration::from_millis(20),
        Duration::from_secs(10),
        crate::mint::tasks::Operations::new(),
    );
    let result = lease.run(std::future::pending::<Result<(), Error>>()).await;
    crate::test_helpers::mint::clear_fail_for("MELT_LEASE_RENEW");

    assert!(matches!(result, Err(Error::MeltQuoteLocked)));
    assert!(
        started.elapsed() < lease_length,
        "work must stop before the lease lapses"
    );
    lease.release().await;
}

#[tokio::test]
async fn lapsed_lease_skips_database_unlock_on_release_and_drop() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let operations = crate::mint::tasks::Operations::new();

    for call_release in [true, false] {
        let quote = pending_quote(&db).await;
        let mut tx = db.begin_transaction().await.unwrap();
        let quote = tx
            .claim_melt_quote_lease(&quote.id, "owner", MELT_LEASE_SECONDS)
            .await
            .unwrap()
            .unwrap();
        tx.commit().await.unwrap();

        for _ in 0..1_000 {
            set_fail_for("MELT_LEASE_RENEW");
        }
        let mut lease = MeltLease::with_timing(
            db.clone(),
            &quote,
            tokio::time::Instant::now(),
            Duration::from_millis(300),
            Duration::from_millis(20),
            Duration::from_secs(10),
            operations.clone(),
        );
        let result = lease.run(std::future::pending::<Result<(), Error>>()).await;
        crate::test_helpers::mint::clear_fail_for("MELT_LEASE_RENEW");
        assert!(matches!(result, Err(Error::MeltQuoteLocked)));
        assert!(lease.lost.is_cancelled());

        // Neither release() nor Drop should attempt to unlock in the database
        // once the lease has already been lost.
        set_fail_for("MELT_LEASE_RELEASE");
        if call_release {
            lease.release().await;
            assert!(lease.released);
        }
        drop(lease);
        assert_eq!(operations.active(), 0);
        assert!(
            should_fail_for("MELT_LEASE_RELEASE"),
            "release/drop must not touch the database after lease loss"
        );
        crate::test_helpers::mint::clear_fail_for("MELT_LEASE_RELEASE");
    }
}
