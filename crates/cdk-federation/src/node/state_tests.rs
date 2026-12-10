use std::time::Duration;

use cdk::federation::{
    FederationError, FederationJournalAppendOutcome, FederationOperationEnvelope,
    FederationOperationId, FederationOperationStatus, FederationSubmitOperationResponse,
};

use super::alerts::{
    FederationInvalidOperationAlertTracker, FederationInvalidOperationSource,
    FederationInvalidOperationSourceKind,
};
use super::notifications::{FederationOperationNotifications, FederationOperationWaitRegistration};
use super::retry::validate_federation_submit_response;
use super::sync_state::{FederationSyncState, FederationSyncStatus};
use crate::dkg::admission::FederationDkgMemberRateLimit;

#[tokio::test]
async fn applied_frontier_wakes_waiters_monotonically() {
    let notifications = FederationOperationNotifications::default();
    let mut rx = notifications.subscribe_applied_frontier();
    assert_eq!(*rx.borrow_and_update(), 0);
    assert_eq!(notifications.applied_frontier(), 0);

    notifications.notify_applied_frontier(3, true);
    tokio::time::timeout(Duration::from_millis(100), rx.changed())
        .await
        .expect("frontier advance must wake immediately")
        .expect("watch sender stays alive");
    assert_eq!(*rx.borrow_and_update(), 3);
    assert_eq!(notifications.applied_frontier(), 3);

    // Unmutated replay at or below current frontier must not spuriously wake waiters.
    notifications.notify_applied_frontier(3, false);
    notifications.notify_applied_frontier(2, false);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), rx.changed())
            .await
            .is_err(),
        "non-mutating replay at or below frontier must not wake waiters"
    );

    // Mutated retry at or below current frontier wakes waiters without regressing the value.
    notifications.notify_applied_frontier(2, true);
    tokio::time::timeout(Duration::from_millis(100), rx.changed())
        .await
        .expect("mutated retry must wake waiters")
        .expect("watch sender stays alive");
    assert_eq!(*rx.borrow_and_update(), 3);
    assert_eq!(notifications.applied_frontier(), 3);
}

#[cfg(feature = "federation-bdk")]
#[test]
fn active_onchain_application_requires_local_watch_only_config() {
    use std::collections::BTreeMap;

    use super::bootstrap::initialize_accepted_federation_onchain_wallets;

    let application_id =
        cdk::federation::FederationFrostApplicationId::from_bytes([7; 32]).expect("application id");
    let root = cdk::federation::FederationFrostRootPublicConfig {
        version: 2,
        federation_id: cdk::federation::FederationId::from_bytes([11; 32]),
        setup_authorization: cdk::federation::FederationSetupAuthorizationHash::from_bytes(
            [10; 32],
        ),
        ceremony_id: cdk::federation::FederationDkgCeremonyId::from_bytes([12; 32]),
        root_key_epoch: 1,
        dkg_protocol_version: 2,
        ciphersuite_version: 1,
        threshold: 2,
        participant_mapping: BTreeMap::new(),
        verification_shares: BTreeMap::new(),
        untweaked_group_key: [2; 33],
        transcript_binding: [3; 32],
        canonical_public_package: Vec::new(),
    };
    let application = cdk::federation::FederationFrostApplicationConfig {
        version: 1,
        application_id,
        application_key_epoch: 1,
        root_key_epoch: 1,
        derivation_version: 1,
        authorization_policy: [8; 32],
        threshold: 2,
        verification_shares: BTreeMap::new(),
        derived_group_key: [2; 33],
        chain_code: [9; 32],
        external_descriptor: "unused-invalid-external".to_string(),
        internal_descriptor: "unused-invalid-internal".to_string(),
        descriptor_commitment: [10; 32],
        network: cdk_common::bitcoin::Network::Regtest,
        confirmation_policy: cdk::federation::FederationOnchainConfirmationPolicy::new(1)
            .expect("confirmation policy"),
        fee_policy_version: 1,
    };
    let wallet: cdk::federation::FederationFrostWalletConfig =
        serde_json::from_value(serde_json::json!({
            "version": 1,
            "root": root,
            "cdk_onchain_application": application,
            "extension_applications": {},
        }))
        .expect("test wallet config");
    let federation_id = cdk::federation::FederationId::from_bytes([11; 32]);

    let error = initialize_accepted_federation_onchain_wallets(federation_id, &wallet, None)
        .expect_err("active application must require local BDK config");
    assert!(error.to_string().contains("member-local BDK"));
}

#[test]
fn federation_halted_sync_status_redacts_operator_message() {
    let status = FederationSyncStatus::Halted {
        reason: concat!(
            "peer 2 digest mismatch at operation count 4 ",
            "password=hunter2 token=sync-token ",
            "private_config_path=/home/example/fed/private.json ",
            "database_url=postgresql://status:db-secret@db.example.invalid/cdk"
        )
        .to_string(),
    };

    let message = status.not_ready_message();

    assert!(message.contains("digest mismatch"));
    assert!(!message.contains("hunter2"));
    assert!(!message.contains("sync-token"));
    assert!(!message.contains("/home/example"));
    assert!(!message.contains("db-secret"));
}

#[test]
fn federation_sync_state_stores_redacted_halted_reason() {
    let mut state = FederationSyncState::default();

    state.mark_halted(
        "halted while reading secret=sync-secret from /home/example/fed/private.json".to_string(),
    );

    match state.status() {
        FederationSyncStatus::Halted { reason } => {
            assert!(reason.contains("secret=[REDACTED]"));
            assert!(reason.contains("[REDACTED_PATH]"));
            assert!(!reason.contains("sync-secret"));
            assert!(!reason.contains("/home/example"));
        }
        _ => panic!("expected halted status"),
    }
}

#[test]
fn dkg_member_rate_limit_refills_without_exceeding_capacity() {
    let mut rate_limit = FederationDkgMemberRateLimit::new(2, Duration::from_millis(100));
    let start = rate_limit.last_refill;

    assert!(rate_limit.try_acquire_at(start));
    assert!(rate_limit.try_acquire_at(start));
    assert!(!rate_limit.try_acquire_at(start));
    assert!(!rate_limit.try_acquire_at(start + Duration::from_millis(99)));
    assert!(rate_limit.try_acquire_at(start + Duration::from_millis(100)));
    assert!(!rate_limit.try_acquire_at(start + Duration::from_millis(100)));
    assert!(rate_limit.try_acquire_at(start + Duration::from_secs(1)));
    assert!(rate_limit.try_acquire_at(start + Duration::from_secs(1)));
    assert!(!rate_limit.try_acquire_at(start + Duration::from_secs(1)));
}

fn test_mint_quote_envelope() -> FederationOperationEnvelope {
    FederationOperationEnvelope::new(
        cdk::federation::FederationId::from_bytes([1; 32]),
        cdk::federation::FederationOperation::MintQuote(
            cdk::federation::FederationMintQuoteOperation {
                quote: "quote-1".to_string(),
                request_lookup_id: cdk::cdk_payment::PaymentIdentifier::CustomId(
                    "quote-1".to_string(),
                ),
                request: cdk::mint::MintQuoteRequest::Bolt11(cdk::nuts::MintQuoteBolt11Request {
                    amount: cdk::Amount::from(1),
                    unit: cdk::nuts::CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }),
                response: cdk::mint::MintQuoteResponse::Bolt11(
                    cdk::nuts::MintQuoteBolt11Response {
                        quote: "quote-1".to_string(),
                        request: "invoice-quote-1".to_string(),
                        amount: Some(cdk::Amount::from(1)),
                        unit: Some(cdk::nuts::CurrencyUnit::Sat),
                        method: cdk::nuts::PaymentMethod::Known(
                            cdk::nuts::nut00::KnownMethod::Bolt11,
                        ),
                        amount_paid: cdk::Amount::ZERO,
                        amount_issued: cdk::Amount::ZERO,
                        updated_at: 0,
                        state: cdk::nuts::MintQuoteState::Unpaid,
                        expiry: None,
                        pubkey: None,
                    },
                ),
            },
        ),
    )
}

#[test]
fn federation_submit_validation_rejects_terminal_status_before_state_read() {
    let envelope = test_mint_quote_envelope();
    let operation_id = envelope.operation_id().expect("operation id");
    let mut journal = cdk::federation::InMemoryFederationJournal::new();
    let mut response =
        FederationSubmitOperationResponse::from_outcome(journal.append(envelope).expect("append"));
    match &mut response.outcome {
        FederationJournalAppendOutcome::Appended(entry)
        | FederationJournalAppendOutcome::Duplicate(entry) => {
            entry.application = cdk::federation::FederationApplicationState::ConsensusRejected {};
        }
    }

    assert!(matches!(
        validate_federation_submit_response(&response, operation_id),
        Err(cdk::Error::Federation(
            FederationError::RejectedOperation {
                operation_id: found_operation_id,
                status: FederationOperationStatus::Rejected,
            }
        )) if found_operation_id == operation_id
    ));
}

#[test]
fn invalid_operation_alert_tracker_reports_threshold_without_raw_source() {
    let mut tracker =
        FederationInvalidOperationAlertTracker::new(3, std::time::Duration::from_secs(60));
    let now = std::time::Instant::now();

    assert!(tracker
        .record(
            FederationInvalidOperationSource::auth_token("clear", b"secret-token"),
            now
        )
        .is_none());
    assert!(tracker
        .record(
            FederationInvalidOperationSource::auth_token("clear", b"secret-token"),
            now
        )
        .is_none());
    let event = tracker
        .record(
            FederationInvalidOperationSource::auth_token("clear", b"secret-token"),
            now,
        )
        .expect("threshold crossing alert");

    assert_eq!(
        event.source,
        FederationInvalidOperationSourceKind::AuthToken
    );
    assert_eq!(event.count, 3);
    let summaries = tracker.summaries(now);
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].source, "auth_token");
    assert_eq!(summaries[0].alerting_buckets, 1);
    assert_eq!(summaries[0].max_count, 3);
    let serialized = serde_json::to_string(&summaries).expect("serialize summaries");
    assert!(!serialized.contains("secret-token"));
}

#[test]
fn invalid_operation_alert_tracker_keeps_auth_buckets_separate() {
    let mut tracker =
        FederationInvalidOperationAlertTracker::new(2, std::time::Duration::from_secs(60));
    let now = std::time::Instant::now();

    assert!(tracker
        .record(
            FederationInvalidOperationSource::auth_token("clear", b"token-a"),
            now
        )
        .is_none());
    assert!(tracker
        .record(
            FederationInvalidOperationSource::auth_token("clear", b"token-b"),
            now
        )
        .is_none());
    assert!(tracker.summaries(now).is_empty());
    assert!(tracker
        .record(
            FederationInvalidOperationSource::auth_token("clear", b"token-a"),
            now
        )
        .is_some());

    let summaries = tracker.summaries(now);
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].alerting_buckets, 1);
}

#[test]
fn invalid_operation_alert_tracker_expires_old_buckets() {
    let mut tracker =
        FederationInvalidOperationAlertTracker::new(1, std::time::Duration::from_secs(5));
    let now = std::time::Instant::now();
    assert!(tracker
        .record(FederationInvalidOperationSource::anonymous(), now)
        .is_some());
    assert_eq!(tracker.summaries(now).len(), 1);

    assert!(tracker
        .summaries(now + std::time::Duration::from_secs(5))
        .is_empty());
}

#[tokio::test]
async fn operation_waiter_does_not_lose_wakeup_when_notified_before_poll() {
    use cdk::federation::{
        FederationApplicationState, FederationId, FederationJournalAppendOutcome,
        FederationJournalDigest, FederationJournalEntry, FederationOperation,
        FederationOperationEnvelope,
    };

    let notifications = FederationOperationNotifications::default();
    let operation_id = FederationOperationId::from_bytes([77; 32]);
    let entry = FederationJournalEntry {
        index: 1,
        operation_id,
        conflict_keys: Vec::new(),
        envelope: FederationOperationEnvelope::new(
            FederationId::from_bytes([1; 32]),
            FederationOperation::AddressAllocation(
                cdk::federation::FederationAddressAllocationOperation {
                    quote: "waiter-race-quote".to_string(),
                    application_id: cdk::federation::FederationFrostApplicationId::from_bytes(
                        [1; 32],
                    )
                    .expect("app id"),
                    application_key_epoch: 1,
                    keychain: cdk::federation::FederationAddressKeychain::Internal,
                },
            ),
        ),
        previous_order_digest: FederationJournalDigest::genesis(),
        order_digest: FederationJournalDigest::from_bytes([2; 32]),
        consensus_evidence: None,
        application: FederationApplicationState::Applied {},
    };
    let response = FederationSubmitOperationResponse::from_outcome(
        FederationJournalAppendOutcome::Appended(entry),
    );

    let registration_one = notifications
        .register_waiter(operation_id, 16)
        .expect("register first waiter");
    let FederationOperationWaitRegistration::Waiting(waiter_one) = registration_one else {
        panic!("expected waiting registration before notify");
    };
    let registration_two = notifications
        .register_waiter(operation_id, 16)
        .expect("register second waiter");
    let FederationOperationWaitRegistration::Waiting(waiter_two) = registration_two else {
        panic!("expected second waiting registration before notify");
    };
    let registration_cancelled = notifications
        .register_waiter(operation_id, 16)
        .expect("register cancelled waiter");
    let FederationOperationWaitRegistration::Waiting(waiter_cancelled) = registration_cancelled
    else {
        panic!("expected cancelled waiting registration before notify");
    };
    assert_eq!(notifications.pending_waiter_count(), 3);
    drop(waiter_cancelled);
    assert_eq!(notifications.pending_waiter_count(), 2);

    // Notify with response_cache_limit = 0 BEFORE either waiter is polled.
    notifications.notify(response.clone(), 0);
    assert_eq!(notifications.response_cache_count(), 0);

    let (resolved_one, resolved_two) = tokio::time::timeout(Duration::from_millis(200), async {
        (waiter_one.wait().await, waiter_two.wait().await)
    })
    .await
    .expect("waiters must not lose wakeup when notified before poll");
    assert_eq!(resolved_one.operation_id, response.operation_id);
    assert_eq!(resolved_two.operation_id, response.operation_id);
    assert_eq!(notifications.pending_waiter_count(), 0);
    assert!(notifications.lock_inner().notifiers.is_empty());
}
