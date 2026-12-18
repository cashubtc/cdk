use std::sync::Arc;

use cdk_common::dhke::{blind_secret, construct_proofs};
use cdk_common::nutxx::{DelegationCheckStateRequest, ProofStateEvent};
use cdk_common::secret::Secret;
use cdk_common::{
    Amount, BlindedMessage, CheckStateRequest, KeySetVersion, MeltQuoteBolt11Request,
    MeltQuoteState, PaymentMethod, PreMintSecrets, ProofsMethods, RestoreRequest, SwapRequest,
};
use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription};

use super::*;
use crate::mint::MintServer;
use crate::test_helpers::mint::{create_test_mint, mint_v3_test_proofs, sign_v3_inputs, V3Keys};

async fn v3_mint(fee_ppk: u64) -> Arc<Mint> {
    let mint = create_test_mint().await.unwrap();
    mint.rotate_keyset_by_version(
        CurrencyUnit::Sat,
        (0..32).map(|i| 1_u64 << i).collect(),
        fee_ppk,
        KeySetVersion::Version02,
        None,
    )
    .await
    .unwrap();
    mint
}

async fn enroll(dave: &Mint, bob: &Mint, url: &str, capacity: u64) -> MintUrl {
    let issuer = url.parse::<MintUrl>().unwrap();
    let keys = bob
        .pubkeys()
        .keysets
        .into_iter()
        .filter(|keys| keys.id.get_version() == KeySetVersion::Version02)
        .collect::<Vec<_>>();
    assert!(dave
        .localstore
        .enroll_source(&issuer, "registration", None, &keys)
        .await
        .unwrap());
    dave.localstore
        .apply_mirror_events(&issuer, "registration", &[], true)
        .await
        .unwrap();
    dave.test_recovery_authority
        .write()
        .await
        .insert(issuer.clone(), (url.to_string(), capacity));
    issuer
}

fn swap(dave: &Mint, inputs: Proofs, keys: &V3Keys, amount: u64) -> SwapRequest {
    let id = dave.get_active_keysets()[&CurrencyUnit::Sat];
    let (secret, _) = Secret::generate_v3();
    let (blinded, _) = blind_secret(&secret, None, id.get_version()).unwrap();
    let mut request = SwapRequest::new(
        inputs,
        vec![BlindedMessage::new(amount.into(), id, blinded)],
    );
    sign_v3_inputs(&request.transaction().unwrap(), request.inputs_mut(), keys).unwrap();
    request
}

#[tokio::test]
async fn reciprocal_recovery_keeps_each_issuers_feed_separate() {
    use cdk_common::nutxx::{BatchRequest, Delegate, Reserve, SequenceRange};
    use cdk_common::SecretKey;

    use crate::mint::{FirehoseDelegate, FirehoseEnrollment};

    for (url, peer) in [
        ("https://bob.example", "https://dave.example"),
        ("https://dave.example", "https://bob.example"),
    ] {
        let primary = v3_mint(0).await;
        let survivor = v3_mint(0).await;
        for (mint, other, own, source) in [
            (&primary, &survivor, url, peer),
            (&survivor, &primary, peer, url),
        ] {
            mint.enroll_firehose(FirehoseEnrollment {
                mint_url: own.parse().unwrap(),
                reserve: Reserve {
                    method: "onchain".into(),
                    descriptor: None,
                    address: None,
                },
                delegates: vec![FirehoseDelegate {
                    delegate: Delegate {
                        mint_url: source.parse().unwrap(),
                        pubkey: SecretKey::generate()
                            .public_key()
                            .x_only_public_key()
                            .to_string(),
                        delay: 16,
                    },
                    feed_key: SecretKey::generate().public_key(),
                }],
            })
            .await
            .unwrap();
            enroll(mint, other, source, 8_000).await;
            mint.test_recovery_authority.write().await.clear();
        }

        let (spent, spent_keys) = mint_v3_test_proofs(&primary, 4.into()).await.unwrap();
        let (fresh, keys) = mint_v3_test_proofs(&primary, 8.into()).await.unwrap();
        primary
            .process_swap_request(swap(&primary, spent.clone(), &spent_keys, 4))
            .await
            .unwrap();
        let issuer = url.parse::<MintUrl>().unwrap();
        let all = || BatchRequest {
            ranges: vec![SequenceRange { from: 0, to: None }],
            indexes: vec![],
        };
        let page = primary
            .firehose_batch(&issuer, all())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            page.events
                .iter()
                .map(|e| (e.seq, e.state))
                .collect::<Vec<_>>(),
            [(0, State::Pending), (1, State::Spent)]
        );
        primary.stop().await.unwrap();
        survivor
            .localstore
            .apply_mirror_events(&issuer, "registration", &page.events, true)
            .await
            .unwrap();

        let request = swap(&survivor, fresh, &keys, 8);
        assert!(matches!(
            survivor.process_swap_request(request.clone()).await,
            Err(Error::DelegationInactive)
        ));
        survivor
            .test_recovery_authority
            .write()
            .await
            .insert(issuer, (url.into(), 8_000));
        assert!(matches!(
            survivor
                .process_swap_request(swap(&survivor, spent, &spent_keys, 4))
                .await,
            Err(Error::TokenAlreadySpent)
        ));
        let reply = survivor
            .process_swap_request(request.clone())
            .await
            .unwrap();
        assert_eq!(
            reply.signatures[0].keyset_id,
            survivor.get_active_keysets()[&CurrencyUnit::Sat]
        );
        assert!(matches!(
            survivor.process_swap_request(request).await,
            Err(Error::TokenAlreadySpent)
        ));
        assert_eq!(
            survivor
                .firehose_batch(&peer.parse().unwrap(), all())
                .await
                .unwrap()
                .unwrap()
                .latest,
            -1
        );
    }
}

#[tokio::test]
async fn swaps_use_issuer_state_and_consume_the_shared_budget() {
    let bob = v3_mint(1).await;
    let carol = v3_mint(0).await;
    let dave = v3_mint(0).await;
    let issuer = enroll(&dave, &bob, "https://bob.example", 16_000).await;
    enroll(&dave, &carol, "https://carol.example", 16_000).await;

    let (mut inputs, mut keys) = mint_v3_test_proofs(&bob, 8.into()).await.unwrap();
    let (local, local_keys) = mint_v3_test_proofs(&dave, 1.into()).await.unwrap();
    let bob_id = inputs[0].keyset_id;
    let carol_id = carol.get_active_keysets()[&CurrencyUnit::Sat];
    let y = inputs[0].y().unwrap();
    let req = |id| DelegationCheckStateRequest { id, ys: vec![y, y] };
    let native_y = local[0].y().unwrap();
    inputs.extend(local);
    keys.extend(local_keys);

    let mut invalid = inputs.clone();
    invalid[0].c = invalid[1].c;
    assert!(matches!(
        dave.process_swap_request(swap(&dave, invalid, &keys, 8))
            .await,
        Err(Error::DHKE(cdk_common::dhke::Error::TokenNotVerified))
    ));
    dave.test_recovery_authority.write().await.remove(&issuer);
    let signed = swap(&dave, inputs.clone(), &keys, 8);
    assert!(matches!(
        dave.process_swap_request(signed.clone()).await,
        Err(Error::DelegationInactive)
    ));
    assert!(matches!(
        dave.check_delegated_state(req(bob_id)).await,
        Err(Error::DelegationInactive)
    ));
    dave.test_recovery_authority
        .write()
        .await
        .insert(issuer.clone(), (issuer.to_string(), 16_000));

    let (a, b) = tokio::join!(
        dave.process_swap_request(signed.clone()),
        dave.process_swap_request(signed.clone())
    );
    let (response, err) = match (a, b) {
        (Ok(res), Err(err)) | (Err(err), Ok(res)) => (res, err),
        result => panic!("expected one swap to commit: {result:?}"),
    };
    assert!(matches!(
        err,
        Error::TokenAlreadySpent | Error::TokenPending
    ));
    assert_eq!(
        response.signatures[0].keyset_id,
        dave.get_active_keysets()[&CurrencyUnit::Sat]
    );
    let restored = dave
        .post_restore(RestoreRequest {
            outputs: signed.outputs().clone(),
        })
        .await
        .unwrap();
    assert_eq!(restored.signatures, response.signatures);

    for (id, expected) in [(bob_id, State::Spent), (carol_id, State::Unspent)] {
        let got = dave.check_delegated_state(req(id)).await.unwrap();
        assert_eq!(
            got.states
                .iter()
                .map(|s| (s.y, s.state))
                .collect::<Vec<_>>(),
            vec![(y, expected); 2]
        );
    }
    let result = dave
        .check_state(&CheckStateRequest {
            ys: vec![y, native_y],
        })
        .await
        .unwrap();
    assert_eq!(
        result.states.iter().map(|s| s.state).collect::<Vec<_>>(),
        [State::Unspent, State::Spent]
    );

    // Refreshing the mirror doesn't restore capacity. Two requests competing
    // for the remaining eight sats may reserve it only once.
    dave.localstore
        .apply_mirror_events(&issuer, "registration", &[], true)
        .await
        .unwrap();
    let (a, akeys) = mint_v3_test_proofs(&bob, 8.into()).await.unwrap();
    let (b, bkeys) = mint_v3_test_proofs(&bob, 8.into()).await.unwrap();
    // Fee rounds to one sat, so pick outputs 4 + 2 + 1.
    let request = |proofs, keys: &V3Keys| {
        let id = dave.get_active_keysets()[&CurrencyUnit::Sat];
        let outputs = [4, 2, 1].map(|amount| {
            let (secret, _) = Secret::generate_v3();
            let (blinded, _) = blind_secret(&secret, None, id.get_version()).unwrap();
            BlindedMessage::new(Amount::from(amount), id, blinded)
        });
        let mut request = SwapRequest::new(proofs, outputs.to_vec());
        sign_v3_inputs(&request.transaction().unwrap(), request.inputs_mut(), keys).unwrap();
        request
    };
    let (a, b) = tokio::join!(
        dave.process_swap_request(request(a, &akeys)),
        dave.process_swap_request(request(b, &bkeys))
    );
    assert!(matches!(
        (a, b),
        (Ok(_), Err(Error::DelegationReserveExhausted))
            | (Err(Error::DelegationReserveExhausted), Ok(_))
    ));
}

#[tokio::test]
async fn melt_finalizes_change_and_refunds_definitive_failure() {
    let bob = v3_mint(0).await;
    let dave = v3_mint(0).await;
    let issuer = enroll(&dave, &bob, "https://bob.example", 8_000).await;
    let (inputs, keys) = mint_v3_test_proofs(&bob, 8.into()).await.unwrap();
    let id = dave.get_active_keysets()[&CurrencyUnit::Sat];
    let blanks = PreMintSecrets::from_seed_blank(id, 0, &[5; 64], 4.into()).unwrap();
    for state in [MeltQuoteState::Failed, MeltQuoteState::Paid] {
        let invoice = create_fake_invoice(
            4000,
            serde_json::to_string(&FakeInvoiceDescription {
                pay_invoice_state: state,
                check_payment_state: state,
                pay_err: false,
                check_err: false,
            })
            .unwrap(),
        );
        let quote = dave
            .get_melt_quote(
                MeltQuoteBolt11Request {
                    request: invoice,
                    unit: CurrencyUnit::Sat,
                    options: None,
                }
                .into(),
            )
            .await
            .unwrap();
        let quote_id = quote.quote().unwrap().clone();
        let quote = dave
            .check_melt_quote(&quote_id, Some(&PaymentMethod::BOLT11))
            .await
            .unwrap();
        let mut request = cdk_common::MeltRequest::new(
            quote_id.clone(),
            inputs.clone(),
            Some(blanks.blinded_messages()),
        );
        let tr = request
            .transaction(quote.amount().checked_add(quote.fee_reserve()).unwrap())
            .unwrap();
        sign_v3_inputs(&tr, request.inputs_mut(), &keys).unwrap();
        let outcome = dave.melt(&request).await.unwrap().await;
        let ys = inputs.ys().unwrap();
        let proof_states = dave
            .check_delegated_state(DelegationCheckStateRequest {
                id: inputs[0].keyset_id,
                ys: ys.clone(),
            })
            .await
            .unwrap()
            .states;
        if state == MeltQuoteState::Failed {
            assert!(outcome.is_err());
            assert_eq!(proof_states[0].state, State::Unspent);
            continue;
        }
        let outcome = outcome.unwrap();
        assert_eq!(outcome.state(), MeltQuoteState::Paid);
        assert_eq!(proof_states[0].state, State::Spent);
        let change = outcome.change().unwrap();
        let keys = &dave.keyset_pubkeys(&id).unwrap().keysets[0].keys;
        assert!(construct_proofs(change.clone(), blanks.rs(), blanks.secrets(), keys).is_ok());
        let restored = dave
            .post_restore(RestoreRequest {
                outputs: blanks.blinded_messages(),
            })
            .await
            .unwrap();
        assert_eq!(restored.signatures, *change);
        let status = dave
            .check_melt_quote(&quote_id, Some(&PaymentMethod::BOLT11))
            .await
            .unwrap();
        assert_eq!(status.change(), Some(change));
    }

    // Unavailable authority does not erase a recorded spend.
    dave.localstore
        .apply_mirror_events(
            &issuer,
            "registration",
            &[ProofStateEvent {
                seq: 0,
                proof_hash: proof_hash(&issuer.to_string(), &inputs[0].y().unwrap()),
                state: State::Spent,
            }],
            true,
        )
        .await
        .unwrap();
    dave.test_recovery_authority.write().await.remove(&issuer);
    assert_eq!(
        dave.check_delegated_state(DelegationCheckStateRequest {
            id: inputs[0].keyset_id,
            ys: inputs.ys().unwrap()
        })
        .await
        .unwrap()
        .states[0]
            .state,
        State::Spent
    );
}

#[tokio::test]
async fn delegated_melt_retains_uncertain_inputs_until_reconciliation() {
    use cdk_common::mint::OperationKind;

    let bob = v3_mint(0).await;
    let dave = v3_mint(0).await;
    let issuer = enroll(&dave, &bob, "https://bob.example", 8_000).await;
    let (proofs, keys) = mint_v3_test_proofs(&bob, 8.into()).await.unwrap();
    let invoice = create_fake_invoice(
        4000,
        serde_json::to_string(&FakeInvoiceDescription {
            pay_invoice_state: MeltQuoteState::Pending,
            check_payment_state: MeltQuoteState::Pending,
            pay_err: false,
            check_err: false,
        })
        .unwrap(),
    );
    let created = dave
        .get_melt_quote(
            MeltQuoteBolt11Request {
                request: invoice,
                unit: CurrencyUnit::Sat,
                options: None,
            }
            .into(),
        )
        .await
        .unwrap();
    let id = created.quote().unwrap().clone();
    let quote = dave
        .check_melt_quote(&id, Some(&PaymentMethod::BOLT11))
        .await
        .unwrap();
    let output_id = dave.get_active_keysets()[&CurrencyUnit::Sat];
    let blanks = PreMintSecrets::from_seed_blank(output_id, 0, &[13; 64], 4.into())
        .unwrap()
        .blinded_messages();
    let mut request =
        cdk_common::MeltRequest::new(id.clone(), proofs.clone(), Some(blanks.clone()));
    let transaction = request
        .transaction(quote.amount().checked_add(quote.fee_reserve()).unwrap())
        .unwrap();
    sign_v3_inputs(&transaction, request.inputs_mut(), &keys).unwrap();

    let store = dave.localstore();
    let setup = crate::mint::melt::melt_saga::MeltSaga::new(
        dave.clone(),
        store.clone(),
        dave.pubsub_manager(),
    )
    .setup_melt(
        &request,
        dave.verify_inputs(request.inputs()).await.unwrap(),
        PaymentMethod::BOLT11,
    )
    .await
    .unwrap();
    drop(setup);
    let mut tx = store.begin_transaction().await.unwrap();
    tx.force_unlock_melt_quote(&id).await.unwrap();
    tx.commit().await.unwrap();
    dave.recover_from_incomplete_melt_sagas().await.unwrap();
    assert_eq!(
        dave.check_delegated_state(DelegationCheckStateRequest {
            id: proofs[0].keyset_id,
            ys: proofs.ys().unwrap(),
        })
        .await
        .unwrap()
        .states[0]
            .state,
        State::Unspent
    );

    let pending = dave.melt(&request).await.unwrap();
    assert_eq!(pending.pending_response().state(), MeltQuoteState::Pending);
    let store = dave.localstore();
    let saga = tokio::time::timeout(std::time::Duration::from_secs(12), async {
        loop {
            let mut sagas = store
                .get_incomplete_sagas(OperationKind::Melt)
                .await
                .unwrap();
            let quote = store.get_melt_quote(&id).await.unwrap().unwrap();
            if !quote.is_locked() && !sagas.is_empty() {
                break sagas.remove(0);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let states = || DelegationCheckStateRequest {
        id: proofs[0].keyset_id,
        ys: proofs.ys().unwrap(),
    };
    assert_eq!(
        dave.check_delegated_state(states()).await.unwrap().states[0].state,
        State::Pending
    );
    assert!(matches!(
        dave.process_swap_request(swap(&dave, proofs.clone(), &keys, 8))
            .await,
        Err(Error::TokenPending)
    ));

    // Keyset rotation and suspension of new recovery cannot erase a dispatched
    // payment's reservation or the acceptance-time change keyset.
    dave.rotate_keyset_by_version(
        CurrencyUnit::Sat,
        (0..32).map(|i| 1_u64 << i).collect(),
        0,
        KeySetVersion::Version02,
        None,
    )
    .await
    .unwrap();
    assert_ne!(dave.get_active_keysets()[&CurrencyUnit::Sat], output_id);
    dave.test_recovery_authority.write().await.remove(&issuer);
    assert_eq!(
        dave.localstore
            .get_incomplete_sagas(OperationKind::Melt)
            .await
            .unwrap()
            .len(),
        1
    );
    dave.recover_from_incomplete_melt_sagas().await.unwrap();
    assert_eq!(
        dave.check_delegated_state(states()).await.unwrap().states[0].state,
        State::Pending
    );
    let mut stored_quote = store.get_melt_quote(&id).await.unwrap().unwrap();
    let settlement = cdk_common::payment::MakePaymentResponse {
        payment_lookup_id: stored_quote.request_lookup_id.clone().unwrap(),
        payment_proof: None,
        status: MeltQuoteState::Paid,
        total_spent: Amount::new(4, CurrencyUnit::Sat),
    };
    crate::mint::saga_recovery::process_melt_saga_outcome(
        &saga,
        &mut stored_quote,
        &settlement,
        &store,
        &dave.pubsub_manager(),
        &dave,
    )
    .await
    .unwrap();
    let final_quote = dave
        .check_melt_quote(&id, Some(&PaymentMethod::BOLT11))
        .await
        .unwrap();
    assert_eq!(final_quote.state(), MeltQuoteState::Paid);
    let change = final_quote.change().unwrap();
    assert!(change.iter().all(|sig| sig.keyset_id == output_id));
    assert_eq!(
        dave.post_restore(RestoreRequest { outputs: blanks })
            .await
            .unwrap()
            .signatures,
        *change
    );
    assert_eq!(
        dave.check_delegated_state(states()).await.unwrap().states[0].state,
        State::Spent
    );
}
