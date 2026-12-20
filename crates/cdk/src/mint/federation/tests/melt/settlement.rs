use super::*;

#[tokio::test]
async fn apply_federation_melt_retries_failed_quote_state_with_payment_attempt() {
    let runtime_config = runtime_config();
    let (mint, localstore, make_payment_calls) =
        federated_test_mint_with_counting_payment_processor(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    let quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            quote.clone(),
            pending_melt_quote_request(1_000),
        ),
    );
    persist_and_apply_entry(&mint, &quote_entry).await;
    set_melt_quote_state(&localstore, &quote, MeltQuoteState::Failed).await;

    let (melt_envelope, input_ys) = locally_authored_melt_operation(&runtime_config, |attempt| {
        let inputs = vec![
            proof_for_runtime(
                &runtime_config,
                &format!("failed quote retry {attempt} input one"),
            ),
            proof_for_runtime(
                &runtime_config,
                &format!("failed quote retry {attempt} input two"),
            ),
        ];
        let input_ys = inputs.ys().expect("failed quote retry input ys");
        (MeltRequest::new(quote.clone(), inputs, None), input_ys)
    });
    let melt_entry = appended_entry(&mut journal, melt_envelope);

    persist_and_apply_entry(&mint, &melt_entry).await;

    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 0);
    assert!(mint
        .probe_federation_melt_quote_payment(&quote)
        .await
        .expect("failed quote retry payment probe")
        .is_none());
    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        1,
        "the observer should attempt the reserved outgoing payment"
    );
    let stored_quote = localstore
        .get_melt_quote(&quote)
        .await
        .expect("failed quote retry quote lookup")
        .expect("failed quote retry quote");
    assert_eq!(stored_quote.state, MeltQuoteState::Pending);
    let saga = localstore
        .get_melt_saga_by_quote_id(&quote)
        .await
        .expect("failed quote retry saga lookup")
        .expect("failed quote retry saga");
    assert_eq!(
        localstore
            .get_federation_saga_operation_id(&saga.operation_id)
            .await
            .expect("saga federation link"),
        Some(melt_entry.operation_id)
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("failed quote retry proof state"),
        vec![Some(State::Pending), Some(State::Pending)]
    );
    assert!(
        localstore
            .get_completed_operation(&federation_operation_uuid(melt_entry.operation_id))
            .await
            .expect("failed quote retry completed operation lookup")
            .is_none(),
        "pending retry must not store a terminal completed operation"
    );
}

#[tokio::test]
async fn apply_federation_melt_keeps_quote_pending_when_backend_status_is_unknown() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    let description = cdk_fake_wallet::FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Pending,
        check_payment_state: MeltQuoteState::Unknown,
        pay_err: false,
        check_err: false,
    };
    let quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            quote.clone(),
            MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
                request: cdk_fake_wallet::create_fake_invoice(
                    1_000,
                    serde_json::to_string(&description).expect("fake invoice description"),
                ),
                unit: CurrencyUnit::Sat,
                options: None,
            }),
        ),
    );
    persist_and_apply_entry(&mint, &quote_entry).await;

    let (melt_envelope, (input_ys, change_output)) =
        locally_authored_melt_operation(&runtime_config, |attempt| {
            let inputs = vec![
                proof_for_runtime(
                    &runtime_config,
                    &format!("unknown backend {attempt} input one"),
                ),
                proof_for_runtime(
                    &runtime_config,
                    &format!("unknown backend {attempt} input two"),
                ),
            ];
            let input_ys = inputs.ys().expect("unknown backend input ys");
            let mut change_output = output_for_runtime(&runtime_config, b"unknown backend change");
            change_output.amount = Amount::ZERO;
            (
                MeltRequest::new(quote.clone(), inputs, Some(vec![change_output.clone()])),
                (input_ys, change_output),
            )
        });
    let melt_entry = appended_entry(&mut journal, melt_envelope);
    persist_and_apply_entry(&mint, &melt_entry).await;
    assert!(mint
        .probe_federation_melt_quote_payment(&quote)
        .await
        .expect("unknown backend payment probe")
        .is_none());

    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("unknown backend proof states"),
        vec![Some(State::Pending), Some(State::Pending)],
        "unknown backend payment status must leave proofs pending"
    );
    let stored_quote = localstore
        .get_melt_quote(&quote)
        .await
        .expect("unknown backend quote lookup")
        .expect("unknown backend quote");
    assert_eq!(
        stored_quote.state,
        MeltQuoteState::Pending,
        "unknown backend payment status must keep the durable quote pending"
    );
    assert_ne!(
        stored_quote.state,
        MeltQuoteState::Unknown,
        "backend uncertainty must not be persisted as an UNKNOWN quote state"
    );
    let saga = localstore
        .get_melt_saga_by_quote_id(&quote)
        .await
        .expect("unknown backend saga lookup")
        .expect("unknown backend saga");
    assert_eq!(
        saga.state,
        SagaStateEnum::Melt(MeltSagaState::PaymentAttempted)
    );
    assert_eq!(
        localstore
            .get_federation_saga_operation_id(&saga.operation_id)
            .await
            .expect("saga federation link"),
        Some(melt_entry.operation_id)
    );
    assert!(
        localstore
            .get_completed_operation(&federation_operation_uuid(melt_entry.operation_id))
            .await
            .expect("unknown backend completed operation lookup")
            .is_none(),
        "unknown backend payment status must not store a terminal completed operation"
    );
    assert_eq!(
        localstore
            .get_blind_signatures(&[change_output.blinded_secret])
            .await
            .expect("unknown backend change signature lookup"),
        vec![None],
        "unknown backend payment status must not sign change"
    );
    assert!(
        localstore
            .get_federation_signature_shares(FederationSignatureShareKey::BlindedMessage(
                change_output.blinded_secret
            ))
            .await
            .expect("unknown backend change share lookup")
            .is_empty(),
        "unknown backend payment status must not persist change shares"
    );
    assert_eq!(
        localstore
            .get_federation_journal_entry(
                FederationJournalEntryKey::Operation(melt_entry.operation_id),
                None
            )
            .await
            .expect("unknown backend journal lookup")
            .expect("unknown backend journal entry")
            .status(),
        FederationOperationStatus::Applied,
        "accepted unknown-backend melt should apply as a pending operation"
    );
}

#[tokio::test]
async fn apply_federation_melt_payment_observation_keeps_unknown_transient() {
    let runtime_config = runtime_config();
    let (mint, localstore) =
        federated_test_mint_with_backend_agnostic_payment(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (quote, input_ys) =
        setup_pending_federated_melt(&mint, &localstore, &runtime_config, &mut journal).await;

    let unknown_observation = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 1,
                state: MeltQuoteState::Unknown,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: None,
            },
        ),
    );
    persist_and_apply_entry(&mint, &unknown_observation).await;

    let stored_quote = localstore
        .get_melt_quote(&quote)
        .await
        .expect("unknown observation quote lookup")
        .expect("unknown observation quote");
    assert_eq!(
        stored_quote.state,
        MeltQuoteState::Pending,
        "unknown observations are backend status only and must not become durable quote state"
    );
    assert!(
        localstore
            .get_melt_saga_by_quote_id(&quote)
            .await
            .expect("unknown observation saga lookup")
            .is_some(),
        "unknown observations must keep the melt parked for later polling"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("unknown observation proof states"),
        vec![Some(State::Pending), Some(State::Pending)]
    );
    assert!(
        localstore
            .get_completed_operation(&federation_operation_uuid(unknown_observation.operation_id))
            .await
            .expect("unknown observation completed operation lookup")
            .is_none(),
        "unknown observations must not store terminal melt responses"
    );

    let observations = localstore
        .get_federation_payment_observations(FederationPaymentObservationSelection::Live {
            context: FederationPaymentObservationContext::MeltQuote,
            quote: &quote.to_string(),
        })
        .await
        .expect("unknown observation rows")
        .into_iter()
        .map(|observation| observation.record)
        .collect::<Vec<_>>();
    assert_eq!(observations.len(), 1);
    let observation = observations
        .first()
        .expect("stored unknown payment observation");
    match &observation.observation {
        FederationPaymentObservation::MeltQuote(stored) => {
            assert_eq!(stored.state, MeltQuoteState::Unknown);
        }
        FederationPaymentObservation::MintQuote(_) => panic!("expected melt observation"),
    }
    assert_eq!(
        localstore
            .get_federation_journal_entry(
                FederationJournalEntryKey::Operation(unknown_observation.operation_id),
                None
            )
            .await
            .expect("unknown observation journal lookup")
            .expect("unknown observation journal entry")
            .status(),
        FederationOperationStatus::Applied
    );
}

#[tokio::test]
async fn accepted_federation_melt_persists_reserve_before_payment_attempt() {
    let runtime_config = runtime_config();
    let (mint, localstore, expected_reserve, make_payment_calls) =
        federated_test_mint_with_reserve_checking_payment_processor(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();

    let quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            quote.clone(),
            pending_melt_quote_request(1_000),
        ),
    );
    persist_and_apply_entry(&mint, &quote_entry).await;

    let (melt_envelope, input_ys) = locally_authored_melt_operation(&runtime_config, |attempt| {
        let proofs = vec![
            proof_for_runtime(
                &runtime_config,
                &format!("reserve-before-payment-{attempt}-input-one"),
            ),
            proof_for_runtime(
                &runtime_config,
                &format!("reserve-before-payment-{attempt}-input-two"),
            ),
        ];
        let input_ys = proofs.ys().expect("reserve-before-payment input ys");
        (MeltRequest::new(quote.clone(), proofs, None), input_ys)
    });
    *expected_reserve.lock().await = Some(ExpectedMeltReserve {
        quote: quote.clone(),
        input_ys: input_ys.clone(),
    });

    let melt_entry = appended_entry(&mut journal, melt_envelope);
    persist_and_apply_entry(&mint, &melt_entry).await;

    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 0);
    let stored_quote = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(stored_quote.state, MeltQuoteState::Pending);

    let saga = localstore
        .get_melt_saga_by_quote_id(&quote)
        .await
        .expect("melt saga lookup")
        .expect("melt saga");
    assert_eq!(
        saga.state,
        SagaStateEnum::Melt(MeltSagaState::SetupComplete)
    );
    assert_eq!(
        localstore
            .get_federation_saga_operation_id(&saga.operation_id)
            .await
            .expect("melt saga federation link"),
        Some(melt_entry.operation_id)
    );
    assert_eq!(
        saga.operation_id,
        federation_operation_uuid(melt_entry.operation_id),
        "federated melt saga IDs must be deterministic so completed-operation rows converge"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states"),
        vec![Some(State::Pending), Some(State::Pending)]
    );

    let stored_entries = localstore
        .get_federation_journal_entries(FederationIndexRange::ALL)
        .await
        .expect("journal entries");
    let stored_entry = stored_entries
        .iter()
        .find(|entry| entry.operation_id == melt_entry.operation_id)
        .expect("stored melt entry");
    assert_eq!(stored_entry.status(), FederationOperationStatus::Applied);

    assert!(mint
        .probe_federation_melt_quote_payment(&quote)
        .await
        .expect("reserved melt payment probe")
        .is_none());
    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 1);
    let saga = localstore
        .get_melt_saga_by_quote_id(&quote)
        .await
        .expect("melt saga lookup after payment attempt")
        .expect("melt saga after payment attempt");
    assert_eq!(
        saga.state,
        SagaStateEnum::Melt(MeltSagaState::PaymentAttempted)
    );
}

/// A reserved federated melt whose paid payment observation is accepted in
/// the journal but not yet applied.
struct PaidFederationMeltAwaitingEvidence {
    runtime_config: FederationRuntimeConfig,
    localstore: Arc<MintSqliteDatabase>,
    make_payment_calls: Arc<AtomicUsize>,
    quote: QuoteId,
    input_ys: Vec<PublicKey>,
    change_output: BlindedMessage,
    melt_entry: FederationJournalEntry,
    payment_entry: FederationJournalEntry,
}

async fn paid_federation_melt_awaiting_evidence(
    label: &str,
) -> (Mint, PaidFederationMeltAwaitingEvidence) {
    let runtime_config = runtime_config();
    let (mint, localstore, expected_reserve, make_payment_calls) =
        federated_test_mint_with_reserve_checking_payment_response(
            runtime_config.clone(),
            MeltQuoteState::Paid,
            2,
        )
        .await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    let quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            quote.clone(),
            fake_melt_quote_request(1_000, MeltQuoteState::Paid),
        ),
    );
    persist_and_apply_entry(&mint, &quote_entry).await;

    let (melt_envelope, (input_ys, change_output)) =
        locally_authored_melt_operation(&runtime_config, |attempt| {
            let proofs = vec![
                proof_for_runtime(&runtime_config, &format!("{label}-{attempt}-input-one")),
                proof_for_runtime(&runtime_config, &format!("{label}-{attempt}-input-two")),
                proof_for_runtime(&runtime_config, &format!("{label}-{attempt}-input-three")),
            ];
            let input_ys = proofs.ys().expect("paid melt input ys");
            let mut change_output =
                output_for_runtime(&runtime_config, format!("{label} change output").as_bytes());
            change_output.amount = Amount::ZERO;
            (
                MeltRequest::new(quote.clone(), proofs, Some(vec![change_output.clone()])),
                (input_ys, change_output),
            )
        });
    *expected_reserve.lock().await = Some(ExpectedMeltReserve {
        quote: quote.clone(),
        input_ys: input_ys.clone(),
    });
    let melt_entry = appended_entry(&mut journal, melt_envelope);
    persist_journal_entry(&localstore, &melt_entry).await;

    assert_eq!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&melt_entry))
            .await
            .expect("reserve paid melt"),
        vec![melt_entry.operation_id]
    );
    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 0);
    let payment_observation = mint
        .probe_federation_melt_quote_payment(&quote)
        .await
        .expect("paid payment probe")
        .expect("paid payment observation");
    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 1);
    let payment_entry = appended_entry(
        &mut journal,
        runtime_config
            .operation_envelope(FederationOperation::MeltQuotePayment(payment_observation)),
    );
    persist_journal_entry(&localstore, &payment_entry).await;

    (
        mint,
        PaidFederationMeltAwaitingEvidence {
            runtime_config,
            localstore,
            make_payment_calls,
            quote,
            input_ys,
            change_output,
            melt_entry,
            payment_entry,
        },
    )
}

async fn stored_melt_request(
    localstore: &Arc<MintSqliteDatabase>,
    quote: &QuoteId,
) -> Option<cdk_common::database::mint::MeltRequestInfo> {
    let mut tx = localstore
        .begin_transaction()
        .await
        .expect("melt request read transaction");
    let request = tx
        .get_melt_request_and_blinded_messages(quote)
        .await
        .expect("melt request lookup");
    tx.rollback()
        .await
        .expect("rollback melt request read transaction");
    request
}

/// A failed apply of paid melt evidence must leave no trace: the quote stays
/// pending, the inputs stay pending, and neither the observation, the change,
/// the completed operation nor the applied mark exist.
async fn assert_paid_melt_evidence_left_no_effect(
    fixture: &PaidFederationMeltAwaitingEvidence,
    saga_before: &cdk_common::mint::Saga,
) {
    let localstore = &fixture.localstore;
    let quote = localstore
        .get_melt_quote(&fixture.quote)
        .await
        .expect("quote lookup after failed apply")
        .expect("quote after failed apply");
    assert_eq!(quote.state, MeltQuoteState::Pending);
    assert_eq!(
        localstore
            .get_proofs_states(&fixture.input_ys)
            .await
            .expect("proof states after failed apply"),
        vec![
            Some(State::Pending),
            Some(State::Pending),
            Some(State::Pending)
        ]
    );
    let saga = localstore
        .get_melt_saga_by_quote_id(&fixture.quote)
        .await
        .expect("saga lookup after failed apply")
        .expect("saga after failed apply");
    assert_eq!(saga.operation_id, saga_before.operation_id);
    assert_eq!(saga.state, saga_before.state);
    assert_eq!(saga.finalization_data, saga_before.finalization_data);
    assert!(stored_melt_request(localstore, &fixture.quote)
        .await
        .is_some());
    assert!(localstore
        .get_federation_payment_observations(FederationPaymentObservationSelection::Live {
            context: FederationPaymentObservationContext::MeltQuote,
            quote: &fixture.quote.to_string()
        })
        .await
        .expect("payment observations after failed apply")
        .into_iter()
        .map(|observation| observation.record)
        .collect::<Vec<_>>()
        .is_empty());
    assert_eq!(
        localstore
            .get_blind_signatures(&[fixture.change_output.blinded_secret])
            .await
            .expect("change signature after failed apply"),
        vec![None]
    );
    assert!(localstore
        .get_federation_signature_shares(FederationSignatureShareKey::Output {
            operation_id: fixture.melt_entry.operation_id,
            output_index: 0
        })
        .await
        .expect("change share after failed apply")
        .is_empty());
    let operation_uuid = federation_operation_uuid(fixture.melt_entry.operation_id);
    assert!(localstore
        .get_completed_operation(&operation_uuid)
        .await
        .expect("completed melt after failed apply")
        .is_none());
    assert_eq!(
        localstore
            .get_federation_journal_entry(
                FederationJournalEntryKey::Operation(fixture.payment_entry.operation_id),
                None
            )
            .await
            .expect("payment journal lookup after failed apply")
            .expect("payment journal entry after failed apply")
            .status(),
        FederationOperationStatus::Accepted
    );
}

/// Every effect of a paid melt observation that reaches quorum is present.
async fn assert_paid_melt_evidence_applied(fixture: &PaidFederationMeltAwaitingEvidence) {
    let localstore = &fixture.localstore;
    let quote = localstore
        .get_melt_quote(&fixture.quote)
        .await
        .expect("quote lookup after apply")
        .expect("quote after apply");
    assert_eq!(quote.state, MeltQuoteState::Paid);
    assert_eq!(
        localstore
            .get_proofs_states(&fixture.input_ys)
            .await
            .expect("proof states after apply"),
        vec![Some(State::Spent), Some(State::Spent), Some(State::Spent)]
    );
    assert!(localstore
        .get_blind_signatures(&[fixture.change_output.blinded_secret])
        .await
        .expect("change signature after apply")[0]
        .is_some());
    assert_eq!(
        localstore
            .get_federation_signature_shares(FederationSignatureShareKey::Output {
                operation_id: fixture.melt_entry.operation_id,
                output_index: 0
            })
            .await
            .expect("change share after apply")
            .len(),
        1
    );
    let operation_uuid = federation_operation_uuid(fixture.melt_entry.operation_id);
    let completed_operation = localstore
        .get_completed_operation(&operation_uuid)
        .await
        .expect("completed melt after apply")
        .expect("completed melt operation after apply");
    assert_eq!(
        completed_operation.kind(),
        cdk_common::mint::OperationKind::Melt
    );
    assert!(localstore
        .get_melt_saga_by_quote_id(&fixture.quote)
        .await
        .expect("saga lookup after apply")
        .is_none());
    assert!(stored_melt_request(localstore, &fixture.quote)
        .await
        .is_none());
    // The quote is paid and final: its observation is stored, retired.
    let observations = localstore
        .get_federation_payment_observations(FederationPaymentObservationSelection::History {
            context: FederationPaymentObservationContext::MeltQuote,
            quote: &fixture.quote.to_string(),
        })
        .await
        .expect("payment observations after apply");
    assert_eq!(observations.len(), 1);
    assert_eq!(
        observations[0].record.operation_id,
        fixture.payment_entry.operation_id
    );
    assert_eq!(
        observations[0].terminal_operation_index,
        Some(fixture.payment_entry.index)
    );
    assert_eq!(
        localstore
            .get_federation_journal_entry(
                FederationJournalEntryKey::Operation(fixture.payment_entry.operation_id),
                None
            )
            .await
            .expect("payment journal lookup after apply")
            .expect("payment journal entry after apply")
            .status(),
        FederationOperationStatus::Applied
    );
    assert_eq!(
        localstore
            .get_federation_journal_entry(
                FederationJournalEntryKey::Operation(fixture.melt_entry.operation_id),
                None
            )
            .await
            .expect("melt journal lookup after apply")
            .expect("melt journal entry after apply")
            .status(),
        FederationOperationStatus::Applied
    );
}

#[tokio::test]
async fn paid_federation_melt_evidence_applies_in_one_transaction() {
    let (mint, fixture) =
        paid_federation_melt_awaiting_evidence("paid-evidence-one-transaction").await;
    let saga_before = fixture
        .localstore
        .get_melt_saga_by_quote_id(&fixture.quote)
        .await
        .expect("saga lookup before apply")
        .expect("saga before apply");
    let mut quote_events = mint
        .pubsub_manager()
        .subscribe(cdk_common::subscription::Params {
            kind: cdk_common::nut17::Kind::Bolt11MeltQuote,
            filters: vec![fixture.quote.to_string()],
            id: Arc::new(cdk_common::subscription::SubId::from(
                "paid-evidence-one-transaction",
            )),
        })
        .expect("subscribe to melt quote");
    let snapshot = tokio::time::timeout(std::time::Duration::from_secs(5), quote_events.recv())
        .await
        .expect("melt quote snapshot timeout")
        .expect("melt quote snapshot");
    match snapshot.into_inner() {
        cdk_common::NotificationPayload::MeltQuoteBolt11Response(response) => {
            assert_eq!(response.state, MeltQuoteState::Pending);
        }
        payload => panic!("unexpected melt quote snapshot: {payload:?}"),
    }

    // Fail after the observation row is written and the melt is finalized,
    // just before the apply transaction commits.
    crate::test_helpers::mint::set_fail_for("FEDERATION_MELT_PAYMENT_APPLY_BEFORE_COMMIT");
    let result = mint
        .apply_federation_journal_entries(std::slice::from_ref(&fixture.payment_entry))
        .await;
    crate::test_helpers::mint::clear_fail_for("FEDERATION_MELT_PAYMENT_APPLY_BEFORE_COMMIT");
    assert!(matches!(result, Err(Error::Internal)));
    assert_paid_melt_evidence_left_no_effect(&fixture, &saga_before).await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), quote_events.recv())
            .await
            .is_err(),
        "a rolled-back apply must not publish melt quote events"
    );

    assert_eq!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&fixture.payment_entry))
            .await
            .expect("replay paid melt evidence"),
        vec![fixture.payment_entry.operation_id]
    );
    assert_eq!(
        fixture.make_payment_calls.load(Ordering::Relaxed),
        1,
        "replaying paid evidence must not call the payment backend again"
    );
    assert_paid_melt_evidence_applied(&fixture).await;

    let paid_event = tokio::time::timeout(std::time::Duration::from_secs(5), quote_events.recv())
        .await
        .expect("paid melt quote event timeout")
        .expect("paid melt quote event");
    match paid_event.into_inner() {
        cdk_common::NotificationPayload::MeltQuoteBolt11Response(response) => {
            assert_eq!(response.state, MeltQuoteState::Paid);
            assert_eq!(response.change.map(|change| change.len()), Some(1));
        }
        payload => panic!("unexpected paid melt quote payload: {payload:?}"),
    }
}

#[tokio::test]
async fn paid_federation_melt_failure_before_commit_leaves_melt_pending_and_replays() {
    let (mint, fixture) =
        paid_federation_melt_awaiting_evidence("paid-finalize-before-commit").await;
    let saga_before = fixture
        .localstore
        .get_melt_saga_by_quote_id(&fixture.quote)
        .await
        .expect("saga lookup before apply")
        .expect("saga before apply");

    // Fail inside the single finalization transaction after every write.
    crate::test_helpers::mint::set_fail_for("FEDERATION_MELT_FINALIZE_BEFORE_COMMIT");
    let result = mint
        .apply_federation_journal_entries(std::slice::from_ref(&fixture.payment_entry))
        .await;
    crate::test_helpers::mint::clear_fail_for("FEDERATION_MELT_FINALIZE_BEFORE_COMMIT");
    assert!(matches!(result, Err(Error::Internal)));
    assert_eq!(fixture.make_payment_calls.load(Ordering::Relaxed), 1);
    assert_paid_melt_evidence_left_no_effect(&fixture, &saga_before).await;

    drop(mint);
    let restarted = restart_federated_test_mint(
        fixture.runtime_config.clone(),
        Arc::clone(&fixture.localstore),
    )
    .await;
    assert_eq!(
        restarted
            .apply_federation_journal_entries(std::slice::from_ref(&fixture.payment_entry))
            .await
            .expect("restart replay paid melt"),
        vec![fixture.payment_entry.operation_id]
    );
    assert_eq!(
        fixture.make_payment_calls.load(Ordering::Relaxed),
        1,
        "replay must not call the payment backend again"
    );
    assert_paid_melt_evidence_applied(&fixture).await;

    drop(restarted);
    let restarted_again = restart_federated_test_mint(
        fixture.runtime_config.clone(),
        Arc::clone(&fixture.localstore),
    )
    .await;
    assert!(
        restarted_again
            .apply_federation_journal_entries(std::slice::from_ref(&fixture.payment_entry))
            .await
            .expect("second restart replay of completed melt")
            .is_empty(),
        "an already-applied payment observation must remain terminal after repeated restart"
    );
    assert_paid_melt_evidence_applied(&fixture).await;
}

#[tokio::test]
async fn failed_federation_melt_rolls_back_atomically_and_replays() {
    let runtime_config = runtime_config();
    let (mint, localstore, make_payment_calls) =
        federated_test_mint_with_counting_payment_processor(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (quote, input_ys) =
        setup_pending_federated_melt(&mint, &localstore, &runtime_config, &mut journal).await;
    assert!(mint
        .probe_federation_melt_quote_payment(&quote)
        .await
        .expect("pending melt payment probe")
        .is_none());
    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 1);
    let saga = localstore
        .get_melt_saga_by_quote_id(&quote)
        .await
        .expect("pending saga lookup")
        .expect("pending saga");

    let failed_observation = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 1,
                state: MeltQuoteState::Failed,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: None,
            },
        ),
    );
    persist_journal_entry(&localstore, &failed_observation).await;

    crate::test_helpers::mint::set_fail_for("FEDERATION_MELT_ROLLBACK_BEFORE_COMMIT");
    let result = mint
        .apply_federation_journal_entries(std::slice::from_ref(&failed_observation))
        .await;
    crate::test_helpers::mint::clear_fail_for("FEDERATION_MELT_ROLLBACK_BEFORE_COMMIT");
    assert!(matches!(result, Err(Error::Internal)));
    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 1);

    let pending_quote = localstore
        .get_melt_quote(&quote)
        .await
        .expect("quote lookup after rollback failure")
        .expect("quote after rollback failure");
    assert_eq!(pending_quote.state, MeltQuoteState::Pending);
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states after rollback failure"),
        vec![Some(State::Pending), Some(State::Pending)]
    );
    let saga_after_failure = localstore
        .get_melt_saga_by_quote_id(&quote)
        .await
        .expect("saga lookup after rollback failure")
        .expect("saga after rollback failure");
    assert_eq!(saga_after_failure.operation_id, saga.operation_id);
    assert_eq!(
        saga_after_failure.state, saga.state,
        "the PaymentFailed record rolls back with the failed apply"
    );
    let melt_request_after_failure = {
        let mut tx = localstore
            .begin_transaction()
            .await
            .expect("melt request read transaction after rollback failure");
        let request = tx
            .get_melt_request_and_blinded_messages(&quote)
            .await
            .expect("melt request after rollback failure");
        tx.rollback()
            .await
            .expect("rollback melt request read transaction after failure");
        request
    };
    assert!(melt_request_after_failure.is_some());
    assert_eq!(
        localstore
            .get_federation_payment_observations(FederationPaymentObservationSelection::Live {
                context: FederationPaymentObservationContext::MeltQuote,
                quote: &quote.to_string()
            })
            .await
            .expect("payment observations after rollback failure")
            .into_iter()
            .map(|observation| observation.record)
            .collect::<Vec<_>>()
            .len(),
        0,
        "the observation rolls back with the failed apply; replay records it again"
    );
    assert_eq!(
        localstore
            .get_federation_journal_entry(
                FederationJournalEntryKey::Operation(failed_observation.operation_id),
                None
            )
            .await
            .expect("failed observation journal lookup")
            .expect("failed observation journal entry")
            .status(),
        FederationOperationStatus::Accepted
    );

    assert_eq!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&failed_observation))
            .await
            .expect("replay failed melt observation"),
        vec![failed_observation.operation_id]
    );
    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        1,
        "failed-observation replay must not attempt another outgoing payment"
    );
    let unpaid_quote = localstore
        .get_melt_quote(&quote)
        .await
        .expect("quote lookup after rollback replay")
        .expect("quote after rollback replay");
    assert_eq!(unpaid_quote.state, MeltQuoteState::Unpaid);
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states after rollback replay"),
        vec![None, None]
    );
    assert!(localstore
        .get_melt_saga_by_quote_id(&quote)
        .await
        .expect("saga lookup after rollback replay")
        .is_none());
    let melt_request_after_replay = {
        let mut tx = localstore
            .begin_transaction()
            .await
            .expect("melt request read transaction after replay");
        let request = tx
            .get_melt_request_and_blinded_messages(&quote)
            .await
            .expect("melt request after rollback replay");
        tx.rollback()
            .await
            .expect("rollback melt request read transaction after replay");
        request
    };
    assert!(melt_request_after_replay.is_none());
    assert!(localstore
        .get_federation_payment_observations(FederationPaymentObservationSelection::Live {
            context: FederationPaymentObservationContext::MeltQuote,
            quote: &quote.to_string()
        })
        .await
        .expect("live payment observations after rollback replay")
        .is_empty());
    assert_eq!(
        localstore
            .get_federation_payment_observations(FederationPaymentObservationSelection::History {
                context: FederationPaymentObservationContext::MeltQuote,
                quote: &quote.to_string()
            })
            .await
            .expect("payment observations after rollback replay")
            .into_iter()
            .map(|observation| observation.record)
            .collect::<Vec<_>>()
            .len(),
        1
    );
    assert_eq!(
        localstore
            .get_federation_journal_entry(
                FederationJournalEntryKey::Operation(failed_observation.operation_id),
                None
            )
            .await
            .expect("failed observation journal lookup after replay")
            .expect("failed observation journal entry after replay")
            .status(),
        FederationOperationStatus::Applied
    );
}

#[tokio::test]
async fn real_policy_melt_reservation_does_not_attempt_payment() {
    let policy = FederationPaymentObservationPolicy::member_quorum(2);
    let runtime_config = runtime_config_with_payment_policy(policy);

    let (mint, localstore, make_payment_calls) =
        federated_test_mint_with_counting_payment_processor(runtime_config.clone()).await;
    let quote = QuoteId::new();
    let mut journal = InMemoryFederationJournal::new();
    let quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            quote.clone(),
            pending_melt_quote_request(1_000),
        ),
    );
    persist_and_apply_entry(&mint, &quote_entry).await;
    let input_ys;
    let request = {
        let proofs = vec![
            proof_for_runtime(&runtime_config, "reserved-melt-input-one"),
            proof_for_runtime(&runtime_config, "reserved-melt-input-two"),
        ];
        input_ys = proofs.ys().expect("input ys");
        MeltRequest::new(quote.clone(), proofs, None)
    };
    let operation_id = runtime_config
        .melt_operation(request.clone())
        .expect("melt operation")
        .operation_id()
        .expect("melt operation id");

    let response = mint
        .melt_federation(&request, operation_id)
        .await
        .expect("federation melt reserve");

    assert_eq!(response.state(), MeltQuoteState::Pending);
    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 0);
    assert!(
        localstore
            .get_melt_saga_by_quote_id(&quote)
            .await
            .expect("melt saga lookup")
            .is_some(),
        "reserved melt should keep pending saga for later payment observation"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states"),
        vec![Some(State::Pending), Some(State::Pending)]
    );
}

#[tokio::test]
async fn real_policy_melt_payment_observations_finalize_from_stored_quorum() {
    let policy = FederationPaymentObservationPolicy::member_quorum(2);
    let runtime_config = runtime_config_with_payment_policy(policy);
    let (mint, localstore) =
        federated_test_mint_with_backend_agnostic_payment(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (quote, input_ys) =
        setup_pending_federated_melt(&mint, &localstore, &runtime_config, &mut journal).await;

    let first_observation = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 1,
                state: MeltQuoteState::Paid,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: Some("paid-preimage"),
            },
        ),
    );
    persist_and_apply_entry(&mint, &first_observation).await;

    let quote_after_single = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(quote_after_single.state, MeltQuoteState::Pending);
    assert_eq!(quote_after_single.payment_proof, None);
    assert!(
        localstore
            .get_melt_saga_by_quote_id(&quote)
            .await
            .expect("melt saga lookup")
            .is_some(),
        "single real-backend observation must not finalize the saga"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states after single observation"),
        vec![Some(State::Pending), Some(State::Pending)]
    );

    let observations_after_single = localstore
        .get_federation_payment_observations(FederationPaymentObservationSelection::Live {
            context: FederationPaymentObservationContext::MeltQuote,
            quote: &quote.to_string(),
        })
        .await
        .expect("single melt observation rows")
        .into_iter()
        .map(|observation| observation.record)
        .collect::<Vec<_>>();
    assert_eq!(observations_after_single.len(), 1);

    let matching_second = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 2,
                state: MeltQuoteState::Paid,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: Some("paid-preimage"),
            },
        ),
    );
    persist_and_apply_entry(&mint, &matching_second).await;

    let quote_after_quorum = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(quote_after_quorum.state, MeltQuoteState::Paid);
    assert_eq!(
        quote_after_quorum.payment_proof,
        Some("paid-preimage".to_string())
    );
    assert!(
        localstore
            .get_melt_saga_by_quote_id(&quote)
            .await
            .expect("melt saga lookup")
            .is_none(),
        "matching quorum should clear the pending melt saga"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states after quorum"),
        vec![Some(State::Spent), Some(State::Spent)]
    );

    let conflicting_third = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 3,
                state: MeltQuoteState::Paid,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: Some("different-preimage"),
            },
        ),
    );
    persist_and_apply_entry(&mint, &conflicting_third).await;

    let quote_after_conflict = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(quote_after_conflict.state, MeltQuoteState::Paid);
    assert_eq!(
        quote_after_conflict.payment_proof,
        Some("paid-preimage".to_string())
    );

    // The paid quote is final: its quorum observations retired when it was
    // paid, and the later conflicting observation is not recorded.
    assert!(localstore
        .get_federation_payment_observations(FederationPaymentObservationSelection::Live {
            context: FederationPaymentObservationContext::MeltQuote,
            quote: &quote.to_string()
        })
        .await
        .expect("live melt observation rows")
        .into_iter()
        .map(|observation| observation.record)
        .collect::<Vec<_>>()
        .is_empty());
    let history = localstore
        .get_federation_payment_observations(FederationPaymentObservationSelection::History {
            context: FederationPaymentObservationContext::MeltQuote,
            quote: &quote.to_string(),
        })
        .await
        .expect("melt observation history");
    assert_eq!(history.len(), 2);
    assert!(history.iter().all(|stored| {
        stored.terminal_operation_index.is_some()
            && stored.record.observation.observer() != MemberId::new(3).expect("member three")
    }));
}

#[tokio::test]
async fn catch_up_melt_payment_observations_finalize_without_duplicate_payment() {
    let policy = FederationPaymentObservationPolicy::member_quorum(2);
    let runtime_config = runtime_config_with_payment_policy(policy);
    let (mint, localstore, make_payment_calls) =
        federated_test_mint_with_counting_payment_processor(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    let quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            quote.clone(),
            pending_melt_quote_request(1_000),
        ),
    );
    persist_and_apply_entry(&mint, &quote_entry).await;

    let proofs = vec![
        proof_for_runtime(&runtime_config, "catch-up-paid-input-one"),
        proof_for_runtime(&runtime_config, "catch-up-paid-input-two"),
        proof_for_runtime(&runtime_config, "catch-up-paid-input-three"),
    ];
    let input_ys = proofs.ys().expect("catch-up paid input ys");
    let mut change_output = output_for_runtime(&runtime_config, b"catch-up-paid-change");
    change_output.amount = Amount::ZERO;
    let request = MeltRequest::new(quote.clone(), proofs, Some(vec![change_output.clone()]));
    let melt_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(request.clone())
            .expect("melt operation envelope"),
    );
    persist_and_apply_entry(&mint, &melt_entry).await;

    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        0,
        "catch-up reservation must not pay during deterministic application"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("reserved proof states"),
        vec![
            Some(State::Pending),
            Some(State::Pending),
            Some(State::Pending)
        ]
    );
    assert!(localstore
        .get_blind_signatures(&[change_output.blinded_secret])
        .await
        .expect("pre-observation change signature lookup")[0]
        .is_none());

    let first_observation = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 2,
                state: MeltQuoteState::Paid,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: Some("catch-up-paid-preimage"),
            },
        ),
    );
    persist_and_apply_entry(&mint, &first_observation).await;
    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        0,
        "first catch-up observation must not pay"
    );
    let quote_after_single = localstore
        .get_melt_quote(&quote)
        .await
        .expect("single-observation quote lookup")
        .expect("melt quote");
    assert_eq!(quote_after_single.state, MeltQuoteState::Pending);

    let matching_second = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 3,
                state: MeltQuoteState::Paid,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: Some("catch-up-paid-preimage"),
            },
        ),
    );
    persist_and_apply_entry(&mint, &matching_second).await;

    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        0,
        "catch-up paid quorum must not duplicate the outgoing payment"
    );
    let quote_after_quorum = localstore
        .get_melt_quote(&quote)
        .await
        .expect("quorum quote lookup")
        .expect("melt quote");
    assert_eq!(quote_after_quorum.state, MeltQuoteState::Paid);
    assert_eq!(
        quote_after_quorum.payment_proof,
        Some("catch-up-paid-preimage".to_string())
    );
    assert!(
        localstore
            .get_melt_saga_by_quote_id(&quote)
            .await
            .expect("quorum saga lookup")
            .is_none(),
        "paid catch-up quorum should clear the melt saga"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("quorum proof states"),
        vec![Some(State::Spent), Some(State::Spent), Some(State::Spent)]
    );
    let change = localstore
        .get_blind_signatures(&[change_output.blinded_secret])
        .await
        .expect("quorum change signature lookup")[0]
        .clone()
        .expect("catch-up paid change signature");
    assert_eq!(change.amount, Amount::from(1));
    let completed_operation = localstore
        .get_completed_operation(&federation_operation_uuid(melt_entry.operation_id))
        .await
        .expect("catch-up paid completed operation lookup")
        .expect("catch-up paid completed operation");
    assert_eq!(completed_operation.completed_at(), &Some(0));

    let duplicate = mint
        .melt_federation(&request, melt_entry.operation_id)
        .await
        .expect("duplicate catch-up melt should return persisted final response");
    assert_eq!(duplicate.state(), MeltQuoteState::Paid);
    let duplicate_change = duplicate.change().expect("duplicate catch-up change");
    assert_eq!(duplicate_change.len(), 1);
    assert_eq!(duplicate_change[0].amount, Amount::from(1));
    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        0,
        "duplicate final response after catch-up must not pay"
    );
}

#[tokio::test]
async fn stale_pending_melt_observation_after_paid_settlement_is_idempotent() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (quote, input_ys) =
        setup_pending_federated_melt(&mint, &localstore, &runtime_config, &mut journal).await;

    let paid_observation = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 1,
                state: MeltQuoteState::Paid,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: Some("paid-preimage"),
            },
        ),
    );
    persist_and_apply_entry(&mint, &paid_observation).await;

    let quote_after_paid = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(quote_after_paid.state, MeltQuoteState::Paid);
    assert_eq!(
        quote_after_paid.payment_proof,
        Some("paid-preimage".to_string())
    );

    let stale_pending = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 2,
                state: MeltQuoteState::Pending,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: None,
            },
        ),
    );
    persist_and_apply_entry(&mint, &stale_pending).await;

    let quote_after_stale = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(quote_after_stale.state, MeltQuoteState::Paid);
    assert_eq!(
        quote_after_stale.payment_proof,
        Some("paid-preimage".to_string())
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states after stale pending"),
        vec![Some(State::Spent), Some(State::Spent)]
    );
    // The stale observation of the paid, final quote is not recorded.
    let observations = localstore
        .get_federation_payment_observations(FederationPaymentObservationSelection::History {
            context: FederationPaymentObservationContext::MeltQuote,
            quote: &quote.to_string(),
        })
        .await
        .expect("observation rows");
    assert_eq!(observations.len(), 1);
    assert!(observations[0].terminal_operation_index.is_some());
}

#[tokio::test]
async fn stale_pending_melt_observation_after_failed_rollback_is_idempotent() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (quote, input_ys) =
        setup_pending_federated_melt(&mint, &localstore, &runtime_config, &mut journal).await;

    let failed_observation = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 1,
                state: MeltQuoteState::Failed,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: None,
            },
        ),
    );
    persist_and_apply_entry(&mint, &failed_observation).await;

    let quote_after_failed = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(quote_after_failed.state, MeltQuoteState::Unpaid);
    assert!(
        localstore
            .get_melt_saga_by_quote_id(&quote)
            .await
            .expect("melt saga lookup")
            .is_none(),
        "failed rollback should clear the pending melt saga"
    );

    let stale_pending = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 2,
                state: MeltQuoteState::Pending,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: None,
            },
        ),
    );
    persist_and_apply_entry(&mint, &stale_pending).await;

    let quote_after_stale = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(quote_after_stale.state, MeltQuoteState::Unpaid);
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states after stale pending"),
        vec![None, None]
    );
    let observations = localstore
        .get_federation_payment_observations(FederationPaymentObservationSelection::History {
            context: FederationPaymentObservationContext::MeltQuote,
            quote: &quote.to_string(),
        })
        .await
        .expect("observation rows")
        .into_iter()
        .map(|observation| observation.record)
        .collect::<Vec<_>>();
    assert_eq!(observations.len(), 2);
}

#[tokio::test]
async fn real_policy_failed_melt_observations_rollback_from_stored_quorum() {
    let policy = FederationPaymentObservationPolicy::member_quorum(2);
    let runtime_config = runtime_config_with_payment_policy(policy);
    let (mint, localstore) =
        federated_test_mint_with_backend_agnostic_payment(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (quote, input_ys) =
        setup_pending_federated_melt(&mint, &localstore, &runtime_config, &mut journal).await;

    let first_observation = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 1,
                state: MeltQuoteState::Failed,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: None,
            },
        ),
    );
    persist_and_apply_entry(&mint, &first_observation).await;

    let quote_after_single = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(quote_after_single.state, MeltQuoteState::Pending);
    assert!(
        localstore
            .get_melt_saga_by_quote_id(&quote)
            .await
            .expect("melt saga lookup")
            .is_some(),
        "single failed observation must not compensate pending inputs"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states after single failed observation"),
        vec![Some(State::Pending), Some(State::Pending)]
    );

    let matching_second = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 2,
                state: MeltQuoteState::Failed,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: None,
            },
        ),
    );
    persist_and_apply_entry(&mint, &matching_second).await;

    let quote_after_quorum = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(quote_after_quorum.state, MeltQuoteState::Unpaid);
    assert!(
        localstore
            .get_melt_saga_by_quote_id(&quote)
            .await
            .expect("melt saga lookup")
            .is_none(),
        "matching failed quorum should clear the pending melt saga"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states after rollback"),
        vec![None, None]
    );

    let conflicting_paid = appended_entry(
        &mut journal,
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer: 3,
                state: MeltQuoteState::Paid,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: Some("late-preimage"),
            },
        ),
    );
    persist_and_apply_entry(&mint, &conflicting_paid).await;

    let quote_after_conflict = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(quote_after_conflict.state, MeltQuoteState::Unpaid);
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states after conflict"),
        vec![None, None]
    );

    let observations_after_conflict = localstore
        .get_federation_payment_observations(FederationPaymentObservationSelection::History {
            context: FederationPaymentObservationContext::MeltQuote,
            quote: &quote.to_string(),
        })
        .await
        .expect("conflicting melt observation rows")
        .into_iter()
        .map(|observation| observation.record)
        .collect::<Vec<_>>();
    assert_eq!(observations_after_conflict.len(), 3);
}

#[tokio::test]
async fn offline_melt_author_cannot_veto_payment_beyond_bounded_lease() {
    let mut configs = runtime_configs();
    let author_config = configs.remove(0);
    let follower_config = configs.remove(0);
    let (author, _author_store) = federated_test_mint(author_config.clone()).await;
    let (follower, follower_store) = federated_test_mint(follower_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    let quote_request = fake_melt_quote_request(1_000, MeltQuoteState::Paid);
    let MeltQuoteRequest::Bolt11(bolt11_request) = &quote_request else {
        panic!("bolt11 quote request");
    };
    let quote_entry = appended_entry(
        &mut journal,
        author_config.melt_quote_operation(
            quote.clone(),
            quote_request.clone(),
            test_melt_quote_response(&quote, &quote_request),
            cdk_common::federation::FederationMeltQuoteMetadata {
                created_time: 1_700_000_000,
                request_lookup_id: Some(cdk_common::payment::PaymentIdentifier::PaymentHash(
                    *bolt11_request.request.payment_hash().as_ref(),
                )),
                extra_json: None,
                estimated_blocks: None,
            },
        ),
    );
    persist_and_apply_entry(&author, &quote_entry).await;
    persist_and_apply_entry(&follower, &quote_entry).await;

    let melt_entry = appended_entry(
        &mut journal,
        author_config
            .melt_operation(MeltRequest::new(
                quote.clone(),
                vec![
                    proof_for_runtime(&author_config, "author-veto-input-one"),
                    proof_for_runtime(&author_config, "author-veto-input-two"),
                ],
                None,
            ))
            .expect("melt operation"),
    );
    persist_and_apply_entry(&author, &melt_entry).await;
    persist_and_apply_entry(&follower, &melt_entry).await;
    assert_eq!(
        follower
            .localstore
            .get_melt_quote(&quote)
            .await
            .expect("follower quote lookup")
            .expect("follower quote")
            .state,
        MeltQuoteState::Pending
    );

    // The accepted author is offline: it never probes. While the lease has
    // not expired, the follower still cannot pay.
    assert!(follower
        .probe_federation_melt_quote_payment(&quote)
        .await
        .expect("follower probe before lease expiry")
        .is_none());

    // Advance the follower's consensus frontier beyond the bounded actor
    // lease with unrelated operations.
    for nonce in 0..8_u64 {
        let filler_entry = appended_entry(
            &mut journal,
            melt_quote_op(
                &author_config,
                QuoteId::new(),
                pending_melt_quote_request(2_000 + nonce),
            ),
        );
        persist_and_apply_entry(&follower, &filler_entry).await;
    }

    // With the author still offline past the bounded lease, the follower must
    // be able to continue the same payment safely and the quote must reach a
    // paid observation instead of remaining vetoed.
    let takeover = follower
        .probe_federation_melt_quote_payment(&quote)
        .await
        .expect("follower takeover probe");
    assert!(
        takeover.is_some(),
        "the accepted author's offline veto left the quote pending: follower \
         probe returned None"
    );
    let takeover = takeover.expect("takeover observation");
    assert_eq!(takeover.state, MeltQuoteState::Paid);
    assert_eq!(
        takeover.payment_id,
        Some(cdk_common::payment::PaymentIdentifier::PaymentHash(
            *bolt11_request.request.payment_hash().as_ref()
        )),
        "the takeover must continue the same payment under its durable key"
    );
    let saga_after = follower_store
        .get_melt_saga_by_quote_id(&quote)
        .await
        .expect("follower saga lookup")
        .expect("follower saga");
    assert_eq!(
        saga_after.state,
        cdk_common::mint::SagaStateEnum::Melt(cdk_common::mint::MeltSagaState::PaymentAttempted)
    );
}

#[tokio::test]
async fn lease_takeover_after_author_backend_success_keeps_matching_paid_evidence() {
    let mut configs = runtime_configs();
    let author_config = configs.remove(0);
    let follower_config = configs.remove(0);
    let (author, _author_store) = federated_test_mint(author_config.clone()).await;
    let (follower, _follower_store) = federated_test_mint(follower_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    let quote_request = fake_melt_quote_request(1_000, MeltQuoteState::Paid);
    let MeltQuoteRequest::Bolt11(bolt11_request) = &quote_request else {
        panic!("bolt11 quote request");
    };
    let expected_payment_id = cdk_common::payment::PaymentIdentifier::PaymentHash(
        *bolt11_request.request.payment_hash().as_ref(),
    );
    let quote_entry = appended_entry(
        &mut journal,
        author_config.melt_quote_operation(
            quote.clone(),
            quote_request.clone(),
            test_melt_quote_response(&quote, &quote_request),
            cdk_common::federation::FederationMeltQuoteMetadata {
                created_time: 1_700_000_000,
                request_lookup_id: Some(expected_payment_id.clone()),
                extra_json: None,
                estimated_blocks: None,
            },
        ),
    );
    persist_and_apply_entry(&author, &quote_entry).await;
    persist_and_apply_entry(&follower, &quote_entry).await;

    let melt_entry = appended_entry(
        &mut journal,
        author_config
            .melt_operation(MeltRequest::new(
                quote.clone(),
                vec![
                    proof_for_runtime(&author_config, "author-success-input-one"),
                    proof_for_runtime(&author_config, "author-success-input-two"),
                ],
                None,
            ))
            .expect("melt operation"),
    );
    persist_and_apply_entry(&author, &melt_entry).await;
    persist_and_apply_entry(&follower, &melt_entry).await;

    // The author pays while it holds the first lease epoch, then crashes
    // before its observation can help the quote finalize.
    let author_observation = author
        .probe_federation_melt_quote_payment(&quote)
        .await
        .expect("author probe")
        .expect("author paid observation");
    assert_eq!(author_observation.state, MeltQuoteState::Paid);
    assert_eq!(
        author_observation.payment_id,
        Some(expected_payment_id.clone())
    );

    for nonce in 0..8_u64 {
        let filler_entry = appended_entry(
            &mut journal,
            melt_quote_op(
                &author_config,
                QuoteId::new(),
                pending_melt_quote_request(2_000 + nonce),
            ),
        );
        persist_and_apply_entry(&follower, &filler_entry).await;
    }

    // The takeover member continues the same payment under the same durable
    // key, so the paid evidence it reports matches the author's instead of
    // splitting the observation quorum.
    let takeover = follower
        .probe_federation_melt_quote_payment(&quote)
        .await
        .expect("follower takeover probe")
        .expect("follower takeover observation");
    assert_eq!(takeover.state, MeltQuoteState::Paid);
    assert_eq!(takeover.payment_id, Some(expected_payment_id));
}

#[tokio::test]
async fn retried_melt_after_failed_rollback_finalizes_paid_without_competing_quorums() {
    let policy = FederationPaymentObservationPolicy::member_quorum(2);
    let runtime_config = runtime_config_with_payment_policy(policy);
    let (mint, localstore) =
        federated_test_mint_with_backend_agnostic_payment(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (quote, _input_ys) =
        setup_pending_federated_melt(&mint, &localstore, &runtime_config, &mut journal).await;

    // Attempt 1 fails with a 2-of-3 Failed quorum, rolling the quote back Pending -> Unpaid.
    for observer in [1_u16, 2] {
        let failed = appended_entry(
            &mut journal,
            melt_payment_observation_envelope(
                &runtime_config,
                &quote,
                MeltPaymentObservationFixture {
                    observer,
                    state: MeltQuoteState::Failed,
                    amount: Amount::from(1),
                    fee_reserve: Amount::from(1),
                    payment_id: None,
                    payment_proof: None,
                },
            ),
        );
        persist_and_apply_entry(&mint, &failed).await;
    }
    assert_eq!(
        localstore
            .get_melt_quote(&quote)
            .await
            .expect("quote after rollback")
            .expect("quote")
            .state,
        MeltQuoteState::Unpaid
    );

    // A late Member 3 Failed observation arriving while Unpaid must be retired
    // before Attempt 2 begins so it cannot interfere with Attempt 2.
    let mut next_index = journal.next_index();
    let mut prev_digest = journal.latest_order_digest();
    let mut next_chained_entry = |envelope: FederationOperationEnvelope| {
        let mut entry = accepted_entry_without_journal(next_index, envelope);
        entry.previous_order_digest = prev_digest;
        entry.order_digest = FederationJournalDigest::from_bytes([(next_index + 50) as u8; 32]);
        prev_digest = entry.order_digest;
        next_index += 1;
        entry
    };
    let late_m3_failed = next_chained_entry(melt_payment_observation_envelope(
        &runtime_config,
        &quote,
        MeltPaymentObservationFixture {
            observer: 3,
            state: MeltQuoteState::Failed,
            amount: Amount::from(1),
            fee_reserve: Amount::from(1),
            payment_id: None,
            payment_proof: None,
        },
    ));
    persist_and_apply_entry(&mint, &late_m3_failed).await;

    // Attempt 2 submits a fresh melt for the same quote (Unpaid -> Pending).
    let attempt_2_inputs = vec![
        proof_for_runtime(&runtime_config, "retry-melt-input-1"),
        proof_for_runtime(&runtime_config, "retry-melt-input-2"),
    ];
    let attempt_2_ys: Vec<PublicKey> = attempt_2_inputs
        .iter()
        .map(|p| p.y().expect("proof y"))
        .collect();
    let attempt_2_melt = next_chained_entry(
        runtime_config
            .melt_operation(MeltRequest::new(quote.clone(), attempt_2_inputs, None))
            .expect("attempt 2 melt op"),
    );
    persist_and_apply_entry(&mint, &attempt_2_melt).await;
    assert_eq!(
        localstore
            .get_melt_quote(&quote)
            .await
            .expect("quote after attempt 2")
            .expect("quote")
            .state,
        MeltQuoteState::Pending
    );

    // Attempt 2 succeeds with a 2-of-3 Paid quorum.
    for observer in [1_u16, 2] {
        let paid = next_chained_entry(melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer,
                state: MeltQuoteState::Paid,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: Some("attempt-2-preimage"),
            },
        ));
        persist_and_apply_entry(&mint, &paid).await;
    }

    let final_quote = localstore
        .get_melt_quote(&quote)
        .await
        .expect("final quote lookup")
        .expect("final quote");
    assert_eq!(
        final_quote.state,
        MeltQuoteState::Paid,
        "retried melt must finalize to Paid instead of deadlocking on retired Attempt 1 Failed observations"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&attempt_2_ys)
            .await
            .expect("attempt 2 proof states"),
        vec![Some(State::Spent), Some(State::Spent)]
    );
}

#[tokio::test]
async fn non_actor_member_submits_failed_melt_observation_promptly_on_idle_federation() {
    let mut configs = runtime_configs();
    let author_config = configs.remove(0);
    let follower_config = configs.remove(0);

    // Author and follower share a payment backend so the follower observes
    // the Failed outgoing payment status once the author attempts payment.
    let shared_wallet: DynMintPayment = std::sync::Arc::new(cdk_fake_wallet::FakeWallet::new(
        cdk_common::common::FeeReserve {
            min_fee_reserve: Amount::from(1),
            percent_fee_reserve: 0.0,
        },
        HashMap::new(),
        HashSet::new(),
        0,
        CurrencyUnit::Sat,
    ));

    let (author, _author_store) =
        federated_test_mint_with_payment_processor(author_config.clone(), shared_wallet.clone())
            .await;
    let (follower, _follower_store) =
        federated_test_mint_with_payment_processor(follower_config.clone(), shared_wallet).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    let quote_request = fake_melt_quote_request(1_000, MeltQuoteState::Failed);
    let MeltQuoteRequest::Bolt11(bolt11_request) = &quote_request else {
        panic!("bolt11 quote request");
    };
    let quote_entry = appended_entry(
        &mut journal,
        author_config.melt_quote_operation(
            quote.clone(),
            quote_request.clone(),
            test_melt_quote_response(&quote, &quote_request),
            cdk_common::federation::FederationMeltQuoteMetadata {
                created_time: 1_700_000_000,
                request_lookup_id: Some(cdk_common::payment::PaymentIdentifier::PaymentHash(
                    *bolt11_request.request.payment_hash().as_ref(),
                )),
                extra_json: None,
                estimated_blocks: None,
            },
        ),
    );
    persist_and_apply_entry(&author, &quote_entry).await;
    persist_and_apply_entry(&follower, &quote_entry).await;

    let melt_entry = appended_entry(
        &mut journal,
        author_config
            .melt_operation(MeltRequest::new(
                quote.clone(),
                vec![
                    proof_for_runtime(&author_config, "idle-fail-input-1"),
                    proof_for_runtime(&author_config, "idle-fail-input-2"),
                ],
                None,
            ))
            .expect("melt op"),
    );
    persist_and_apply_entry(&author, &melt_entry).await;
    persist_and_apply_entry(&follower, &melt_entry).await;

    // Author attempts payment and gets Failed (writing Failed to shared backend).
    let author_obs = author
        .probe_federation_melt_quote_payment(&quote)
        .await
        .expect("author probe")
        .expect("author must observe Failed");
    assert_eq!(author_obs.state, MeltQuoteState::Failed);

    // Without advancing the journal (idle federation, author still holds lease),
    // the non-actor follower probes and must ALSO submit Failed so MemberQuorum can roll back.
    let follower_obs = follower
        .probe_federation_melt_quote_payment(&quote)
        .await
        .expect("follower probe");
    assert_eq!(
        follower_obs.as_ref().map(|obs| obs.state),
        Some(MeltQuoteState::Failed),
        "non-actor member must emit Failed when backend authoritatively reports Failed"
    );
}

#[tokio::test]
async fn over_reserve_paid_melt_observation_finalizes_with_zero_change() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (quote, input_ys) =
        setup_pending_federated_melt(&mint, &localstore, &runtime_config, &mut journal).await;

    // External payment settled at total_spent = 3 sat (> amount 1 + fee_reserve 1 = 2 sat),
    // e.g. from msat-to-sat ceiling rounding or an uncapped backend fee.
    let over_reserve_paid = FederationMeltQuotePaymentObservation {
        quote: quote.to_string(),
        observer: MemberId::new(1).expect("member 1"),
        method: PaymentMethod::Known(KnownMethod::Bolt11),
        state: MeltQuoteState::Paid,
        amount: Amount::from(1),
        fee_reserve: Amount::from(1),
        total_spent: Some(Amount::from(3)),
        payment_id: None,
        payment_proof: Some("over-reserve-preimage".to_string()),
    };
    over_reserve_paid
        .validate_settlement()
        .expect("over-reserve paid observation must pass validate_settlement");

    let paid_entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::MeltQuotePayment(over_reserve_paid)),
    );
    persist_and_apply_entry(&mint, &paid_entry).await;

    let final_quote = localstore
        .get_melt_quote(&quote)
        .await
        .expect("quote lookup")
        .expect("quote");
    assert_eq!(final_quote.state, MeltQuoteState::Paid);
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states"),
        vec![Some(State::Spent), Some(State::Spent)]
    );
    assert!(
        localstore
            .get_blind_signatures_for_quote(&quote)
            .await
            .expect("change sigs")
            .is_empty(),
        "over-reserve melt must issue zero change signatures"
    );
}

#[tokio::test]
async fn refused_failure_rollback_preserves_federation_saga_link_until_finalization() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (quote_id, _) =
        setup_pending_federated_melt(&mint, &localstore, &runtime_config, &mut journal).await;

    let saga = localstore
        .get_melt_saga_by_quote_id(&quote_id)
        .await
        .expect("saga lookup")
        .expect("pending melt saga");
    let linked_op = localstore
        .get_federation_saga_operation_id(&saga.operation_id)
        .await
        .expect("saga link lookup")
        .expect("federation saga link must exist");

    // Advance the saga to Finalizing (e.g. crash after payment succeeded).
    let mut tx = localstore.begin_transaction().await.expect("begin tx");
    let mut acquired_saga = tx
        .get_saga_for_update(&saga.operation_id)
        .await
        .expect("lock saga")
        .expect("saga exists");
    tx.update_acquired_saga(
        &mut acquired_saga,
        SagaStateEnum::Melt(MeltSagaState::Finalizing),
    )
    .await
    .expect("update saga to finalizing");
    tx.commit().await.expect("commit finalizing state");
    let finalizing_saga = acquired_saga.inner();

    let mut quote = localstore
        .get_melt_quote(&quote_id)
        .await
        .expect("quote lookup")
        .expect("quote");
    let failed_response = cdk_common::payment::MakePaymentResponse {
        payment_lookup_id: cdk_common::payment::PaymentIdentifier::CustomId(
            "late-failed".to_string(),
        ),
        payment_proof: None,
        status: MeltQuoteState::Failed,
        total_spent: Amount::new(0, CurrencyUnit::Sat),
    };

    // A late negative outcome is ignored while Finalizing and must NOT delete
    // the federation saga link while the saga row is still alive.
    let mut tx = localstore.begin_transaction().await.expect("begin tx");
    let _ = crate::mint::federation::melt::process_federation_melt_saga_outcome_in_transaction(
        &mut tx,
        &runtime_config,
        &finalizing_saga,
        &mut quote,
        &failed_response,
    )
    .await
    .expect("ignored failure outcome should succeed");
    tx.commit().await.expect("commit ignored outcome");

    assert_eq!(
        localstore
            .get_federation_saga_operation_id(&saga.operation_id)
            .await
            .expect("saga link after refused rollback"),
        Some(linked_op),
        "refused rollback must preserve federation_saga_links for the live saga"
    );

    // Once the saga is actually finalized and deleted, the link must be gone.
    let paid_observation = FederationMeltQuotePaymentObservation {
        quote: quote_id.to_string(),
        observer: MemberId::new(1).expect("member 1"),
        method: PaymentMethod::Known(KnownMethod::Bolt11),
        state: MeltQuoteState::Paid,
        amount: Amount::from(1),
        fee_reserve: Amount::from(1),
        total_spent: Some(Amount::from(1)),
        payment_id: None,
        payment_proof: Some("finalized-preimage".to_string()),
    };
    let paid_entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::MeltQuotePayment(paid_observation)),
    );
    persist_and_apply_entry(&mint, &paid_entry).await;

    assert!(localstore
        .get_melt_saga_by_quote_id(&quote_id)
        .await
        .expect("saga lookup after finalization")
        .is_none());
    assert_eq!(
        localstore
            .get_federation_saga_operation_id(&saga.operation_id)
            .await
            .expect("saga link after finalization"),
        None,
        "finalizing the saga must leave no orphaned federation_saga_links row"
    );
}
