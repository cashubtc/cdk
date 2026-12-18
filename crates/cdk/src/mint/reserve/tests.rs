use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bitcoin::secp256k1::{Keypair, Secp256k1, SecretKey};
use bitcoin::{PrivateKey, Txid};
use cdk_common::nutxx::Reserve;
use cdk_common::{KeySetVersion, PaymentMethod};
use cdk_fake_wallet::FakeWallet;
use cdk_sqlite::mint::memory;
use serde_json::json;

use super::*;
use crate::mint::{FirehoseDelegate, FirehoseEnrollment, MintBuilder, MintMeltLimits};
use crate::nuts::{MintQuoteBolt11Request, SwapRequest};
use crate::test_helpers::mint::{issue_v3_test_proofs, sign_v3_inputs};
use crate::types::FeeReserve;

struct Fixture {
    rpc: ReserveBitcoinRpc,
    miner: String,
    primary: ReserveEnrollment,
    dave: ReserveEnrollment,
    frank: ReserveEnrollment,
    hints: Reserve,
}

fn provision() -> Fixture {
    let port = std::env::var("CDK_RESERVE_TEST_RPC_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let rpc = ReserveBitcoinRpc::new(
        "127.0.0.1",
        port,
        "cdktest".into(),
        "cdk-test-only".into(),
        1,
    )
    .unwrap();
    assert_eq!(
        rpc.0.node.get_blockchain_info().unwrap().chain,
        Network::Regtest
    );
    let node = &rpc.0.node;
    let address = |wallet: &str| -> String {
        rpc.0
            .wallet(wallet)
            .unwrap()
            .call("getnewaddress", &[])
            .unwrap()
    };
    for name in ["miner", "bob", "dave", "frank"] {
        let _: serde_json::Value = node.call("createwallet", &[json!(name)]).unwrap();
    }
    let miner = address("miner");
    mine(&rpc.0, &miner, 101);
    let keys = [11, 12, 13].map(|byte| {
        let key = SecretKey::from_slice(&[byte; 32]).unwrap();
        let pair = Keypair::from_secret_key(&Secp256k1::signing_only(), &key);
        (
            PrivateKey::new(key, Network::Regtest).to_wif(),
            pair.x_only_public_key().0.to_string(),
        )
    });
    let [(bob_wif, bob), (dave_wif, dave), (frank_wif, frank)] = keys;
    let descriptor = |bob: &str, dave: &str, frank: &str| {
        format!("tr({bob},{{and_v(v:older(8),pk({dave})),and_v(v:older(12),pk({frank}))}})")
    };
    let public = node
        .get_descriptor_info(&descriptor(&bob, &dave, &frank))
        .unwrap()
        .descriptor;
    for (wallet, private) in [
        ("bob", descriptor(&bob_wif, &dave, &frank)),
        ("dave", descriptor(&bob, &dave_wif, &frank)),
        ("frank", descriptor(&bob, &dave, &frank_wif)),
    ] {
        let checksum = node
            .get_descriptor_info(&private)
            .unwrap()
            .checksum
            .unwrap();
        let result: Vec<serde_json::Value> = rpc
            .0
            .wallet(wallet)
            .unwrap()
            .call(
                "importdescriptors",
                &[json!([{"desc":format!("{private}#{checksum}"),"timestamp":"now"}])],
            )
            .unwrap();
        assert_eq!(result[0]["success"], true, "{result:?}");
    }
    let reserve_address: Vec<String> = node.call("deriveaddresses", &[json!(public)]).unwrap();
    let funder = rpc.0.wallet("miner").unwrap();
    let txid: Txid = funder
        .call("sendtoaddress", &[json!(reserve_address[0]), json!(0.01)])
        .unwrap();
    let [block] = mine(&rpc.0, &miner, 1).try_into().unwrap();
    let tx = node.get_raw_transaction(&txid, Some(&block)).unwrap();
    let script = reserve_address[0]
        .parse::<Address<_>>()
        .unwrap()
        .require_network(Network::Regtest)
        .unwrap()
        .script_pubkey();
    let index = tx
        .output
        .iter()
        .position(|output| output.script_pubkey == script)
        .unwrap();
    let issuer = "https://bob.example".parse().unwrap();
    let primary = ReserveEnrollment {
        issuer,
        network: Network::Regtest,
        funding: OutPoint::new(txid, index as u32),
        internal_key: bob.parse().unwrap(),
        wallet: "bob".into(),
        role: ReserveRole::Primary,
        delegates: vec![
            Delegate {
                mint_url: "https://dave.example".parse().unwrap(),
                pubkey: dave,
                delay: 8,
            },
            Delegate {
                mint_url: "https://frank.example".parse().unwrap(),
                pubkey: frank,
                delay: 12,
            },
        ],
    };
    let dave = ReserveEnrollment {
        wallet: "dave".into(),
        role: ReserveRole::Delegate {
            mint_url: primary.delegates[0].mint_url.clone(),
            destination: address("dave"),
        },
        ..primary.clone()
    };
    let frank = ReserveEnrollment {
        wallet: "frank".into(),
        role: ReserveRole::Delegate {
            mint_url: primary.delegates[1].mint_url.clone(),
            destination: address("frank"),
        },
        ..primary.clone()
    };
    let hints = Reserve {
        method: "onchain".into(),
        descriptor: Some(public),
        address: Some(reserve_address[0].clone()),
    };
    assert_eq!(primary.address().unwrap().script_pubkey(), script);
    Fixture {
        rpc,
        miner,
        primary,
        dave,
        frank,
        hints,
    }
}

fn mine(core: &Core, miner: &str, blocks: u64) -> Vec<BlockHash> {
    // Each block stays inside the same short RPC timeout as normal chain reads.
    (0..blocks)
        .flat_map(|_| {
            core.node
                .call::<Vec<BlockHash>>("generatetoaddress", &[json!(1), json!(miner)])
                .unwrap()
        })
        .collect()
}

async fn mint(
    db: Arc<cdk_sqlite::mint::MintSqliteDatabase>,
    rpc: &ReserveBitcoinRpc,
    seed: u8,
) -> Arc<Mint> {
    let mut builder = MintBuilder::new(db.clone())
        .with_keyset_version(Some(KeySetVersion::Version02))
        .with_delegation_reserves(Some(rpc.clone()));
    builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::BOLT11,
            MintMeltLimits::new(1, 10000),
            Arc::new(FakeWallet::new(
                FeeReserve {
                    min_fee_reserve: 1.into(),
                    percent_fee_reserve: 0.0,
                },
                HashMap::new(),
                HashSet::new(),
                1,
                CurrencyUnit::Sat,
            )),
        )
        .await
        .unwrap();
    builder.build_with_seed(db, &[seed; 32]).await.unwrap()
}

async fn paid_change_waits_for_primary_control(bob: &Arc<Mint>, core: &Core) {
    use cdk_common::{Amount, MeltQuoteBolt11Request, MeltQuoteState, MeltRequest, PreMintSecrets};
    use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription};

    use crate::mint::melt::melt_saga::{MeltSaga, PaymentOutcome};

    let (inputs, keys) = crate::test_helpers::mint::mint_v3_test_proofs(bob, 8.into())
        .await
        .unwrap();
    let invoice = create_fake_invoice(
        4000,
        serde_json::to_string(&FakeInvoiceDescription {
            pay_invoice_state: MeltQuoteState::Paid,
            check_payment_state: MeltQuoteState::Paid,
            pay_err: false,
            check_err: false,
        })
        .unwrap(),
    );
    let created = bob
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
    let quote = bob
        .check_melt_quote(&id, Some(&PaymentMethod::BOLT11))
        .await
        .unwrap();
    let blanks = PreMintSecrets::from_seed_blank(inputs[0].keyset_id, 0, &[18; 64], 4.into())
        .unwrap()
        .blinded_messages();
    let mut request = MeltRequest::new(id.clone(), inputs, Some(blanks.clone()));
    let transaction = request
        .transaction(quote.amount().checked_add(quote.fee_reserve()).unwrap())
        .unwrap();
    sign_v3_inputs(&transaction, request.inputs_mut(), &keys).unwrap();
    let store = bob.localstore();
    let setup = MeltSaga::new(bob.clone(), store.clone(), bob.pubsub_manager())
        .setup_melt(
            &request,
            bob.verify_inputs(request.inputs()).await.unwrap(),
            PaymentMethod::BOLT11,
        )
        .await
        .unwrap();
    let (saga, decision) = setup.attempt_internal_settlement(&request).await.unwrap();
    let PaymentOutcome::Confirmed(paid) = saga.make_payment(decision).await.unwrap() else {
        panic!("Expected a settled payment");
    };
    let _: serde_json::Value = core.node.call("unloadwallet", &[json!("bob")]).unwrap();
    assert!(matches!(
        paid.finalize().await,
        Err(Error::DelegationInactive)
    ));
    assert_eq!(
        store.get_melt_quote(&id).await.unwrap().unwrap().state,
        MeltQuoteState::Paid
    );
    let restore = cdk_common::RestoreRequest { outputs: blanks };
    assert!(bob
        .restore(restore.clone())
        .await
        .unwrap()
        .signatures
        .is_empty());
    let _: serde_json::Value = core.node.call("loadwallet", &[json!("bob")]).unwrap();
    let mut tx = store.begin_transaction().await.unwrap();
    tx.force_unlock_melt_quote(&id).await.unwrap();
    tx.commit().await.unwrap();
    bob.recover_from_incomplete_melt_sagas().await.unwrap();
    let change = bob.restore(restore).await.unwrap();
    assert_eq!(
        Amount::try_sum(change.signatures.iter().map(|sig| sig.amount)).unwrap(),
        Amount::from(3) // Eight sats in, four paid and one in FakeWallet fees.
    );
}

async fn sync(mint: &Mint, enrollment: &ReserveEnrollment, core: &Core) {
    mint.sync_reserve(&enrollment.key(), core, CancellationToken::new())
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires a fresh Bitcoin Core regtest node on CDK_RESERVE_TEST_RPC_PORT"]
async fn reserve_renews_fences_and_tracks_a_confirmed_claim() {
    let Fixture {
        rpc,
        miner,
        primary,
        dave,
        frank,
        hints,
    } = tokio::task::spawn_blocking(provision).await.unwrap();
    let core = &rpc.0;
    let bob_store = Arc::new(memory::empty().await.unwrap());
    let bob = mint(bob_store.clone(), &rpc, 31).await;
    let dave_mint = mint(Arc::new(memory::empty().await.unwrap()), &rpc, 32).await;
    let frank_mint = mint(Arc::new(memory::empty().await.unwrap()), &rpc, 33).await;

    bob.enroll_firehose(FirehoseEnrollment {
        mint_url: primary.issuer.clone(),
        reserve: hints.clone(),
        delegates: primary
            .delegates
            .iter()
            .map(|delegate| FirehoseDelegate {
                delegate: delegate.clone(),
                feed_key: cdk_common::SecretKey::generate().public_key(),
            })
            .collect(),
    })
    .await
    .unwrap();
    assert!(matches!(
        bob.check_reserve_authority(&CurrencyUnit::Sat).await,
        Err(Error::DelegationInactive)
    ));
    let mut mismatched = primary.clone();
    mismatched.internal_key = bob.firehose_enrollment().await.unwrap().unwrap().delegates[0]
        .feed_key
        .x_only_public_key();
    assert!(
        matches!(bob.enroll_reserve(mismatched).await, Err(Error::Custom(message)) if message == "Feed and reserve keys must be distinct")
    );
    bob.enroll_reserve(primary.clone()).await.unwrap();
    let _: serde_json::Value = core.node.call("unloadwallet", &[json!("bob")]).unwrap();
    assert!(matches!(
        bob.check_reserve_authority(&CurrencyUnit::Sat).await,
        Err(Error::DelegationInactive)
    ));
    let _: serde_json::Value = core.node.call("loadwallet", &[json!("bob")]).unwrap();
    for (mint, enrollment) in [(&dave_mint, &dave), (&frank_mint, &frank)] {
        let ReserveRole::Delegate { mint_url, .. } = &enrollment.role else {
            unreachable!()
        };
        let nominee = nominee(&enrollment.delegates, mint_url).unwrap().1;
        let source = json!({
            "delegate_url":mint_url, "reserve_key":nominee.pubkey, "delay":nominee.delay,
            "nominees":enrollment.delegates, "reserve":hints, "feed_secret":cdk_common::SecretKey::generate(),
            "leaves":["0001","0002","0003"],
            "firehose":{"http":"https://bob.example/v1/firehose/batch","sse":"https://bob.example/v1/firehose/sse"},
        });
        let keysets = bob.pubkeys().keysets;
        mint.localstore
            .enroll_source(&enrollment.issuer, &source.to_string(), None, &keysets)
            .await
            .unwrap();
        mint.localstore
            .apply_mirror_events(&enrollment.issuer, &source.to_string(), &[], true)
            .await
            .unwrap();
        mint.enroll_reserve(enrollment.clone()).await.unwrap();
        sync(mint, enrollment, core).await;
        assert!(mint.reserve_claim(&primary.issuer).await.unwrap().is_none());
    }
    bob.check_reserve_authority(&CurrencyUnit::Sat)
        .await
        .unwrap();
    paid_change_waits_for_primary_control(&bob, core).await;
    let (proofs, keys, issued_quote, issued_response) =
        issue_v3_test_proofs(&bob, 12.into()).await.unwrap();
    let (unspent, spent): (cdk_common::Proofs, cdk_common::Proofs) = proofs
        .into_iter()
        .partition(|proof| proof.amount == 4.into());
    let (secret, _) = cdk_common::secret::Secret::generate_v3();
    let bob_id = bob.get_active_keysets()[&CurrencyUnit::Sat];
    let change =
        cdk_common::PreMintSecrets::from_secrets(bob_id, vec![8.into()], vec![secret]).unwrap();
    let mut bob_swap = SwapRequest::new(spent.clone(), change.blinded_messages());
    sign_v3_inputs(
        &bob_swap.transaction().unwrap(),
        bob_swap.inputs_mut(),
        &keys,
    )
    .unwrap();
    bob.process_swap_request(bob_swap).await.unwrap();

    // The primary committed a state transition after Dave's last durable cursor.
    assert_eq!(
        dave_mint
            .localstore
            .mirror_cursor(&primary.issuer)
            .await
            .unwrap()
            .seq,
        -1
    );
    let tail = bob
        .firehose_batch(
            &primary.issuer,
            cdk_common::nutxx::BatchRequest {
                ranges: vec![cdk_common::nutxx::SequenceRange { from: 0, to: None }],
                indexes: Vec::new(),
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tail.events.last().unwrap().state, cdk_common::State::Spent);
    assert!(tail.latest > -1);

    let tail_outputs = cdk_common::PreMintSecrets::from_secrets(
        dave_mint.get_active_keysets()[&CurrencyUnit::Sat],
        vec![8.into()],
        vec![cdk_common::secret::Secret::generate_v3().0],
    )
    .unwrap();
    let mut unread_spend = SwapRequest::new(spent, tail_outputs.blinded_messages());
    sign_v3_inputs(
        &unread_spend.transaction().unwrap(),
        unread_spend.inputs_mut(),
        &keys,
    )
    .unwrap();
    let status = bob.delegation_status().await.unwrap().primary.unwrap();
    assert!(status.reserve_admission_open);
    assert_eq!(status.latest, tail.latest);
    assert_eq!(status.reserve.unwrap().outpoint, primary.funding);
    let status = dave_mint.delegation_status().await.unwrap();
    assert!(status.primary.is_none());
    let [delegate] = status.delegates.as_slice() else {
        panic!("expected one delegate enrollment");
    };
    assert_eq!(delegate.issuer, primary.issuer);
    assert_eq!(delegate.mirror.seq, -1);
    assert!(delegate.mirror.bootstrapped);
    assert_eq!(delegate.blocked_by, RecoveryBlock::ClaimUnconfirmed);
    assert!(delegate.claim.is_none());

    dave_mint.start().await.unwrap();
    let (secret, _) = cdk_common::secret::Secret::generate_v3();
    let output_id = dave_mint.get_active_keysets()[&CurrencyUnit::Sat];
    let outputs =
        cdk_common::PreMintSecrets::from_secrets(output_id, vec![4.into()], vec![secret]).unwrap();
    let mut foreign = SwapRequest::new(unspent, outputs.blinded_messages());
    sign_v3_inputs(&foreign.transaction().unwrap(), foreign.inputs_mut(), &keys).unwrap();
    assert!(matches!(
        dave_mint.process_swap_request(foreign.clone()).await,
        Err(Error::DelegationInactive)
    ));
    dave_mint.stop().await.unwrap();

    let (record, stored) = bob.load_reserve(PRIMARY).await.unwrap().unwrap();
    let initial = record.current().unwrap().clone();
    let signed = core
        .signed_spend(&dave, &Policy::new(&dave).unwrap(), &initial)
        .unwrap();
    assert!(core.node.send_raw_transaction(&signed).is_err());

    // Persist a renewal, send it, and restart without recording the response.
    mine(core, &miner, 3);
    let (record, pending) = reconcile(core, record, CancellationToken::new()).unwrap();
    let pending = pending.unwrap();
    assert!(bob
        .replace_reserve(PRIMARY, &stored, &record)
        .await
        .unwrap());
    core.node.send_raw_transaction(&pending).unwrap();
    let bob = mint(bob_store.clone(), &rpc, 31).await;
    sync(&bob, &primary, core).await;
    assert_eq!(
        core.node.get_raw_mempool().unwrap(),
        vec![pending.compute_txid()]
    );
    mine(core, &miner, 1);
    sync(&bob, &primary, core).await;
    sync(&dave_mint, &dave, core).await;
    sync(&frank_mint, &frank, core).await;
    let renewed = bob.load_reserve(PRIMARY).await.unwrap().unwrap().0;
    assert_eq!(
        renewed.current().unwrap().outpoint.txid,
        pending.compute_txid()
    );
    bob.check_reserve_authority(&CurrencyUnit::Sat)
        .await
        .unwrap();

    // Leave Bob's HTTP acceptance path up while its renewal worker is stopped.
    let (pending, _) = crate::test_helpers::mint::mint_v3_test_proofs(&bob, 2.into())
        .await
        .unwrap();
    let swap_outputs = cdk_common::PreMintSecrets::from_secrets(
        bob_id,
        vec![2.into()],
        vec![cdk_common::secret::Secret::generate_v3().0],
    )
    .unwrap()
    .blinded_messages();
    let signed =
        crate::mint::swap::swap_saga::SwapSaga::new(&bob, bob.localstore(), bob.pubsub_manager())
            .setup_swap(
                &pending,
                &swap_outputs,
                None,
                bob.verify_inputs(&pending).await.unwrap(),
            )
            .await
            .unwrap()
            .sign_outputs()
            .await
            .unwrap();
    mine(core, &miner, 6);
    bob.check_reserve_authority(&CurrencyUnit::Sat)
        .await
        .unwrap();
    mine(core, &miner, 1);
    assert!(matches!(
        bob.check_reserve_authority(&CurrencyUnit::Sat).await,
        Err(Error::DelegationInactive)
    ));
    assert!(matches!(
        signed.finalize().await,
        Err(Error::DelegationInactive)
    ));
    assert!(bob
        .restore(cdk_common::RestoreRequest {
            outputs: swap_outputs
        })
        .await
        .unwrap()
        .signatures
        .is_empty());
    let tail = bob
        .firehose_batch(
            &primary.issuer,
            cdk_common::nutxx::BatchRequest {
                ranges: vec![cdk_common::nutxx::SequenceRange { from: 0, to: None }],
                indexes: vec![],
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        tail.events.last().unwrap().state,
        cdk_common::State::Unspent
    );
    let quote = MintQuoteBolt11Request {
        amount: 4.into(),
        unit: CurrencyUnit::Sat,
        description: None,
        pubkey: Some(cdk_common::SecretKey::generate().public_key()),
    };
    assert!(matches!(
        bob.get_mint_quote(quote.into()).await,
        Err(Error::DelegationInactive)
    ));
    let competing = core
        .signed_spend(
            &frank,
            &Policy::new(&frank).unwrap(),
            renewed.current().unwrap(),
        )
        .unwrap();
    // Issuance is fenced, while the exact committed outputs and quote remain readable.
    assert_eq!(
        bob.restore(cdk_common::RestoreRequest {
            outputs: issued_response.outputs.clone()
        })
        .await
        .unwrap(),
        issued_response
    );
    let quote: cdk_common::MintQuoteBolt11Response<_> = bob
        .check_mint_quotes(&[issued_quote], None)
        .await
        .unwrap()
        .remove(0)
        .into();
    assert_eq!(quote.amount_issued, 12.into());

    bob.stop().await.unwrap();
    let _: serde_json::Value = core.node.call("unloadwallet", &[json!("bob")]).unwrap();
    assert!(core.node.send_raw_transaction(&competing).is_err());
    let reserve_address = primary.address().unwrap();
    let unrelated: Txid = core
        .wallet("miner")
        .unwrap()
        .call(
            "sendtoaddress",
            &[json!(reserve_address.to_string()), json!(0.01)],
        )
        .unwrap();
    sync(&dave_mint, &dave, core).await;
    sync(&frank_mint, &frank, core).await;
    let [claim_block] = mine(core, &miner, 1).try_into().unwrap();
    sync(&dave_mint, &dave, core).await;
    sync(&frank_mint, &frank, core).await;
    sync(&bob, &primary, core).await;
    let claim = dave_mint
        .reserve_claim(&primary.issuer)
        .await
        .unwrap()
        .unwrap();
    assert!(claim.confirmed);
    let primary_status = bob.delegation_status().await.unwrap().primary.unwrap();
    assert!(!primary_status.reserve_admission_open);
    assert!(primary_status.reserve.unwrap().fenced);
    let status = dave_mint
        .delegation_status()
        .await
        .unwrap()
        .delegates
        .remove(0);
    assert_eq!(status.blocked_by, RecoveryBlock::FinalStateUnverified);
    assert_eq!(status.claim.as_ref(), Some(&claim));
    assert_eq!(
        status.reserve.unwrap().outpoint,
        renewed.current().unwrap().outpoint
    );
    println!("funding {} height {}", primary.funding, initial.height);
    println!(
        "renewal {} height {}",
        renewed.current().unwrap().outpoint,
        renewed.current().unwrap().height
    );
    println!(
        "claim {} height {}",
        claim.outpoint,
        core.node
            .get_block_header_info(&claim_block)
            .unwrap()
            .height
    );

    let received = core
        .node
        .get_tx_out(&claim.outpoint.txid, claim.outpoint.vout, Some(false))
        .unwrap()
        .unwrap();
    assert_eq!(received.value.to_sat(), claim.amount_sat);
    dave_mint.start().await.unwrap();
    assert!(matches!(
        dave_mint.process_swap_request(foreign.clone()).await,
        Err(Error::DelegationInactive)
    ));
    assert!(matches!(
        dave_mint.process_swap_request(unread_spend.clone()).await,
        Err(Error::DelegationInactive)
    ));
    assert!(claim.amount_sat < renewed.current().unwrap().value.to_sat());
    assert!(frank_mint
        .reserve_claim(&primary.issuer)
        .await
        .unwrap()
        .is_none());

    // Apply the primary's committed tail. Even a matching cursor and confirmed
    // claim leave unseen proofs unavailable without final-state evidence.
    let source = dave_mint
        .localstore
        .delegation_source(&primary.issuer)
        .await
        .unwrap()
        .unwrap();
    dave_mint
        .localstore
        .apply_mirror_events(&primary.issuer, &source, &tail.events, true)
        .await
        .unwrap();
    assert_eq!(
        dave_mint
            .localstore
            .mirror_cursor(&primary.issuer)
            .await
            .unwrap()
            .seq,
        tail.latest
    );
    assert!(matches!(
        dave_mint.process_swap_request(unread_spend.clone()).await,
        Err(Error::TokenAlreadySpent)
    ));
    assert!(matches!(
        dave_mint.process_swap_request(foreign.clone()).await,
        Err(Error::DelegationInactive)
    ));

    // Only the Rust fixture supplies the final boundary.
    dave_mint
        .test_recovery_authority
        .write()
        .await
        .insert(primary.issuer.clone(), (primary.funding.to_string(), 4_000));
    assert!(matches!(
        dave_mint.process_swap_request(unread_spend).await,
        Err(Error::TokenAlreadySpent)
    ));
    let issued = dave_mint
        .process_swap_request(foreign.clone())
        .await
        .unwrap();
    assert_eq!(issued.signatures[0].keyset_id, output_id);
    assert_eq!(issued.signatures[0].amount, 4.into());
    let old_input = &foreign.inputs()[0];
    let state_request = cdk_common::nutxx::DelegationCheckStateRequest {
        id: old_input.keyset_id,
        ys: vec![old_input.y().unwrap()],
    };
    let unseen = cdk_common::nutxx::DelegationCheckStateRequest {
        id: old_input.keyset_id,
        ys: vec![cdk_common::ProofId::from(
            cdk_common::nut01::BlsG1PublicKey::hash_to_curve(b"unseen"),
        )],
    };
    assert_eq!(
        dave_mint
            .check_delegated_state(state_request.clone())
            .await
            .unwrap()
            .states[0]
            .state,
        cdk_common::State::Spent
    );
    // Check stale confirmation at read time, then re-confirm the same spend.
    core.node.invalidate_block(&claim_block).unwrap();
    let status = dave_mint
        .delegation_status()
        .await
        .unwrap()
        .delegates
        .remove(0);
    assert_eq!(status.blocked_by, RecoveryBlock::ClaimUnconfirmed);
    assert!(!status.claim.unwrap().confirmed);
    assert!(
        !dave_mint
            .reserve_claim(&primary.issuer)
            .await
            .unwrap()
            .unwrap()
            .confirmed
    );
    assert!(matches!(
        dave_mint.check_delegated_state(unseen.clone()).await,
        Err(Error::DelegationInactive)
    ));
    assert_eq!(
        dave_mint
            .check_delegated_state(state_request.clone())
            .await
            .unwrap()
            .states[0]
            .state,
        cdk_common::State::Spent
    );
    sync(&dave_mint, &dave, core).await;
    let alternate: String = core
        .wallet("miner")
        .unwrap()
        .call("getnewaddress", &[])
        .unwrap();
    mine(core, &alternate, 1);
    sync(&dave_mint, &dave, core).await;
    assert_eq!(
        dave_mint.reserve_claim(&primary.issuer).await.unwrap(),
        Some(claim)
    );
    assert_eq!(
        dave_mint
            .check_delegated_state(unseen)
            .await
            .unwrap()
            .states[0]
            .state,
        cdk_common::State::Unspent
    );
    assert_eq!(
        dave_mint
            .check_delegated_state(state_request)
            .await
            .unwrap()
            .states[0]
            .state,
        cdk_common::State::Spent
    );
    let mut tx = dave_mint.localstore.begin_transaction().await.unwrap();
    let id = uuid::Uuid::now_v7();
    let input = cdk_common::database::mint::RedemptionInput {
        keyset_id: old_input.keyset_id,
        proof_hash: "ff".repeat(32),
        amount_msat: 1,
        input_fee_ppk: 0,
    };
    assert!(matches!(
        tx.reserve_redemption(
            &id,
            &primary.issuer,
            &primary.funding.to_string(),
            4_000,
            &[input]
        )
        .await,
        Err(Error::DelegationReserveExhausted)
    ));
    tx.rollback().await.unwrap();
    dave_mint.stop().await.unwrap();

    mine(core, &miner, 4);
    sync(&frank_mint, &frank, core).await;
    assert!(core.node.send_raw_transaction(&competing).is_err());
    assert!(frank_mint
        .reserve_claim(&primary.issuer)
        .await
        .unwrap()
        .is_none());
    let deposit = core
        .node
        .get_tx_out(&unrelated, 0, Some(false))
        .unwrap()
        .is_some()
        || core
            .node
            .get_tx_out(&unrelated, 1, Some(false))
            .unwrap()
            .is_some();
    assert!(deposit);

    let bob = mint(bob_store, &rpc, 31).await;
    assert!(matches!(
        bob.check_reserve_authority(&CurrencyUnit::Sat).await,
        Err(Error::DelegationInactive)
    ));
}
