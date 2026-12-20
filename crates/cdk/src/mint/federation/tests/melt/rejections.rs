use super::*;

#[tokio::test]
async fn apply_federation_melt_rejects_bad_proof_signature_before_state_changes() {
    let mut harness = FederationMeltTestHarness::new().await;
    let quote = harness.apply_bolt11_quote(1_000).await;

    let mut input = proof_for_runtime(&harness.runtime_config, "bad melt proof signature");
    input.c = PublicKey::from(BlsG1PublicKey::hash_to_curve(
        b"invalid federation melt proof signature",
    ));
    let mut change_output = output_for_runtime(&harness.runtime_config, b"bad melt proof change");
    change_output.amount = Amount::ZERO;

    harness
        .assert_melt_rejected_before_state_changes(
            &quote,
            vec![input],
            Some(vec![change_output]),
            "bad proof signature",
            |err| {
                assert!(matches!(
                    err,
                    Error::DHKE(cdk_common::dhke::Error::TokenNotVerified)
                ))
            },
        )
        .await;
}

#[tokio::test]
async fn apply_federation_melt_rejects_oversized_proof_content_before_state_changes() {
    use cdk_common::nuts::{P2PKWitness, Witness};

    let mut harness = FederationMeltTestHarness::new().await;
    let secret_quote = harness.apply_bolt11_quote(1_000).await;
    let keyset = harness.runtime_config.public_config().keysets[0].clone();

    let oversized_secret =
        Secret::new("s".repeat(crate::mint::verification::MAX_PROOF_CONTENT_LEN + 1));
    let secret_input = proof_for_secret(&keyset, 2, oversized_secret);
    harness
        .assert_melt_rejected_before_state_changes(
            &secret_quote,
            vec![secret_input],
            None,
            "oversized secret",
            |err| {
                assert!(matches!(
                    err,
                    Error::ProofContentTooLarge {
                        actual,
                        max: crate::mint::verification::MAX_PROOF_CONTENT_LEN,
                    } if actual == crate::mint::verification::MAX_PROOF_CONTENT_LEN + 1
                ));
            },
        )
        .await;

    let witness_quote = harness.apply_bolt11_quote(1_000).await;
    let mut witness_input =
        proof_for_runtime(&harness.runtime_config, "oversized witness melt input");
    witness_input.witness = Some(Witness::P2PKWitness(P2PKWitness {
        signatures: vec!["s".repeat(crate::mint::verification::MAX_PROOF_CONTENT_LEN + 1)],
    }));
    harness
        .assert_melt_rejected_before_state_changes(
            &witness_quote,
            vec![witness_input],
            None,
            "oversized witness",
            |err| {
                assert!(matches!(
                    err,
                    Error::ProofContentTooLarge {
                        max: crate::mint::verification::MAX_PROOF_CONTENT_LEN,
                        ..
                    }
                ));
            },
        )
        .await;
}

#[tokio::test]
async fn apply_federation_melt_rejects_duplicate_inputs_before_state_changes() {
    let mut harness = FederationMeltTestHarness::new().await;
    let quote = harness.apply_bolt11_quote(1_000).await;
    let input = proof_for_runtime(&harness.runtime_config, "duplicate melt input");

    harness
        .assert_melt_rejected_before_state_changes(
            &quote,
            vec![input.clone(), input],
            None,
            "duplicate inputs",
            |err| assert!(matches!(err, Error::DuplicateInputs)),
        )
        .await;
}

#[tokio::test]
async fn apply_federation_melt_rejects_p2pk_missing_witness_before_state_changes() {
    let mut harness = FederationMeltTestHarness::new().await;
    let quote = harness.apply_bolt11_quote(1_000).await;
    let (input, _signing_key) =
        p2pk_locked_proof_for_runtime(&harness.runtime_config, SigFlag::SigInputs);

    harness
        .assert_melt_rejected_before_state_changes(
            &quote,
            vec![input],
            None,
            "p2pk missing witness",
            |_err| {},
        )
        .await;
}

#[tokio::test]
async fn apply_federation_melt_rejects_non_v3_change_before_state_changes() {
    let mut harness = FederationMeltTestHarness::new().await;
    let quote = harness.apply_bolt11_quote(1_000).await;
    let input = proof_for_runtime(&harness.runtime_config, "non-v3 melt change input");
    let mut change_output = non_v3_output_for_runtime(&harness.runtime_config);
    change_output.amount = Amount::ZERO;

    harness
        .assert_melt_rejected_before_state_changes(
            &quote,
            vec![input],
            Some(vec![change_output]),
            "non-v3 change",
            |err| {
                assert!(matches!(
                    err,
                    Error::Federation(FederationError::InvalidFederatedKeysetVersion { .. })
                ));
            },
        )
        .await;
}

#[tokio::test]
async fn apply_federation_melt_rejects_unbalanced_inputs_before_payment_attempt() {
    let mut harness = FederationMeltTestHarness::new().await;
    let quote = harness.apply_bolt11_quote(1_000).await;
    let input = proof_for_runtime(&harness.runtime_config, "unbalanced melt input");

    harness
        .assert_melt_rejected_before_state_changes(
            &quote,
            vec![input],
            None,
            "unbalanced inputs",
            |err| assert!(matches!(err, Error::TransactionUnbalanced(1, 1, 1))),
        )
        .await;
}

#[tokio::test]
async fn apply_federation_melt_rejects_pending_quote_reuse_before_payment_attempt() {
    let runtime_config = runtime_config();
    let (mint, localstore, make_payment_calls) =
        federated_test_mint_with_counting_payment_processor(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (quote, original_input_ys) =
        setup_pending_federated_melt(&mint, &localstore, &runtime_config, &mut journal).await;
    let payment_calls_after_original = make_payment_calls.load(Ordering::Relaxed);

    let input = proof_for_runtime(&runtime_config, "pending quote reuse melt input");
    let input_y = input.y().expect("pending quote reuse melt input y");
    let conflicting_envelope = runtime_config
        .melt_operation(MeltRequest::new(quote.clone(), vec![input], None))
        .expect("pending quote reuse melt operation");
    let conflicting_operation_id = conflicting_envelope
        .operation_id()
        .expect("pending quote reuse operation id");
    let conflicting_operation_id_string = conflicting_operation_id.to_string();
    let previous_order_digest = FederationJournalDigest::from_bytes([1; 32]);
    let order_digest = FederationJournalDigest::from_bytes([2; 32]);
    let conflicting_entry = FederationJournalEntry {
        index: 42,
        operation_id: conflicting_operation_id,
        conflict_keys: conflicting_envelope.operation.conflict_keys(),
        envelope: conflicting_envelope,
        previous_order_digest,
        order_digest,
        consensus_evidence: None,
        application: FederationApplicationState::Accepted {},
    };
    persist_journal_entry(&localstore, &conflicting_entry).await;

    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&conflicting_entry))
            .await,
        Err(Error::PendingQuote)
    ));

    assert_eq!(
        localstore
            .get_proofs_states(&[input_y])
            .await
            .expect("conflicting pending-quote proof state"),
        vec![None],
        "conflicting pending-quote melt must fail before proof state storage"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&original_input_ys)
            .await
            .expect("original pending-quote proof states"),
        vec![Some(State::Pending), Some(State::Pending)],
        "the original pending melt must remain reserved"
    );

    let stored_quote = localstore
        .get_melt_quote(&quote)
        .await
        .expect("pending quote lookup")
        .expect("pending quote");
    assert_eq!(
        stored_quote.state,
        MeltQuoteState::Pending,
        "conflicting pending-quote melt must leave the first operation pending"
    );
    let saga = localstore
        .get_melt_saga_by_quote_id(&quote)
        .await
        .expect("pending quote saga lookup")
        .expect("pending quote saga");
    assert_ne!(
        localstore
            .get_federation_saga_operation_id(&saga.operation_id)
            .await
            .expect("pending quote saga federation link")
            .map(|id| id.to_string())
            .as_deref(),
        Some(conflicting_operation_id_string.as_str()),
        "conflicting operation must not take over the pending quote saga"
    );
    assert!(
        localstore
            .get_completed_operation(&federation_operation_uuid(conflicting_entry.operation_id))
            .await
            .expect("conflicting pending-quote completed operation lookup")
            .is_none(),
        "conflicting pending-quote melt must fail before completed-operation storage"
    );
    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        payment_calls_after_original,
        "conflicting pending-quote melt must not attempt another payment"
    );
}

#[tokio::test]
async fn melt_federation_pending_quote_allows_same_operation_replay_without_payment_attempt() {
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

    let proofs = vec![
        proof_for_runtime(&runtime_config, "same operation replay first input"),
        proof_for_runtime(&runtime_config, "same operation replay second input"),
    ];
    let input_ys = proofs.ys().expect("same operation replay input ys");
    let request = MeltRequest::new(quote.clone(), proofs, None);
    let melt_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(request.clone())
            .expect("same operation replay melt operation"),
    );
    persist_and_apply_entry(&mint, &melt_entry).await;
    let payment_calls_after_original = make_payment_calls.load(Ordering::Relaxed);

    let replay = mint
        .melt_federation(&request, melt_entry.operation_id)
        .await
        .expect("same operation pending replay");
    assert_eq!(replay.state(), MeltQuoteState::Pending);
    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        payment_calls_after_original,
        "same-operation pending replay must not attempt another payment"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("same operation replay proof states"),
        vec![Some(State::Pending), Some(State::Pending)]
    );
}

#[tokio::test]
async fn apply_federation_melt_rejects_paid_quote_reuse_with_different_inputs() {
    let policy = FederationPaymentObservationPolicy::member_quorum(2);
    let runtime_config = runtime_config_with_payment_policy(policy);
    let (mint, localstore, make_payment_calls) =
        federated_test_mint_with_counting_payment_processor(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (quote, original_input_ys) =
        setup_pending_federated_melt(&mint, &localstore, &runtime_config, &mut journal).await;

    apply_paid_melt_observation_quorum(
        &mint,
        &runtime_config,
        &mut journal,
        &quote,
        "terminal-paid-input-preimage",
    )
    .await;
    let payment_calls_after_paid = make_payment_calls.load(Ordering::Relaxed);

    let conflicting_input = proof_for_runtime(&runtime_config, "paid quote reuse different input");
    let conflicting_input_y = conflicting_input
        .y()
        .expect("paid quote reuse different input y");
    let conflicting_envelope = runtime_config
        .melt_operation(MeltRequest::new(
            quote.clone(),
            vec![conflicting_input],
            None,
        ))
        .expect("paid quote reuse different input operation");
    let conflicting_operation_id = conflicting_envelope
        .operation_id()
        .expect("paid quote reuse different input operation id");
    let conflicting_entry = accepted_entry_without_journal(43, conflicting_envelope);
    persist_journal_entry(&localstore, &conflicting_entry).await;

    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&conflicting_entry))
            .await,
        Err(Error::RequestAlreadyPaid)
    ));

    assert_eq!(
        localstore
            .get_proofs_states(&[conflicting_input_y])
            .await
            .expect("conflicting terminal-paid input state"),
        vec![None],
        "conflicting terminal-paid melt must fail before proof state storage"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&original_input_ys)
            .await
            .expect("original terminal-paid input states"),
        vec![Some(State::Spent), Some(State::Spent)]
    );
    assert!(
        localstore
            .get_completed_operation(&federation_operation_uuid(conflicting_operation_id))
            .await
            .expect("conflicting terminal-paid completed operation lookup")
            .is_none(),
        "conflicting terminal-paid melt must fail before completed-operation storage"
    );
    assert_eq!(
        localstore
            .get_federation_journal_entry(
                FederationJournalEntryKey::Operation(conflicting_operation_id),
                None
            )
            .await
            .expect("conflicting terminal-paid journal lookup")
            .expect("conflicting terminal-paid journal entry")
            .status(),
        FederationOperationStatus::Accepted,
        "conflicting terminal-paid melt must not be marked applied"
    );
    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        payment_calls_after_paid,
        "conflicting terminal-paid melt must not attempt another payment"
    );
}

#[tokio::test]
async fn apply_federation_melt_rejects_paid_quote_reuse_with_different_change_outputs() {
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

    let original_proofs = vec![
        proof_for_runtime(&runtime_config, "terminal-paid-change-input-one"),
        proof_for_runtime(&runtime_config, "terminal-paid-change-input-two"),
        proof_for_runtime(&runtime_config, "terminal-paid-change-input-three"),
    ];
    let original_input_ys = original_proofs.ys().expect("terminal-paid change input ys");
    let mut original_change = output_for_runtime(&runtime_config, b"terminal-paid original change");
    original_change.amount = Amount::ZERO;
    let original_request = MeltRequest::new(
        quote.clone(),
        original_proofs.clone(),
        Some(vec![original_change.clone()]),
    );
    let original_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(original_request.clone())
            .expect("terminal-paid change melt operation"),
    );
    persist_and_apply_entry(&mint, &original_entry).await;

    apply_paid_melt_observation_quorum(
        &mint,
        &runtime_config,
        &mut journal,
        &quote,
        "terminal-paid-change-preimage",
    )
    .await;
    let payment_calls_after_paid = make_payment_calls.load(Ordering::Relaxed);

    let mut conflicting_change =
        output_for_runtime(&runtime_config, b"terminal-paid conflicting change");
    conflicting_change.amount = Amount::ZERO;
    let conflicting_request = MeltRequest::new(
        quote.clone(),
        original_proofs,
        Some(vec![conflicting_change.clone()]),
    );
    let conflicting_envelope = runtime_config
        .melt_operation(conflicting_request)
        .expect("terminal-paid conflicting change operation");
    let conflicting_operation_id = conflicting_envelope
        .operation_id()
        .expect("terminal-paid conflicting change operation id");
    let conflicting_entry = accepted_entry_without_journal(44, conflicting_envelope);
    persist_journal_entry(&localstore, &conflicting_entry).await;

    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&conflicting_entry))
            .await,
        Err(Error::RequestAlreadyPaid)
    ));

    assert_eq!(
        localstore
            .get_proofs_states(&original_input_ys)
            .await
            .expect("original terminal-paid change input states"),
        vec![Some(State::Spent), Some(State::Spent), Some(State::Spent)]
    );
    assert!(
        localstore
            .get_blind_signatures(&[conflicting_change.blinded_secret])
            .await
            .expect("conflicting terminal-paid change signature lookup")[0]
            .is_none(),
        "conflicting terminal-paid change output must remain unsigned"
    );
    assert_eq!(
        localstore
            .get_federation_journal_entry(
                FederationJournalEntryKey::Operation(conflicting_operation_id),
                None
            )
            .await
            .expect("conflicting terminal-paid change journal lookup")
            .expect("conflicting terminal-paid change journal entry")
            .status(),
        FederationOperationStatus::Accepted,
        "conflicting terminal-paid change operation must not be marked applied"
    );
    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        payment_calls_after_paid,
        "conflicting terminal-paid change operation must not attempt another payment"
    );
}

#[tokio::test]
async fn apply_federation_melt_rejects_distinct_quote_for_paid_lookup_id_before_payment() {
    let policy = FederationPaymentObservationPolicy::member_quorum(2);
    let runtime_config = runtime_config_with_payment_policy(policy);
    let (mint, localstore, make_payment_calls) =
        federated_test_mint_with_counting_payment_processor(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let request = pending_melt_quote_request(1_000);
    let MeltQuoteRequest::Bolt11(bolt11_request) = &request else {
        panic!("expected bolt11 test request");
    };
    let request_lookup_id =
        PaymentIdentifier::PaymentHash(*bolt11_request.request.payment_hash().as_ref());
    let original_quote = QuoteId::new();
    let duplicate_quote = QuoteId::new();

    for quote in [&original_quote, &duplicate_quote] {
        let response = test_melt_quote_response(quote, &request);
        let entry = appended_entry(
            &mut journal,
            runtime_config.melt_quote_operation(
                quote.clone(),
                request.clone(),
                response,
                FederationMeltQuoteMetadata {
                    request_lookup_id: Some(request_lookup_id.clone()),
                    ..FederationMeltQuoteMetadata::default()
                },
            ),
        );
        persist_and_apply_entry(&mint, &entry).await;
    }

    let original_inputs = vec![
        proof_for_runtime(&runtime_config, "paid-lookup-original-input-one"),
        proof_for_runtime(&runtime_config, "paid-lookup-original-input-two"),
    ];
    let original_input_ys = original_inputs.ys().expect("paid lookup original input ys");
    let original_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(MeltRequest::new(
                original_quote.clone(),
                original_inputs,
                None,
            ))
            .expect("paid lookup original melt operation"),
    );
    persist_and_apply_entry(&mint, &original_entry).await;
    assert!(mint
        .probe_federation_melt_quote_payment(&original_quote)
        .await
        .expect("start original outgoing payment")
        .is_none());
    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 1);
    apply_paid_melt_observation_quorum(
        &mint,
        &runtime_config,
        &mut journal,
        &original_quote,
        "paid-lookup-original-preimage",
    )
    .await;

    let duplicate_inputs = vec![
        proof_for_runtime(&runtime_config, "paid-lookup-duplicate-input-one"),
        proof_for_runtime(&runtime_config, "paid-lookup-duplicate-input-two"),
    ];
    let duplicate_input_ys = duplicate_inputs
        .ys()
        .expect("paid lookup duplicate input ys");
    let duplicate_envelope = runtime_config
        .melt_operation(MeltRequest::new(
            duplicate_quote.clone(),
            duplicate_inputs,
            None,
        ))
        .expect("paid lookup duplicate melt operation");
    let duplicate_operation_id = duplicate_envelope
        .operation_id()
        .expect("paid lookup duplicate operation id");
    let duplicate_entry = appended_entry(&mut journal, duplicate_envelope);
    persist_journal_entry(&localstore, &duplicate_entry).await;

    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&duplicate_entry))
            .await,
        Err(Error::RequestAlreadyPaid)
    ));
    assert_eq!(
        localstore
            .get_melt_quote(&original_quote)
            .await
            .expect("original quote lookup")
            .expect("original quote")
            .state,
        MeltQuoteState::Paid
    );
    assert_eq!(
        localstore
            .get_melt_quote(&duplicate_quote)
            .await
            .expect("duplicate quote lookup")
            .expect("duplicate quote")
            .state,
        MeltQuoteState::Unpaid
    );
    assert_eq!(
        localstore
            .get_proofs_states(&original_input_ys)
            .await
            .expect("original proof states"),
        vec![Some(State::Spent), Some(State::Spent)]
    );
    assert_eq!(
        localstore
            .get_proofs_states(&duplicate_input_ys)
            .await
            .expect("duplicate proof states"),
        vec![None, None]
    );
    assert!(localstore
        .get_melt_saga_by_quote_id(&duplicate_quote)
        .await
        .expect("duplicate saga lookup")
        .is_none());
    assert!(localstore
        .get_completed_operation(&federation_operation_uuid(duplicate_operation_id))
        .await
        .expect("duplicate completed-operation lookup")
        .is_none());
    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        1,
        "duplicate lookup ID must fail before a second backend payment"
    );
}

#[tokio::test]
async fn apply_federation_melt_keeps_terminal_zero_change_paid_quote_immutable() {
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

    let original_proofs = vec![
        proof_for_runtime(&runtime_config, "terminal-paid-zero-change-input-one"),
        proof_for_runtime(&runtime_config, "terminal-paid-zero-change-input-two"),
    ];
    let original_input_ys = original_proofs
        .ys()
        .expect("terminal-paid zero-change input ys");
    let mut zero_change =
        output_for_runtime(&runtime_config, b"terminal-paid zero-change placeholder");
    zero_change.amount = Amount::ZERO;
    let original_request = MeltRequest::new(
        quote.clone(),
        original_proofs,
        Some(vec![zero_change.clone()]),
    );
    let original_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(original_request)
            .expect("terminal-paid zero-change melt operation"),
    );
    persist_and_apply_entry(&mint, &original_entry).await;

    apply_paid_melt_observation_quorum(
        &mint,
        &runtime_config,
        &mut journal,
        &quote,
        "terminal-paid-zero-change-preimage",
    )
    .await;
    let payment_calls_after_paid = make_payment_calls.load(Ordering::Relaxed);
    assert!(
        localstore
            .get_blind_signatures(&[zero_change.blinded_secret])
            .await
            .expect("zero-change signature lookup")[0]
            .is_none(),
        "zero-change placeholder should not be signed or stored"
    );

    let mut tx = localstore
        .begin_transaction()
        .await
        .expect("begin failed-status transaction");
    tx.set_federation_operation_application_state(
        original_entry.operation_id,
        &FederationApplicationState::Failed {},
    )
    .await
    .expect_err("terminal application state must be immutable");
    tx.rollback()
        .await
        .expect("roll back failed-status transaction");

    assert!(!mint
        .apply_accepted_federation_operation(&original_entry)
        .await
        .expect("terminal paid zero-change replay should be a no-op"));
    assert_eq!(
        localstore
            .get_federation_journal_entry(
                FederationJournalEntryKey::Operation(original_entry.operation_id),
                None
            )
            .await
            .expect("zero-change replay journal lookup")
            .expect("zero-change replay journal entry")
            .status(),
        FederationOperationStatus::Applied
    );
    assert_eq!(
        localstore
            .get_proofs_states(&original_input_ys)
            .await
            .expect("zero-change replay proof states"),
        vec![Some(State::Spent), Some(State::Spent)]
    );
    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        payment_calls_after_paid,
        "terminal paid zero-change replay must not attempt another payment"
    );
}

#[tokio::test]
async fn duplicate_post_window_melt_with_fresh_operation_id_rejects_cleanly_in_batch() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();

    // Create a melt quote and settle Attempt 1 (op_1) to Paid.
    let quote = QuoteId::new();
    let quote_request = pending_melt_quote_request(1_000);
    let quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(&runtime_config, quote.clone(), quote_request),
    );
    persist_and_apply_entry(&mint, &quote_entry).await;

    let proofs = vec![
        proof_for_runtime(&runtime_config, "dup-melt-op-input-1"),
        proof_for_runtime(&runtime_config, "dup-melt-op-input-2"),
    ];
    let melt_request = MeltRequest::new(quote.clone(), proofs, None);
    let op_1_env = runtime_config
        .melt_operation(melt_request.clone())
        .expect("op 1 melt");
    let op_1_entry = appended_entry(&mut journal, op_1_env);
    persist_and_apply_entry(&mint, &op_1_entry).await;

    let paid_entry = appended_entry(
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
                payment_proof: Some("dup-melt-preimage"),
            },
        ),
    );
    persist_and_apply_entry(&mint, &paid_entry).await;
    assert_eq!(
        localstore
            .get_melt_quote(&quote)
            .await
            .expect("quote lookup")
            .expect("quote")
            .state,
        MeltQuoteState::Paid
    );

    // Construct a post-replay-window duplicate Melt(Q) with the exact same
    // inputs/outputs under a distinct operation_id (op_2 != op_1).
    let op_2_env =
        runtime_config.operation_envelope(FederationOperation::Melt(FederationMeltOperation {
            request: MeltRequest::new(quote.to_string(), melt_request.inputs().to_vec(), None),
            evaluation_time: Some(1),
            evaluation_time_attestations: Vec::new(),
        }));
    let op_2_id = op_2_env.operation_id().expect("op 2 id");
    assert_ne!(op_2_id, op_1_entry.operation_id);

    let mut op_2_entry = accepted_entry_without_journal(journal.next_index(), op_2_env);
    op_2_entry.previous_order_digest = journal.latest_order_digest();
    op_2_entry.order_digest = FederationJournalDigest::from_bytes([0xCC; 32]);
    persist_journal_entry(&localstore, &op_2_entry).await;

    // Batch apply with record_definitive_rejections = true must reject op_2
    // cleanly without committing Applied or crashing on verify_completed_federation_melt_operation.
    mint.apply_federation_journal_entries_batch(std::slice::from_ref(&op_2_entry), true)
        .await
        .expect("batch apply must record definitive rejection cleanly instead of failing");

    let persisted_op_2 = localstore
        .get_federation_journal_entry(FederationJournalEntryKey::Operation(op_2_id), None)
        .await
        .expect("op 2 journal lookup")
        .expect("op 2 entry");
    assert_eq!(
        persisted_op_2.status(),
        FederationOperationStatus::Rejected,
        "duplicate post-window melt under fresh operation_id must be Rejected, not Applied"
    );
    assert!(
        localstore
            .get_completed_operation(&crate::mint::federation::federation_operation_uuid(op_2_id))
            .await
            .expect("completed op lookup")
            .is_none(),
        "rejected duplicate melt must not have a CompletedOperation"
    );
}
