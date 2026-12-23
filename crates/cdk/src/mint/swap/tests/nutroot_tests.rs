//! v3 (nutroot) inputs on the mint: the NUT-00 signing rule, NUT-07 state
//! and v3 issuance

use std::str::FromStr;
use std::sync::Arc;

use cdk_common::dhke::{blind_secret, construct_proofs};
use cdk_common::nut00::transaction::MintQuoteState as QuoteInputState;
use cdk_common::nuts::nut02::KeySetVersion;
use cdk_common::nuts::nut10::nutroot::{
    sign_input_key_path, LeafType, NutrootWitness, RawNutrootWitness,
};
use cdk_common::nuts::{
    BlindedMessage, CheckStateRequest, CurrencyUnit, PreMintSecrets, Proofs, ProofsMethods,
    SwapRequest, Witness,
};
use cdk_common::secret::Secret;
use cdk_common::{
    Amount, Error, MintQuoteBolt11Request, MintQuoteBolt11Response, MintRequest, ProofDleq,
    SecretKey, State,
};

use crate::mint::MintInput;
use crate::test_helpers::mint::{
    create_test_mint, mint_v3_test_proofs, sign_v3_inputs, with_busy_work_pool, V3Keys,
};
use crate::Mint;

async fn v3_mint() -> Arc<Mint> {
    let mint = create_test_mint().await.expect("test mint");
    mint.rotate_keyset_by_version(
        CurrencyUnit::Sat,
        (0..32).map(|i| 2u64.pow(i)).collect(),
        0,
        KeySetVersion::Version02,
        None,
    )
    .await
    .expect("rotate to v3");
    mint
}

/// One fresh v3 output for `amount`, with its key
fn fresh_output(mint: &Mint, amount: Amount) -> (BlindedMessage, V3Keys) {
    let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
    let (secret, key) = Secret::generate_v3();
    let (blinded, _) = blind_secret(&secret, None, keyset_id.get_version()).unwrap();
    (
        BlindedMessage::new(amount, keyset_id, blinded),
        V3Keys::from([(key.public_key(), key)]),
    )
}

#[tokio::test]
async fn signed_v3_swap_succeeds_and_reports_its_witness() {
    let mint = v3_mint().await;
    let (inputs, keys) = mint_v3_test_proofs(&mint, Amount::from(8)).await.unwrap();
    let (output, _) = fresh_output(&mint, Amount::from(8));

    let mut request = SwapRequest::new(inputs.clone(), vec![output]);
    let transaction = request.transaction().unwrap();
    sign_v3_inputs(&transaction, request.inputs_mut(), &keys).unwrap();
    let sent_witness = request.inputs()[0].witness.clone();
    mint.process_swap_request(request).await.unwrap();

    // NUT-07: a spent v3 proof carries its witness, as received, and the
    // input digest it signed.
    let ys = inputs.ys().unwrap();
    let states = mint
        .check_state(&CheckStateRequest { ys: ys.clone() })
        .await
        .unwrap()
        .states;
    assert_eq!(states[0].state, State::Spent);
    assert_eq!(states[0].witness, sent_witness);
    assert!(matches!(states[0].witness, Some(Witness::Nutroot(_))));
    assert_eq!(
        states[0].input_digest,
        Some(transaction.input_digest(0).unwrap())
    );

    // The JSON response round-trips the v3 witness and digest.
    let json = serde_json::to_string(&states[0]).unwrap();
    assert!(json.contains("input_digest"));
    let parsed: cdk_common::ProofState = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, states[0]);
}

/// Live notifications and the backfill on reconnecting report a spent v3
/// proof exactly as HTTP check-state does: state, witness and input digest
#[tokio::test]
async fn proof_state_notifications_match_check_state_after_reconnect() {
    use std::sync::Arc;
    use std::time::Duration;

    use cdk_common::nut17::Kind;
    use cdk_common::subscription::{Params, SubId};
    use cdk_common::NotificationPayload;

    let mint = v3_mint().await;
    let (inputs, keys) = mint_v3_test_proofs(&mint, Amount::from(8)).await.unwrap();
    let y = inputs.ys().unwrap()[0];
    let (output, _) = fresh_output(&mint, Amount::from(8));
    let params = |id: &str| Params {
        kind: Kind::ProofState,
        filters: vec![y.to_string()],
        id: Arc::new(SubId::from(id)),
    };

    macro_rules! next_state {
        ($subscription:expr) => {{
            let event = tokio::time::timeout(Duration::from_secs(5), $subscription.recv())
                .await
                .expect("notification")
                .expect("open subscription");
            match event.inner().clone() {
                NotificationPayload::ProofState(state) => state,
                payload => panic!("unexpected payload: {payload:?}"),
            }
        }};
    }

    let manager = mint.pubsub_manager();
    let mut live = manager.subscribe(params("live")).unwrap();
    // Drain the initial Unspent backfill before spending the proof so the
    // subscription is synchronized ahead of the live Pending/Spent events.
    let initial = next_state!(live);
    assert_eq!(initial.state, State::Unspent);

    let mut request = SwapRequest::new(inputs, vec![output]);
    let transaction = request.transaction().unwrap();
    sign_v3_inputs(&transaction, request.inputs_mut(), &keys).unwrap();
    mint.process_swap_request(request).await.unwrap();

    let http = mint
        .check_state(&CheckStateRequest { ys: vec![y] })
        .await
        .unwrap()
        .states
        .remove(0);
    assert_eq!(http.state, State::Spent);
    assert!(matches!(http.witness, Some(Witness::Nutroot(_))));
    assert!(http.input_digest.is_some());

    // Live: pending, then spent, each with the witness and digest.
    let pending = next_state!(live);
    assert_eq!(pending.state, State::Pending);
    assert_eq!(pending.witness, http.witness);
    assert_eq!(pending.input_digest, http.input_digest);
    let spent = next_state!(live);
    assert_eq!(spent, http);

    // Reconnecting: the backfill matches check-state.
    let mut reconnected = manager.subscribe(params("reconnected")).unwrap();
    let backfill = next_state!(reconnected);
    assert_eq!(backfill, http);
}

#[tokio::test]
async fn a_full_work_pool_refuses_a_v3_swap_and_leaves_its_inputs_unspent() {
    let mint = v3_mint().await;
    let (inputs, keys) = mint_v3_test_proofs(&mint, Amount::from(8)).await.unwrap();
    let (output, _) = fresh_output(&mint, Amount::from(8));

    let mut request = SwapRequest::new(inputs.clone(), vec![output]);
    let transaction = request.transaction().unwrap();
    sign_v3_inputs(&transaction, request.inputs_mut(), &keys).unwrap();

    let result = with_busy_work_pool(mint.process_swap_request(request.clone())).await;
    assert!(matches!(result, Err(Error::Busy)), "{result:?}");

    // Nothing was reserved, so the same request goes through on a retry.
    mint.process_swap_request(request).await.unwrap();
}

#[tokio::test]
async fn unsigned_or_missigned_v3_inputs_are_rejected() {
    let mint = v3_mint().await;
    let (inputs, keys) = mint_v3_test_proofs(&mint, Amount::from(8)).await.unwrap();
    let (output, _) = fresh_output(&mint, Amount::from(8));

    // No witness.
    let result = mint
        .process_swap_request(SwapRequest::new(inputs.clone(), vec![output.clone()]))
        .await;
    assert!(
        matches!(result, Err(Error::SignatureMissingOrInvalid)),
        "{result:?}"
    );

    // Signed by another key.
    let mut request = SwapRequest::new(inputs.clone(), vec![output.clone()]);
    let transaction = request.transaction().unwrap();
    let other: V3Keys = keys
        .keys()
        .map(|point| (*point, SecretKey::generate()))
        .collect();
    sign_v3_inputs(&transaction, request.inputs_mut(), &other).unwrap();
    let result = mint.process_swap_request(request).await;
    assert!(
        matches!(result, Err(Error::SignatureMissingOrInvalid)),
        "{result:?}"
    );

    // Signed for a different transaction: the witness binds the outputs.
    let (other_output, _) = fresh_output(&mint, Amount::from(8));
    let mut signed_elsewhere = SwapRequest::new(inputs.clone(), vec![other_output]);
    let transaction = signed_elsewhere.transaction().unwrap();
    sign_v3_inputs(&transaction, signed_elsewhere.inputs_mut(), &keys).unwrap();
    let request = SwapRequest::new(signed_elsewhere.inputs().clone(), vec![output.clone()]);
    let result = mint.process_swap_request(request).await;
    assert!(
        matches!(result, Err(Error::SignatureMissingOrInvalid)),
        "{result:?}"
    );

    // A DLEQ proof on a v3 input is malformed.
    let mut request = SwapRequest::new(inputs.clone(), vec![output.clone()]);
    let transaction = request.transaction().unwrap();
    sign_v3_inputs(&transaction, request.inputs_mut(), &keys).unwrap();
    request.inputs_mut()[0].dleq = Some(ProofDleq::new(
        SecretKey::generate(),
        SecretKey::generate(),
        SecretKey::generate().into(),
    ));
    let result = mint.process_swap_request(request).await;
    assert!(matches!(result, Err(Error::NUT12(_))), "{result:?}");

    // None of these spent the proofs.
    let states = mint
        .check_state(&CheckStateRequest {
            ys: inputs.ys().unwrap(),
        })
        .await
        .unwrap()
        .states;
    assert!(states.iter().all(|state| state.state == State::Unspent));
    assert!(states.iter().all(|state| state.witness.is_none()));
}

#[tokio::test]
async fn a_witness_cannot_be_replayed_with_extra_outputs() {
    let mint = v3_mint().await;
    let (inputs, keys) = mint_v3_test_proofs(&mint, Amount::from(8)).await.unwrap();
    let (half_a, _) = fresh_output(&mint, Amount::from(4));
    let (half_b, _) = fresh_output(&mint, Amount::from(4));

    let mut request = SwapRequest::new(inputs, vec![half_a.clone(), half_b]);
    let transaction = request.transaction().unwrap();
    sign_v3_inputs(&transaction, request.inputs_mut(), &keys).unwrap();

    // Swapping one output for another of the same amount changes the
    // transcript, so the witness no longer verifies.
    let (thief, _) = fresh_output(&mint, Amount::from(4));
    let tampered = SwapRequest::new(request.inputs().clone(), vec![half_a, thief]);
    let result = mint.process_swap_request(tampered).await;
    assert!(
        matches!(result, Err(Error::SignatureMissingOrInvalid)),
        "{result:?}"
    );
    mint.process_swap_request(request).await.unwrap();
}

/// Pad a signed v3 witness with JSON whitespace to `len` characters
fn pad_v3_witness(proof: &mut cdk_common::Proof, len: usize) {
    let Some(Witness::Nutroot(raw)) = &proof.witness else {
        panic!("expected a v3 witness");
    };
    let raw = raw.as_str();
    let padding = " ".repeat(len - raw.len());
    let padded = format!("{{{padding}{}", &raw[1..]);
    assert_eq!(padded.len(), len);
    proof.witness = Some(Witness::Nutroot(
        RawNutrootWitness::new(padded).expect("padded witness parses"),
    ));
}

#[tokio::test]
async fn v3_witnesses_use_the_v3_length_bound() {
    let mint = v3_mint().await;

    // Above the legacy 1024 bound but within the v3 bound: the request
    // reaches the v3 signing rule and succeeds.
    let (inputs, keys) = mint_v3_test_proofs(&mint, Amount::from(8)).await.unwrap();
    let (output, _) = fresh_output(&mint, Amount::from(8));
    let mut request = SwapRequest::new(inputs, vec![output]);
    let transaction = request.transaction().unwrap();
    sign_v3_inputs(&transaction, request.inputs_mut(), &keys).unwrap();
    pad_v3_witness(&mut request.inputs_mut()[0], 4096);
    mint.process_swap_request(request).await.unwrap();

    // Above the v3 bound: rejected.
    let (inputs, keys) = mint_v3_test_proofs(&mint, Amount::from(8)).await.unwrap();
    let (output, _) = fresh_output(&mint, Amount::from(8));
    let mut request = SwapRequest::new(inputs, vec![output]);
    let transaction = request.transaction().unwrap();
    sign_v3_inputs(&transaction, request.inputs_mut(), &keys).unwrap();
    pad_v3_witness(&mut request.inputs_mut()[0], 4097);
    let result = mint.process_swap_request(request).await;
    assert!(
        matches!(
            result,
            Err(Error::ProofContentTooLarge {
                actual: 4097,
                max: 4096
            })
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn v3_minting_needs_a_locked_quote_and_a_valid_transcript_signature() {
    let mint = v3_mint().await;
    let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
    let paid_quote = |pubkey| {
        let mint = &mint;
        async move {
            let quote: MintQuoteBolt11Response<_> = mint
                .get_mint_quote(
                    MintQuoteBolt11Request {
                        amount: Amount::from(8),
                        unit: CurrencyUnit::Sat,
                        description: None,
                        pubkey,
                    }
                    .into(),
                )
                .await
                .unwrap()
                .into();
            let id = cdk_common::QuoteId::from_str(&quote.quote).unwrap();
            loop {
                let check: MintQuoteBolt11Response<_> = mint
                    .check_mint_quotes(std::slice::from_ref(&id), None)
                    .await
                    .unwrap()
                    .first()
                    .unwrap()
                    .clone()
                    .into();
                if check.state == cdk_common::MintQuoteState::Paid {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            id
        }
    };
    let outputs = || {
        let (secret, _) = Secret::generate_v3();
        PreMintSecrets::from_secrets(keyset_id, vec![Amount::from(8)], vec![secret]).unwrap()
    };

    // A quote without a lock key is refused: 20009.
    let result = mint
        .get_mint_quote(
            MintQuoteBolt11Request {
                amount: Amount::from(8),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }
            .into(),
        )
        .await;
    assert!(matches!(result, Err(Error::PubkeyRequired)), "{result:?}");

    // Locked quote, signature over the wrong `issued`: 20008.
    let lock = SecretKey::generate();
    let locked = paid_quote(Some(lock.public_key())).await;
    let premint = outputs();
    let mut request = MintRequest {
        quote: locked.clone(),
        outputs: premint.blinded_messages(),
        signature: None,
    };
    let wrong = request
        .transaction(&QuoteInputState {
            lock_key: lock.public_key(),
            issued: Amount::from(1),
        })
        .unwrap();
    request.signature = Some(sign_input_key_path(&wrong, 0, &lock).unwrap().to_string());
    let result = mint
        .process_mint_request(MintInput::Single(request.clone()))
        .await;
    assert!(
        matches!(result, Err(Error::SignatureMissingOrInvalid)),
        "{result:?}"
    );

    // The legacy NUT-20 signature does not satisfy a v3 mint either.
    let mut legacy = request.clone();
    legacy.signature = None;
    legacy.sign(&lock).unwrap();
    let result = mint.process_mint_request(MintInput::Single(legacy)).await;
    assert!(
        matches!(result, Err(Error::SignatureMissingOrInvalid)),
        "{result:?}"
    );

    // A full work pool refuses the witness check before anything is issued.
    let result =
        with_busy_work_pool(mint.process_mint_request(MintInput::Single(request.clone()))).await;
    assert!(matches!(result, Err(Error::Busy)), "{result:?}");

    // The right transcript, as a bare signature: accepted.
    let right = request
        .transaction(&QuoteInputState {
            lock_key: lock.public_key(),
            issued: Amount::ZERO,
        })
        .unwrap();
    let witness = sign_input_key_path(&right, 0, &lock).unwrap();
    request.signature = Some(cdk_common::util::hex::encode(
        witness.signatures[0].as_bytes(),
    ));
    let response = mint
        .process_mint_request(MintInput::Single(request))
        .await
        .unwrap();
    let keys = mint
        .keyset_pubkeys(&keyset_id)
        .unwrap()
        .keysets
        .first()
        .unwrap()
        .keys
        .clone();
    construct_proofs(response.signatures, premint.rs(), premint.secrets(), &keys).unwrap();
}

#[tokio::test]
async fn non_point_v3_secret_is_rejected() {
    let mint = v3_mint().await;
    let (mut inputs, _) = mint_v3_test_proofs(&mint, Amount::from(8)).await.unwrap();
    inputs[0].secret = Secret::generate();
    let (output, _) = fresh_output(&mint, Amount::from(8));
    let result = mint
        .process_swap_request(SwapRequest::new(inputs, vec![output]))
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn mint_info_lists_core_leaves_with_v3_keysets() {
    let mint = create_test_mint().await.unwrap();
    assert!(mint.mint_info().await.unwrap().nuts.nut10.leaves.is_empty());
    let mint = v3_mint().await;
    let info = mint.mint_info().await.unwrap();
    for leaf in LeafType::CORE {
        assert!(info.nuts.nut10.supports_leaf(&leaf.signal()));
    }
    for leaf in LeafType::SHRINCS {
        assert!(info
            .nuts
            .nut10
            .supports_leaf(&leaf.signal_for(cdk_common::nuts::nut10::nutroot::LeafVersion::V1)));
    }
    assert!(info.pubkey.is_some());
}

#[tokio::test]
async fn key_path_witness_is_kept_byte_for_byte() {
    // A witness has no canonical encoding; the mint stores and echoes the
    // exact string it was sent.
    let mint = v3_mint().await;
    let (inputs, keys) = mint_v3_test_proofs(&mint, Amount::from(8)).await.unwrap();
    let (output, _) = fresh_output(&mint, Amount::from(8));
    let mut request = SwapRequest::new(inputs.clone(), vec![output]);
    let transaction = request.transaction().unwrap();
    sign_v3_inputs(&transaction, request.inputs_mut(), &keys).unwrap();
    let signature = request.inputs()[0]
        .witness
        .as_ref()
        .and_then(Witness::as_nutroot)
        .unwrap()
        .parse()
        .unwrap()
        .signatures[0]
        .as_schnorr()
        .unwrap();
    let spaced = format!(
        "{{ \"signatures\" : [ \"{}\" ] }}",
        cdk_common::util::hex::encode(signature.serialize())
    );
    let raw: cdk_common::nuts::nut10::nutroot::RawNutrootWitness =
        serde_json::from_value(serde_json::json!(spaced)).unwrap();
    request.inputs_mut()[0].witness = Some(Witness::Nutroot(raw));
    let _: Proofs = request.inputs().clone();
    let _ = NutrootWitness::key_path(signature);
    mint.process_swap_request(request).await.unwrap();
    let states = mint
        .check_state(&CheckStateRequest {
            ys: inputs.ys().unwrap(),
        })
        .await
        .unwrap()
        .states;
    let Some(Witness::Nutroot(stored)) = &states[0].witness else {
        panic!("nutroot witness");
    };
    assert_eq!(stored.as_str(), spaced);
}

#[tokio::test]
async fn v3_swap_empty_and_duplicate_outputs_return_nut00_errors() {
    let mint = v3_mint().await;
    let (inputs, _) = mint_v3_test_proofs(&mint, Amount::from(8)).await.unwrap();

    // Empty outputs must return 11005 (TransactionUnbalanced), not 50000.
    let err = mint
        .process_swap_request(SwapRequest::new(inputs.clone(), vec![]))
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::TransactionUnbalanced(_, _, _)),
        "{err:?}"
    );

    // Duplicate output B_ must return 11008 (DuplicateOutputs), not 50000.
    let (output, _) = fresh_output(&mint, Amount::from(4));
    let err = mint
        .process_swap_request(SwapRequest::new(inputs, vec![output.clone(), output]))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::DuplicateOutputs), "{err:?}");
}

#[tokio::test]
async fn v3_mint_rejects_oversized_quote_witness() {
    let mint = v3_mint().await;
    let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
    let lock = SecretKey::generate();
    let quote: MintQuoteBolt11Response<_> = mint
        .get_mint_quote(
            MintQuoteBolt11Request {
                amount: Amount::from(8),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: Some(lock.public_key()),
            }
            .into(),
        )
        .await
        .unwrap()
        .into();
    let id = cdk_common::QuoteId::from_str(&quote.quote).unwrap();
    loop {
        let check: MintQuoteBolt11Response<_> = mint
            .check_mint_quotes(std::slice::from_ref(&id), None)
            .await
            .unwrap()
            .first()
            .unwrap()
            .clone()
            .into();
        if check.state == cdk_common::MintQuoteState::Paid {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let (secret, _) = Secret::generate_v3();
    let premint =
        PreMintSecrets::from_secrets(keyset_id, vec![Amount::from(8)], vec![secret]).unwrap();
    let oversized = format!(
        "{{\"signatures\":[\"{}\"]}}",
        "a".repeat(crate::mint::nutroot::MAX_V3_WITNESS_LEN)
    );
    let request = MintRequest {
        quote: id,
        outputs: premint.blinded_messages(),
        signature: Some(oversized),
    };
    let err = mint
        .process_mint_request(MintInput::Single(request))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ProofContentTooLarge { .. }), "{err:?}");
}

#[tokio::test]
async fn v3_pending_notification_omits_rolled_back_proof() {
    use cdk_common::nut17::Kind;
    use cdk_common::subscription::{Params, SubId};

    let mint = v3_mint().await;
    let (proofs, _) = mint_v3_test_proofs(&mint, Amount::from(8)).await.unwrap();
    let ys = proofs.ys().unwrap();

    let manager = mint.pubsub_manager();
    let mut subscription = manager
        .subscribe(Params {
            kind: Kind::ProofState,
            filters: ys.iter().map(|y| y.to_string()).collect(),
            id: Arc::new(SubId::from("v3-rollback")),
        })
        .unwrap();

    // Drain initial Unspent backfill.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), subscription.recv())
        .await
        .expect("backfill")
        .expect("open subscription");

    // Simulate a notification fired after a concurrent rollback removed the row:
    // must NOT publish a torn (Pending, witness: None, input_digest: None) event.
    manager
        .proof_states_with_witnesses(&ys, State::Pending)
        .await;
    let next =
        tokio::time::timeout(std::time::Duration::from_millis(100), subscription.recv()).await;
    assert!(
        next.is_err(),
        "rolled-back v3 pending proof must not emit incomplete notification"
    );
}

#[tokio::test]
async fn v3_batch_mint_verifies_witnesses_and_rejects_invalid_batch() {
    use cdk_common::mint::MintQuote;
    use cdk_common::nut00::KnownMethod;
    use cdk_common::nuts::BatchMintRequest;
    use cdk_common::payment::PaymentIdentifier;
    use cdk_common::util::unix_time;
    use cdk_common::{PaymentMethod, QuoteId};

    let mint = v3_mint().await;
    let mut mint_info = mint.mint_info().await.unwrap();
    mint_info.nuts.nut29 =
        cdk_common::nut29::Settings::new(Some(10), Some(vec!["bolt11".to_string()]));
    mint.set_mint_info(mint_info).await.unwrap();
    let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();

    let make_paid = |pubkey| {
        let mint = &mint;
        async move {
            let quote: MintQuoteBolt11Response<_> = mint
                .get_mint_quote(
                    MintQuoteBolt11Request {
                        amount: Amount::from(8),
                        unit: CurrencyUnit::Sat,
                        description: None,
                        pubkey,
                    }
                    .into(),
                )
                .await
                .unwrap()
                .into();
            let id = cdk_common::QuoteId::from_str(&quote.quote).unwrap();
            loop {
                let check: MintQuoteBolt11Response<_> = mint
                    .check_mint_quotes(std::slice::from_ref(&id), None)
                    .await
                    .unwrap()
                    .first()
                    .unwrap()
                    .clone()
                    .into();
                if check.state == cdk_common::MintQuoteState::Paid {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            id
        }
    };

    let lock1 = SecretKey::generate();
    let lock2 = SecretKey::generate();
    let q1 = make_paid(Some(lock1.public_key())).await;
    let q2 = make_paid(Some(lock2.public_key())).await;

    let (secret, _) = Secret::generate_v3();
    let premint =
        PreMintSecrets::from_secrets(keyset_id, vec![Amount::from(16)], vec![secret]).unwrap();

    // A batch containing an unlocked quote must be rejected with PubkeyRequired (20009).
    let unlocked_id = QuoteId::new();
    let now = unix_time();
    let mut unlocked_quote = MintQuote::new(
        Some(unlocked_id.clone()),
        "lnbc80n1unlocked".to_string(),
        CurrencyUnit::Sat,
        Some(Amount::new(8, CurrencyUnit::Sat)),
        now + 3600,
        PaymentIdentifier::CustomId(unlocked_id.to_string()),
        None,
        Amount::new(0, CurrencyUnit::Sat),
        Amount::new(0, CurrencyUnit::Sat),
        PaymentMethod::Known(KnownMethod::Bolt11),
        now,
        now,
        vec![],
        vec![],
        None,
    );
    unlocked_quote
        .add_payment(
            Amount::new(8, CurrencyUnit::Sat),
            "unlocked-pay".to_string(),
            None,
        )
        .unwrap();
    {
        let mut tx = mint.localstore.begin_transaction().await.unwrap();
        let mut acquired = tx.add_mint_quote(unlocked_quote).await.unwrap();
        tx.update_mint_quote(&mut acquired).await.unwrap();
        tx.commit().await.unwrap();
    }
    let unlocked_batch = BatchMintRequest {
        quotes: vec![q1.clone(), unlocked_id],
        quote_amounts: Some(vec![Amount::from(8), Amount::from(8)]),
        outputs: premint.blinded_messages(),
        signatures: Some(vec![None, None]),
    };
    let err = mint
        .process_mint_request(MintInput::Batch(unlocked_batch))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::PubkeyRequired), "{err:?}");

    // Missing quote_amounts is rejected for v3 batch mints.
    let missing_amounts = BatchMintRequest {
        quotes: vec![q1.clone(), q2.clone()],
        quote_amounts: None,
        outputs: premint.blinded_messages(),
        signatures: Some(vec![None, None]),
    };
    let err = mint
        .process_mint_request(MintInput::Batch(missing_amounts))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Transaction(_)), "{err:?}");

    // Build valid batch transcript and witnesses.
    let mut batch = BatchMintRequest {
        quotes: vec![q1.clone(), q2.clone()],
        quote_amounts: Some(vec![Amount::from(8), Amount::from(8)]),
        outputs: premint.blinded_messages(),
        signatures: None,
    };
    let states = vec![
        QuoteInputState {
            lock_key: lock1.public_key(),
            issued: Amount::ZERO,
        },
        QuoteInputState {
            lock_key: lock2.public_key(),
            issued: Amount::ZERO,
        },
    ];
    let tx = batch.transaction(&states).unwrap();
    let sig1 = sign_input_key_path(&tx, 0, &lock1).unwrap().to_string();
    let sig2 = sign_input_key_path(&tx, 1, &lock2).unwrap().to_string();

    // One invalid signature rejects the entire batch atomically (neither quote issued).
    let mut bad_batch = batch.clone();
    bad_batch.signatures = Some(vec![Some(sig1.clone()), Some(sig1.clone())]);
    let err = mint
        .process_mint_request(MintInput::Batch(bad_batch))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::SignatureMissingOrInvalid), "{err:?}");
    assert_eq!(
        mint.localstore
            .get_mint_quote(&q1)
            .await
            .unwrap()
            .unwrap()
            .amount_issued(),
        Amount::new(0, CurrencyUnit::Sat)
    );

    // Valid per-quote witnesses issue both quotes atomically.
    batch.signatures = Some(vec![Some(sig1), Some(sig2)]);
    let response = mint
        .process_mint_request(MintInput::Batch(batch))
        .await
        .unwrap();
    assert_eq!(response.signatures.len(), 1);
    assert_eq!(
        mint.localstore
            .get_mint_quote(&q1)
            .await
            .unwrap()
            .unwrap()
            .amount_issued(),
        Amount::new(8, CurrencyUnit::Sat)
    );
    assert_eq!(
        mint.localstore
            .get_mint_quote(&q2)
            .await
            .unwrap()
            .unwrap()
            .amount_issued(),
        Amount::new(8, CurrencyUnit::Sat)
    );
}

#[tokio::test]
async fn v3_partial_mint_binds_amount_issued() {
    use std::collections::{HashMap, HashSet};

    use bip39::Mnemonic;
    use cdk_common::common::{FeeReserve, QuoteTTL};
    use cdk_common::mint::MintQuote;
    use cdk_common::nut00::KnownMethod;
    use cdk_common::payment::PaymentIdentifier;
    use cdk_common::util::unix_time;
    use cdk_common::{PaymentMethod, QuoteId};
    use cdk_fake_wallet::FakeWallet;
    use cdk_signatory::db_signatory::DbSignatory;
    use cdk_signatory::embedded;

    use crate::mint::{MintBuilder, MintMeltLimits};

    let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let mut mint_builder = MintBuilder::new(db.clone());
    let fake_backend = Arc::new(FakeWallet::new(
        FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 1.0,
        },
        HashMap::default(),
        HashSet::default(),
        2,
        CurrencyUnit::Sat,
    ));
    mint_builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Bolt12),
            MintMeltLimits::new(1, 10_000),
            fake_backend,
        )
        .await
        .unwrap();
    let mnemonic = Mnemonic::generate(12).unwrap();
    mint_builder = mint_builder
        .with_name("test mint".to_string())
        .with_description("test mint".to_string())
        .with_urls(vec!["https://test-mint".to_string()])
        .with_pubkey(SecretKey::generate().public_key());
    let signatory = Arc::new(
        DbSignatory::new(
            db.clone(),
            &mnemonic.to_seed_normalized(""),
            mint_builder.supported_units().clone(),
            HashMap::new(),
        )
        .await
        .unwrap(),
    );
    let mint = mint_builder
        .build_with_signatory(Arc::new(embedded::Service::new(signatory)))
        .await
        .unwrap();
    mint.set_quote_ttl(QuoteTTL::new(10_000, 10_000))
        .await
        .unwrap();
    mint.start().await.unwrap();
    mint.rotate_keyset_by_version(
        CurrencyUnit::Sat,
        (0..32).map(|i| 2u64.pow(i)).collect(),
        0,
        KeySetVersion::Version02,
        None,
    )
    .await
    .unwrap();
    let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
    let lock = SecretKey::generate();
    let id = QuoteId::new();
    let now = unix_time();
    let mut quote = MintQuote::new(
        Some(id.clone()),
        "lno1partialv3test".to_string(),
        CurrencyUnit::Sat,
        Some(Amount::new(16, CurrencyUnit::Sat)),
        now + 3600,
        PaymentIdentifier::CustomId(id.to_string()),
        Some(lock.public_key()),
        Amount::new(0, CurrencyUnit::Sat),
        Amount::new(0, CurrencyUnit::Sat),
        PaymentMethod::Known(KnownMethod::Bolt12),
        now,
        now,
        vec![],
        vec![],
        None,
    );
    quote
        .add_payment(
            Amount::new(16, CurrencyUnit::Sat),
            "partial-pay-1".to_string(),
            None,
        )
        .unwrap();
    {
        let mut tx = mint.localstore.begin_transaction().await.unwrap();
        let mut acquired = tx.add_mint_quote(quote).await.unwrap();
        tx.update_mint_quote(&mut acquired).await.unwrap();
        tx.commit().await.unwrap();
    }

    // First partial mint: 8 sats with amount_issued = 0.
    let (secret1, _) = Secret::generate_v3();
    let premint1 =
        PreMintSecrets::from_secrets(keyset_id, vec![Amount::from(8)], vec![secret1]).unwrap();
    let mut req1 = MintRequest {
        quote: id.clone(),
        outputs: premint1.blinded_messages(),
        signature: None,
    };
    let tx1 = req1
        .transaction(&QuoteInputState {
            lock_key: lock.public_key(),
            issued: Amount::ZERO,
        })
        .unwrap();
    req1.signature = Some(sign_input_key_path(&tx1, 0, &lock).unwrap().to_string());
    mint.process_mint_request(MintInput::Single(req1))
        .await
        .unwrap();

    // Second partial mint signed with stale amount_issued = 0 must be rejected.
    let (secret2, _) = Secret::generate_v3();
    let premint2 =
        PreMintSecrets::from_secrets(keyset_id, vec![Amount::from(8)], vec![secret2]).unwrap();
    let mut req2 = MintRequest {
        quote: id.clone(),
        outputs: premint2.blinded_messages(),
        signature: None,
    };
    let stale_tx = req2
        .transaction(&QuoteInputState {
            lock_key: lock.public_key(),
            issued: Amount::ZERO,
        })
        .unwrap();
    req2.signature = Some(
        sign_input_key_path(&stale_tx, 0, &lock)
            .unwrap()
            .to_string(),
    );
    let err = mint
        .process_mint_request(MintInput::Single(req2.clone()))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::SignatureMissingOrInvalid), "{err:?}");

    // Second partial mint signed with updated amount_issued = 8 succeeds.
    let fresh_tx = req2
        .transaction(&QuoteInputState {
            lock_key: lock.public_key(),
            issued: Amount::from(8),
        })
        .unwrap();
    req2.signature = Some(
        sign_input_key_path(&fresh_tx, 0, &lock)
            .unwrap()
            .to_string(),
    );
    mint.process_mint_request(MintInput::Single(req2))
        .await
        .unwrap();
    assert_eq!(
        mint.localstore
            .get_mint_quote(&id)
            .await
            .unwrap()
            .unwrap()
            .amount_issued(),
        Amount::new(16, CurrencyUnit::Sat)
    );
}

#[tokio::test]
async fn v3_script_path_swap_threshold_after_and_hashlock() {
    use bitcoin::hashes::{sha256, Hash};
    use cdk_common::nuts::nut10::nutroot::{
        merkle_path, merkle_root, script_digest, sign_digest, tweak, tweaked_key, Control, Leaf,
        LeafBytes,
    };
    use cdk_common::util::unix_time;

    let sign_script = |key: &SecretKey, digest: &[u8; 32], leaf: &LeafBytes| {
        sign_digest(key, &script_digest(digest, &leaf.hash()))
    };

    let mint = v3_mint().await;
    let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
    let keys = mint
        .keyset_pubkeys(&keyset_id)
        .unwrap()
        .keysets
        .first()
        .unwrap()
        .keys
        .clone();

    // Helper to issue a single v3 proof locked to `secret_point`.
    let mint_custom_proof = |secret_point: cdk_common::PublicKey| {
        let mint = &mint;
        let keys = &keys;
        async move {
            let lock = SecretKey::generate();
            let quote: MintQuoteBolt11Response<_> = mint
                .get_mint_quote(
                    MintQuoteBolt11Request {
                        amount: Amount::from(8),
                        unit: CurrencyUnit::Sat,
                        description: None,
                        pubkey: Some(lock.public_key()),
                    }
                    .into(),
                )
                .await
                .unwrap()
                .into();
            let id = cdk_common::QuoteId::from_str(&quote.quote).unwrap();
            loop {
                let check: MintQuoteBolt11Response<_> = mint
                    .check_mint_quotes(std::slice::from_ref(&id), None)
                    .await
                    .unwrap()
                    .first()
                    .unwrap()
                    .clone()
                    .into();
                if check.state == cdk_common::MintQuoteState::Paid {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            let secret = Secret::from_str(&secret_point.to_hex()).unwrap();
            let premint =
                PreMintSecrets::from_secrets(keyset_id, vec![Amount::from(8)], vec![secret])
                    .unwrap();
            let mut req = MintRequest {
                quote: id,
                outputs: premint.blinded_messages(),
                signature: None,
            };
            let tx = req
                .transaction(&QuoteInputState {
                    lock_key: lock.public_key(),
                    issued: Amount::ZERO,
                })
                .unwrap();
            req.signature = Some(sign_input_key_path(&tx, 0, &lock).unwrap().to_string());
            let resp = mint
                .process_mint_request(MintInput::Single(req))
                .await
                .unwrap();
            construct_proofs(resp.signatures, premint.rs(), premint.secrets(), keys)
                .unwrap()
                .pop()
                .unwrap()
        }
    };

    let k1 = SecretKey::generate();
    let k2 = SecretKey::generate();
    let preimage = b"nutroot-mint-script-preimage-32b".to_vec();
    let hash = sha256::Hash::hash(&preimage).to_byte_array();
    let now = unix_time();

    let leaf_threshold = Leaf::Threshold {
        n: 2,
        keys: vec![k1.public_key(), k2.public_key()],
    }
    .to_leaf_bytes()
    .unwrap();
    let leaf_after_future = Leaf::After {
        n: 1,
        keys: vec![k1.public_key()],
        time: now + 3600,
    }
    .to_leaf_bytes()
    .unwrap();
    let leaf_after_past = Leaf::After {
        n: 1,
        keys: vec![k1.public_key()],
        time: now.saturating_sub(10),
    }
    .to_leaf_bytes()
    .unwrap();
    let leaf_hashlock = Leaf::Hashlock {
        n: 1,
        keys: vec![k1.public_key()],
        hash,
    }
    .to_leaf_bytes()
    .unwrap();

    let leaves = vec![
        leaf_threshold.clone(),
        leaf_after_future.clone(),
        leaf_after_past.clone(),
        leaf_hashlock.clone(),
    ];
    let root = merkle_root(&leaves).unwrap();
    let fresh_secret_point = || {
        let internal_key = SecretKey::generate().public_key();
        let secret_point = tweaked_key(&internal_key, &tweak(&internal_key, Some(&root))).unwrap();
        (internal_key, secret_point)
    };

    // 1) After leaf with future locktime is rejected against mint clock.
    let (internal_after, secret_after) = fresh_secret_point();
    let proof_future = mint_custom_proof(secret_after).await;
    let (out, _) = fresh_output(&mint, Amount::from(8));
    let mut req = SwapRequest::new(vec![proof_future.clone()], vec![out]);
    let tx = req.transaction().unwrap();
    let digest = tx.input_digest(0).unwrap();
    let path = merkle_path(&leaves, 1).unwrap();
    let sig = sign_script(&k1, &digest, &leaf_after_future);
    req.inputs_mut()[0].witness = Some(Witness::Nutroot(
        NutrootWitness {
            signatures: vec![sig.into()],
            leaf: Some(leaf_after_future.clone()),
            control: Some(Control {
                internal_key: internal_after,
                path,
            }),
            preimage: None,
        }
        .into(),
    ));
    let err = mint.process_swap_request(req).await.unwrap_err();
    assert!(matches!(err, Error::SignatureMissingOrInvalid), "{err:?}");

    // 2) After leaf with past locktime succeeds.
    let (out, _) = fresh_output(&mint, Amount::from(8));
    let mut req = SwapRequest::new(vec![proof_future], vec![out]);
    let tx = req.transaction().unwrap();
    let digest = tx.input_digest(0).unwrap();
    let path = merkle_path(&leaves, 2).unwrap();
    let sig = sign_script(&k1, &digest, &leaf_after_past);
    req.inputs_mut()[0].witness = Some(Witness::Nutroot(
        NutrootWitness {
            signatures: vec![sig.into()],
            leaf: Some(leaf_after_past.clone()),
            control: Some(Control {
                internal_key: internal_after,
                path,
            }),
            preimage: None,
        }
        .into(),
    ));
    mint.process_swap_request(req).await.unwrap();

    // 3) Threshold 2-of-2 script-path spend succeeds.
    let (internal_thresh, secret_thresh) = fresh_secret_point();
    let proof_thresh = mint_custom_proof(secret_thresh).await;
    let (out, _) = fresh_output(&mint, Amount::from(8));
    let mut req = SwapRequest::new(vec![proof_thresh], vec![out]);
    let tx = req.transaction().unwrap();
    let digest = tx.input_digest(0).unwrap();
    let path = merkle_path(&leaves, 0).unwrap();
    let s1 = sign_script(&k1, &digest, &leaf_threshold);
    let s2 = sign_script(&k2, &digest, &leaf_threshold);
    req.inputs_mut()[0].witness = Some(Witness::Nutroot(
        NutrootWitness {
            signatures: vec![s1.into(), s2.into()],
            leaf: Some(leaf_threshold.clone()),
            control: Some(Control {
                internal_key: internal_thresh,
                path,
            }),
            preimage: None,
        }
        .into(),
    ));
    mint.process_swap_request(req).await.unwrap();

    // 4) Hashlock leaf rejects wrong preimage, accepts valid preimage, and
    //    NUT-07 check_state reports both witness and input_digest.
    let (internal_hl, secret_hl) = fresh_secret_point();
    let proof_hl = mint_custom_proof(secret_hl).await;
    let hl_y = proof_hl.y().unwrap();
    let (out, _) = fresh_output(&mint, Amount::from(8));
    let mut req = SwapRequest::new(vec![proof_hl], vec![out]);
    let tx = req.transaction().unwrap();
    let digest = tx.input_digest(0).unwrap();
    let path = merkle_path(&leaves, 3).unwrap();
    let sig = sign_script(&k1, &digest, &leaf_hashlock);
    req.inputs_mut()[0].witness = Some(Witness::Nutroot(
        NutrootWitness {
            signatures: vec![sig.into()],
            leaf: Some(leaf_hashlock.clone()),
            control: Some(Control {
                internal_key: internal_hl,
                path: path.clone(),
            }),
            preimage: Some(b"wrong-preimage".to_vec()),
        }
        .into(),
    ));
    let err = mint.process_swap_request(req.clone()).await.unwrap_err();
    assert!(matches!(err, Error::SignatureMissingOrInvalid), "{err:?}");

    let expected_witness: RawNutrootWitness = NutrootWitness {
        signatures: vec![sig.into()],
        leaf: Some(leaf_hashlock),
        control: Some(Control {
            internal_key: internal_hl,
            path,
        }),
        preimage: Some(preimage),
    }
    .into();
    req.inputs_mut()[0].witness = Some(Witness::Nutroot(expected_witness.clone()));
    mint.process_swap_request(req).await.unwrap();

    let states = mint
        .check_state(&CheckStateRequest { ys: vec![hl_y] })
        .await
        .unwrap()
        .states;
    assert_eq!(states[0].state, State::Spent);
    assert_eq!(states[0].input_digest, Some(digest));
    assert_eq!(states[0].witness, Some(Witness::Nutroot(expected_witness)));
}

#[tokio::test]
async fn dual_version_unit_allows_unlocked_quote_but_rejects_v3_mint() {
    let mint = create_test_mint().await.unwrap();
    // Create a second active keyset on Sat using v3 while keeping the existing
    // pre-v3 Sat keyset active.
    let v3_ks = mint
        .rotate_keyset_by_version(
            CurrencyUnit::Sat,
            (0..32).map(|i| 2u64.pow(i)).collect(),
            0,
            KeySetVersion::Version02,
            None,
        )
        .await
        .unwrap();
    // Re-activate the original pre-v3 keyset in the mint's loaded keysets so
    // both versions are active simultaneously on Sat.
    let mut updated: Vec<_> = mint.keysets.load().iter().cloned().collect();
    for ks in &mut updated {
        if ks.unit == CurrencyUnit::Sat {
            ks.active = true;
        }
    }
    mint.keysets.store(Arc::new(updated));

    // Unlocked quote creation is allowed because an active non-expired pre-v3 keyset exists.
    let quote: MintQuoteBolt11Response<_> = mint
        .get_mint_quote(
            MintQuoteBolt11Request {
                amount: Amount::from(8),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }
            .into(),
        )
        .await
        .unwrap()
        .into();
    let id = cdk_common::QuoteId::from_str(&quote.quote).unwrap();
    loop {
        let check: MintQuoteBolt11Response<_> = mint
            .check_mint_quotes(std::slice::from_ref(&id), None)
            .await
            .unwrap()
            .first()
            .unwrap()
            .clone()
            .into();
        if check.state == cdk_common::MintQuoteState::Paid {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    // Minting that unlocked quote onto v3 outputs must fail with PubkeyRequired (20009).
    let (secret, _) = Secret::generate_v3();
    let premint =
        PreMintSecrets::from_secrets(v3_ks.id, vec![Amount::from(8)], vec![secret]).unwrap();
    let req = MintRequest {
        quote: id,
        outputs: premint.blinded_messages(),
        signature: None,
    };
    let err = mint
        .process_mint_request(MintInput::Single(req))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::PubkeyRequired), "{err:?}");
}

#[tokio::test]
async fn shrincs_v1_script_path_swap_and_witness_size_limit() {
    use cdk_common::nuts::nut10::nutroot::{
        merkle_path, merkle_root, script_digest, shrincs_keygen, tweak, tweaked_key, Control, Leaf,
        SHRINCS_NUT13_SF_STRUCTURE, SHRINCS_SCRIPT_CTX,
    };

    let mint = v3_mint().await;
    let (sk, pk) = shrincs_keygen(&[0x77; 48], SHRINCS_NUT13_SF_STRUCTURE).unwrap();
    let leaf = Leaf::ShrincsThreshold {
        n: 1,
        keys: vec![pk],
    }
    .to_leaf_bytes()
    .unwrap();
    let leaves = [leaf.clone()];
    let root = merkle_root(&leaves).unwrap();
    let internal_key = SecretKey::generate().public_key();
    let secret_point = tweaked_key(&internal_key, &tweak(&internal_key, Some(&root))).unwrap();

    // Mint a proof committed to the v1 SHRINCS leaf.
    let (inputs, keys) = mint_v3_test_proofs(&mint, Amount::from(8)).await.unwrap();
    let keyset_id = inputs[0].keyset_id;
    let premint = PreMintSecrets::from_secrets(
        keyset_id,
        vec![Amount::from(8)],
        vec![Secret::from_point(&secret_point)],
    )
    .unwrap();
    let mut setup_req = SwapRequest::new(inputs, premint.blinded_messages());
    let setup_tx = setup_req.transaction().unwrap();
    sign_v3_inputs(&setup_tx, setup_req.inputs_mut(), &keys).unwrap();
    let setup_resp = mint.process_swap_request(setup_req).await.unwrap();
    let ks_keys = mint
        .keyset_pubkeys(&keyset_id)
        .unwrap()
        .keysets
        .first()
        .unwrap()
        .keys
        .clone();
    let shrincs_proofs = construct_proofs(
        setup_resp.signatures,
        premint.rs(),
        premint.secrets(),
        &ks_keys,
    )
    .unwrap();

    // Spend using a stateless SHRINCS signature (> 4096 chars, <= 120000 chars).
    let (out, _) = fresh_output(&mint, Amount::from(8));
    let mut req = SwapRequest::new(shrincs_proofs, vec![out]);
    let tx = req.transaction().unwrap();
    let digest = tx.input_digest(0).unwrap();
    let sd = script_digest(&digest, &leaf.hash());
    let sig = sk.sign_stateless(&sd, SHRINCS_SCRIPT_CTX, None).unwrap();
    let witness = NutrootWitness {
        signatures: vec![sig.into()],
        leaf: Some(leaf),
        control: Some(Control {
            internal_key,
            path: merkle_path(&leaves, 0).unwrap(),
        }),
        preimage: None,
    };
    let raw: RawNutrootWitness = witness.into();
    assert!(raw.as_str().len() > crate::mint::nutroot::MAX_V3_WITNESS_LEN);
    assert!(raw.as_str().len() <= crate::mint::nutroot::MAX_V3_SHRINCS_WITNESS_LEN);

    // First verify an over-120000-char padded v1 witness is rejected with ProofContentTooLarge.
    let padded_len = crate::mint::nutroot::MAX_V3_SHRINCS_WITNESS_LEN + 1;
    let pad = " ".repeat(padded_len - raw.as_str().len());
    let oversized = RawNutrootWitness::new(format!("{}{pad}", raw.as_str())).unwrap();
    let mut oversized_req = req.clone();
    oversized_req.inputs_mut()[0].witness = Some(Witness::Nutroot(oversized));
    let err = mint.process_swap_request(oversized_req).await.unwrap_err();
    assert!(
        matches!(err, Error::ProofContentTooLarge { .. }),
        "expected ProofContentTooLarge, got {err:?}"
    );

    // Normal stateless SHRINCS witness succeeds on the mint!
    req.inputs_mut()[0].witness = Some(Witness::Nutroot(raw));
    mint.process_swap_request(req).await.unwrap();
}
