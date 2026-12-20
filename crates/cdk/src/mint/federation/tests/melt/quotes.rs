use super::*;

#[tokio::test]
async fn concurrent_same_federation_melt_quote_apply_is_idempotent() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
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
    persist_journal_entry(&localstore, &quote_entry).await;

    let (first, second) = tokio::join!(
        mint.apply_accepted_federation_operation(&quote_entry),
        mint.apply_accepted_federation_operation(&quote_entry),
    );

    let first = first.expect("first concurrent apply");
    let second = second.expect("second concurrent apply");
    assert!(
        first || second,
        "one concurrent apply must materialize the quote"
    );
    let persisted_quote = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("persisted melt quote");
    assert_eq!(persisted_quote.id, quote);
    assert_eq!(persisted_quote.state, MeltQuoteState::Unpaid);
}

#[tokio::test]
async fn accepted_melt_quote_materializes_canonical_terms_without_follower_backend_call() {
    let runtime_config = runtime_config();
    let (proposer, proposer_store) =
        federated_test_mint_with_backend_agnostic_payment(runtime_config.clone()).await;
    let request = pending_melt_quote_request(1_000);
    let (response, metadata) = proposer
        .prepare_melt_quote(request.clone())
        .await
        .expect("prepare canonical melt quote");
    let quote = response.quote().expect("melt quote id").clone();
    assert_eq!(response.quote(), Some(&quote));
    assert!(proposer_store
        .get_melt_quote(&quote)
        .await
        .expect("proposer quote lookup")
        .is_none());

    let quote_calls = Arc::new(AtomicUsize::new(0));
    let follower_backend =
        Arc::new(MockMintPayment::default().with_quote_calls(Arc::clone(&quote_calls)));
    let (follower, follower_store) =
        federated_test_mint_with_payment_processor(runtime_config.clone(), follower_backend).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote_entry = appended_entry(
        &mut journal,
        runtime_config.melt_quote_operation(
            quote.clone(),
            request,
            response.clone(),
            metadata.clone(),
        ),
    );
    persist_and_apply_entry(&follower, &quote_entry).await;
    assert!(!follower
        .apply_accepted_federation_operation(&quote_entry)
        .await
        .expect("exact quote replay"));

    assert_eq!(quote_calls.load(Ordering::Relaxed), 0);
    let stored = follower_store
        .get_melt_quote(&quote)
        .await
        .expect("follower quote lookup")
        .expect("follower quote");
    assert_eq!(
        FederationMeltQuoteMetadata::from_melt_quote(&stored),
        metadata
    );
    let MeltQuoteCreateResponse::Bolt11(response) = response else {
        panic!("expected bolt11 response");
    };
    assert_eq!(
        stored.amount(),
        response.amount.with_unit(stored.unit.clone())
    );
    assert_eq!(
        stored.fee_reserve(),
        response.fee_reserve.with_unit(stored.unit.clone())
    );
    assert_eq!(stored.expiry, response.expiry);
    assert_eq!(stored.created_time, metadata.created_time);
}

#[tokio::test]
async fn accepted_melt_quote_rejects_conflicting_preexisting_quote_without_rewrite() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let quote = QuoteId::new();
    let request = pending_melt_quote_request(1_000);
    let response = test_melt_quote_response(&quote, &request);
    let envelope = runtime_config.melt_quote_operation(
        quote.clone(),
        request,
        response,
        FederationMeltQuoteMetadata::default(),
    );
    let FederationOperation::MeltQuote(operation) = &envelope.operation else {
        panic!("expected melt quote operation");
    };
    let mut conflicting = operation
        .into_melt_quote(quote.clone())
        .expect("conflicting local quote");
    conflicting.created_time = 999;
    let mut tx = localstore.begin_transaction().await.expect("begin");
    tx.add_melt_quote(conflicting)
        .await
        .expect("insert conflicting quote");
    tx.commit().await.expect("commit conflicting quote");

    let mut journal = InMemoryFederationJournal::new();
    let quote_entry = appended_entry(&mut journal, envelope);
    persist_journal_entry(&localstore, &quote_entry).await;
    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&quote_entry))
            .await,
        Err(Error::InvalidPaymentRequest)
    ));
    assert_eq!(
        localstore
            .get_melt_quote(&quote)
            .await
            .expect("conflicting quote lookup")
            .expect("conflicting quote")
            .created_time,
        999
    );
}

#[tokio::test]
async fn standalone_melt_quote_creation_still_persists_quote() {
    let (mint, localstore) = standalone_test_mint_with_backend_agnostic_payment().await;
    let request = pending_melt_quote_request(1_000);
    let response = mint
        .get_melt_quote(request)
        .await
        .expect("standalone melt quote");
    let quote = response.quote().cloned().expect("quote id");
    let stored = localstore
        .get_melt_quote(&quote)
        .await
        .expect("standalone quote lookup")
        .expect("standalone quote persisted");
    assert_eq!(stored.id, quote);
    assert_eq!(stored.state, MeltQuoteState::Unpaid);
}

#[tokio::test]
async fn accepted_melt_author_is_the_only_payment_actor() {
    let mut configs = runtime_configs();
    let author_config = configs.remove(0);
    let follower_config = configs.remove(0);
    let (author, author_store, author_payment_calls) =
        federated_test_mint_with_counting_payment_processor(author_config.clone()).await;
    let (follower, follower_store, follower_payment_calls) =
        federated_test_mint_with_counting_payment_processor(follower_config).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    let quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &author_config,
            quote.clone(),
            pending_melt_quote_request(1_000),
        ),
    );
    persist_and_apply_entry(&author, &quote_entry).await;
    persist_and_apply_entry(&follower, &quote_entry).await;

    let melt_entry = (0..64)
        .find_map(|attempt| {
            let proofs = vec![
                proof_for_runtime(
                    &author_config,
                    &format!("author-payment-input-{attempt}-one"),
                ),
                proof_for_runtime(
                    &author_config,
                    &format!("author-payment-input-{attempt}-two"),
                ),
            ];
            let envelope = author_config
                .melt_operation(MeltRequest::new(quote.clone(), proofs, None))
                .expect("melt operation");
            let operation_id = envelope.operation_id().expect("melt operation id");
            let selector = u64::from_be_bytes(
                operation_id.to_bytes()[..8]
                    .try_into()
                    .expect("operation selector bytes"),
            );
            (selector % 2 == 1).then(|| appended_entry(&mut journal, envelope))
        })
        .expect("operation whose old roster selector points at the follower");
    assert_eq!(
        melt_entry
            .envelope
            .verify_authorization(author_config.public_config())
            .expect("melt operation authorization"),
        author_config.member_id()
    );
    persist_and_apply_entry(&author, &melt_entry).await;
    persist_and_apply_entry(&follower, &melt_entry).await;

    let _ = follower.probe_federation_melt_quote_payment(&quote).await;
    assert_eq!(follower_payment_calls.load(Ordering::Relaxed), 0);
    assert!(author
        .probe_federation_melt_quote_payment(&quote)
        .await
        .expect("author payment probe")
        .is_none());
    assert_eq!(author_payment_calls.load(Ordering::Relaxed), 1);
    assert!(author_store
        .get_federation_journal_entry(
            FederationJournalEntryKey::Operation(melt_entry.operation_id),
            None
        )
        .await
        .expect("author journal lookup")
        .is_some());
    assert!(follower_store
        .get_federation_journal_entry(
            FederationJournalEntryKey::Operation(melt_entry.operation_id),
            None
        )
        .await
        .expect("follower journal lookup")
        .is_some());
}

#[tokio::test]
async fn concurrent_same_quote_payment_probe_has_one_durable_winner() {
    let runtime_config = runtime_config();
    let (mint, localstore, make_payment_calls, first_started, release_first) =
        federated_test_mint_with_blocking_payment_processor(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (quote, _) =
        setup_pending_federated_melt(&mint, &localstore, &runtime_config, &mut journal).await;

    let first_mint = mint.clone();
    let first_quote = quote.clone();
    let first = tokio::spawn(async move {
        first_mint
            .probe_federation_melt_quote_payment(&first_quote)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), first_started.acquire())
        .await
        .expect("first payment attempt start timeout")
        .expect("first payment start semaphore closed")
        .forget();

    let duplicate = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        mint.probe_federation_melt_quote_payment(&quote),
    )
    .await
    .expect("duplicate probe must not wait for the payment backend")
    .expect("duplicate probe");
    assert!(duplicate.is_none());
    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 1);

    release_first.add_permits(1);
    assert!(first
        .await
        .expect("first probe task")
        .expect("first probe")
        .is_none());
    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn unrelated_quote_payment_probes_do_not_serialize() {
    let runtime_config = runtime_config();
    let (mint, localstore, make_payment_calls, first_started, release_first) =
        federated_test_mint_with_blocking_payment_processor(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (first_quote, _) = setup_pending_federated_melt_with_label(
        &mint,
        &localstore,
        &runtime_config,
        &mut journal,
        "first-concurrent-melt",
    )
    .await;
    let (second_quote, _) = setup_pending_federated_melt_with_label(
        &mint,
        &localstore,
        &runtime_config,
        &mut journal,
        "second-concurrent-melt",
    )
    .await;

    let first_mint = mint.clone();
    let first = tokio::spawn(async move {
        first_mint
            .probe_federation_melt_quote_payment(&first_quote)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), first_started.acquire())
        .await
        .expect("first payment attempt start timeout")
        .expect("first payment start semaphore closed")
        .forget();

    let second = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        mint.probe_federation_melt_quote_payment(&second_quote),
    )
    .await
    .expect("unrelated quote must proceed while first backend call is blocked")
    .expect("second probe");
    assert!(second.is_none());
    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 2);

    release_first.add_permits(1);
    assert!(first
        .await
        .expect("first probe task")
        .expect("first probe")
        .is_none());
}

#[tokio::test]
async fn later_melt_quote_does_not_retroactively_authorize_older_melt() {
    let runtime_config = runtime_config();
    let (mint, localstore, make_payment_calls) =
        federated_test_mint_with_counting_payment_processor(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    let proofs = vec![
        proof_for_runtime(&runtime_config, "pre-quote-melt-input-one"),
        proof_for_runtime(&runtime_config, "pre-quote-melt-input-two"),
    ];
    let input_ys = proofs.ys().expect("pre-quote input ys");
    let melt_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(MeltRequest::new(quote.clone(), proofs, None))
            .expect("melt operation"),
    );
    persist_journal_entry(&localstore, &melt_entry).await;
    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&melt_entry))
            .await,
        Err(Error::UnknownQuote)
    ));

    let quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            quote.clone(),
            pending_melt_quote_request(1_000),
        ),
    );
    persist_and_apply_entry(&mint, &quote_entry).await;
    assert!(quote_entry.index > melt_entry.index);
    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&melt_entry))
            .await,
        Err(Error::UnknownQuote)
    ));
    assert_eq!(make_payment_calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("pre-quote input states"),
        vec![None, None]
    );
}

#[tokio::test]
async fn add_federation_melt_change_signs_rotated_keyset() {
    let runtime_config = runtime_config_with_inactive_rotation_keyset();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let mut next_keyset = runtime_config
        .public_config()
        .keysets
        .iter()
        .find(|keyset| !keyset.active)
        .expect("inactive rotation keyset")
        .clone();
    next_keyset.active = true;
    let rotation_entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::KeysetRotation(
            FederationKeysetRotationOperation {
                keyset: next_keyset.clone(),
            },
        )),
    );
    persist_and_apply_entry(&mint, &rotation_entry).await;

    let effective = mint
        .effective_federation_config()
        .await
        .expect("effective config")
        .expect("federation config");
    let quote = QuoteId::new();
    let change_output = output_for_keyset(&next_keyset, b"rotated melt change");
    let change_secret = change_output.blinded_secret;
    let envelope = effective
        .melt_operation(MeltRequest::new(
            quote.clone(),
            Vec::new(),
            Some(vec![change_output.clone()]),
        ))
        .expect("melt operation");
    let mut entry = accepted_entry_without_journal(23, envelope);
    let operation_id = entry.operation_id;
    let consensus_evidence =
        FederationJournalConsensusEvidence::new(7, 11, 13, effective.member_id(), 17);
    entry.consensus_evidence = Some(consensus_evidence);
    let signature_share_provenance =
        crate::mint::federation::melt::FederationSignatureShareProvenance::new(entry);

    let mut tx = mint
        .localstore()
        .begin_transaction()
        .await
        .expect("change transaction");
    let change_sigs = crate::mint::federation::melt::add_federation_melt_change(
        &mut tx,
        &effective,
        &quote,
        operation_id,
        signature_share_provenance,
        crate::mint::federation::melt::FederationMeltChange {
            inputs_amount: Amount::new(3, CurrencyUnit::Sat),
            total_spent: Amount::new(2, CurrencyUnit::Sat),
            inputs_fee: Amount::ZERO.with_unit(CurrencyUnit::Sat),
            outputs: vec![change_output],
        },
    )
    .await
    .expect("add federated change");
    tx.commit().await.expect("commit change signatures");

    let signatures = localstore
        .get_blind_signatures(&[change_secret])
        .await
        .expect("stored change signature");
    let signature = signatures
        .first()
        .and_then(Option::as_ref)
        .expect("rotated melt change signature");
    assert_eq!(signature.keyset_id, next_keyset.id);
    assert_eq!(signature.amount, Amount::from(1));
    assert_eq!(
        change_sigs.expect("change response")[0].keyset_id,
        next_keyset.id
    );

    let share_records = localstore
        .get_federation_signature_shares(FederationSignatureShareKey::BlindedMessage(change_secret))
        .await
        .expect("stored federation change signature shares");
    assert_eq!(share_records.len(), 1);
    assert_eq!(share_records[0].operation_id, operation_id);
    assert_eq!(share_records[0].output_index, 0);
    assert_eq!(share_records[0].member_id, effective.member_id());
    assert_eq!(share_records[0].keyset_id, next_keyset.id);
    assert_eq!(share_records[0].amount, Amount::from(1));
    assert_eq!(share_records[0].blinded_secret, change_secret);
    assert_eq!(share_records[0].accepted_operation_index, Some(23));
    assert_eq!(
        share_records[0].consensus_evidence,
        Some(consensus_evidence)
    );
}

#[tokio::test]
async fn bolt11_and_bolt12_melt_quote_operations_reject_underquoted_response_amount() {
    use cdk_common::mint::{MeltPaymentRequest, MeltQuote};
    use cdk_common::nuts::{
        MeltQuoteBolt11Response, MeltQuoteBolt12Request, MeltQuoteBolt12Response,
    };
    use cdk_common::payment::OutgoingPaymentOptions;

    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();

    // 1. Bolt11: 10,000-sat invoice forged with response.amount = 1 sat.
    let request = pending_melt_quote_request(10_000_000);
    let quote_id = QuoteId::new();
    let MeltQuoteRequest::Bolt11(ref bolt11_req) = request else {
        panic!("expected bolt11 request");
    };
    let forged_response = MeltQuoteCreateResponse::Bolt11(MeltQuoteBolt11Response {
        quote: quote_id.clone(),
        amount: Amount::from(1),
        fee_reserve: Amount::from(1),
        state: MeltQuoteState::Unpaid,
        expiry: 4_000_000_000,
        payment_preimage: None,
        change: None,
        request: Some(bolt11_req.request.to_string()),
        unit: Some(CurrencyUnit::Sat),
        method: PaymentMethod::BOLT11,
    });
    let forged_envelope = runtime_config.melt_quote_operation(
        quote_id.clone(),
        request.clone(),
        forged_response,
        FederationMeltQuoteMetadata::default(),
    );
    let forged_entry = appended_entry(&mut journal, forged_envelope);
    persist_journal_entry(&localstore, &forged_entry).await;

    let err = mint
        .apply_federation_journal_entries(std::slice::from_ref(&forged_entry))
        .await
        .expect_err("forged 1-sat Bolt11 melt quote for 10,000-sat invoice must be rejected");
    assert!(
        matches!(
            err,
            Error::IncorrectQuoteAmount | Error::InvalidPaymentRequest
        ),
        "unexpected error for underquoted Bolt11 melt quote: {err}"
    );
    assert!(localstore
        .get_melt_quote(&quote_id)
        .await
        .expect("lookup forged bolt11 quote")
        .is_none());

    // 2. Defense-in-depth: OutgoingPaymentOptions::from_melt_quote_with_fee must also reject
    // an underquoted Bolt11 quote before dispatching payment.
    let bad_quote = MeltQuote::from_db(
        QuoteId::new(),
        CurrencyUnit::Sat,
        MeltPaymentRequest::Bolt11 {
            bolt11: bolt11_req.request.clone(),
        },
        1,
        1,
        MeltQuoteState::Pending,
        4_000_000_000,
        None,
        None,
        None,
        0,
        None,
        PaymentMethod::BOLT11,
        None,
        None,
        Vec::new(),
        None,
    )
    .expect("construct underquoted bolt11 MeltQuote");
    assert!(
        OutgoingPaymentOptions::from_melt_quote_with_fee(bad_quote).is_err(),
        "OutgoingPaymentOptions must refuse to dispatch underquoted Bolt11 melt"
    );

    // 3. Bolt12: 50,000-sat offer forged with response.amount = 1 sat.
    let offer_str = {
        use cdk_common::bitcoin::secp256k1::{Keypair, Secp256k1, SecretKey};
        use lightning::offers::offer::OfferBuilder;
        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(&[7_u8; 32]).expect("secret key");
        let kp = Keypair::from_secret_key(&secp, &sk);
        OfferBuilder::new(kp.public_key())
            .amount_msats(50_000_000)
            .build()
            .expect("bolt12 offer")
            .to_string()
    };
    let bolt12_quote_id = QuoteId::new();
    let bolt12_request = MeltQuoteRequest::Bolt12(MeltQuoteBolt12Request {
        request: offer_str.clone(),
        unit: CurrencyUnit::Sat,
        options: None,
    });
    let forged_bolt12_response = MeltQuoteCreateResponse::Bolt12(MeltQuoteBolt12Response {
        quote: bolt12_quote_id.clone(),
        amount: Amount::from(1),
        fee_reserve: Amount::from(1),
        state: MeltQuoteState::Unpaid,
        expiry: 4_000_000_000,
        payment_preimage: None,
        change: None,
        request: Some(offer_str),
        unit: Some(CurrencyUnit::Sat),
        method: PaymentMethod::BOLT12,
    });
    let forged_bolt12_entry = appended_entry(
        &mut journal,
        runtime_config.melt_quote_operation(
            bolt12_quote_id.clone(),
            bolt12_request,
            forged_bolt12_response,
            FederationMeltQuoteMetadata::default(),
        ),
    );
    persist_journal_entry(&localstore, &forged_bolt12_entry).await;

    let err = mint
        .apply_federation_journal_entries(std::slice::from_ref(&forged_bolt12_entry))
        .await
        .expect_err("forged 1-sat Bolt12 melt quote for 50,000-sat offer must be rejected");
    assert!(
        matches!(
            err,
            Error::IncorrectQuoteAmount | Error::InvalidPaymentRequest
        ),
        "unexpected error for underquoted Bolt12 melt quote: {err}"
    );
}
