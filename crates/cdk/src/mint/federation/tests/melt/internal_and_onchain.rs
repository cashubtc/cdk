use super::*;

struct FrostOnchainPendingMeltFixture {
    runtime_config: FederationRuntimeConfig,
    mint: Mint,
    localstore: Arc<MintSqliteDatabase>,
    journal: InMemoryFederationJournal,
    quote: QuoteId,
    stored_quote: cdk_common::mint::MeltQuote,
    melt_entry: FederationJournalEntry,
    input_ys: Vec<PublicKey>,
    intent: cdk_common::federation::FederationOnchainPaymentIntent,
}

async fn setup_frost_onchain_pending_melt() -> FrostOnchainPendingMeltFixture {
    use cdk_common::bitcoin::{Address, Network};
    use cdk_common::nuts::nut30::{
        MeltQuoteOnchainFeeOption, MeltQuoteOnchainRequest, MeltQuoteOnchainResponse,
    };

    let (public_config, mut private_configs) =
        cdk_common::federation::test_support::TestFederationBuilder::new(3)
            .with_threshold(ThresholdParams::with_bft_consensus(3, 2).expect("params"))
            .with_api_url_suffix("")
            .with_coefficient_seed(2)
            .with_keysets(vec![cdk_common::federation::TrustedDealerKeysetSpec::new(
                CurrencyUnit::Sat,
                true,
                0,
                None,
                std::collections::BTreeMap::from([
                    (
                        Amount::from(1),
                        vec![
                            BlsSecretKey::from_reduced_bytes(&[2; 32]),
                            BlsSecretKey::from_reduced_bytes(&[3; 32]),
                        ],
                    ),
                    (
                        Amount::from(512),
                        vec![
                            BlsSecretKey::from_reduced_bytes(&[2; 32]),
                            BlsSecretKey::from_reduced_bytes(&[3; 32]),
                        ],
                    ),
                ]),
            )])
            .build();
    let mut runtime_config = FederationRuntimeConfig::new(public_config, private_configs.remove(0))
        .expect("runtime config");
    address_allocation::attach_address_application(&mut runtime_config);
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let destination_script = runtime_config
        .public_config()
        .frost_wallet
        .as_ref()
        .expect("FROST wallet")
        .derive_cdk_onchain_script(
            runtime_config.public_config(),
            runtime_config
                .cdk_onchain_application()
                .expect("application")
                .application_id,
            3,
            cdk_common::federation::FederationAddressKeychain::External,
            90,
        )
        .expect("destination script");
    let destination = Address::from_script(&destination_script, Network::Regtest)
        .expect("regtest destination")
        .to_string();
    let quote = QuoteId::new();
    let request = MeltQuoteRequest::Onchain(MeltQuoteOnchainRequest {
        request: destination.clone(),
        unit: CurrencyUnit::Sat,
        amount: Amount::from(512),
    });
    let fee_option = MeltQuoteOnchainFeeOption {
        fee_index: 7,
        fee_reserve: Amount::from(512),
        estimated_blocks: 6,
    };
    let response = MeltQuoteCreateResponse::Onchain(MeltQuoteOnchainResponse {
        quote: quote.clone(),
        amount: Amount::from(512),
        unit: CurrencyUnit::Sat,
        method: PaymentMethod::Known(KnownMethod::Onchain),
        state: MeltQuoteState::Unpaid,
        expiry: 4_000_000_000,
        request: destination,
        fee_options: vec![fee_option],
        selected_fee_index: None,
        outpoint: None,
        change: None,
    });
    let metadata = FederationMeltQuoteMetadata {
        created_time: 1_700_000_000,
        request_lookup_id: Some(PaymentIdentifier::QuoteId(quote.clone())),
        extra_json: None,
        estimated_blocks: Some(6),
    };
    let mut journal = InMemoryFederationJournal::new();
    let quote_entry = appended_entry(
        &mut journal,
        runtime_config.melt_quote_operation(quote.clone(), request, response, metadata),
    );
    persist_and_apply_entry(&mint, &quote_entry).await;

    let proofs = vec![
        proof_for_runtime_amount(&runtime_config, 512, "frost-onchain-input-one"),
        proof_for_runtime_amount(&runtime_config, 512, "frost-onchain-input-two"),
    ];
    let input_ys = proofs.ys().expect("on-chain melt input ys");
    let melt = MeltRequest::new(quote.clone(), proofs, None).fee_index(7);
    let melt_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(melt)
            .expect("on-chain melt operation"),
    );
    persist_and_apply_entry(&mint, &melt_entry).await;

    let stored_quote = localstore
        .get_melt_quote(&quote)
        .await
        .expect("quote lookup")
        .expect("stored quote");
    assert_eq!(stored_quote.state, MeltQuoteState::Pending);
    let state = mint
        .federation_transaction_state()
        .await
        .expect("transaction state");
    let intent = state
        .intent_for_quote(&quote.to_string())
        .expect("pending payment intent");
    assert_eq!(intent.intent.amount_sat, 512);
    assert_eq!(intent.intent.maximum_fee_sat, 512);
    assert_eq!(intent.intent.fee_tier, 7);
    assert_eq!(
        intent.state,
        cdk_common::federation::FederationOnchainPaymentIntentState::Pending
    );
    assert_eq!(
        intent.intent.creation_time,
        helpers::federation_accepted_order(&melt_entry)
    );
    assert_eq!(intent.intent.melt_operation_id, melt_entry.operation_id);

    FrostOnchainPendingMeltFixture {
        runtime_config,
        mint,
        localstore,
        journal,
        quote,
        stored_quote,
        melt_entry,
        input_ys,
        intent: intent.intent.clone(),
    }
}

async fn confirm_frost_onchain_transaction(
    fixture: &FrostOnchainPendingMeltFixture,
) -> (
    cdk_common::federation::FederationTransactionState,
    cdk_common::federation::FederationSignedTransaction,
    cdk_common::federation::FederationTransactionSettlementPolicy,
) {
    use cdk_common::bitcoin::{hashes::Hash, BlockHash};

    let (mut completed_state, signed) =
        transaction_signing::signed_fixture_for_intent(fixture.intent.clone(), 1);
    completed_state
        .mark_transaction_signed(signed.proposal_id, signed.clone())
        .expect("persist signed transaction");
    let settlement_policy = fixture
        .runtime_config
        .onchain_transaction_settlement_policy(fixture.intent.scope)
        .expect("settlement policy");
    completed_state
        .authorize_transaction_broadcast(
            cdk_common::federation::FederationTransactionBroadcastIntent {
                proposal_id: signed.proposal_id,
                txid: signed.txid,
                settlement_policy,
            },
            FederationOperationId::from_bytes([35; 32]),
            11,
        )
        .expect("authorize broadcast");
    for (offset, observer) in fixture
        .runtime_config
        .public_config()
        .members
        .keys()
        .copied()
        .take(usize::from(settlement_policy.required_observers))
        .enumerate()
    {
        completed_state
            .record_transaction_broadcast_observation(
                cdk_common::federation::FederationTransactionBroadcastObservation {
                    proposal_id: signed.proposal_id,
                    txid: signed.txid,
                    observer,
                    attempt: 1,
                    result:
                        cdk_common::federation::FederationTransactionBroadcastResult::Confirmed {
                            block_hash: BlockHash::from_byte_array([36; 32]),
                            block_height: 200,
                            confirmation_depth: settlement_policy.minimum_confirmations,
                        },
                    detail: None,
                },
                FederationOperationId::from_bytes(
                    [u8::try_from(offset + 37).expect("operation marker"); 32],
                ),
                u64::try_from(offset + 12).expect("operation index"),
            )
            .expect("record threshold confirmation");
    }
    transaction_signing::persist_transaction_state(&fixture.localstore, &completed_state).await;
    transaction_signing::persist_reserved_inputs(&fixture.localstore, &completed_state).await;
    (completed_state, signed, settlement_policy)
}

async fn assert_frost_onchain_melt_pruning_and_replay(
    fixture: &FrostOnchainPendingMeltFixture,
    completed_state: &cdk_common::federation::FederationTransactionState,
    signed: &cdk_common::federation::FederationSignedTransaction,
    last_payment_entry: &FederationJournalEntry,
) {
    let settled_index = last_payment_entry.index;
    let input = completed_state
        .accepted_transaction(signed.proposal_id)
        .expect("completed transaction")
        .proposal
        .selected_inputs[0]
        .outpoint;
    let retired = fixture
        .mint
        .federation_transaction_state()
        .await
        .expect("retired transaction view");
    assert!(retired
        .intent_for_quote(&fixture.quote.to_string())
        .is_none());
    assert!(retired.accepted_transaction(signed.proposal_id).is_none());
    let chain = fixture
        .mint
        .federation_chain_observation_state()
        .await
        .expect("chain view");
    assert!(chain.utxo(input).is_none());
    assert!(chain.is_spent(input));
    assert!(fixture
        .mint
        .federation_transaction_retention_pin()
        .await
        .expect("retention pin")
        .is_none());

    let floor = settled_index + 1;
    let before = fixture
        .mint
        .federation_materialized_state_snapshot_at(floor)
        .await
        .expect("digest rows before deletion")
        .digest()
        .expect("digest before deletion");
    let unpruned = fixture
        .mint
        .federation_materialized_state_snapshot_at(settled_index)
        .await
        .expect("digest rows at the settlement")
        .digest()
        .expect("digest at the settlement");
    assert_ne!(before, unpruned);
    assert_eq!(
        fixture
            .mint
            .prune_federation_terminal_state(settled_index, 100)
            .await
            .expect("prune at the settlement"),
        0
    );
    assert!(
        fixture
            .mint
            .prune_federation_terminal_state(floor, 100)
            .await
            .expect("prune below the floor")
            > 0
    );
    assert_eq!(
        fixture
            .mint
            .prune_federation_terminal_state(floor, 100)
            .await
            .expect("prune again"),
        0
    );
    assert_eq!(
        fixture
            .mint
            .federation_materialized_state_snapshot_at(floor)
            .await
            .expect("digest rows after deletion")
            .digest()
            .expect("digest after deletion"),
        before
    );
    assert_eq!(
        fixture
            .mint
            .federation_materialized_state_snapshot_at(0)
            .await
            .expect("stored rows after deletion")
            .digest()
            .expect("stored digest after deletion"),
        before,
        "nothing below the floor is left to leave out"
    );
    let stored_chain = cdk_common::federation::read_federation_state_rows::<
        cdk_common::federation::FederationChainObservationState,
    >(&fixture.mint.localstore())
    .await
    .expect("stored chain rows");
    assert!(!stored_chain.contains_key(&cdk_common::federation::outpoint_row_key("utxo", &input)));
    assert!(stored_chain.contains_key(&cdk_common::federation::outpoint_row_key("spent", &input)));
    assert!(cdk_common::federation::read_federation_state_rows::<
        cdk_common::federation::FederationTransactionState,
    >(&fixture.mint.localstore())
    .await
    .expect("stored transaction rows")
    .is_empty());

    let mut replayed = last_payment_entry.clone();
    replayed.index = settled_index + 10;
    persist_and_apply_entry(&fixture.mint, &replayed).await;
    assert_eq!(
        fixture
            .mint
            .federation_materialized_state_snapshot_at(floor)
            .await
            .expect("digest rows after the replay")
            .digest()
            .expect("digest after the replay"),
        before
    );
}

fn assert_onchain_and_offchain_payment_response_shapes(fixture: &FrostOnchainPendingMeltFixture) {
    use cdk_common::bitcoin::{hashes::Hash, OutPoint, Txid};
    use cdk_common::federation::FederationOnchainMeltPaymentReceipt;

    let txid = Txid::from_byte_array([33; 32]);
    let receipt = FederationOnchainMeltPaymentReceipt {
        quote: fixture.quote.to_string(),
        melt_operation_id: fixture.melt_entry.operation_id,
        txid,
        outpoint: OutPoint::new(txid, 0),
        amount_sat: 1,
        fee_sat: 0,
    };
    let observation = FederationMeltQuotePaymentObservation {
        quote: fixture.quote.to_string(),
        observer: fixture.runtime_config.member_id(),
        method: PaymentMethod::Known(KnownMethod::Onchain),
        state: MeltQuoteState::Paid,
        amount: Amount::from(1),
        fee_reserve: Amount::from(1),
        total_spent: Some(Amount::from(1)),
        payment_id: Some(PaymentIdentifier::QuoteId(fixture.quote.clone())),
        payment_proof: Some(receipt.outpoint.to_string()),
    };
    let response = helpers::melt_quote_payment_response(
        FederationOperationId::from_bytes([34; 32]),
        &fixture.stored_quote,
        &observation,
        Some(&receipt),
    )
    .expect("existing on-chain response shape");
    assert_eq!(
        response.payment_lookup_id,
        PaymentIdentifier::QuoteId(fixture.quote.clone())
    );
    assert_eq!(response.payment_proof, Some(receipt.outpoint.to_string()));
    assert_eq!(response.status, MeltQuoteState::Paid);
    assert_eq!(response.total_spent, Amount::new(1, CurrencyUnit::Sat));

    let exact_offchain_response = helpers::melt_quote_payment_response(
        FederationOperationId::from_bytes([35; 32]),
        &fixture.stored_quote,
        &observation,
        None,
    )
    .expect("exact off-chain response");
    assert_eq!(
        exact_offchain_response.total_spent,
        Amount::new(1, CurrencyUnit::Sat),
        "unused fee reserve must remain available as melt change"
    );
}

#[tokio::test]
async fn accepted_frost_onchain_melt_materializes_one_pending_payment_intent() {
    use cdk_common::bitcoin::{hashes::Hash, OutPoint, Txid};

    let mut fixture = setup_frost_onchain_pending_melt().await;
    assert!(fixture
        .mint
        .probe_federation_melt_quote_payment(&fixture.quote)
        .await
        .expect("joint-wallet payment probe")
        .is_none());

    let premature_txid = Txid::from_byte_array([32; 32]);
    let premature_observation = FederationMeltQuotePaymentObservation {
        quote: fixture.quote.to_string(),
        observer: fixture.runtime_config.member_id(),
        method: PaymentMethod::Known(KnownMethod::Onchain),
        state: MeltQuoteState::Paid,
        amount: Amount::from(1),
        fee_reserve: Amount::from(1),
        total_spent: Some(Amount::from(1)),
        payment_id: Some(PaymentIdentifier::QuoteId(fixture.quote.clone())),
        payment_proof: Some(OutPoint::new(premature_txid, 0).to_string()),
    };
    assert!(matches!(
        fixture
            .mint
            .validate_federation_onchain_melt_payment_observation(
                &fixture.stored_quote,
                &premature_observation
            )
            .await,
        Err(Error::Federation(
            cdk_common::federation::FederationError::OperationStateInvalid { .. }
        ))
    ));

    let (completed_state, signed, settlement_policy) =
        confirm_frost_onchain_transaction(&fixture).await;
    let terminal_observation = fixture
        .mint
        .probe_federation_melt_quote_payment(&fixture.quote)
        .await
        .expect("completed joint-wallet payment probe")
        .expect("paid observation");
    let completed_receipt = completed_state
        .completed_payment_for_quote(&fixture.quote.to_string())
        .expect("completed receipt")
        .expect("receipt");
    assert_eq!(
        terminal_observation.payment_id,
        Some(PaymentIdentifier::QuoteId(fixture.quote.clone()))
    );
    assert_eq!(
        terminal_observation.payment_proof,
        Some(completed_receipt.outpoint.to_string())
    );

    let mut last_payment_entry = None;
    for observer in fixture
        .runtime_config
        .public_config()
        .members
        .keys()
        .copied()
        .take(usize::from(settlement_policy.required_observers))
    {
        let mut observation = terminal_observation.clone();
        observation.observer = observer;
        let entry = appended_entry(
            &mut fixture.journal,
            fixture
                .runtime_config
                .operation_envelope(FederationOperation::MeltQuotePayment(observation)),
        );
        persist_and_apply_entry(&fixture.mint, &entry).await;
        last_payment_entry = Some(entry);
    }
    let last_payment_entry = last_payment_entry.expect("last payment observation");

    let paid_quote = fixture
        .localstore
        .get_melt_quote(&fixture.quote)
        .await
        .expect("paid quote lookup")
        .expect("paid quote");
    assert_eq!(paid_quote.state, MeltQuoteState::Paid);
    assert_eq!(
        paid_quote.payment_proof,
        Some(completed_receipt.outpoint.to_string())
    );
    assert!(fixture
        .localstore
        .get_proofs_states(&fixture.input_ys)
        .await
        .expect("paid input states")
        .into_iter()
        .all(|state| state == Some(State::Spent)));
    assert!(!fixture
        .mint
        .apply_accepted_federation_operation(&last_payment_entry)
        .await
        .expect("payment observation replay"));

    assert_frost_onchain_melt_pruning_and_replay(
        &fixture,
        &completed_state,
        &signed,
        &last_payment_entry,
    )
    .await;
    assert_onchain_and_offchain_payment_response_shapes(&fixture);
}

#[tokio::test]
async fn internal_melt_to_mint_settlement_updates_both_quotes_in_accepted_melt() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let invoice = cdk_fake_wallet::create_fake_invoice(1_000, "internal settlement".to_string());

    let mint_quote = QuoteId::new();
    let mint_quote_entry = appended_entry(
        &mut journal,
        runtime_config.mint_quote_operation(
            mint_quote.clone(),
            bolt11_quote_request(1),
            MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
                quote: mint_quote.to_string(),
                request: invoice.to_string(),
                amount: Some(Amount::from(1)),
                unit: Some(CurrencyUnit::Sat),
                method: PaymentMethod::Known(KnownMethod::Bolt11),
                amount_paid: Amount::ZERO,
                amount_issued: Amount::ZERO,
                updated_at: 0,
                state: MintQuoteState::Unpaid,
                expiry: None,
                pubkey: None,
            }),
        ),
    );
    persist_and_apply_entry(&mint, &mint_quote_entry).await;

    let melt_quote = QuoteId::new();
    let melt_quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            melt_quote.clone(),
            MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
                request: invoice,
                unit: CurrencyUnit::Sat,
                options: None,
            }),
        ),
    );
    persist_and_apply_entry(&mint, &melt_quote_entry).await;

    let proofs = vec![
        proof_for_runtime(&runtime_config, "internal-settlement-input-one"),
        proof_for_runtime(&runtime_config, "internal-settlement-input-two"),
    ];
    let input_ys = proofs.ys().expect("input ys");
    let melt_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(MeltRequest::new(melt_quote.clone(), proofs, None))
            .expect("melt operation"),
    );
    persist_and_apply_entry(&mint, &melt_entry).await;

    let stored_mint_quote = localstore
        .get_mint_quote(&mint_quote)
        .await
        .expect("mint quote lookup")
        .expect("mint quote");
    assert_eq!(stored_mint_quote.state(), MintQuoteState::Paid);
    assert_eq!(
        stored_mint_quote.amount_paid(),
        Amount::new(1, CurrencyUnit::Sat)
    );
    assert_eq!(stored_mint_quote.payments.len(), 1);
    assert_eq!(
        stored_mint_quote.payments[0].payment_id,
        melt_quote.to_string()
    );
    assert_eq!(stored_mint_quote.payments[0].time, 0);

    let stored_melt_quote = localstore
        .get_melt_quote(&melt_quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(stored_melt_quote.state, MeltQuoteState::Paid);
    assert!(
        localstore
            .get_melt_saga_by_quote_id(&melt_quote)
            .await
            .expect("melt saga lookup")
            .is_none(),
        "internal settlement should complete and delete the melt saga"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states"),
        vec![Some(State::Spent), Some(State::Spent)]
    );
    let completed_operation = localstore
        .get_completed_operation(&federation_operation_uuid(melt_entry.operation_id))
        .await
        .expect("internal settlement completed operation lookup")
        .expect("internal settlement completed operation");
    assert_eq!(completed_operation.completed_at(), &Some(0));
    assert!(
        localstore
            .get_federation_payment_observations(FederationPaymentObservationSelection::Live {
                context: FederationPaymentObservationContext::MeltQuote,
                quote: &melt_quote.to_string()
            })
            .await
            .expect("melt payment observations")
            .into_iter()
            .map(|observation| observation.record)
            .collect::<Vec<_>>()
            .is_empty(),
        "internal settlement should not require a separate melt payment observation"
    );
}

struct FrostOnchainInternalMeltFixture {
    runtime_config: FederationRuntimeConfig,
    mint: Mint,
    localstore: Arc<MintSqliteDatabase>,
    mint_quote: QuoteId,
    melt_quote: QuoteId,
    input_ys: Vec<PublicKey>,
    melt_request: MeltRequest<QuoteId>,
    melt_entry: FederationJournalEntry,
    journal: InMemoryFederationJournal,
}

async fn frost_onchain_internal_melt_fixture() -> FrostOnchainInternalMeltFixture {
    use cdk_common::bitcoin::Address;
    use cdk_common::federation::{FederationAddressAllocationScope, FederationAddressKeychain};
    use cdk_common::nuts::nut30::{
        MeltQuoteOnchainFeeOption, MeltQuoteOnchainRequest, MeltQuoteOnchainResponse,
        MintQuoteOnchainRequest, MintQuoteOnchainResponse,
    };

    let (runtime_config, application_id) = address_allocation::runtime_with_address_application();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let mint_quote = QuoteId::new();

    let allocation_entry = appended_entry(
        &mut journal,
        runtime_config
            .address_allocation_operation(
                mint_quote.to_string(),
                application_id,
                3,
                FederationAddressKeychain::External,
            )
            .expect("allocation operation"),
    );
    persist_and_apply_entry(&mint, &allocation_entry).await;
    let allocation = mint
        .federation_address_allocation(
            FederationAddressAllocationScope {
                application_id,
                application_key_epoch: 3,
            },
            &mint_quote.to_string(),
        )
        .await
        .expect("allocation lookup")
        .expect("allocation");
    let application = runtime_config
        .cdk_onchain_application()
        .expect("active application");
    let script = runtime_config
        .public_config()
        .frost_wallet
        .as_ref()
        .expect("FROST wallet")
        .derive_cdk_onchain_script(
            runtime_config.public_config(),
            application_id,
            3,
            allocation.keychain,
            allocation.derivation_index,
        )
        .expect("allocated script");
    let address = Address::from_script(script.as_script(), application.network)
        .expect("allocated address")
        .to_string();
    let wallet_key = SecretKey::from_slice(&[24; 32]).expect("wallet key");
    let mint_quote_entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::MintQuote(
            FederationMintQuoteOperation {
                quote: mint_quote.to_string(),
                request_lookup_id: PaymentIdentifier::QuoteId(mint_quote.clone()),
                request: MintQuoteRequest::Onchain(MintQuoteOnchainRequest {
                    unit: CurrencyUnit::Sat,
                    pubkey: wallet_key.public_key(),
                }),
                response: MintQuoteResponse::Onchain(MintQuoteOnchainResponse {
                    quote: mint_quote.to_string(),
                    request: address.clone(),
                    unit: CurrencyUnit::Sat,
                    method: PaymentMethod::Known(KnownMethod::Onchain),
                    expiry: None,
                    pubkey: wallet_key.public_key(),
                    amount_paid: Amount::ZERO,
                    amount_issued: Amount::ZERO,
                    updated_at: 0,
                }),
            },
        )),
    );
    persist_and_apply_entry(&mint, &mint_quote_entry).await;

    let melt_quote = QuoteId::new();
    let fee_option = MeltQuoteOnchainFeeOption {
        fee_index: 7,
        fee_reserve: Amount::from(1),
        estimated_blocks: 6,
    };
    let melt_quote_entry = appended_entry(
        &mut journal,
        runtime_config.melt_quote_operation(
            melt_quote.clone(),
            MeltQuoteRequest::Onchain(MeltQuoteOnchainRequest {
                request: address.clone(),
                unit: CurrencyUnit::Sat,
                amount: Amount::from(1),
            }),
            MeltQuoteCreateResponse::Onchain(MeltQuoteOnchainResponse {
                quote: melt_quote.clone(),
                amount: Amount::from(1),
                unit: CurrencyUnit::Sat,
                method: PaymentMethod::Known(KnownMethod::Onchain),
                state: MeltQuoteState::Unpaid,
                expiry: 4_000_000_000,
                request: address,
                fee_options: vec![fee_option],
                selected_fee_index: None,
                outpoint: None,
                change: None,
            }),
            FederationMeltQuoteMetadata {
                created_time: 1_700_000_000,
                request_lookup_id: Some(PaymentIdentifier::QuoteId(melt_quote.clone())),
                extra_json: None,
                estimated_blocks: Some(6),
            },
        ),
    );
    persist_and_apply_entry(&mint, &melt_quote_entry).await;

    let proofs = vec![
        proof_for_runtime(&runtime_config, "onchain-internal-input-one"),
        proof_for_runtime(&runtime_config, "onchain-internal-input-two"),
    ];
    let input_ys = proofs.ys().expect("input ys");
    let melt_request = MeltRequest::new(melt_quote.clone(), proofs, None).fee_index(7);
    let melt_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(melt_request.clone())
            .expect("melt operation"),
    );

    FrostOnchainInternalMeltFixture {
        runtime_config,
        mint,
        localstore,
        mint_quote,
        melt_quote,
        input_ys,
        melt_request,
        melt_entry,
        journal,
    }
}

async fn assert_frost_onchain_internal_melt_finalized(
    fixture: &FrostOnchainInternalMeltFixture,
    mint: &Mint,
) {
    assert_eq!(
        fixture
            .localstore
            .get_mint_quote(&fixture.mint_quote)
            .await
            .expect("mint quote lookup")
            .expect("mint quote")
            .state(),
        MintQuoteState::Paid
    );
    assert_eq!(
        fixture
            .localstore
            .get_melt_quote(&fixture.melt_quote)
            .await
            .expect("melt quote lookup")
            .expect("melt quote")
            .state,
        MeltQuoteState::Paid
    );
    assert_eq!(
        fixture
            .localstore
            .get_proofs_states(&fixture.input_ys)
            .await
            .expect("proof states"),
        vec![Some(State::Spent), Some(State::Spent)]
    );
    assert!(fixture
        .localstore
        .get_melt_saga_by_quote_id(&fixture.melt_quote)
        .await
        .expect("melt saga lookup")
        .is_none());
    let mut tx = fixture.localstore.begin_transaction().await.expect("begin");
    assert!(tx
        .get_melt_request_and_blinded_messages(&fixture.melt_quote)
        .await
        .expect("melt request lookup")
        .is_none());
    tx.rollback().await.expect("rollback read transaction");
    assert!(fixture
        .localstore
        .get_federation_payment_observations(FederationPaymentObservationSelection::Live {
            context: FederationPaymentObservationContext::MeltQuote,
            quote: &fixture.melt_quote.to_string()
        })
        .await
        .expect("melt payment observations")
        .into_iter()
        .map(|observation| observation.record)
        .collect::<Vec<_>>()
        .is_empty());
    assert!(fixture
        .localstore
        .get_completed_operation(&federation_operation_uuid(fixture.melt_entry.operation_id,))
        .await
        .expect("completed operation lookup")
        .is_some());
    assert!(mint
        .federation_transaction_state()
        .await
        .expect("transaction state")
        .intent_for_quote(&fixture.melt_quote.to_string())
        .is_none());
    assert_eq!(
        fixture
            .localstore
            .get_federation_journal_entry(
                FederationJournalEntryKey::Operation(fixture.melt_entry.operation_id),
                None
            )
            .await
            .expect("journal lookup")
            .expect("journal entry")
            .status(),
        FederationOperationStatus::Applied
    );
}

#[tokio::test]
async fn accepted_frost_onchain_internal_melt_finalizes_without_pending_intent() {
    let fixture = frost_onchain_internal_melt_fixture().await;
    persist_and_apply_entry(&fixture.mint, &fixture.melt_entry).await;
    assert_frost_onchain_internal_melt_finalized(&fixture, &fixture.mint).await;
    assert!(!fixture
        .mint
        .apply_accepted_federation_operation(&fixture.melt_entry)
        .await
        .expect("terminal internal melt replay"));
}

#[tokio::test]
async fn failed_frost_onchain_internal_melt_replays_after_restart() {
    let fixture = frost_onchain_internal_melt_fixture().await;
    persist_journal_entry(&fixture.localstore, &fixture.melt_entry).await;
    let response = fixture
        .mint
        .melt_federation(&fixture.melt_request, fixture.melt_entry.operation_id)
        .await
        .expect("commit internal settlement before application status");
    assert_eq!(response.state(), MeltQuoteState::Paid);

    let mut tx = fixture.localstore.begin_transaction().await.expect("begin");
    tx.set_federation_operation_application_state(
        fixture.melt_entry.operation_id,
        &FederationApplicationState::Failed {},
    )
    .await
    .expect("mark interrupted journal application failed");
    tx.commit().await.expect("commit failed application status");

    let restarted = restart_federated_test_mint(
        fixture.runtime_config.clone(),
        Arc::clone(&fixture.localstore),
    )
    .await;
    assert_eq!(
        restarted
            .apply_federation_journal_entries(std::slice::from_ref(&fixture.melt_entry))
            .await
            .expect("replay terminal internal melt"),
        vec![fixture.melt_entry.operation_id]
    );
    assert_frost_onchain_internal_melt_finalized(&fixture, &restarted).await;
}

/// A mint of `amount` one-sat outputs on `quote`, ordered as finalized
/// consensus orders it: a later mint on the same quote is accepted (mint
/// operations are exempt from conflict rejection).
fn internal_settlement_mint_entry(
    journal: &mut InMemoryFederationJournal,
    runtime_config: &FederationRuntimeConfig,
    quote: &QuoteId,
    amount: u64,
    signing_key: Option<&SecretKey>,
    label: &str,
) -> FederationJournalEntry {
    let outputs = (0..amount)
        .map(|index| output_for_runtime(runtime_config, format!("{label} {index}").as_bytes()))
        .collect();
    let mut request = MintRequest {
        quote: quote.clone(),
        outputs,
        signature: None,
    };
    if let Some(signing_key) = signing_key {
        request.sign(signing_key).expect("nut20 signature");
    }
    let envelope = runtime_config
        .mint_operation(MintInput::Single(request))
        .expect("mint operation");
    let evidence = cdk_common::federation::FederationJournalConsensusEvidence::new(
        0,
        journal.next_index(),
        0,
        runtime_config.member_id(),
        0,
    );
    let entry = journal
        .append_finalized_with_consensus_evidence(envelope, evidence)
        .expect("append mint")
        .entry()
        .clone();
    assert_eq!(entry.status(), FederationOperationStatus::Accepted);
    entry
}

async fn assert_mint_quote_issued(
    localstore: &Arc<MintSqliteDatabase>,
    quote: &QuoteId,
    amount: u64,
) {
    let stored = localstore
        .get_mint_quote(quote)
        .await
        .expect("mint quote lookup")
        .expect("mint quote");
    assert_eq!(stored.state(), MintQuoteState::Issued);
    assert_eq!(stored.amount_paid(), Amount::new(amount, CurrencyUnit::Sat));
    assert_eq!(
        stored.amount_issued(),
        Amount::new(amount, CurrencyUnit::Sat)
    );
}

#[tokio::test]
async fn internally_settled_bolt11_mint_quote_mints_without_payment_observations() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let invoice = cdk_fake_wallet::create_fake_invoice(1_000, "internal mint".to_string());

    let mint_quote = QuoteId::new();
    let mint_quote_entry = appended_entry(
        &mut journal,
        runtime_config.mint_quote_operation(
            mint_quote.clone(),
            bolt11_quote_request(1),
            MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
                quote: mint_quote.to_string(),
                request: invoice.to_string(),
                amount: Some(Amount::from(1)),
                unit: Some(CurrencyUnit::Sat),
                method: PaymentMethod::Known(KnownMethod::Bolt11),
                amount_paid: Amount::ZERO,
                amount_issued: Amount::ZERO,
                updated_at: 0,
                state: MintQuoteState::Unpaid,
                expiry: None,
                pubkey: None,
            }),
        ),
    );
    persist_and_apply_entry(&mint, &mint_quote_entry).await;

    // A mint ordered before the internal settlement has no payment evidence.
    let early_mint_entry = internal_settlement_mint_entry(
        &mut journal,
        &runtime_config,
        &mint_quote,
        1,
        None,
        "early internal mint output",
    );
    persist_journal_entry(&localstore, &early_mint_entry).await;
    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&early_mint_entry))
            .await,
        Err(Error::UnpaidQuote)
    ));

    let melt_quote = QuoteId::new();
    let melt_quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            melt_quote.clone(),
            MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
                request: invoice,
                unit: CurrencyUnit::Sat,
                options: None,
            }),
        ),
    );
    persist_and_apply_entry(&mint, &melt_quote_entry).await;
    let melt_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(MeltRequest::new(
                melt_quote.clone(),
                vec![
                    proof_for_runtime(&runtime_config, "internal-mint-input-one"),
                    proof_for_runtime(&runtime_config, "internal-mint-input-two"),
                ],
                None,
            ))
            .expect("melt operation"),
    );
    persist_and_apply_entry(&mint, &melt_entry).await;

    let mint_entry = internal_settlement_mint_entry(
        &mut journal,
        &runtime_config,
        &mint_quote,
        1,
        None,
        "internal mint output",
    );
    persist_and_apply_entry(&mint, &mint_entry).await;
    assert_mint_quote_issued(&localstore, &mint_quote, 1).await;
    assert!(!mint
        .apply_accepted_federation_operation(&mint_entry)
        .await
        .expect("applied mint replay"));
    assert_mint_quote_issued(&localstore, &mint_quote, 1).await;
}

#[tokio::test]
async fn internally_settled_onchain_mint_quote_mints_exactly_the_settled_amount() {
    let mut fixture = frost_onchain_internal_melt_fixture().await;
    persist_and_apply_entry(&fixture.mint, &fixture.melt_entry).await;
    let wallet_key = SecretKey::from_slice(&[24; 32]).expect("wallet key");

    // Minting more than the settled amount is refused.
    let over_mint_entry = internal_settlement_mint_entry(
        &mut fixture.journal,
        &fixture.runtime_config,
        &fixture.mint_quote,
        2,
        Some(&wallet_key),
        "onchain internal over mint output",
    );
    persist_journal_entry(&fixture.localstore, &over_mint_entry).await;
    assert!(fixture
        .mint
        .apply_federation_journal_entries(std::slice::from_ref(&over_mint_entry))
        .await
        .is_err());

    let mint_entry = internal_settlement_mint_entry(
        &mut fixture.journal,
        &fixture.runtime_config,
        &fixture.mint_quote,
        1,
        Some(&wallet_key),
        "onchain internal mint output",
    );
    persist_and_apply_entry(&fixture.mint, &mint_entry).await;
    assert_mint_quote_issued(&fixture.localstore, &fixture.mint_quote, 1).await;
}

#[tokio::test]
async fn mixed_external_and_internal_settlement_on_reusable_custom_quote_mints_full_amount() {
    use cdk_common::nuts::{
        MeltQuoteCustomRequest, MintQuoteCustomRequest, MintQuoteCustomResponse,
    };

    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let method = PaymentMethod::Custom("reusable".to_string());

    // Helper: create a reusable custom MintQuote.
    let create_reusable_quote =
        |journal: &mut InMemoryFederationJournal, quote_id: &QuoteId, req_str: &str| {
            appended_entry(
                journal,
                runtime_config.mint_quote_operation(
                    quote_id.clone(),
                    MintQuoteRequest::Custom {
                        method: method.clone(),
                        request: MintQuoteCustomRequest {
                            amount: Some(Amount::from(1)),
                            unit: CurrencyUnit::Sat,
                            description: None,
                            pubkey: None,
                            extra: serde_json::Value::Null,
                        },
                    },
                    MintQuoteResponse::Custom {
                        method: method.clone(),
                        response: MintQuoteCustomResponse {
                            quote: quote_id.to_string(),
                            request: req_str.to_string(),
                            amount: None,
                            unit: Some(CurrencyUnit::Sat),
                            method: method.clone(),
                            amount_paid: Amount::ZERO,
                            amount_issued: Amount::ZERO,
                            updated_at: 0,
                            expiry: None,
                            pubkey: None,
                            extra: serde_json::Value::Null,
                        },
                    },
                ),
            )
        };

    // Helper: settle 1 sat internally to `req_str`.
    let make_internal_melt_entries =
        |journal: &mut InMemoryFederationJournal, req_str: &str, proof_label_prefix: &str| {
            let melt_quote = QuoteId::new();
            let melt_quote_entry = appended_entry(
                journal,
                melt_quote_op(
                    &runtime_config,
                    melt_quote.clone(),
                    MeltQuoteRequest::Custom(MeltQuoteCustomRequest {
                        method: "reusable".to_string(),
                        request: req_str.to_string(),
                        unit: CurrencyUnit::Sat,
                        amount: Some(Amount::from(1)),
                        extra: serde_json::Value::Null,
                    }),
                ),
            );
            let melt_entry = appended_entry(
                journal,
                runtime_config
                    .melt_operation(MeltRequest::new(
                        melt_quote,
                        vec![
                            proof_for_runtime(&runtime_config, &format!("{proof_label_prefix}-1")),
                            proof_for_runtime(&runtime_config, &format!("{proof_label_prefix}-2")),
                        ],
                        None,
                    ))
                    .expect("melt op"),
            );
            (melt_quote_entry, melt_entry)
        };

    // --- Ordering 1: External 1 sat FIRST, Internal melt 1 sat SECOND ---
    let q1 = QuoteId::new();
    let req1 = "custom-reusable-request-1";
    let q1_entry = create_reusable_quote(&mut journal, &q1, req1);
    persist_and_apply_entry(&mint, &q1_entry).await;

    let ext_obs_1 = appended_entry(
        &mut journal,
        runtime_config.mint_quote_payment_observation(
            q1.clone(),
            method.clone(),
            MintQuoteState::Paid,
            Amount::from(1),
            Amount::ZERO,
            Some("ext-reusable-1".to_string()),
        ),
    );
    persist_and_apply_entry(&mint, &ext_obs_1).await;

    let (mq1, m1) = make_internal_melt_entries(&mut journal, req1, "mixed-order1");
    persist_and_apply_entry(&mint, &mq1).await;
    persist_and_apply_entry(&mint, &m1).await;

    let stored_q1 = localstore
        .get_mint_quote(&q1)
        .await
        .expect("q1 lookup")
        .expect("q1");
    assert_eq!(stored_q1.amount_paid().value(), 2);

    // Over-issuance (3 sat) must be rejected.
    let over_mint_1 = internal_settlement_mint_entry(
        &mut journal,
        &runtime_config,
        &q1,
        3,
        None,
        "mixed-order1-over",
    );
    persist_journal_entry(&localstore, &over_mint_1).await;
    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&over_mint_1))
            .await,
        Err(Error::UnpaidQuote)
    ));

    // Minting the full 2 sat (1 external + 1 internal) MUST succeed!
    let full_mint_1 = internal_settlement_mint_entry(
        &mut journal,
        &runtime_config,
        &q1,
        2,
        None,
        "mixed-order1-full",
    );
    persist_and_apply_entry(&mint, &full_mint_1).await;
    assert_mint_quote_issued(&localstore, &q1, 2).await;

    // --- Ordering 2: Internal melt 1 sat FIRST, External 1 sat SECOND ---
    let q2 = QuoteId::new();
    let req2 = "custom-reusable-request-2";
    let q2_entry = create_reusable_quote(&mut journal, &q2, req2);
    persist_and_apply_entry(&mint, &q2_entry).await;

    let (mq2, m2) = make_internal_melt_entries(&mut journal, req2, "mixed-order2");
    persist_and_apply_entry(&mint, &mq2).await;
    persist_and_apply_entry(&mint, &m2).await;

    let ext_obs_2 = appended_entry(
        &mut journal,
        runtime_config.mint_quote_payment_observation(
            q2.clone(),
            method.clone(),
            MintQuoteState::Paid,
            Amount::from(1),
            Amount::ZERO,
            Some("ext-reusable-2".to_string()),
        ),
    );
    persist_and_apply_entry(&mint, &ext_obs_2).await;

    let stored_q2 = localstore
        .get_mint_quote(&q2)
        .await
        .expect("q2 lookup")
        .expect("q2");
    assert_eq!(
        stored_q2.amount_paid().value(),
        2,
        "internal 1 sat + external 1 sat must total exactly 2 sat"
    );

    // Over-issuance (3 sat) must be rejected.
    let over_mint_2 = internal_settlement_mint_entry(
        &mut journal,
        &runtime_config,
        &q2,
        3,
        None,
        "mixed-order2-over",
    );
    persist_journal_entry(&localstore, &over_mint_2).await;
    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&over_mint_2))
            .await,
        Err(Error::UnpaidQuote)
    ));

    // Minting the full 2 sat MUST succeed!
    let full_mint_2 = internal_settlement_mint_entry(
        &mut journal,
        &runtime_config,
        &q2,
        2,
        None,
        "mixed-order2-full",
    );
    persist_and_apply_entry(&mint, &full_mint_2).await;
    assert_mint_quote_issued(&localstore, &q2, 2).await;
}

#[tokio::test]
async fn apply_federation_melt_crash_between_setup_and_internal_settlement_does_not_fork() {
    let runtime_config = runtime_config();
    let (mint_clean, db_clean) = federated_test_mint(runtime_config.clone()).await;
    let (mint_crashed, db_crashed) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();

    // Create a Bolt11 mint quote + matching melt quote for internal settlement.
    let mint_quote_id = QuoteId::new();
    let invoice_req = fake_melt_quote_request(1_000, MeltQuoteState::Pending);
    let invoice_str = match &invoice_req {
        MeltQuoteRequest::Bolt11(req) => req.request.to_string(),
        _ => unreachable!(),
    };
    let mint_quote_entry = appended_entry(
        &mut journal,
        runtime_config.mint_quote_operation(
            mint_quote_id.clone(),
            MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
                amount: Amount::from(1),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }),
            MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
                quote: mint_quote_id.to_string(),
                request: invoice_str.clone(),
                amount: Some(Amount::from(1)),
                unit: Some(CurrencyUnit::Sat),
                method: PaymentMethod::Known(KnownMethod::Bolt11),
                amount_paid: Amount::ZERO,
                amount_issued: Amount::ZERO,
                updated_at: 0,
                state: MintQuoteState::Unpaid,
                expiry: Some(4_000_000_000),
                pubkey: None,
            }),
        ),
    );
    let melt_quote_id = QuoteId::new();
    let melt_quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(&runtime_config, melt_quote_id.clone(), invoice_req),
    );

    let p1 = proof_for_runtime(&runtime_config, "p2-02 internal melt input 1");
    let p2 = proof_for_runtime(&runtime_config, "p2-02 internal melt input 2");
    let change_out = output_for_runtime(&runtime_config, b"p2-02 internal melt change");
    let melt_request =
        MeltRequest::new(melt_quote_id.clone(), vec![p1, p2], Some(vec![change_out]));
    let melt_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(melt_request.clone())
            .expect("melt op"),
    );

    for entry in [&mint_quote_entry, &melt_quote_entry] {
        persist_and_apply_entry(&mint_clean, entry).await;
        persist_and_apply_entry(&mint_crashed, entry).await;
    }
    persist_journal_entry(&db_clean, &melt_entry).await;
    persist_journal_entry(&db_crashed, &melt_entry).await;

    // Peer A (clean) applies normally.
    mint_clean
        .apply_federation_journal_entries(std::slice::from_ref(&melt_entry))
        .await
        .expect("clean peer applies internal melt");

    // Peer B simulates a crash right after TX1 (setup_melt committed while journal is still Accepted).
    let verification = mint_crashed
        .verify_federation_inputs_with_context(
            melt_entry.operation_id,
            melt_request.inputs(),
            crate::mint::federation::FederationProofVerificationContext::MeltApply,
        )
        .await
        .expect("verify inputs");
    let _setup_saga = crate::mint::melt::melt_saga::MeltSaga::new(
        Arc::new(mint_crashed.clone()),
        db_crashed.clone(),
        Arc::clone(&mint_crashed.pubsub_manager),
    )
    .with_federation_operation_id(melt_entry.operation_id)
    .setup_melt(
        &melt_request,
        verification,
        PaymentMethod::Known(KnownMethod::Bolt11),
    )
    .await
    .expect("simulate TX1 commit before crash");
    // Drop setup_saga without finalizing (process crashed) and replay the accepted journal entry.
    mint_crashed
        .apply_federation_journal_entries(std::slice::from_ref(&melt_entry))
        .await
        .expect("crashed peer replays internal melt");

    // Both peers MUST agree on melt quote state, mint quote state, and materialized state!
    let clean_melt = db_clean
        .get_melt_quote(&melt_quote_id)
        .await
        .expect("clean melt")
        .expect("clean melt quote");
    let crashed_melt = db_crashed
        .get_melt_quote(&melt_quote_id)
        .await
        .expect("crashed melt")
        .expect("crashed melt quote");
    assert_eq!(
        crashed_melt.state, clean_melt.state,
        "crashed peer forked from clean peer on melt quote state!"
    );
    assert_eq!(crashed_melt.state, MeltQuoteState::Paid);

    let clean_mint = db_clean
        .get_mint_quote(&mint_quote_id)
        .await
        .expect("clean mint")
        .expect("clean mint quote");
    let crashed_mint = db_crashed
        .get_mint_quote(&mint_quote_id)
        .await
        .expect("crashed mint")
        .expect("crashed mint quote");
    assert_eq!(
        crashed_mint.state(),
        clean_mint.state(),
        "crashed peer forked from clean peer on mint quote state!"
    );
    assert_eq!(crashed_mint.state(), MintQuoteState::Paid);

    // Also test single-tx atomicity via FEDERATION_MELT_APPLY_BEFORE_COMMIT:
    // 1. Valid internal melt crashes before commit -> rolls back completely (quote Unpaid, proofs absent) -> replay converges.
    let (mint_atomic, db_atomic) = federated_test_mint(runtime_config.clone()).await;
    for entry in [&mint_quote_entry, &melt_quote_entry] {
        persist_and_apply_entry(&mint_atomic, entry).await;
    }
    persist_journal_entry(&db_atomic, &melt_entry).await;
    let input_ys = melt_request.inputs().ys().expect("input ys");

    crate::test_helpers::mint::set_fail_for("FEDERATION_MELT_APPLY_BEFORE_COMMIT");
    let failed = mint_atomic
        .apply_federation_journal_entries(std::slice::from_ref(&melt_entry))
        .await;
    crate::test_helpers::mint::clear_fail_for("FEDERATION_MELT_APPLY_BEFORE_COMMIT");
    assert!(matches!(failed, Err(Error::Internal)));

    assert_eq!(
        db_atomic
            .get_melt_quote(&melt_quote_id)
            .await
            .expect("atomic melt quote")
            .expect("atomic melt quote")
            .state,
        MeltQuoteState::Unpaid,
        "pre-commit crash must leave zero partial melt state"
    );
    assert_eq!(
        db_atomic
            .get_mint_quote(&mint_quote_id)
            .await
            .expect("atomic mint quote")
            .expect("atomic mint quote")
            .state(),
        MintQuoteState::Unpaid,
        "pre-commit crash must leave zero partial mint payment"
    );
    assert_eq!(
        db_atomic
            .get_proofs_states(&input_ys)
            .await
            .expect("proof states"),
        vec![None, None],
        "pre-commit crash must not persist proofs"
    );

    mint_atomic
        .apply_federation_journal_entries(std::slice::from_ref(&melt_entry))
        .await
        .expect("replay after atomic rollback succeeds");
    assert_eq!(
        db_atomic
            .get_melt_quote(&melt_quote_id)
            .await
            .expect("replayed melt quote")
            .expect("replayed melt quote")
            .state,
        MeltQuoteState::Paid
    );
    assert_eq!(
        db_atomic
            .get_mint_quote(&mint_quote_id)
            .await
            .expect("replayed mint quote")
            .expect("replayed mint quote")
            .state(),
        MintQuoteState::Paid
    );
    assert_eq!(
        db_atomic
            .get_proofs_states(&input_ys)
            .await
            .expect("replayed proof states"),
        vec![Some(State::Spent), Some(State::Spent)]
    );

    // 2. Second internal melt targeting the already-paid Bolt11 mint quote must atomically reject
    // with RequestAlreadyPaid, leaving the second melt quote Unpaid and its proofs absent.
    let second_melt_quote_id = QuoteId::new();
    let second_melt_quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            second_melt_quote_id.clone(),
            MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
                request: invoice_str.parse().expect("bolt11 invoice"),
                unit: CurrencyUnit::Sat,
                options: None,
            }),
        ),
    );
    let p3 = proof_for_runtime(&runtime_config, "p2-02 already-paid input 1");
    let p4 = proof_for_runtime(&runtime_config, "p2-02 already-paid input 2");
    let second_input_ys = vec![p3.y().expect("p3 y"), p4.y().expect("p4 y")];
    let second_melt_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(MeltRequest::new(
                second_melt_quote_id.clone(),
                vec![p3, p4],
                None,
            ))
            .expect("second melt op"),
    );
    persist_and_apply_entry(&mint_atomic, &second_melt_quote_entry).await;
    persist_journal_entry(&db_atomic, &second_melt_entry).await;
    let outcomes = mint_atomic
        .apply_federation_journal_entries_batch(std::slice::from_ref(&second_melt_entry), true)
        .await
        .expect("batch apply already-paid internal melt");
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].2.status(), FederationOperationStatus::Rejected);
    assert_eq!(
        db_atomic
            .get_melt_quote(&second_melt_quote_id)
            .await
            .expect("second melt quote")
            .expect("second melt quote")
            .state,
        MeltQuoteState::Unpaid
    );
    assert_eq!(
        db_atomic
            .get_proofs_states(&second_input_ys)
            .await
            .expect("second proof states"),
        vec![None, None]
    );
}

#[tokio::test]
async fn internal_bolt11_melt_rejects_mpp_and_mismatched_amount() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let invoice = cdk_fake_wallet::create_fake_invoice(2_000, "internal bolt11 quote".to_string());

    // Create a 2-sat Bolt11 mint quote for the invoice.
    let mint_quote = QuoteId::new();
    let mint_quote_entry = appended_entry(
        &mut journal,
        runtime_config.mint_quote_operation(
            mint_quote.clone(),
            bolt11_quote_request(2),
            MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
                quote: mint_quote.to_string(),
                request: invoice.to_string(),
                amount: Some(Amount::from(2)),
                unit: Some(CurrencyUnit::Sat),
                method: PaymentMethod::Known(KnownMethod::Bolt11),
                amount_paid: Amount::ZERO,
                amount_issued: Amount::ZERO,
                updated_at: 0,
                state: MintQuoteState::Unpaid,
                expiry: None,
                pubkey: None,
            }),
        ),
    );
    persist_and_apply_entry(&mint, &mint_quote_entry).await;

    // Create a 1-sat MPP melt quote referencing the same 2-sat invoice.
    let melt_quote = QuoteId::new();
    let mpp_request = MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
        request: invoice.clone(),
        unit: CurrencyUnit::Sat,
        options: Some(cdk_common::MeltOptions::new_mpp(1_000)),
    });
    let mpp_response = MeltQuoteCreateResponse::Bolt11(MeltQuoteBolt11Response {
        quote: melt_quote.clone(),
        amount: Amount::from(1),
        fee_reserve: Amount::from(1),
        state: MeltQuoteState::Unpaid,
        expiry: 4_000_000_000,
        payment_preimage: None,
        change: None,
        request: Some(invoice.to_string()),
        unit: Some(CurrencyUnit::Sat),
        method: PaymentMethod::Known(KnownMethod::Bolt11),
    });
    let melt_quote_entry = appended_entry(
        &mut journal,
        runtime_config.melt_quote_operation(
            melt_quote.clone(),
            mpp_request,
            mpp_response,
            FederationMeltQuoteMetadata::default(),
        ),
    );
    persist_and_apply_entry(&mint, &melt_quote_entry).await;

    // Submit a melt with 2 sats of inputs (>= mint_quote.amount) and expect definitive rejection.
    let proofs = vec![
        proof_for_runtime(&runtime_config, "internal-mpp-input-1"),
        proof_for_runtime(&runtime_config, "internal-mpp-input-2"),
    ];
    let melt_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(MeltRequest::new(melt_quote.clone(), proofs, None))
            .expect("melt operation"),
    );
    persist_journal_entry(&localstore, &melt_entry).await;

    let err = mint
        .apply_federation_journal_entries(std::slice::from_ref(&melt_entry))
        .await
        .expect_err("MPP internal Bolt11 melt must be rejected");
    assert!(
        matches!(
            err,
            Error::InternalMultiPartMeltQuote | Error::IncorrectQuoteAmount
        ),
        "unexpected error: {err}"
    );
    assert!(err.is_definitive_failure());

    let stored_mint_quote = localstore
        .get_mint_quote(&mint_quote)
        .await
        .expect("mint quote lookup")
        .expect("mint quote");
    assert_eq!(stored_mint_quote.state(), MintQuoteState::Unpaid);
    assert_eq!(stored_mint_quote.amount_paid().value(), 0);
}
