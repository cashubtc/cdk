use std::collections::BTreeMap;
use std::str::FromStr;

use bark::ark::vtxo::{Bare, Full, Vtxo};
use bark::ark::ProtocolEncoding;
use bark::custody::CustodySessionContext;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
use bitcoin::{
    absolute, transaction, Amount as BtcAmount, Network, OutPoint, ScriptBuf, Transaction, Txid,
};
use cashu::MintUrl;
use cdk_common::federation::{
    FederationAllocatedAddressRef, FederationConfig, FederationDkgCeremonyId,
    FederationFrostApplicationConfig, FederationFrostApplicationId, FederationFrostDkgContext,
    FederationFrostRootPublicConfig, FederationFrostRootRecord, FederationFrostWalletConfig,
    FederationOnchainConfirmationPolicy, FederationOperationId, MemberConfigPublic, MemberId,
    ThresholdParams,
};
use cdk_common::{Amount, SecretKey as CdkSecretKey};
use cdk_federation_bark::{
    federation_bark_frost_applications, FederationBarkActionId, FederationBarkActionPlan,
    FederationBarkArtifact, FederationBarkArtifactKind, FederationBarkCustodyProtocol,
    FederationBarkDigest, FederationBarkExternalId, FederationBarkFrostApplicationConfig,
    FederationBarkFrostAuthorization, FederationBarkOperation, FederationBarkPolicyConfig,
    FederationBarkReceiveAntiDosPolicy, FederationBarkRecoveryApplicationConfig,
    FederationBarkRecoverySetupConfig, FederationBarkSemanticPhase, FederationBarkVtxoId,
    FederationBarkVtxoInput, FederationBarkVtxoLocator, FEDERATION_BARK_AUTHORIZATION_VERSION,
    FEDERATION_BARK_OPERATION_VERSION,
};
use cdk_frost::bark::{BarkKeyLocator, FrostBark};
use cdk_frost::rand_core::SeedableRng;
use cdk_frost::{advance_dkg, finish_dkg, start_dkg, SecretEncryptionKey};
use rand_chacha::ChaCha20Rng;

use super::*;

fn test_adapter_and_config(server_pubkey: PublicKey) -> (FederationConfig, FrostBark) {
    let members = (1..=3)
        .map(|id| {
            let member_id = MemberId::new(id).expect("member");
            let secret = CdkSecretKey::from_slice(&[id as u8; 32]).expect("identity");
            (
                member_id,
                MemberConfigPublic {
                    member_id,
                    public_mint_url: MintUrl::from_str(&format!("https://mint{id}.example.com"))
                        .expect("mint url"),
                    federation_api_url: MintUrl::from_str(&format!("https://fed{id}.example.com"))
                        .expect("fed url"),
                    identity_public_key: secret.public_key(),
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut config = FederationConfig::new(
        cdk_common::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        ThresholdParams::new(3, 2, 2).expect("threshold"),
        members,
        Vec::new(),
    )
    .expect("config");

    let context =
        FederationFrostDkgContext::new(&config, FederationDkgCeremonyId::from_bytes([41; 32]), 1)
            .expect("dkg context");
    let frost_context = context.to_frost_context().expect("frost context");
    let mut rng = ChaCha20Rng::from_seed([42; 32]);
    let mut r1_sec = BTreeMap::new();
    let mut r1_pkg = BTreeMap::new();
    for id in 1..=3 {
        let fm = cdk_frost::MemberId::new(id).expect("fm");
        let (s, p) = start_dkg(frost_context.clone(), fm, &mut rng).expect("r1");
        r1_sec.insert(id, s);
        r1_pkg.insert(id, p);
    }
    let mut r2_sec = BTreeMap::new();
    let mut r2_pkg = BTreeMap::new();
    for id in 1..=3 {
        let received = r1_pkg
            .iter()
            .filter(|(peer, _)| **peer != id)
            .map(|(_, pkg)| pkg.clone());
        let (s, out) = advance_dkg(r1_sec.remove(&id).expect("r1s"), received).expect("r2");
        r2_sec.insert(id, s);
        r2_pkg.insert(id, out);
    }
    let fm1 = cdk_frost::MemberId::new(1).expect("fm1");
    let root = finish_dkg(
        r2_sec.remove(&1).expect("r2s"),
        r1_pkg
            .iter()
            .filter(|(peer, _)| **peer != 1)
            .map(|(_, pkg)| pkg.clone()),
        r2_pkg
            .iter()
            .filter(|(peer, _)| **peer != 1)
            .map(|(_, out)| out.get(&fm1).expect("r2c").clone()),
    )
    .expect("finish dkg");
    let enc = SecretEncryptionKey::new([91; 32]).expect("enc");
    let sealed = root.seal(&enc, &mut rng).expect("sealed");
    let record = FederationFrostRootRecord {
        context,
        member_id: MemberId::new(1).expect("m1"),
        public_package: root.public().encode(),
        encrypted_root_share: sealed.to_bytes(),
    };
    let root_pub =
        FederationFrostRootPublicConfig::from_dkg_record(&config, &record).expect("root pub");
    let onchain = FederationFrostApplicationConfig::new_cdk_onchain(
        &config,
        &root_pub,
        1,
        Network::Regtest,
        FederationOnchainConfirmationPolicy::new(2).expect("confirmations"),
        1,
    )
    .expect("onchain");
    let policy = FederationBarkPolicyConfig::new(
        0,
        0,
        10,
        5_000,
        18,
        18,
        144,
        18,
        30,
        FederationBarkReceiveAntiDosPolicy::NoProof,
    )
    .expect("policy");
    let bark_app = FederationBarkFrostApplicationConfig::new(
        &config,
        &root_pub,
        1,
        Network::Regtest,
        server_pubkey,
        policy,
    )
    .expect("bark app");
    let recovery_app = FederationBarkRecoveryApplicationConfig::new(
        &config,
        &root_pub,
        FederationBarkRecoverySetupConfig {
            application_key_epoch: 1,
            network: Network::Regtest,
            minimum_confirmations: 2,
            fee_policy_version: 1,
        },
    )
    .expect("rec app");
    let apps =
        federation_bark_frost_applications(&config, &root_pub, bark_app.clone(), recovery_app)
            .expect("apps");
    config.frost_wallet = Some(
        FederationFrostWalletConfig::new(&config, root_pub.clone(), Some(onchain), apps)
            .expect("fw"),
    );
    let adapter = FrostBark::new(
        bark_app
            .derived_public_package(&config, &root_pub)
            .expect("derived"),
    )
    .expect("adapter");
    (config, adapter)
}

fn test_vtxo(
    user_pubkey: PublicKey,
    server_pubkey: PublicKey,
    amount_sat: u64,
    seed: u8,
) -> Vtxo<Full> {
    let point = OutPoint::new(Txid::from_slice(&[seed; 32]).expect("txid"), 0);
    let bare = Vtxo::<Bare>::new(
        point,
        VtxoPolicy::new_pubkey(user_pubkey),
        BtcAmount::from_sat(amount_sat),
        1_000,
        server_pubkey,
        12,
        point,
    );
    Vtxo::<Full>::deserialize(&bare.serialize()).expect("vtxo")
}

fn build_exit_plan(
    vtxos: &[Vtxo<Full>],
    locators: &[FederationBarkVtxoLocator],
    destination_script: ScriptBuf,
) -> (FederationBarkActionPlan, FederationBarkDigest) {
    let m1 = MemberId::new(1).expect("m1");
    let m2 = MemberId::new(2).expect("m2");
    let action_id = FederationBarkActionId::from_bytes([0x55; 32]).expect("action");
    let pred_id = FederationOperationId::from_bytes([0x66; 32]);
    let mut inputs = vtxos
        .iter()
        .zip(locators)
        .map(|(vtxo, locator)| FederationBarkVtxoInput {
            vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes()).expect("id"),
            locator: *locator,
            amount: Amount::from(vtxo.amount().to_sat()),
        })
        .collect::<Vec<_>>();
    inputs.sort();
    let total_input: u64 = vtxos.iter().map(|v| v.amount().to_sat()).sum();
    let fee_bound = 2_000u64;
    let minimum_recovered = total_input - fee_bound;
    let external_id =
        FederationBarkExternalId::derive_emergency_exit(action_id, pred_id, 1).expect("ext");
    let mut plan = FederationBarkActionPlan {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id,
        actor: m1,
        predecessor_operation_id: pred_id,
        inputs,
        artifacts: Vec::new(),
        external_id,
        signer_set: vec![m1, m2],
        attempt: 1,
        expires_at: 1_000,
        payload: cdk_federation_bark::FederationBarkActionPlanPayload::EmergencyExit {
            minimum_recovered: Amount::from(minimum_recovered),
            fee_bound: Amount::from(fee_bound),
        },
    };
    let vtxo_artifacts = vtxos
        .iter()
        .map(|v| {
            let bytes = v.serialize();
            FederationBarkArtifact {
                kind: FederationBarkArtifactKind::Vtxo,
                hash: FederationBarkDigest::from_bytes(
                    bitcoin::hashes::sha256::Hash::hash(&bytes).to_byte_array(),
                )
                .expect("hash"),
                bytes,
            }
        })
        .collect::<Vec<_>>();
    let dummy_tx_bytes = bitcoin::consensus::serialize(&Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: Vec::new(),
        output: Vec::new(),
    });
    let destination = FederationAllocatedAddressRef {
        application_id: FederationFrostApplicationId::from_bytes([0xaa; 32]).expect("app id"),
        application_key_epoch: 1,
        quote: cdk_federation_bark::federation_bark_exit_allocation_quote(action_id),
        keychain: cdk_common::federation::FederationAddressKeychain::External,
        derivation_index: 0,
    };
    plan.bind_emergency_exit_artifacts(
        destination,
        destination_script.to_bytes(),
        Network::Regtest,
        250,
        800,
        2,
        vtxo_artifacts,
        [dummy_tx_bytes],
    )
    .expect("bind");
    let commitment = FederationBarkOperation::ActionPlan(plan.clone())
        .commitment()
        .expect("commit");
    (plan, commitment)
}

fn build_schnorr_transcript(
    inner_auth: &[u8],
    session_id: bark::custody::CustodySessionId,
    locator_index: u32,
    message: [u8; 32],
    op_tag: u8,
) -> Vec<u8> {
    CustodyRequestTranscript {
        session_id,
        locator_index,
        message,
        operation: parse_operation_tag(op_tag).expect("op tag"),
        payload: CustodyTranscriptPayload::Schnorr,
    }
    .encode(inner_auth)
    .expect("encode schnorr transcript")
}

fn build_frost_auth(
    config: &FederationConfig,
    adapter: &FrostBark,
    plan: &FederationBarkActionPlan,
    plan_commitment: FederationBarkDigest,
    locator: FederationBarkVtxoLocator,
    message: [u8; 32],
    request_transcript: Vec<u8>,
) -> FederationBarkFrostAuthorization {
    let app = cdk_federation_bark::federation_bark_application(config)
        .expect("app")
        .expect("some");
    let derived = adapter
        .derive(BarkKeyLocator::vtxo(locator.index))
        .expect("derived");
    let reference = cdk_federation_bark::FederationBarkAuthorizationReference {
        version: FEDERATION_BARK_AUTHORIZATION_VERSION,
        federation_id: config.federation_id,
        application_id: app.application_id(),
        root_key_epoch: app.root_key_epoch(),
        application_key_epoch: app.application_key_epoch(),
        application_derivation_version: app.derivation_version(),
        accepted_operation_id: FederationOperationId::from_bytes([0x77; 32]),
        accepted_operation_index: 1,
        action_id: plan.action_id,
        phase: FederationBarkSemanticPhase::ExitPlanned,
        object_ordinal: 0,
        operation_kind: cdk_federation_bark::FederationBarkOperationKind::ActionPlan,
        plan_or_result_hash: plan_commitment,
        locator,
        protocol: FederationBarkCustodyProtocol::Frost,
        transcript_hash: cdk_federation_bark::federation_bark_custody_transcript_hash(
            &request_transcript,
        )
        .expect("th"),
        signer_set: plan.signer_set.clone(),
        attempt: plan.attempt,
        network: app.network(),
        ark_server_public_key: app.ark_server_public_key(),
    };
    FederationBarkFrostAuthorization::new(
        reference,
        message,
        derived.signing_derivation(),
        request_transcript,
    )
    .expect("auth")
}

#[test]
fn emergency_exit_rejects_arbitrary_message_signing_oracle() {
    let server_pubkey = SecretKey::from_slice(&[0x11; 32])
        .expect("sk")
        .public_key(&Secp256k1::new());
    let (config, adapter) = test_adapter_and_config(server_pubkey);
    let locator = FederationBarkVtxoLocator::vtxo_custody(0);
    let derived_key = adapter
        .derive(BarkKeyLocator::vtxo(locator.index))
        .expect("derived")
        .public_key();
    let vtxo = test_vtxo(derived_key, server_pubkey, 50_000, 0x22);
    let dest_script = ScriptBuf::new_p2tr_tweaked(
        bitcoin::key::TweakedPublicKey::dangerous_assume_tweaked(derived_key.x_only_public_key().0),
    );
    let (plan, plan_commitment) =
        build_exit_plan(std::slice::from_ref(&vtxo), &[locator], dest_script);

    // Craft an arbitrary 32-byte message (e.g., sighash paying an attacker)
    // with a fake script_and_cb containing only `[xonly_derived_key, 0x00]`.
    let attacker_message = [0xde; 32];
    let mut inner_auth = plan_commitment.to_bytes().to_vec();
    inner_auth.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
    inner_auth.extend_from_slice(&vtxo.id().to_bytes());
    inner_auth.extend_from_slice(&vtxo.amount().to_sat().to_be_bytes());
    inner_auth.extend_from_slice(&derived_key.serialize());
    inner_auth.extend_from_slice(&derived_key.x_only_public_key().0.serialize());
    inner_auth.push(0x00);
    inner_auth.extend_from_slice(&attacker_message);

    let session_ctx =
        CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt).expect("ctx");
    let session_id = session_ctx.derive_session_id(30, 0, 0, &inner_auth);
    let transcript =
        build_schnorr_transcript(&inner_auth, session_id, locator.index, attacker_message, 9);
    let typed = build_frost_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        locator,
        attacker_message,
        transcript,
    );

    let result = validate_bark_signing_transcript(
        &plan,
        plan_commitment,
        plan.attempt,
        None,
        &adapter,
        server_pubkey,
        &typed,
    );
    assert!(
        result.is_err(),
        "arbitrary message under UNILATERAL_EXIT_DOMAIN must be rejected"
    );
}

fn build_schnorr_exit_transcript(
    inner_auth: &[u8],
    session_id: bark::custody::CustodySessionId,
    locator_index: u32,
    message: [u8; 32],
    op_tag: u8,
    params: EmergencyExitDrainParams,
) -> Vec<u8> {
    CustodyRequestTranscript {
        session_id,
        locator_index,
        message,
        operation: parse_operation_tag(op_tag).expect("op tag"),
        payload: CustodyTranscriptPayload::SchnorrExit(params),
    }
    .encode(inner_auth)
    .expect("encode schnorr exit transcript")
}

#[test]
fn emergency_exit_accepts_valid_pass1_and_pass2_drain_and_rejects_tampering() {
    let server_pubkey = SecretKey::from_slice(&[0x11; 32])
        .expect("sk")
        .public_key(&Secp256k1::new());
    let (config, adapter) = test_adapter_and_config(server_pubkey);
    let loc0 = FederationBarkVtxoLocator::vtxo_custody(0);
    let loc1 = FederationBarkVtxoLocator::vtxo_custody(1);
    let key0 = adapter
        .derive(BarkKeyLocator::vtxo(loc0.index))
        .expect("k0")
        .public_key();
    let key1 = adapter
        .derive(BarkKeyLocator::vtxo(loc1.index))
        .expect("k1")
        .public_key();
    let vtxo0 = test_vtxo(key0, server_pubkey, 40_000, 0x33);
    let vtxo1 = test_vtxo(key1, server_pubkey, 60_000, 0x44);
    let dest_script = ScriptBuf::new_p2tr_tweaked(
        bitcoin::key::TweakedPublicKey::dangerous_assume_tweaked(key0.x_only_public_key().0),
    );
    let (plan, plan_commitment) = build_exit_plan(
        &[vtxo0.clone(), vtxo1.clone()],
        &[loc0, loc1],
        dest_script.clone(),
    );
    let model = EmergencyExitDrainModel::from_plan(&plan, &adapter, server_pubkey).expect("model");
    let tip_height = 850_u32;
    let lock_time = absolute::LockTime::from_height(tip_height).expect("lock time");
    let pass2_output = model
        .expected_pass2_output_sat(lock_time)
        .expect("pass2 output");
    assert!(pass2_output < model.total_input_sat);

    let session_ctx =
        CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt).expect("ctx");

    // 1. Both Pass 1 (weight estimation) and Pass 2 (final drain) succeed for every input.
    for output_value_sat in [model.total_input_sat, pass2_output] {
        for (idx, entry) in model.entries.iter().enumerate() {
            let sighash = model
                .compute_input_sighash(idx, lock_time, output_value_sat)
                .expect("sighash");
            let mut inner_auth = plan_commitment.to_bytes().to_vec();
            inner_auth.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
            inner_auth.extend_from_slice(&entry.vtxo.id().to_bytes());
            inner_auth.extend_from_slice(&entry.vtxo.amount().to_sat().to_be_bytes());
            inner_auth.extend_from_slice(&entry.clause.pubkey().serialize());
            inner_auth.extend_from_slice(entry.clause.tapscript().as_bytes());
            inner_auth.extend_from_slice(&entry.clause.control_block(&entry.vtxo).serialize());
            inner_auth.extend_from_slice(&sighash);

            // Coordinator resolution finds the exact drain params.
            let resolved = resolve_emergency_exit_drain_params(
                &plan,
                plan_commitment,
                &adapter,
                server_pubkey,
                Some(tip_height.saturating_sub(1)),
                &inner_auth,
                sighash,
            )
            .expect("resolve params");
            assert_eq!(
                resolved,
                EmergencyExitDrainParams {
                    lock_time_height: tip_height,
                    output_value_sat,
                }
            );

            let session_id = session_ctx.derive_session_id(30, 0, 0, &inner_auth);
            let transcript = build_schnorr_exit_transcript(
                &inner_auth,
                session_id,
                entry.input.locator.index,
                sighash,
                9,
                resolved,
            );
            let typed = build_frost_auth(
                &config,
                &adapter,
                &plan,
                plan_commitment,
                entry.input.locator,
                sighash,
                transcript,
            );
            let validated = validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                plan.attempt,
                None,
                &adapter,
                server_pubkey,
                &typed,
            )
            .expect("legitimate exit drain signing must succeed");
            assert_eq!(validated.message, sighash);
        }
    }

    // 2. Drain transaction paying an attacker destination script is rejected.
    let attacker_key = SecretKey::from_slice(&[0x99; 32])
        .expect("attacker sk")
        .public_key(&Secp256k1::new());
    let attacker_script =
        ScriptBuf::new_p2tr_tweaked(bitcoin::key::TweakedPublicKey::dangerous_assume_tweaked(
            attacker_key.x_only_public_key().0,
        ));
    assert_ne!(attacker_script, dest_script);
    let target_entry = &model.entries[0];
    let attacker_tx = Transaction {
        version: transaction::Version::TWO,
        lock_time,
        input: model
            .entries
            .iter()
            .map(|entry| TxIn {
                previous_output: entry.vtxo.point(),
                script_sig: ScriptBuf::new(),
                sequence: entry.clause.sequence().unwrap_or(Sequence::ZERO),
                witness: Witness::new(),
            })
            .collect(),
        output: vec![TxOut {
            script_pubkey: attacker_script,
            value: BitcoinAmount::from_sat(pass2_output),
        }],
    };
    let prevouts = model
        .entries
        .iter()
        .map(|entry| entry.vtxo.txout())
        .collect::<Vec<_>>();
    let leaf_hash =
        TapLeafHash::from_script(&target_entry.clause.tapscript(), LeafVersion::TapScript);
    let attacker_sighash = SighashCache::new(&attacker_tx)
        .taproot_script_spend_signature_hash(
            0,
            &Prevouts::All(&prevouts),
            leaf_hash,
            TapSighashType::Default,
        )
        .expect("attacker sighash")
        .to_byte_array();
    let mut attacker_inner = plan_commitment.to_bytes().to_vec();
    attacker_inner.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
    attacker_inner.extend_from_slice(&target_entry.vtxo.id().to_bytes());
    attacker_inner.extend_from_slice(&target_entry.vtxo.amount().to_sat().to_be_bytes());
    attacker_inner.extend_from_slice(&target_entry.clause.pubkey().serialize());
    attacker_inner.extend_from_slice(target_entry.clause.tapscript().as_bytes());
    attacker_inner.extend_from_slice(
        &target_entry
            .clause
            .control_block(&target_entry.vtxo)
            .serialize(),
    );
    attacker_inner.extend_from_slice(&attacker_sighash);
    let attacker_session = session_ctx.derive_session_id(30, 0, 0, &attacker_inner);
    let attacker_transcript = build_schnorr_exit_transcript(
        &attacker_inner,
        attacker_session,
        target_entry.input.locator.index,
        attacker_sighash,
        9,
        EmergencyExitDrainParams {
            lock_time_height: tip_height,
            output_value_sat: pass2_output,
        },
    );
    let attacker_typed = build_frost_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        target_entry.input.locator,
        attacker_sighash,
        attacker_transcript,
    );
    assert!(
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            plan.attempt,
            None,
            &adapter,
            server_pubkey,
            &attacker_typed,
        )
        .is_err(),
        "drain paying attacker script must be rejected"
    );

    // 3. Inflated fee (wrong output value) and lock_time < trigger_height are rejected.
    for bad_params in [
        EmergencyExitDrainParams {
            lock_time_height: tip_height,
            output_value_sat: pass2_output.saturating_sub(1),
        },
        EmergencyExitDrainParams {
            lock_time_height: 799,
            output_value_sat: pass2_output,
        },
    ] {
        let bad_lock = absolute::LockTime::from_height(bad_params.lock_time_height).expect("lt");
        let bad_sighash = model
            .compute_input_sighash(0, bad_lock, bad_params.output_value_sat)
            .expect("bad sighash");
        let mut bad_inner = plan_commitment.to_bytes().to_vec();
        bad_inner.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
        bad_inner.extend_from_slice(&target_entry.vtxo.id().to_bytes());
        bad_inner.extend_from_slice(&target_entry.vtxo.amount().to_sat().to_be_bytes());
        bad_inner.extend_from_slice(&target_entry.clause.pubkey().serialize());
        bad_inner.extend_from_slice(target_entry.clause.tapscript().as_bytes());
        bad_inner.extend_from_slice(
            &target_entry
                .clause
                .control_block(&target_entry.vtxo)
                .serialize(),
        );
        bad_inner.extend_from_slice(&bad_sighash);
        let bad_session = session_ctx.derive_session_id(30, 0, 0, &bad_inner);
        let bad_transcript = build_schnorr_exit_transcript(
            &bad_inner,
            bad_session,
            target_entry.input.locator.index,
            bad_sighash,
            9,
            bad_params,
        );
        let bad_typed = build_frost_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            target_entry.input.locator,
            bad_sighash,
            bad_transcript,
        );
        assert!(
            validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                plan.attempt,
                None,
                &adapter,
                server_pubkey,
                &bad_typed,
            )
            .is_err(),
            "tampered drain fee or pre-trigger lock_time must be rejected"
        );
    }

    // 4. Forged script_and_cb (`[xonly_key, 0x00]`) is rejected even with a real sighash.
    let real_sighash = model
        .compute_input_sighash(0, lock_time, pass2_output)
        .expect("real sighash");
    let mut forged_cb_inner = plan_commitment.to_bytes().to_vec();
    forged_cb_inner.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
    forged_cb_inner.extend_from_slice(&target_entry.vtxo.id().to_bytes());
    forged_cb_inner.extend_from_slice(&target_entry.vtxo.amount().to_sat().to_be_bytes());
    forged_cb_inner.extend_from_slice(&target_entry.clause.pubkey().serialize());
    forged_cb_inner.extend_from_slice(
        &target_entry
            .clause
            .pubkey()
            .x_only_public_key()
            .0
            .serialize(),
    );
    forged_cb_inner.push(0x00);
    forged_cb_inner.extend_from_slice(&real_sighash);
    let forged_cb_session = session_ctx.derive_session_id(30, 0, 0, &forged_cb_inner);
    let forged_cb_transcript = build_schnorr_exit_transcript(
        &forged_cb_inner,
        forged_cb_session,
        target_entry.input.locator.index,
        real_sighash,
        9,
        EmergencyExitDrainParams {
            lock_time_height: tip_height,
            output_value_sat: pass2_output,
        },
    );
    let forged_cb_typed = build_frost_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        target_entry.input.locator,
        real_sighash,
        forged_cb_transcript,
    );
    assert!(
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            plan.attempt,
            None,
            &adapter,
            server_pubkey,
            &forged_cb_typed,
        )
        .is_err(),
        "forged script_and_cb must be rejected"
    );
}

#[allow(clippy::too_many_arguments)]
fn build_musig2_transcript(
    inner_auth: &[u8],
    session_id: bark::custody::CustodySessionId,
    locator_index: u32,
    message: [u8; 32],
    op_tag: u8,
    pk0: PublicKey,
    pk1: PublicKey,
    xonly_tweak: Option<[u8; 32]>,
) -> Vec<u8> {
    CustodyRequestTranscript {
        session_id,
        locator_index,
        message,
        operation: parse_operation_tag(op_tag).expect("op tag"),
        payload: CustodyTranscriptPayload::Musig2 {
            public_keys: vec![pk0, pk1],
            xonly_tweak,
        },
    }
    .encode(inner_auth)
    .expect("encode musig2 transcript")
}

#[allow(clippy::too_many_arguments)]
fn build_bark_auth(
    config: &FederationConfig,
    adapter: &FrostBark,
    plan: &FederationBarkActionPlan,
    plan_commitment: FederationBarkDigest,
    phase: FederationBarkSemanticPhase,
    protocol: FederationBarkCustodyProtocol,
    locator: FederationBarkVtxoLocator,
    message: [u8; 32],
    request_transcript: Vec<u8>,
) -> FederationBarkFrostAuthorization {
    let app = cdk_federation_bark::federation_bark_application(config)
        .expect("app")
        .expect("some");
    let derived = adapter
        .derive(BarkKeyLocator::vtxo(locator.index))
        .expect("derived");
    let reference = cdk_federation_bark::FederationBarkAuthorizationReference {
        version: FEDERATION_BARK_AUTHORIZATION_VERSION,
        federation_id: config.federation_id,
        application_id: app.application_id(),
        root_key_epoch: app.root_key_epoch(),
        application_key_epoch: app.application_key_epoch(),
        application_derivation_version: app.derivation_version(),
        accepted_operation_id: FederationOperationId::from_bytes([0x77; 32]),
        accepted_operation_index: 1,
        action_id: plan.action_id,
        phase,
        object_ordinal: 0,
        operation_kind: if phase == FederationBarkSemanticPhase::SigningAttemptAdvanced {
            cdk_federation_bark::FederationBarkOperationKind::ActionTransition
        } else {
            cdk_federation_bark::FederationBarkOperationKind::ActionPlan
        },
        plan_or_result_hash: plan_commitment,
        locator,
        protocol,
        transcript_hash: cdk_federation_bark::federation_bark_custody_transcript_hash(
            &request_transcript,
        )
        .expect("th"),
        signer_set: plan.signer_set.clone(),
        attempt: plan.attempt,
        network: app.network(),
        ark_server_public_key: app.ark_server_public_key(),
    };
    FederationBarkFrostAuthorization::new(
        reference,
        message,
        derived.signing_derivation(),
        request_transcript,
    )
    .expect("auth")
}

fn build_lightning_send_plan(
    vtxos: &[Vtxo<Full>],
    locators: &[FederationBarkVtxoLocator],
    external_sat: u64,
    fee_sat: u64,
    htlc_expiry: u32,
    payment_hash: FederationBarkDigest,
) -> (FederationBarkActionPlan, FederationBarkDigest) {
    let m1 = MemberId::new(1).expect("m1");
    let m2 = MemberId::new(2).expect("m2");
    let action_id = FederationBarkActionId::from_bytes([0x61; 32]).expect("action");
    let pred_id = FederationOperationId::from_bytes([0x62; 32]);
    let mut inputs = vtxos
        .iter()
        .zip(locators)
        .map(|(vtxo, locator)| FederationBarkVtxoInput {
            vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes()).expect("id"),
            locator: *locator,
            amount: Amount::from(vtxo.amount().to_sat()),
        })
        .collect::<Vec<_>>();
    inputs.sort();
    let total_input: u64 = vtxos.iter().map(|v| v.amount().to_sat()).sum();
    let change_sat = total_input - external_sat - fee_sat;
    let external_id =
        FederationBarkExternalId::derive_lightning_send(action_id, pred_id, 1).expect("ext");
    let mut plan = FederationBarkActionPlan {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id,
        actor: m1,
        predecessor_operation_id: pred_id,
        inputs,
        artifacts: Vec::new(),
        external_id,
        signer_set: vec![m1, m2],
        attempt: 1,
        expires_at: u64::from(htlc_expiry),
        payload: cdk_federation_bark::FederationBarkActionPlanPayload::LightningSend {
            quote: "test-send-quote".to_string(),
            payment_hash,
            output: cdk_federation_bark::FederationBarkVtxoOutput {
                locator: FederationBarkVtxoLocator::vtxo_custody(10),
                amount: Amount::from(change_sat),
                artifact_hash: FederationBarkDigest::from_bytes([0x63; 32]).expect("ah"),
            },
            revocation_locator: FederationBarkVtxoLocator::vtxo_custody(11),
            external_amount: Amount::from(external_sat),
            fee_amount: Amount::from(fee_sat),
            fee_bound: Amount::from(fee_sat),
        },
    };
    let invoice_sk = SecretKey::from_slice(&[0x53; 32]).expect("inv sk");
    let secp = Secp256k1::new();
    let invoice =
        cashu::lightning_invoice::InvoiceBuilder::new(cashu::lightning_invoice::Currency::Regtest)
            .description("test-send".to_string())
            .payment_hash(
                bitcoin::hashes::sha256::Hash::from_slice(&payment_hash.to_bytes()).expect("ph"),
            )
            .payment_secret(cashu::lightning_invoice::PaymentSecret([44u8; 32]))
            .amount_milli_satoshis(external_sat * 1_000)
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &invoice_sk))
            .expect("invoice");
    plan.bind_lightning_send_artifacts(&invoice)
        .expect("bind send");
    let commitment = FederationBarkOperation::ActionPlan(plan.clone())
        .commitment()
        .expect("commit");
    (plan, commitment)
}

#[test]
fn lightning_send_enforces_deterministic_per_input_split_and_htlc_expiry() {
    let server_pubkey = SecretKey::from_slice(&[0x11; 32])
        .expect("sk")
        .public_key(&Secp256k1::new());
    let (config, adapter) = test_adapter_and_config(server_pubkey);
    let loc0 = FederationBarkVtxoLocator::vtxo_custody(0);
    let loc1 = FederationBarkVtxoLocator::vtxo_custody(1);
    let key0 = adapter
        .derive(BarkKeyLocator::vtxo(loc0.index))
        .expect("k0")
        .public_key();
    let key1 = adapter
        .derive(BarkKeyLocator::vtxo(loc1.index))
        .expect("k1")
        .public_key();
    let vtxo0 = test_vtxo(key0, server_pubkey, 6_000, 0x01);
    let vtxo1 = test_vtxo(key1, server_pubkey, 10_000, 0x02);
    let payment_hash = FederationBarkDigest::from_bytes([0x77; 32]).expect("ph");
    // Total inputs = 16_000; HTLC total = 9_000 + 1_000 = 10_000; change = 6_000.
    let (plan, plan_commitment) = build_lightning_send_plan(
        &[vtxo0.clone(), vtxo1.clone()],
        &[loc0, loc1],
        9_000,
        1_000,
        1_500,
        payment_hash,
    );
    let htlc_key = adapter
        .derive(BarkKeyLocator::vtxo(
            plan.output().expect("out").locator.index,
        ))
        .expect("hk")
        .public_key();
    let bark_ph = bark::ark::lightning::PaymentHash::from(payment_hash.to_bytes());
    let mut prefix = plan_commitment.to_bytes().to_vec();
    prefix.extend_from_slice(LIGHTNING_SEND_DOMAIN);
    prefix.extend_from_slice(&payment_hash.to_bytes());
    prefix.extend_from_slice(&u64::from(plan.external_amount()).to_be_bytes());
    prefix.extend_from_slice(&u64::from(plan.fee_amount()).to_be_bytes());
    for input in &plan.inputs {
        prefix.extend_from_slice(&input.vtxo_id.to_bytes());
    }
    let session_ctx =
        CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt).expect("ctx");

    let vtxo_for_input = |locator: FederationBarkVtxoLocator| -> (&Vtxo<Full>, PublicKey) {
        if locator == loc0 {
            (&vtxo0, key0)
        } else {
            (&vtxo1, key1)
        }
    };

    let make_send_auth = |part_index: usize,
                          destinations: Vec<ArkoorDestination>|
     -> FederationBarkFrostAuthorization {
        let input = &plan.inputs[part_index];
        let (vtxo, key) = vtxo_for_input(input.locator);
        let builder = ArkoorPackageBuilder::new_with_checkpoints([vtxo.clone()], destinations)
            .expect("builder");
        let part = &builder.builders[0];
        let intents = &builder.signing_intents()[0];
        let mut inner_auth = prefix.clone();
        inner_auth.extend_from_slice(&vtxo.serialize());
        for unsigned in part.build_unsigned_vtxos() {
            inner_auth.extend_from_slice(&unsigned.serialize());
        }
        for intent in intents {
            inner_auth.extend_from_slice(&intent.sighash);
            inner_auth.extend_from_slice(&intent.xonly_tweak);
        }
        let intent = &intents[0];
        let session_id = session_ctx.derive_session_id(2, part_index as u32, 0, &inner_auth);
        let transcript = build_musig2_transcript(
            &inner_auth,
            session_id,
            input.locator.index,
            intent.sighash,
            6,
            key,
            server_pubkey,
            Some(intent.xonly_tweak),
        );
        build_bark_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            FederationBarkSemanticPhase::SendPlanned,
            FederationBarkCustodyProtocol::Musig2,
            input.locator,
            intent.sighash,
            transcript,
        )
    };

    // 1. Legitimate deterministic split across both inputs MUST succeed.
    let mut htlc_rem = 10_000_u64;
    for (part_index, input) in plan.inputs.iter().enumerate() {
        let amt = u64::from(input.amount);
        let part_htlc = amt.min(htlc_rem);
        htlc_rem -= part_htlc;
        let part_change = amt - part_htlc;
        let mut dests = Vec::new();
        if part_htlc > 0 {
            dests.push(ArkoorDestination {
                total_amount: BtcAmount::from_sat(part_htlc),
                policy: VtxoPolicy::new_server_htlc_send(htlc_key, bark_ph, 1_500),
            });
        }
        if part_change > 0 {
            dests.push(ArkoorDestination {
                total_amount: BtcAmount::from_sat(part_change),
                policy: VtxoPolicy::new_pubkey(htlc_key),
            });
        }
        let valid_typed = make_send_auth(part_index, dests);
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            plan.attempt,
            None,
            &adapter,
            server_pubkey,
            &valid_typed,
        )
        .expect("legitimate deterministic multi-input send split must succeed");
    }

    // 2. Multi-input HTLC amplification on input #1 (routing entire input to HTLC,
    //    stealing the change allocation) MUST be rejected.
    let second_amt = u64::from(plan.inputs[1].amount);
    let amplified_typed = make_send_auth(
        1,
        vec![ArkoorDestination {
            total_amount: BtcAmount::from_sat(second_amt),
            policy: VtxoPolicy::new_server_htlc_send(htlc_key, bark_ph, 1_500),
        }],
    );
    assert!(
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            plan.attempt,
            None,
            &adapter,
            server_pubkey,
            &amplified_typed,
        )
        .is_err(),
        "multi-input HTLC amplification must be rejected"
    );

    // 3. Mismatched htlc_expiry (e.g. plan.expires_at - 1 or far-future height) MUST be rejected.
    let first_amt = u64::from(plan.inputs[0].amount);
    let first_htlc = first_amt.min(10_000);
    for bad_expiry in [1_499_u32, 499_999_999] {
        let bad_expiry_typed = make_send_auth(
            0,
            vec![ArkoorDestination {
                total_amount: BtcAmount::from_sat(first_htlc),
                policy: VtxoPolicy::new_server_htlc_send(htlc_key, bark_ph, bad_expiry),
            }],
        );
        assert!(
            validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                plan.attempt,
                None,
                &adapter,
                server_pubkey,
                &bad_expiry_typed,
            )
            .is_err(),
            "HTLC expiry {bad_expiry} != plan.expires_at must be rejected"
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn build_forfeit_musig2_transcript(
    inner_auth: &[u8],
    session_id: bark::custody::CustodySessionId,
    locator_index: u32,
    message: [u8; 32],
    op_tag: u8,
    pk0: PublicKey,
    pk1: PublicKey,
    xonly_tweak: Option<[u8; 32]>,
    leaf_vtxo_bytes: &[u8],
    funding_tx_bytes: &[u8],
) -> Vec<u8> {
    CustodyRequestTranscript {
        session_id,
        locator_index,
        message,
        operation: parse_operation_tag(op_tag).expect("op tag"),
        payload: CustodyTranscriptPayload::Musig2Forfeit {
            public_keys: vec![pk0, pk1],
            xonly_tweak,
            leaf_vtxo_bytes: leaf_vtxo_bytes.to_vec(),
            funding_tx_bytes: funding_tx_bytes.to_vec(),
        },
    }
    .encode(inner_auth)
    .expect("encode forfeit musig2 transcript")
}

fn build_refresh_plan(
    vtxo: &Vtxo<Full>,
    input_locator: FederationBarkVtxoLocator,
    output_locator: FederationBarkVtxoLocator,
) -> FederationBarkActionPlan {
    let m1 = MemberId::new(1).expect("m1");
    let m2 = MemberId::new(2).expect("m2");
    let action_id = FederationBarkActionId::from_bytes([0x65; 32]).expect("action");
    let pred_id = FederationOperationId::from_bytes([0x66; 32]);
    let vtxo_bytes = vtxo.serialize();
    let vtxo_artifact = FederationBarkArtifact {
        kind: FederationBarkArtifactKind::Vtxo,
        hash: FederationBarkDigest::from_bytes(
            bitcoin::hashes::sha256::Hash::hash(&vtxo_bytes).to_byte_array(),
        )
        .expect("hash"),
        bytes: vtxo_bytes,
    };
    let mut plan = FederationBarkActionPlan {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id,
        actor: m1,
        predecessor_operation_id: pred_id,
        inputs: vec![FederationBarkVtxoInput {
            vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes()).expect("id"),
            locator: input_locator,
            amount: Amount::from(20_000),
        }],
        artifacts: Vec::new(),
        external_id: FederationBarkExternalId::derive_refresh(action_id, pred_id, 1).expect("ext"),
        signer_set: vec![m1, m2],
        attempt: 1,
        expires_at: 900,
        payload: cdk_federation_bark::FederationBarkActionPlanPayload::Refresh {
            output: cdk_federation_bark::FederationBarkVtxoOutput {
                locator: output_locator,
                amount: Amount::from(20_000),
                artifact_hash: FederationBarkDigest::from_bytes([0x67; 32]).expect("ah"),
            },
            fee_amount: Amount::ZERO,
            fee_bound: Amount::ZERO,
        },
    };
    plan.bind_refresh_artifacts(800, 1_000, [vtxo_artifact])
        .expect("bind refresh");
    plan
}

/// Build a fully cosigned hArk round tree and return its first leaf, which
/// pays `out_key`, together with the round funding transaction.
fn build_refresh_round_leaf(
    server_pubkey: PublicKey,
    out_key: PublicKey,
    amount_sat: u64,
    unlock_hash: UnlockHash,
) -> (Vtxo<Full>, Transaction) {
    let secp = Secp256k1::new();
    let user_cosign_kp = bitcoin::key::Keypair::from_seckey_slice(&secp, &[0x21; 32]).expect("uc");
    let server_cosign_kp =
        bitcoin::key::Keypair::from_seckey_slice(&secp, &[0x22; 32]).expect("sc");
    let other_key = SecretKey::from_slice(&[0x31; 32])
        .expect("ok")
        .public_key(&secp);
    let spec = bark::ark::tree::signed::VtxoTreeSpec::new(
        vec![
            bark::ark::tree::signed::VtxoLeafSpec {
                vtxo: VtxoRequest {
                    amount: BtcAmount::from_sat(amount_sat),
                    policy: VtxoPolicy::new_pubkey(out_key),
                },
                cosign_pubkey: None,
                unlock_hash,
            },
            bark::ark::tree::signed::VtxoLeafSpec {
                vtxo: VtxoRequest {
                    amount: BtcAmount::from_sat(15_000),
                    policy: VtxoPolicy::new_pubkey(other_key),
                },
                cosign_pubkey: None,
                unlock_hash: UnlockHash::from_byte_array([0xee; 32]),
            },
        ],
        server_pubkey,
        101_000,
        24,
        vec![user_cosign_kp.public_key(), server_cosign_kp.public_key()],
    );
    let funding_tx = Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: Vec::new(),
        output: vec![spec.funding_tx_txout()],
    };
    let utxo = OutPoint::new(funding_tx.compute_txid(), 0);
    let unsigned = spec.into_unsigned_tree(utxo);
    let gen_nonces = |kp: &bitcoin::key::Keypair| -> (Vec<_>, Vec<_>) {
        unsigned
            .internal_sighashes
            .iter()
            .map(|sh| musig::nonce_pair_with_msg(kp, &sh.to_byte_array()))
            .unzip()
    };
    let (u_sec, u_pub) = gen_nonces(&user_cosign_kp);
    let (s_sec, s_pub) = gen_nonces(&server_cosign_kp);
    let agg_nonces = u_pub
        .iter()
        .zip(&s_pub)
        .map(|(u, s)| musig::AggregatedNonce::new(&[u, s]))
        .collect::<Vec<_>>();
    let u_sigs = unsigned.cosign_tree(&agg_nonces, &user_cosign_kp, u_sec);
    let s_sigs = unsigned.cosign_tree(&agg_nonces, &server_cosign_kp, s_sec);
    let sigs = unsigned
        .combine_partial_signatures(
            &agg_nonces,
            &std::collections::HashMap::new(),
            &[&u_sigs, &s_sigs],
        )
        .expect("combine");
    let signed_tree = unsigned.into_signed_tree(sigs);
    let leaf_vtxo = signed_tree
        .into_cached_tree()
        .output_vtxos()
        .next()
        .expect("leaf vtxo");
    (leaf_vtxo, funding_tx)
}

#[test]
fn refresh_forfeit_requires_verified_round_output_leaf_matching_unlock_hash() {
    let secp = Secp256k1::new();
    let server_kp = bitcoin::key::Keypair::from_seckey_slice(&secp, &[0x11; 32]).expect("sk");
    let server_pubkey = server_kp.public_key();
    let (config, adapter) = test_adapter_and_config(server_pubkey);
    let loc0 = FederationBarkVtxoLocator::vtxo_custody(0);
    let out_loc = FederationBarkVtxoLocator::vtxo_custody(1);
    let key0 = adapter
        .derive(BarkKeyLocator::vtxo(loc0.index))
        .expect("k0")
        .public_key();
    let out_key = adapter
        .derive(BarkKeyLocator::vtxo(out_loc.index))
        .expect("out k")
        .public_key();
    let vtxo0 = test_vtxo(key0, server_pubkey, 20_000, 0x05);
    let plan = build_refresh_plan(&vtxo0, loc0, out_loc);
    let plan_commitment = FederationBarkOperation::ActionPlan(plan.clone())
        .commitment()
        .expect("commit");
    let session_ctx =
        CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt).expect("ctx");

    let pk_bytes = server_pubkey.serialize();
    let mut dummy_nonce_bytes = [0u8; 66];
    dummy_nonce_bytes[..33].copy_from_slice(&pk_bytes);
    dummy_nonce_bytes[33..].copy_from_slice(&pk_bytes);
    let dummy_nonce = musig::PublicNonce::from_byte_array(&dummy_nonce_bytes).expect("nonce");

    // 1. ROUND_FORFEIT_DOMAIN without verified leaf evidence MUST be rejected.
    let arbitrary_unlock = UnlockHash::from_byte_array([0xab; 32]);
    let arb_intent = HashLockedForfeitBundle::signing_intent(&vtxo0, arbitrary_unlock, dummy_nonce);
    let mut arb_inner = plan_commitment.to_bytes().to_vec();
    arb_inner.extend_from_slice(ROUND_FORFEIT_DOMAIN);
    arb_inner.extend_from_slice(&vtxo0.serialize());
    arb_inner.extend_from_slice(&arbitrary_unlock.to_byte_array());
    let arb_session = session_ctx.derive_session_id(22, 0, 0, &arb_inner);
    let arb_transcript = build_musig2_transcript(
        &arb_inner,
        arb_session,
        loc0.index,
        arb_intent.sighash,
        2,
        key0,
        server_pubkey,
        Some(arb_intent.xonly_tweak),
    );
    let arb_typed = build_bark_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        FederationBarkSemanticPhase::RefreshPlanned,
        FederationBarkCustodyProtocol::Musig2,
        loc0,
        arb_intent.sighash,
        arb_transcript,
    );
    assert!(
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            plan.attempt,
            None,
            &adapter,
            server_pubkey,
            &arb_typed,
        )
        .is_err(),
        "ROUND_FORFEIT_DOMAIN without verified output leaf evidence must be rejected"
    );

    // 2. Build a real signed hArk VTXO tree whose leaf pays `out_key` for 20_000 sat
    //    under `real_unlock_hash`.
    let real_unlock = UnlockHash::from_byte_array([0xcd; 32]);
    let (leaf_vtxo, funding_tx) =
        build_refresh_round_leaf(server_pubkey, out_key, 20_000, real_unlock);
    let leaf_vtxo_bytes = leaf_vtxo.serialize();
    let funding_tx_bytes = bitcoin::consensus::serialize(&funding_tx);

    // 2a. Legitimate ROUND_LEAF_DOMAIN succeeds and `extract_round_leaf_evidence` parses it.
    let mut leaf_inner = plan_commitment.to_bytes().to_vec();
    leaf_inner.extend_from_slice(ROUND_LEAF_DOMAIN);
    leaf_inner.extend_from_slice(&leaf_vtxo_bytes);
    leaf_inner.extend_from_slice(&funding_tx_bytes);
    assert_eq!(
        extract_round_leaf_evidence(plan_commitment, &leaf_inner),
        Some((leaf_vtxo_bytes.clone(), funding_tx_bytes.clone()))
    );
    let leaf_msg = ExternalLeafVtxoCosignContext::signing_message_for(&leaf_vtxo, &funding_tx);
    let leaf_session = session_ctx.derive_session_id(21, 0, 0, &leaf_inner);
    let leaf_transcript = build_musig2_transcript(
        &leaf_inner,
        leaf_session,
        out_loc.index,
        leaf_msg,
        5,
        out_key,
        server_pubkey,
        None,
    );
    let leaf_typed = build_bark_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        FederationBarkSemanticPhase::RefreshPlanned,
        FederationBarkCustodyProtocol::Musig2,
        out_loc,
        leaf_msg,
        leaf_transcript,
    );
    validate_bark_signing_transcript(
        &plan,
        plan_commitment,
        plan.attempt,
        None,
        &adapter,
        server_pubkey,
        &leaf_typed,
    )
    .expect("legitimate ROUND_LEAF_DOMAIN must succeed");

    // 2b. Legitimate ROUND_FORFEIT_DOMAIN with matching leaf evidence + real_unlock succeeds.
    let real_intent = HashLockedForfeitBundle::signing_intent(&vtxo0, real_unlock, dummy_nonce);
    let mut real_inner = plan_commitment.to_bytes().to_vec();
    real_inner.extend_from_slice(ROUND_FORFEIT_DOMAIN);
    real_inner.extend_from_slice(&vtxo0.serialize());
    real_inner.extend_from_slice(&real_unlock.to_byte_array());
    let real_session = session_ctx.derive_session_id(22, 0, 0, &real_inner);
    let real_transcript = build_forfeit_musig2_transcript(
        &real_inner,
        real_session,
        loc0.index,
        real_intent.sighash,
        2,
        key0,
        server_pubkey,
        Some(real_intent.xonly_tweak),
        &leaf_vtxo_bytes,
        &funding_tx_bytes,
    );
    let real_typed = build_bark_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        FederationBarkSemanticPhase::RefreshPlanned,
        FederationBarkCustodyProtocol::Musig2,
        loc0,
        real_intent.sighash,
        real_transcript,
    );
    validate_bark_signing_transcript(
        &plan,
        plan_commitment,
        plan.attempt,
        None,
        &adapter,
        server_pubkey,
        &real_typed,
    )
    .expect("legitimate ROUND_FORFEIT_DOMAIN matching verified leaf unlock_hash must succeed");

    // 3. Mismatched unlock_hash (even with valid leaf evidence) MUST be rejected.
    let bad_unlock_transcript = build_forfeit_musig2_transcript(
        &arb_inner,
        arb_session,
        loc0.index,
        arb_intent.sighash,
        2,
        key0,
        server_pubkey,
        Some(arb_intent.xonly_tweak),
        &leaf_vtxo_bytes,
        &funding_tx_bytes,
    );
    let bad_unlock_typed = build_bark_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        FederationBarkSemanticPhase::RefreshPlanned,
        FederationBarkCustodyProtocol::Musig2,
        loc0,
        arb_intent.sighash,
        bad_unlock_transcript,
    );
    assert!(
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            plan.attempt,
            None,
            &adapter,
            server_pubkey,
            &bad_unlock_typed,
        )
        .is_err(),
        "ROUND_FORFEIT_DOMAIN with unlock_hash differing from output leaf must be rejected"
    );

    // 4. Tampered funding_tx (wrong chain anchor) MUST be rejected.
    let mut wrong_funding_tx = funding_tx;
    wrong_funding_tx.lock_time = absolute::LockTime::from_height(1).expect("lt");
    let wrong_funding_bytes = bitcoin::consensus::serialize(&wrong_funding_tx);
    let bad_tx_transcript = build_forfeit_musig2_transcript(
        &real_inner,
        real_session,
        loc0.index,
        real_intent.sighash,
        2,
        key0,
        server_pubkey,
        Some(real_intent.xonly_tweak),
        &leaf_vtxo_bytes,
        &wrong_funding_bytes,
    );
    let bad_tx_typed = build_bark_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        FederationBarkSemanticPhase::RefreshPlanned,
        FederationBarkCustodyProtocol::Musig2,
        loc0,
        real_intent.sighash,
        bad_tx_transcript,
    );
    assert!(
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            plan.attempt,
            None,
            &adapter,
            server_pubkey,
            &bad_tx_typed,
        )
        .is_err(),
        "ROUND_FORFEIT_DOMAIN with tampered funding_tx must be rejected"
    );
}

/// Build the leaf and forfeit authorizations of one finished round that was
/// joined under `round_attempt` and is signed under `signing_attempt`.
fn build_refresh_swap_authorizations(
    config: &FederationConfig,
    adapter: &FrostBark,
    server_pubkey: PublicKey,
    input_locator: FederationBarkVtxoLocator,
    output_locator: FederationBarkVtxoLocator,
    round_attempt: u32,
    signing_attempt: u32,
) -> (
    FederationBarkActionPlan,
    FederationBarkDigest,
    [FederationBarkFrostAuthorization; 2],
) {
    let derive = |locator: FederationBarkVtxoLocator| {
        adapter
            .derive(BarkKeyLocator::vtxo(locator.index))
            .expect("derived key")
            .public_key()
    };
    let input_key = derive(input_locator);
    let output_key = derive(output_locator);
    let input = test_vtxo(input_key, server_pubkey, 20_000, 0x05);
    let plan = build_refresh_plan(&input, input_locator, output_locator);
    let plan_commitment = FederationBarkOperation::ActionPlan(plan.clone())
        .commitment()
        .expect("plan commitment");
    let round_session =
        CustodySessionContext::new(plan.action_id.to_bytes(), round_attempt).expect("session");
    let unlock_hash = UnlockHash::from_byte_array([0xcd; 32]);
    let (leaf, funding_tx) =
        build_refresh_round_leaf(server_pubkey, output_key, 20_000, unlock_hash);
    let leaf_bytes = leaf.serialize();
    let funding_tx_bytes = bitcoin::consensus::serialize(&funding_tx);
    let phase = if signing_attempt == plan.attempt {
        FederationBarkSemanticPhase::RefreshPlanned
    } else {
        FederationBarkSemanticPhase::SigningAttemptAdvanced
    };
    let authorize = |locator, message, transcript| {
        let mut typed = build_bark_auth(
            config,
            adapter,
            &plan,
            plan_commitment,
            phase,
            FederationBarkCustodyProtocol::Musig2,
            locator,
            message,
            transcript,
        );
        typed.reference.attempt = signing_attempt;
        typed
    };

    let mut leaf_auth = plan_commitment.to_bytes().to_vec();
    leaf_auth.extend_from_slice(ROUND_LEAF_DOMAIN);
    leaf_auth.extend_from_slice(&leaf_bytes);
    leaf_auth.extend_from_slice(&funding_tx_bytes);
    let leaf_message = ExternalLeafVtxoCosignContext::signing_message_for(&leaf, &funding_tx);
    let leaf_typed = authorize(
        output_locator,
        leaf_message,
        build_musig2_transcript(
            &leaf_auth,
            round_session.derive_session_id(21, 0, 0, &leaf_auth),
            output_locator.index,
            leaf_message,
            5,
            output_key,
            server_pubkey,
            None,
        ),
    );

    let mut nonce_bytes = [0_u8; 66];
    nonce_bytes[..33].copy_from_slice(&server_pubkey.serialize());
    nonce_bytes[33..].copy_from_slice(&server_pubkey.serialize());
    let nonce = musig::PublicNonce::from_byte_array(&nonce_bytes).expect("nonce");
    let intent = HashLockedForfeitBundle::signing_intent(&input, unlock_hash, nonce);
    let mut forfeit_auth = plan_commitment.to_bytes().to_vec();
    forfeit_auth.extend_from_slice(ROUND_FORFEIT_DOMAIN);
    forfeit_auth.extend_from_slice(&input.serialize());
    forfeit_auth.extend_from_slice(&unlock_hash.to_byte_array());
    let forfeit_typed = authorize(
        input_locator,
        intent.sighash,
        build_forfeit_musig2_transcript(
            &forfeit_auth,
            round_session.derive_session_id(22, 0, 0, &forfeit_auth),
            input_locator.index,
            intent.sighash,
            2,
            input_key,
            server_pubkey,
            Some(intent.xonly_tweak),
            &leaf_bytes,
            &funding_tx_bytes,
        ),
    );
    (plan, plan_commitment, [leaf_typed, forfeit_typed])
}

#[test]
fn validated_musig_outer_keys_match_the_signing_transcript_for_either_key_order() {
    let server_pubkey = SecretKey::from_slice(&[0x11; 32])
        .expect("server key")
        .public_key(&Secp256k1::new());
    let (config, adapter) = test_adapter_and_config(server_pubkey);
    let server_key = server_pubkey.serialize();
    let mut nonce = [0_u8; 66];
    nonce[..33].copy_from_slice(&server_key);
    nonce[33..].copy_from_slice(&server_key);
    let mut sorts_before_server = 0;
    let mut sorts_after_server = 0;

    for index in 0..8 {
        let (plan, plan_commitment, requests) = build_refresh_swap_authorizations(
            &config,
            &adapter,
            server_pubkey,
            FederationBarkVtxoLocator::vtxo_custody(index),
            FederationBarkVtxoLocator::vtxo_custody(index + 8),
            1,
            1,
        );
        for typed in requests {
            let validated = validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                plan.attempt,
                None,
                &adapter,
                server_pubkey,
                &typed,
            )
            .expect("honest refresh signature request");
            let user_key = adapter
                .derive(BarkKeyLocator::vtxo(typed.reference.locator.index))
                .expect("user key")
                .public_key()
                .serialize();
            if user_key < server_key {
                sorts_before_server += 1;
            } else {
                sorts_after_server += 1;
            }
            let transcript = cdk_frost::VirtualMusigTranscript::new(
                cdk_frost::SigningSessionId::from_bytes([0x44; 32]).expect("session"),
                [user_key, server_key],
                user_key,
                nonce,
                nonce,
                validated.message,
                validated.musig_xonly_tweak,
            )
            .expect("signing transcript");
            assert_eq!(
                validated.musig_outer_keys.as_ref(),
                Some(transcript.outer_pubkeys()),
                "participants must accept the transcript the coordinator signs"
            );
        }
    }
    assert!(sorts_before_server > 0 && sorts_after_server > 0);
}

#[test]
fn refresh_retry_signs_only_the_round_of_its_recorded_attempt() {
    let server_pubkey = SecretKey::from_slice(&[0x11; 32])
        .expect("server key")
        .public_key(&Secp256k1::new());
    let (config, adapter) = test_adapter_and_config(server_pubkey);
    let validate = |round_attempt, signing_attempt, resumed_round_attempt| {
        let (plan, plan_commitment, requests) = build_refresh_swap_authorizations(
            &config,
            &adapter,
            server_pubkey,
            FederationBarkVtxoLocator::vtxo_custody(0),
            FederationBarkVtxoLocator::vtxo_custody(1),
            round_attempt,
            signing_attempt,
        );
        requests.map(|typed| {
            validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                signing_attempt,
                resumed_round_attempt,
                &adapter,
                server_pubkey,
                &typed,
            )
            .is_ok()
        })
    };

    // Bark keeps the round under the attempt that joined it. A retry that
    // records that attempt finishes the leaf and forfeit in its session.
    assert_eq!(validate(1, 2, Some(1)), [true, true]);
    assert_eq!(validate(1, 3, Some(1)), [true, true]);
    assert_eq!(validate(2, 3, Some(2)), [true, true]);
    // A retry without a recorded round signs only a round of its own.
    assert_eq!(validate(2, 2, None), [true, true]);
    assert_eq!(validate(1, 2, None), [false, false]);
    // Rounds of any attempt other than the recorded one stay invalid.
    assert_eq!(validate(2, 3, Some(1)), [false, false]);
    assert_eq!(validate(1, 3, Some(2)), [false, false]);
    assert_eq!(validate(3, 3, Some(2)), [false, false]);
    // A recorded round must be an earlier attempt of the plan.
    assert_eq!(validate(2, 2, Some(2)), [false, false]);
    assert_eq!(validate(0, 2, Some(0)), [false, false]);
}

#[test]
fn lightning_send_retry_attempt_accepts_plan_custody_session_on_attempt_advance() {
    let server_pubkey = SecretKey::from_slice(&[0x11; 32])
        .expect("sk")
        .public_key(&Secp256k1::new());
    let (config, adapter) = test_adapter_and_config(server_pubkey);
    let loc0 = FederationBarkVtxoLocator::vtxo_custody(0);
    let key0 = adapter
        .derive(BarkKeyLocator::vtxo(loc0.index))
        .expect("k0")
        .public_key();
    let vtxo0 = test_vtxo(key0, server_pubkey, 10_000, 0x05);
    let payment_hash = FederationBarkDigest::from_bytes([0x88; 32]).expect("ph");
    let (plan, plan_commitment) = build_lightning_send_plan(
        std::slice::from_ref(&vtxo0),
        &[loc0],
        8_000,
        1_000,
        1_500,
        payment_hash,
    );
    let htlc_key = adapter
        .derive(BarkKeyLocator::vtxo(
            plan.output().expect("out").locator.index,
        ))
        .expect("hk")
        .public_key();
    let bark_ph = bark::ark::lightning::PaymentHash::from(payment_hash.to_bytes());
    let destinations = vec![
        ArkoorDestination {
            total_amount: BtcAmount::from_sat(9_000),
            policy: VtxoPolicy::new_server_htlc_send(htlc_key, bark_ph, 1_500),
        },
        ArkoorDestination {
            total_amount: BtcAmount::from_sat(1_000),
            policy: VtxoPolicy::new_pubkey(htlc_key),
        },
    ];
    let builder =
        ArkoorPackageBuilder::new_with_checkpoints([vtxo0.clone()], destinations).expect("b");
    let part = &builder.builders[0];
    let intents = &builder.signing_intents()[0];
    let mut inner_auth = plan_commitment.to_bytes().to_vec();
    inner_auth.extend_from_slice(LIGHTNING_SEND_DOMAIN);
    inner_auth.extend_from_slice(&payment_hash.to_bytes());
    inner_auth.extend_from_slice(&u64::from(plan.external_amount()).to_be_bytes());
    inner_auth.extend_from_slice(&u64::from(plan.fee_amount()).to_be_bytes());
    for input in &plan.inputs {
        inner_auth.extend_from_slice(&input.vtxo_id.to_bytes());
    }
    inner_auth.extend_from_slice(&vtxo0.serialize());
    for unsigned in part.build_unsigned_vtxos() {
        inner_auth.extend_from_slice(&unsigned.serialize());
    }
    for intent in intents {
        inner_auth.extend_from_slice(&intent.sighash);
        inner_auth.extend_from_slice(&intent.xonly_tweak);
    }

    // Bark checkpoints `send.custody_session` at `plan.attempt` (1) during
    // `apply_lightning_send`, and reuses that checkpoint during retry attempt 2.
    let plan_session_ctx =
        CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt).expect("ctx");
    let retry_attempt = 2_u32;

    // Attestation (FROST) under SigningAttemptAdvanced(attempt = 2).
    let outputs = part.all_outputs().collect::<Vec<_>>();
    let attest_msg = ArkoorCosignAttestation::sighash(vtxo0.id(), &outputs);
    let attest_session = plan_session_ctx.derive_session_id(1, 0, 0, &inner_auth);
    let attest_transcript =
        build_schnorr_transcript(&inner_auth, attest_session, loc0.index, attest_msg, 6);
    let mut attest_typed = build_bark_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        FederationBarkSemanticPhase::SigningAttemptAdvanced,
        FederationBarkCustodyProtocol::Frost,
        loc0,
        attest_msg,
        attest_transcript,
    );
    attest_typed.reference.attempt = retry_attempt;
    validate_bark_signing_transcript(
        &plan,
        plan_commitment,
        retry_attempt,
        None,
        &adapter,
        server_pubkey,
        &attest_typed,
    )
    .expect("LightningSend attestation retry at attempt 2 must be accepted");

    // MuSig2 intent under SigningAttemptAdvanced(attempt = 2).
    let intent = &intents[0];
    let musig_session = plan_session_ctx.derive_session_id(2, 0, 0, &inner_auth);
    let musig_transcript = build_musig2_transcript(
        &inner_auth,
        musig_session,
        loc0.index,
        intent.sighash,
        6,
        key0,
        server_pubkey,
        Some(intent.xonly_tweak),
    );
    let mut musig_typed = build_bark_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        FederationBarkSemanticPhase::SigningAttemptAdvanced,
        FederationBarkCustodyProtocol::Musig2,
        loc0,
        intent.sighash,
        musig_transcript,
    );
    musig_typed.reference.attempt = retry_attempt;
    validate_bark_signing_transcript(
        &plan,
        plan_commitment,
        retry_attempt,
        None,
        &adapter,
        server_pubkey,
        &musig_typed,
    )
    .expect("LightningSend MuSig2 retry at attempt 2 must be accepted");

    // Unrelated attempt (e.g. attempt 3 when authorization_attempt is 2) must still fail.
    let wrong_ctx = CustodySessionContext::new(plan.action_id.to_bytes(), 3).expect("ctx3");
    let wrong_session = wrong_ctx.derive_session_id(2, 0, 0, &inner_auth);
    let wrong_transcript = build_musig2_transcript(
        &inner_auth,
        wrong_session,
        loc0.index,
        intent.sighash,
        6,
        key0,
        server_pubkey,
        Some(intent.xonly_tweak),
    );
    let mut wrong_typed = build_bark_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        FederationBarkSemanticPhase::SigningAttemptAdvanced,
        FederationBarkCustodyProtocol::Musig2,
        loc0,
        intent.sighash,
        wrong_transcript,
    );
    wrong_typed.reference.attempt = retry_attempt;
    assert!(
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            retry_attempt,
            None,
            &adapter,
            server_pubkey,
            &wrong_typed,
        )
        .is_err(),
        "unrelated attempt session ID must still be rejected"
    );
}

#[test]
fn emergency_exit_retry_requires_advanced_custody_attempt() {
    let server_pubkey = SecretKey::from_slice(&[0x11; 32])
        .expect("sk")
        .public_key(&Secp256k1::new());
    let (config, adapter) = test_adapter_and_config(server_pubkey);
    let loc0 = FederationBarkVtxoLocator::vtxo_custody(0);
    let key0 = adapter
        .derive(BarkKeyLocator::vtxo(loc0.index))
        .expect("k0")
        .public_key();
    let vtxo0 = test_vtxo(key0, server_pubkey, 50_000, 0x39);
    let dest_script = ScriptBuf::new_p2tr_tweaked(
        bitcoin::key::TweakedPublicKey::dangerous_assume_tweaked(key0.x_only_public_key().0),
    );
    let (plan, plan_commitment) = build_exit_plan(&[vtxo0], &[loc0], dest_script);
    let model = EmergencyExitDrainModel::from_plan(&plan, &adapter, server_pubkey).expect("model");
    let tip_height = 850_u32;
    let lock_time = absolute::LockTime::from_height(tip_height).expect("lock time");
    let output_value_sat = model
        .expected_pass2_output_sat(lock_time)
        .expect("pass2 output");
    let entry = &model.entries[0];
    let sighash = model
        .compute_input_sighash(0, lock_time, output_value_sat)
        .expect("sighash");
    let mut inner_auth = plan_commitment.to_bytes().to_vec();
    inner_auth.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
    inner_auth.extend_from_slice(&entry.vtxo.id().to_bytes());
    inner_auth.extend_from_slice(&entry.vtxo.amount().to_sat().to_be_bytes());
    inner_auth.extend_from_slice(&entry.clause.pubkey().serialize());
    inner_auth.extend_from_slice(entry.clause.tapscript().as_bytes());
    inner_auth.extend_from_slice(&entry.clause.control_block(&entry.vtxo).serialize());
    inner_auth.extend_from_slice(&sighash);

    let drain_params = EmergencyExitDrainParams {
        lock_time_height: tip_height,
        output_value_sat,
    };
    let retry_attempt = 2_u32;

    // Stale attempt-1 session ID must be rejected when authorization_attempt is 2.
    let stale_ctx =
        CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt).expect("ctx1");
    let stale_session = stale_ctx.derive_session_id(30, 0, 0, &inner_auth);
    let stale_transcript = build_schnorr_exit_transcript(
        &inner_auth,
        stale_session,
        entry.input.locator.index,
        sighash,
        9,
        drain_params,
    );
    let mut stale_typed = build_bark_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        FederationBarkSemanticPhase::SigningAttemptAdvanced,
        FederationBarkCustodyProtocol::Frost,
        entry.input.locator,
        sighash,
        stale_transcript,
    );
    stale_typed.reference.attempt = retry_attempt;
    assert!(
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            retry_attempt,
            None,
            &adapter,
            server_pubkey,
            &stale_typed,
        )
        .is_err(),
        "stale attempt-1 session ID must be rejected for EmergencyExit retry"
    );

    // Propagated attempt-2 session ID succeeds cleanly.
    let retry_ctx =
        CustodySessionContext::new(plan.action_id.to_bytes(), retry_attempt).expect("ctx2");
    let retry_session = retry_ctx.derive_session_id(30, 0, 0, &inner_auth);
    let retry_transcript = build_schnorr_exit_transcript(
        &inner_auth,
        retry_session,
        entry.input.locator.index,
        sighash,
        9,
        drain_params,
    );
    let mut retry_typed = build_bark_auth(
        &config,
        &adapter,
        &plan,
        plan_commitment,
        FederationBarkSemanticPhase::SigningAttemptAdvanced,
        FederationBarkCustodyProtocol::Frost,
        entry.input.locator,
        sighash,
        retry_transcript,
    );
    retry_typed.reference.attempt = retry_attempt;
    validate_bark_signing_transcript(
        &plan,
        plan_commitment,
        retry_attempt,
        None,
        &adapter,
        server_pubkey,
        &retry_typed,
    )
    .expect("propagated attempt-2 session ID must succeed for EmergencyExit retry");
}
