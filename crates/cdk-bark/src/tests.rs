use std::collections::BTreeMap;
use std::str::FromStr;

use bark::custody::{
    CustodySessionId, KeySourceDescriptor, SchnorrSigningRequest, VtxoCustody, VtxoKeyLocator,
    VtxoSigningOperation,
};
use bark::{Config as BarkConfig, WalletProperties, WalletSeed};
use bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
use bitcoin::Network;
use cashu::MintUrl;
use cdk_bitcoin_wallet::{
    ChainSource, EsploraConfig, FederatedChainSourceDescriptor, FederatedChainSourceScope,
};
use cdk_common::federation::FederationApplicationDigest;
use cdk_common::federation::{
    FederationCheckpointKind, FederationCheckpointQuorum, FederationCheckpointSignature,
    FederationConfig, FederationConfigDigest, FederationDkgCeremonyId,
    FederationFinalizedItemDigest, FederationFrostApplicationConfig, FederationFrostDkgContext,
    FederationFrostRootPublicConfig, FederationFrostRootRecord, FederationFrostWalletConfig,
    FederationId, FederationJournalDigest, FederationMaterializedStateDigest,
    FederationOnchainConfirmationPolicy, FederationOperationId, FederationOperationSignature,
    MemberConfigPrivate, MemberConfigPublic, MemberId, ThresholdParams,
    VerifiedFederationCheckpointQuorum, FEDERATION_CHECKPOINT_VERSION,
};
use cdk_common::SecretKey as CdkSecretKey;
use cdk_common::{Amount, CurrencyUnit};
use cdk_federation_bark::{
    ark_server_commitment, federation_bark_application, federation_bark_frost_applications,
    federation_bark_next_actor, federation_bark_signer_set_for_attempt, payment_hash_for_preimage,
    preimage_commitment, FederationBarkActionId, FederationBarkEvidenceAttestation,
    FederationBarkEvidenceAttestationRequest, FederationBarkEvidenceAttestationResponse,
    FederationBarkEvidenceBinding, FederationBarkEvidenceCertificate, FederationBarkEvidencePhase,
    FederationBarkFrostApplicationConfig, FederationBarkMemberObservation,
    FederationBarkObservationStatus, FederationBarkPolicyConfig,
    FederationBarkPrepareReceiveSecretRequest, FederationBarkReceiveAntiDosPolicy,
    FederationBarkReceiveIntent, FederationBarkReceiveProof, FederationBarkReceiveSecretBinding,
    FederationBarkRecoveryApplicationConfig, FederationBarkRecoverySetupConfig, FederationBarkUnit,
    FederationBarkVtxoLocator, FEDERATION_BARK_OPERATION_VERSION,
    FEDERATION_MAX_BARK_EVIDENCE_ATTESTATION_REQUEST_BYTES,
};
use cdk_frost::rand_core::SeedableRng;
use cdk_frost::{advance_dkg, finish_dkg, start_dkg, SecretEncryptionKey};
use rand_chacha::ChaCha20Rng;

use crate::runtime::validate_wallet_properties;
use crate::{
    CdkFrostVtxoCustody, Error, FederatedBarkLimits, FederatedBarkLocalBindings,
    FederatedBarkLocalConfig, FederatedBarkMaintenanceControls,
    FederatedBarkReceiveSecretAcceptedRef, FederatedBarkReceiveSecretEncryptionKey,
    FederatedBarkReceiveSecretStore, FederatedBarkReceiveSecretStoreConfig,
    FederatedBarkRecoveryLocalConfig, FederatedBarkStoreAvailability, ValidatedFederatedBarkConfig,
    FEDERATED_BARK_RECEIVE_SECRET_ORPHAN_RETENTION_SECONDS,
};

fn member(id: u16) -> MemberId {
    MemberId::new(id).expect("member")
}

fn public_key(seed: u8) -> PublicKey {
    SecretKey::from_slice(&[seed; 32])
        .expect("secret")
        .public_key(&Secp256k1::new())
}

fn base_config() -> FederationConfig {
    let members = (1..=3)
        .map(|id| {
            let secret = CdkSecretKey::from_slice(&[id as u8; 32]).expect("identity secret");
            (
                member(id),
                MemberConfigPublic {
                    member_id: member(id),
                    public_mint_url: MintUrl::from_str(&format!("https://mint{id}.example.com"))
                        .expect("mint URL"),
                    federation_api_url: MintUrl::from_str(&format!(
                        "https://federation{id}.example.com"
                    ))
                    .expect("federation URL"),
                    identity_public_key: secret.public_key(),
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    FederationConfig::new(
        cdk_common::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        ThresholdParams::new(3, 2, 2).expect("threshold"),
        members,
        Vec::new(),
    )
    .expect("config")
}

fn root_record(config: &FederationConfig) -> FederationFrostRootRecord {
    let context =
        FederationFrostDkgContext::new(config, FederationDkgCeremonyId::from_bytes([41; 32]), 1)
            .expect("context");
    let frost_context = context.to_frost_context().expect("FROST context");
    let mut rng = ChaCha20Rng::from_seed([42; 32]);
    let mut round1_secrets = BTreeMap::new();
    let mut round1_packages = BTreeMap::new();
    for id in 1..=3 {
        let frost_member = cdk_frost::MemberId::new(id).expect("FROST member");
        let (secret, package) =
            start_dkg(frost_context.clone(), frost_member, &mut rng).expect("round one");
        round1_secrets.insert(id, secret);
        round1_packages.insert(id, package);
    }
    let mut round2_secrets = BTreeMap::new();
    let mut round2_packages = BTreeMap::new();
    for id in 1..=3 {
        let received = round1_packages
            .iter()
            .filter(|(peer, _)| **peer != id)
            .map(|(_, package)| package.clone());
        let (secret, outgoing) = advance_dkg(
            round1_secrets.remove(&id).expect("round-one secret"),
            received,
        )
        .expect("round two");
        round2_secrets.insert(id, secret);
        round2_packages.insert(id, outgoing);
    }
    let id = 1;
    let frost_member = cdk_frost::MemberId::new(id).expect("FROST member");
    let received_round1 = round1_packages
        .iter()
        .filter(|(peer, _)| **peer != id)
        .map(|(_, package)| package.clone());
    let received_round2 =
        round2_packages
            .iter()
            .filter(|(peer, _)| **peer != id)
            .map(|(_, outgoing)| {
                outgoing
                    .get(&frost_member)
                    .expect("round-two contribution")
                    .clone()
            });
    let root = finish_dkg(
        round2_secrets.remove(&id).expect("round-two secret"),
        received_round1,
        received_round2,
    )
    .expect("finished root");
    let encryption = SecretEncryptionKey::new([91; 32]).expect("encryption key");
    let encrypted = root.seal(&encryption, &mut rng).expect("sealed root");
    FederationFrostRootRecord {
        context,
        member_id: member(id),
        public_package: root.public().encode(),
        encrypted_root_share: encrypted.to_bytes(),
    }
}

fn policy() -> FederationBarkPolicyConfig {
    FederationBarkPolicyConfig::new(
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
    .expect("policy")
}

fn federated_config() -> FederationConfig {
    let mut config = base_config();
    let root = FederationFrostRootPublicConfig::from_dkg_record(&config, &root_record(&config))
        .expect("public root");
    let onchain = FederationFrostApplicationConfig::new_cdk_onchain(
        &config,
        &root,
        1,
        Network::Regtest,
        FederationOnchainConfirmationPolicy::new(2).expect("confirmations"),
        1,
    )
    .expect("onchain application");
    let bark = FederationBarkFrostApplicationConfig::new(
        &config,
        &root,
        1,
        Network::Regtest,
        public_key(72),
        policy(),
    )
    .expect("Bark application");
    let recovery = FederationBarkRecoveryApplicationConfig::new(
        &config,
        &root,
        FederationBarkRecoverySetupConfig {
            application_key_epoch: 1,
            network: Network::Regtest,
            minimum_confirmations: 2,
            fee_policy_version: 1,
        },
    )
    .expect("Bark recovery application");
    let applications = federation_bark_frost_applications(&config, &root, bark, recovery)
        .expect("Bark applications");
    config.frost_wallet = Some(
        FederationFrostWalletConfig::new(&config, root, Some(onchain), applications)
            .expect("wallet config"),
    );
    config.validate().expect("federated config");
    config
}

fn bark_application(config: &FederationConfig) -> FederationBarkFrostApplicationConfig {
    federation_bark_application(config)
        .expect("valid Bark application")
        .expect("Bark application")
}

fn replace_bark_application(
    config: &mut FederationConfig,
    application: FederationBarkFrostApplicationConfig,
) {
    let extension = application.extension();
    config
        .frost_wallet
        .as_mut()
        .expect("wallet")
        .extension_applications
        .insert(application.application_id(), extension);
}

#[test]
fn bark_signer_attempts_rotate_deterministically_without_repeating() {
    let config = federated_config();
    assert_eq!(
        federation_bark_signer_set_for_attempt(&config, 1).expect("first attempt"),
        vec![member(1), member(2)]
    );
    assert_eq!(
        federation_bark_signer_set_for_attempt(&config, 2).expect("second attempt"),
        vec![member(2), member(3)]
    );
    assert_eq!(
        federation_bark_signer_set_for_attempt(&config, 3).expect("third attempt"),
        vec![member(1), member(3)]
    );
    assert!(federation_bark_signer_set_for_attempt(&config, 4).is_err());
    assert_eq!(
        federation_bark_next_actor(&config, member(1)).expect("second actor"),
        member(2)
    );
    assert_eq!(
        federation_bark_next_actor(&config, member(2)).expect("third actor"),
        member(3)
    );
    assert_eq!(
        federation_bark_next_actor(&config, member(3)).expect("wrapped actor"),
        member(1)
    );
}

fn local_config(config: &FederationConfig) -> FederatedBarkLocalConfig {
    let application = bark_application(config);
    let mut bark = BarkConfig::network_default(Network::Regtest);
    bark.server_address = "https://operator:credential@ark.example.invalid".to_string();
    bark.esplora_address = Some("https://chain-secret.example.invalid".to_string());
    bark.vtxo_refresh_expiry_threshold = application.policy().refresh_before_expiry_blocks;
    bark.vtxo_exit_margin = u16::try_from(application.policy().emergency_exit_before_expiry_blocks)
        .expect("test exit margin");
    bark.htlc_recv_claim_delta =
        u16::try_from(application.policy().minimum_incoming_cltv_delta).expect("test CLTV");
    FederatedBarkLocalConfig {
        enabled: true,
        bindings: FederatedBarkLocalBindings {
            federation_id: config.federation_id,
            network: application.network(),
            ark_server_public_key: PublicKey::from_slice(&application.ark_server_public_key())
                .expect("server key"),
            root_key_epoch: application.root_key_epoch(),
            application_id: application.application_id(),
            application_key_epoch: application.application_key_epoch(),
            threshold: application.threshold(),
            members: config.members.keys().copied().collect(),
            policy: application.policy().clone(),
            unit: CurrencyUnit::Sat,
        },
        bark,
        data_directory: "/private/operator/secret-wallet-path".into(),
        operational_seed: WalletSeed::new_from_seed(Network::Regtest, &[83; 64]),
        create_if_missing: true,
        stores: FederatedBarkStoreAvailability {
            frost_protocol_store: true,
            receive_secret_store: true,
        },
        receive_secret_store: FederatedBarkReceiveSecretStoreConfig {
            database_path: "/private/operator/receive-secrets.redb".into(),
            encryption_key: std::sync::Arc::new(
                FederatedBarkReceiveSecretEncryptionKey::new([85; 32]).expect("receive-secret key"),
            ),
        },
        limits: FederatedBarkLimits::new(1, 1_000_000).expect("limits"),
        maintenance: FederatedBarkMaintenanceControls::default(),
        recovery: FederatedBarkRecoveryLocalConfig {
            chain_source: ChainSource::Esplora(EsploraConfig {
                url: "https://chain.example.invalid".to_string(),
                parallel_requests: 1,
                request_timeout_secs: 1,
                max_retries: 0,
            }),
            storage_root: "/private/operator/recovery-wallet".into(),
            sync_interval: std::time::Duration::from_secs(1),
            observation_source: FederatedChainSourceDescriptor::new(
                FederatedChainSourceScope::Independent,
                "test-source",
            )
            .expect("observation source"),
        },
    }
}

fn validates(config: &FederationConfig, local: &FederatedBarkLocalConfig) -> Result<(), Error> {
    ValidatedFederatedBarkConfig::validate(true, config, local).map(|_| ())
}

#[test]
fn maintenance_controls_default_to_refresh_only() {
    let controls = FederatedBarkMaintenanceControls::default();
    assert!(controls.automatic_refresh);
    assert!(!controls.automatic_emergency_exit);

    let config = federated_config();
    let local = local_config(&config);
    assert_eq!(local.maintenance, controls);
    validates(&config, &local).expect("refresh-only maintenance controls");
}

#[tokio::test]
async fn accepted_scope_derives_bark_keys_and_custody_stays_fail_closed() {
    let config = federated_config();
    let local = local_config(&config);
    let validated =
        ValidatedFederatedBarkConfig::validate(true, &config, &local).expect("validated");
    let custody = CdkFrostVtxoCustody::new(validated.clone());
    validated
        .validate_descriptor(&custody.descriptor())
        .expect("descriptor");
    let derived = custody
        .derive_public_key(VtxoKeyLocator { index: 19 })
        .expect("derived");
    let expected = validated
        .public_adapter()
        .derive(cdk_frost::bark::BarkKeyLocator::vtxo(19))
        .expect("expected");
    assert_eq!(derived.public_key, expected.public_key());
    assert!(custody
        .sign_schnorr(SchnorrSigningRequest {
            session_id: CustodySessionId::from_bytes([7; 32]).expect("session"),
            locator: VtxoKeyLocator { index: 19 },
            message: [8; 32],
            operation: VtxoSigningOperation::LightningSend,
            authorization: vec![9; 32],
        })
        .await
        .is_err());
    let debug = format!("{local:?} {custody:?} {validated:?}");
    for secret in [
        "operator:credential",
        "chain-secret",
        "secret-wallet-path",
        "83838383",
    ] {
        assert!(!debug.contains(secret));
    }
}

#[test]
fn startup_rejects_every_member_local_binding_mismatch_before_io() {
    let config = federated_config();
    let baseline = local_config(&config);
    validates(&config, &baseline).expect("baseline");

    let mut cases: Vec<(&'static str, FederatedBarkLocalConfig)> = Vec::new();
    let mut local = baseline.clone();
    local.bindings.federation_id = FederationId::from_bytes([99; 32]);
    cases.push(("federation_id", local));
    let mut local = baseline.clone();
    local.bindings.network = Network::Bitcoin;
    cases.push(("network", local));
    let mut local = baseline.clone();
    local.bindings.ark_server_public_key = public_key(73);
    cases.push(("ark_server_public_key", local));
    let mut local = baseline.clone();
    local.bindings.root_key_epoch += 1;
    cases.push(("root_key_epoch", local));
    let mut local = baseline.clone();
    local.bindings.application_id =
        cdk_common::federation::FederationFrostApplicationId::from_bytes([74; 32])
            .expect("application id");
    cases.push(("application_id", local));
    let mut local = baseline.clone();
    local.bindings.application_key_epoch += 1;
    cases.push(("application_key_epoch", local));
    let mut local = baseline.clone();
    local.bindings.threshold += 1;
    cases.push(("threshold", local));
    let mut local = baseline.clone();
    local.bindings.members.remove(&member(3));
    cases.push(("member_roster", local));
    let mut local = baseline.clone();
    local.bindings.policy.maximum_outgoing_base_fee_sat += 1;
    cases.push(("policy", local));
    let mut local = baseline.clone();
    local.bark.vtxo_refresh_expiry_threshold += 1;
    cases.push(("refresh_before_expiry_blocks", local));
    let mut local = baseline.clone();
    local.bark.vtxo_exit_margin += 1;
    cases.push(("emergency_exit_before_expiry_blocks", local));
    let mut local = baseline.clone();
    local.bark.htlc_recv_claim_delta -= 1;
    cases.push(("minimum_incoming_cltv_delta", local));

    for (field, local) in cases {
        assert!(matches!(
            validates(&config, &local),
            Err(Error::ConfigMismatch { field: actual }) if actual == field
        ));
    }

    let mut local = baseline.clone();
    local.enabled = false;
    assert!(matches!(validates(&config, &local), Err(Error::Disabled)));
    assert!(matches!(
        ValidatedFederatedBarkConfig::validate(false, &config, &baseline),
        Err(Error::FederationRequired)
    ));
    let mut local = baseline.clone();
    local.bindings.unit = CurrencyUnit::Msat;
    assert!(matches!(
        validates(&config, &local),
        Err(Error::UnsupportedUnit)
    ));
    let mut local = baseline.clone();
    local.stores.frost_protocol_store = false;
    assert!(matches!(
        validates(&config, &local),
        Err(Error::MissingFrostProtocolStore)
    ));
    let mut local = baseline.clone();
    local.stores.receive_secret_store = false;
    assert!(matches!(
        validates(&config, &local),
        Err(Error::MissingReceiveSecretStore)
    ));
    let mut local = baseline.clone();
    local.bark.esplora_address = None;
    assert!(matches!(
        validates(&config, &local),
        Err(Error::InvalidChainSource)
    ));
    let mut local = baseline.clone();
    local.bark.bitcoind_address = Some("http://bitcoind.invalid".to_string());
    assert!(matches!(
        validates(&config, &local),
        Err(Error::InvalidChainSource)
    ));
}

#[test]
fn production_v1_rejects_receive_fees_and_anti_dos_modes_it_does_not_implement() {
    let baseline = federated_config();

    let mut config = baseline.clone();
    let base_app = bark_application(&config);
    let root = config.frost_wallet.as_ref().expect("wallet").root.clone();
    let ark_server =
        PublicKey::from_slice(&base_app.ark_server_public_key()).expect("server public key");
    let mut policy = base_app.policy().clone();
    policy.receive_base_fee_sat = 1;
    let application = FederationBarkFrostApplicationConfig::new(
        &config,
        &root,
        base_app.application_key_epoch(),
        base_app.network(),
        ark_server,
        policy.clone(),
    )
    .expect("mutated policy app");
    let mut local = local_config(&baseline);
    local.bindings.policy = policy;
    replace_bark_application(&mut config, application);
    assert!(matches!(
        validates(&config, &local),
        Err(Error::UnsupportedReceivePolicy)
    ));

    let mut config = baseline.clone();
    let mut policy = base_app.policy().clone();
    policy.receive_anti_dos = FederationBarkReceiveAntiDosPolicy::ProtectedToken;
    let application = FederationBarkFrostApplicationConfig::new(
        &config,
        &root,
        base_app.application_key_epoch(),
        base_app.network(),
        ark_server,
        policy.clone(),
    )
    .expect("mutated anti-dos app");
    let mut local = local_config(&baseline);
    local.bindings.policy = policy;
    replace_bark_application(&mut config, application);
    assert!(matches!(
        validates(&config, &local),
        Err(Error::UnsupportedReceivePolicy)
    ));
}

#[test]
fn persisted_wallet_properties_require_exact_frost_descriptor_and_operational_seed() {
    let config = federated_config();
    let local = local_config(&config);
    let validated =
        ValidatedFederatedBarkConfig::validate(true, &config, &local).expect("validated");
    let descriptor = CdkFrostVtxoCustody::new(validated.clone()).descriptor();
    let mailbox = public_key(75);
    let properties = WalletProperties {
        network: Network::Regtest,
        fingerprint: local.operational_seed.fingerprint(),
        key_source: Some(descriptor.clone()),
        server_pubkey: Some(validated.ark_server_public_key()),
        server_mailbox_pubkey: Some(mailbox),
    };
    validate_wallet_properties(
        &properties,
        Network::Regtest,
        local.operational_seed.fingerprint(),
        &descriptor,
        validated.ark_server_public_key(),
    )
    .expect("matching properties");

    let mut wrong = properties.clone();
    wrong.key_source = Some(KeySourceDescriptor::local(&local.operational_seed));
    assert!(matches!(
        validate_wallet_properties(
            &wrong,
            Network::Regtest,
            local.operational_seed.fingerprint(),
            &descriptor,
            validated.ark_server_public_key(),
        ),
        Err(Error::StandaloneCustodyForbidden)
    ));
    assert!(matches!(
        validated.validate_descriptor(wrong.key_source.as_ref().expect("descriptor")),
        Err(Error::StandaloneCustodyForbidden)
    ));

    let mut wrong = properties.clone();
    wrong.server_pubkey = Some(public_key(76));
    assert!(matches!(
        validate_wallet_properties(
            &wrong,
            Network::Regtest,
            local.operational_seed.fingerprint(),
            &descriptor,
            validated.ark_server_public_key(),
        ),
        Err(Error::ConfigMismatch {
            field: "ark_server_public_key"
        })
    ));

    let mut wrong = properties;
    wrong.fingerprint = WalletSeed::new_from_seed(Network::Regtest, &[84; 64]).fingerprint();
    assert!(matches!(
        validate_wallet_properties(
            &wrong,
            Network::Regtest,
            local.operational_seed.fingerprint(),
            &descriptor,
            validated.ark_server_public_key(),
        ),
        Err(Error::ConfigMismatch {
            field: "operational_seed"
        })
    ));
}

#[test]
fn missing_bark_application_and_invalid_limits_fail_closed() {
    let mut config = federated_config();
    let local = local_config(&config);
    let application_id = bark_application(&config).application_id();
    config
        .frost_wallet
        .as_mut()
        .expect("wallet")
        .extension_applications
        .remove(&application_id);
    assert!(matches!(
        validates(&config, &local),
        Err(Error::InvalidPublicConfig | Error::MissingApplication)
    ));
    assert!(matches!(
        FederatedBarkLimits::new(0, 10),
        Err(Error::InvalidLimits)
    ));
    assert!(matches!(
        FederatedBarkLimits::new(11, 10),
        Err(Error::InvalidLimits)
    ));
}

fn private_member(config: &FederationConfig, id: u16) -> MemberConfigPrivate {
    MemberConfigPrivate {
        federation_id: Some(config.federation_id),
        member_id: member(id),
        identity_secret_key: CdkSecretKey::from_slice(&[id as u8; 32]).expect("identity secret"),
        keyset_secret_shares: BTreeMap::new(),
        setup_transcript_hash: config
            .setup_transcript
            .as_ref()
            .map(|transcript| transcript.transcript_hash),
    }
}

fn receive_binding(
    config: &FederationConfig,
    action_seed: u8,
    preimage: &[u8; 32],
) -> FederationBarkReceiveSecretBinding {
    let application = bark_application(config);
    FederationBarkReceiveSecretBinding {
        version: cdk_federation_bark::FEDERATION_BARK_RECEIVE_SECRET_VERSION,
        federation_id: config.federation_id,
        action_id: FederationBarkActionId::from_bytes([action_seed; 32]).expect("action"),
        quote: format!("receive-secret-quote-{action_seed}"),
        actor: member(1),
        cashu_amount: Amount::from(100),
        gross_amount: Amount::from(100),
        receive_fee: Amount::ZERO,
        minimum_net_amount: Amount::from(100),
        unit: FederationBarkUnit::Sat,
        description_hash: cdk_federation_bark::federation_bark_description_hash(None)
            .expect("description commitment"),
        payment_hash: payment_hash_for_preimage(preimage).expect("payment hash"),
        preimage_commitment: preimage_commitment(preimage).expect("preimage commitment"),
        destination: FederationBarkVtxoLocator::vtxo_custody(u32::from(action_seed)),
        mailbox_scope: cdk_federation_bark::federation_bark_mailbox_scope(
            &application.ark_server_public_key(),
        )
        .expect("mailbox commitment"),
        mailbox_id: application.ark_server_public_key(),
        ark_server: ark_server_commitment(&application.ark_server_public_key())
            .expect("Ark commitment"),
        network: application.network(),
        minimum_cltv_delta: application.policy().minimum_incoming_cltv_delta,
        fee_policy_version: 1,
        anti_dos_policy_version: 1,
        receive_proof: FederationBarkReceiveProof::NoProof,
        expires_at: 1_900_000_000,
    }
}

fn evidence_observation(
    config: &FederationConfig,
    action_seed: u8,
    observer: MemberId,
    result_seed: u8,
) -> FederationBarkMemberObservation {
    let application = bark_application(config);
    FederationBarkMemberObservation {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: FederationBarkActionId::from_bytes([action_seed; 32]).expect("action"),
        quote: Some(format!("evidence-quote-{action_seed}")),
        observer,
        observation_epoch: 1,
        source_scope: ark_server_commitment(&application.ark_server_public_key())
            .expect("Ark scope"),
        payment_hash: Some(
            cdk_federation_bark::FederationBarkDigest::from_bytes([61; 32]).expect("payment hash"),
        ),
        status: FederationBarkObservationStatus::Accepted,
        amount: Amount::from(100),
        fee: Amount::ZERO,
        result_hash: cdk_federation_bark::FederationBarkDigest::from_bytes([result_seed; 32])
            .expect("result hash"),
    }
}

#[test]
fn evidence_certificate_requires_exact_independent_signatures() {
    let config = federated_config();
    let observation = evidence_observation(&config, 31, member(1), 71);
    let binding = FederationBarkEvidenceBinding::from_observation(
        &config,
        FederationBarkEvidencePhase::ReceiveHtlcsReady,
        FederationOperationId::from_bytes([72; 32]),
        1,
        &observation,
    )
    .expect("binding");
    let first = FederationBarkEvidenceAttestation::new_signed(
        &binding,
        &config,
        &private_member(&config, 1),
    )
    .expect("first attestation");
    let second = FederationBarkEvidenceAttestation::new_signed(
        &binding,
        &config,
        &private_member(&config, 2),
    )
    .expect("second attestation");
    let third = FederationBarkEvidenceAttestation::new_signed(
        &binding,
        &config,
        &private_member(&config, 3),
    )
    .expect("third attestation");
    let certificate =
        FederationBarkEvidenceCertificate::new(binding.clone(), vec![second, first], &config, 2)
            .expect("certificate");
    assert_eq!(
        certificate.signers().collect::<Vec<_>>(),
        vec![member(1), member(2)]
    );
    certificate.verify(&config, 2).expect("valid certificate");
    let fallback_certificate =
        FederationBarkEvidenceCertificate::new(binding.clone(), vec![third, second], &config, 2)
            .expect("fallback certificate");
    assert_ne!(certificate.attestations, fallback_certificate.attestations);
    assert_eq!(
        certificate.certificate_id().expect("certificate ID"),
        fallback_certificate
            .certificate_id()
            .expect("fallback certificate ID")
    );
    assert!(certificate.verify(&config, 3).is_err());
    assert!(
        FederationBarkEvidenceCertificate::new(binding.clone(), vec![first], &config, 2,).is_err()
    );
    assert!(FederationBarkEvidenceCertificate::new(
        binding.clone(),
        vec![first, first],
        &config,
        2,
    )
    .is_err());

    let request = FederationBarkEvidenceAttestationRequest::new(binding.clone(), first);
    request
        .validate(&config, member(1))
        .expect("authenticated sender");
    assert!(request.validate(&config, member(2)).is_err());
    request
        .validate_relayed(&config, member(2))
        .expect("authenticated member may relay a signed attestation");
    assert!(request.validate_relayed(&config, member(6)).is_err());
    let response =
        FederationBarkEvidenceAttestationResponse::new(&binding, second.signer).expect("response");
    response
        .validate(&config, &binding, member(2))
        .expect("valid response");
    assert_eq!(response.attestation_signer, member(2));
    assert_eq!(
        response.certificate_id,
        binding.certificate_id().expect("id")
    );
    assert!(response.validate(&config, &binding, member(1)).is_err());
    let request_bytes = serde_json::to_vec(&request).expect("request serialization");
    let response_bytes = serde_json::to_vec(&response).expect("response serialization");
    assert!(request_bytes.len() <= FEDERATION_MAX_BARK_EVIDENCE_ATTESTATION_REQUEST_BYTES);
    assert!(response_bytes.len() <= FEDERATION_MAX_BARK_EVIDENCE_ATTESTATION_REQUEST_BYTES);
}

#[test]
fn outgoing_success_certificate_requires_a_succeeded_result() {
    let config = federated_config();
    let mut observation = evidence_observation(&config, 36, member(1), 76);
    assert!(FederationBarkEvidenceBinding::from_observation(
        &config,
        FederationBarkEvidencePhase::SendSucceeded,
        FederationOperationId::from_bytes([77; 32]),
        1,
        &observation,
    )
    .is_err());

    observation.status = FederationBarkObservationStatus::Succeeded;
    observation.fee = Amount::from(2);
    let binding = FederationBarkEvidenceBinding::from_observation(
        &config,
        FederationBarkEvidencePhase::SendSucceeded,
        FederationOperationId::from_bytes([77; 32]),
        1,
        &observation,
    )
    .expect("outgoing success binding");
    let attestations = [1, 2]
        .map(|id| {
            FederationBarkEvidenceAttestation::new_signed(
                &binding,
                &config,
                &private_member(&config, id),
            )
            .expect("outgoing success attestation")
        })
        .to_vec();
    FederationBarkEvidenceCertificate::new(binding, attestations, &config, 2)
        .expect("outgoing success certificate")
        .verify(&config, 2)
        .expect("valid outgoing success certificate");
}

#[test]
fn evidence_certificate_rejects_every_signed_binding_mutation() {
    let config = federated_config();
    let observation = evidence_observation(&config, 41, member(1), 81);
    let binding = FederationBarkEvidenceBinding::from_observation(
        &config,
        FederationBarkEvidencePhase::ReceiveHtlcsReady,
        FederationOperationId::from_bytes([82; 32]),
        1,
        &observation,
    )
    .expect("binding");
    let attestations = [1, 2]
        .map(|id| {
            FederationBarkEvidenceAttestation::new_signed(
                &binding,
                &config,
                &private_member(&config, id),
            )
            .expect("attestation")
        })
        .to_vec();
    let certificate =
        FederationBarkEvidenceCertificate::new(binding.clone(), attestations, &config, 2)
            .expect("certificate");
    let assert_binding_rejected = |mutated: FederationBarkEvidenceBinding| {
        let mut candidate = certificate.clone();
        candidate.binding = mutated;
        assert!(candidate.verify(&config, 2).is_err());
    };

    let mut mutated = binding.clone();
    mutated.version = mutated.version.saturating_add(1);
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.federation_id = FederationId::from_bytes([83; 32]);
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.config_digest = FederationConfigDigest::from_bytes([89; 32]);
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.application_key_epoch = mutated.application_key_epoch.saturating_add(1);
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.action_id = FederationBarkActionId::from_bytes([84; 32]).expect("action");
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.quote.push_str("-different");
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.phase = FederationBarkEvidencePhase::ReceiveClaimed;
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.evidence_operation_id = FederationOperationId::from_bytes([85; 32]);
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.payment_hash =
        cdk_federation_bark::FederationBarkDigest::from_bytes([86; 32]).expect("payment hash");
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.source_scope =
        cdk_federation_bark::FederationBarkDigest::from_bytes([87; 32]).expect("source scope");
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.status = FederationBarkObservationStatus::Succeeded;
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.amount = Amount::from(101);
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.fee = Amount::from(1);
    assert_binding_rejected(mutated);
    let mut mutated = binding.clone();
    mutated.evidence_digest =
        cdk_federation_bark::FederationBarkDigest::from_bytes([88; 32]).expect("evidence digest");
    assert_binding_rejected(mutated);
    let mut mutated = binding;
    mutated.attempt = mutated.attempt.saturating_add(1);
    assert_binding_rejected(mutated);

    let mut invalid_signature = certificate.clone();
    let mut signature_bytes = invalid_signature.attestations[0].signature.to_bytes();
    signature_bytes[0] ^= 1;
    invalid_signature.attestations[0].signature =
        FederationOperationSignature::from_slice(&signature_bytes).expect("signature bytes");
    assert!(invalid_signature.verify(&config, 2).is_err());

    let mut ineligible_signer = certificate;
    ineligible_signer.attestations[0].signer = member(4);
    assert!(ineligible_signer.verify(&config, 2).is_err());
}

#[test]
fn evidence_attestation_store_is_durable_idempotent_and_first_write_wins() {
    let config = federated_config();
    let observation = evidence_observation(&config, 32, member(1), 73);
    let binding = FederationBarkEvidenceBinding::from_observation(
        &config,
        FederationBarkEvidencePhase::ReceiveHtlcsReady,
        FederationOperationId::from_bytes([74; 32]),
        1,
        &observation,
    )
    .expect("binding");
    let first = FederationBarkEvidenceAttestation::new_signed(
        &binding,
        &config,
        &private_member(&config, 1),
    )
    .expect("first attestation");
    let second = FederationBarkEvidenceAttestation::new_signed(
        &binding,
        &config,
        &private_member(&config, 2),
    )
    .expect("second attestation");
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("evidence.redb");
    let key = std::sync::Arc::new(
        FederatedBarkReceiveSecretEncryptionKey::new([94; 32]).expect("storage key"),
    );
    let store =
        FederatedBarkReceiveSecretStore::open(&path, std::sync::Arc::clone(&key)).expect("store");
    store
        .persist_evidence_attestation(&binding, first, &config)
        .expect("first write");
    store
        .persist_evidence_attestation(&binding, first, &config)
        .expect("exact retry");
    store
        .persist_evidence_attestation(&binding, second, &config)
        .expect("second signer");
    let unrelated_observation = evidence_observation(&config, 33, member(3), 76);
    let unrelated_binding = FederationBarkEvidenceBinding::from_observation(
        &config,
        FederationBarkEvidencePhase::ReceiveHtlcsReady,
        FederationOperationId::from_bytes([77; 32]),
        1,
        &unrelated_observation,
    )
    .expect("unrelated binding");
    let unrelated = FederationBarkEvidenceAttestation::new_signed(
        &unrelated_binding,
        &config,
        &private_member(&config, 3),
    )
    .expect("unrelated attestation");
    store
        .persist_evidence_attestation(&unrelated_binding, unrelated, &config)
        .expect("unrelated write");
    assert_eq!(
        store
            .evidence_attestations(&binding, &config)
            .expect("attestations"),
        vec![first, second]
    );

    let conflicting_observation = evidence_observation(&config, 32, member(1), 75);
    let conflicting_binding = FederationBarkEvidenceBinding::from_observation(
        &config,
        FederationBarkEvidencePhase::ReceiveHtlcsReady,
        FederationOperationId::from_bytes([74; 32]),
        1,
        &conflicting_observation,
    )
    .expect("conflicting binding");
    let conflicting = FederationBarkEvidenceAttestation::new_signed(
        &conflicting_binding,
        &config,
        &private_member(&config, 1),
    )
    .expect("conflicting attestation");
    assert!(matches!(
        store.persist_evidence_attestation(&conflicting_binding, conflicting, &config),
        Err(Error::EvidenceAttestationConflict)
    ));
    drop(store);

    let reopened = FederatedBarkReceiveSecretStore::open(&path, key).expect("reopen store");
    assert_eq!(
        reopened
            .evidence_binding(binding.action_id, binding.phase, member(1), &config,)
            .expect("stored binding"),
        Some(binding.clone())
    );
    assert_eq!(
        reopened
            .evidence_attestations(&binding, &config)
            .expect("reopened attestations"),
        vec![first, second]
    );
}

fn terminal_checkpoint(
    config: &FederationConfig,
    operation_index: u64,
) -> VerifiedFederationCheckpointQuorum {
    let checkpoint = cdk_common::federation::FederationCheckpoint {
        version: FEDERATION_CHECKPOINT_VERSION,
        federation_id: config.federation_id,
        federation_config_digest: config.config_digest().expect("config digest"),
        kind: FederationCheckpointKind::Scheduled,
        scheduled_checkpoint_sequence: 1,
        scheduled_anchor_id: None,
        journal_next_index: operation_index + 1,
        journal_order_digest: FederationJournalDigest::from_bytes([101; 32]),
        finalized_next_item_index: operation_index + 1,
        finalized_item_digest: FederationFinalizedItemDigest::from_bytes([102; 32]),
        application_digest: FederationApplicationDigest::from_bytes([103; 32]),
        aleph_bft_session: 1,
        next_unit_finalization_index: 1,
        next_unit_index_by_member: config
            .members
            .keys()
            .copied()
            .map(|member| (member, 1))
            .collect(),
        materialized_state_digest: FederationMaterializedStateDigest::from_bytes([104; 32]),
    };
    let signatures = [1, 2]
        .into_iter()
        .map(|id| {
            FederationCheckpointSignature::new_signed(&checkpoint, &private_member(config, id))
                .expect("checkpoint signature")
        })
        .collect();
    FederationCheckpointQuorum::new(checkpoint, signatures)
        .verify(config)
        .expect("verified checkpoint")
}

#[test]
fn protected_receive_secret_is_persisted_acknowledged_recoverable_and_retained() {
    let config = federated_config();
    let directory = tempfile::tempdir().expect("temporary secret stores");
    let path = directory.path().join("member-two-receive-secrets.redb");
    let key = std::sync::Arc::new(
        FederatedBarkReceiveSecretEncryptionKey::new([91; 32]).expect("storage key"),
    );
    let store = FederatedBarkReceiveSecretStore::open(&path, std::sync::Arc::clone(&key))
        .expect("open secret store");
    let preimage = [42; 32];
    let binding = receive_binding(&config, 51, &preimage);
    let request =
        FederationBarkPrepareReceiveSecretRequest::new(binding.clone(), member(2), preimage);
    let private = private_member(&config, 2);

    let acknowledgement = store
        .prepare_receive_secret(&request, member(1), &config, &private, 1_000)
        .expect("persist before acknowledgement");
    acknowledgement
        .verify(&config, &binding)
        .expect("durable acknowledgement");
    let identical = store
        .prepare_receive_secret(&request, member(1), &config, &private, 2_000)
        .expect("exact retry");
    assert_eq!(identical, acknowledgement);
    assert_eq!(
        store
            .load_secret(&binding)
            .expect("decrypt receive secret")
            .as_bytes(),
        &preimage
    );
    let status = store
        .status(binding.action_id)
        .expect("secret status")
        .expect("stored secret");
    assert!(status.acknowledged);
    assert_eq!(status.received_at, 1_000);
    assert!(status.accepted.is_none());
    let resumable = store
        .find_by_quote(config.federation_id, &binding.quote)
        .expect("quote recovery lookup")
        .expect("resumable quote secret");
    assert_eq!(resumable.binding, binding);
    assert_eq!(resumable.acknowledgement, Some(acknowledgement));
    assert!(resumable.accepted.is_none());
    assert_eq!(resumable.secret.as_bytes(), &preimage);
    assert!(store
        .find_by_quote(config.federation_id, "unknown-quote")
        .expect("unknown quote lookup")
        .is_none());

    let debug = format!("{request:?} {store:?} {key:?}");
    assert!(!debug.contains(&cdk_common::util::hex::encode(preimage)));
    let backup = store.export_backup().expect("encrypted backup");
    assert!(!String::from_utf8_lossy(&backup).contains(&cdk_common::util::hex::encode(preimage)));
    let mut tampered_backup: serde_json::Value =
        serde_json::from_slice(&backup).expect("backup JSON");
    tampered_backup["records"][0]["received_at"] = serde_json::json!(999);
    let tampered_path = directory.path().join("tampered-receive-secrets.redb");
    let tampered_store =
        FederatedBarkReceiveSecretStore::open(&tampered_path, std::sync::Arc::clone(&key))
            .expect("open tampered restore store");
    assert!(tampered_store
        .import_backup(
            &serde_json::to_vec(&tampered_backup).expect("tampered backup bytes"),
            &config,
        )
        .is_err());

    let mut conflicting_binding = binding.clone();
    conflicting_binding.quote = "another-quote".to_string();
    let conflicting =
        FederationBarkPrepareReceiveSecretRequest::new(conflicting_binding, member(2), preimage);
    assert!(matches!(
        store.prepare_receive_secret(&conflicting, member(1), &config, &private, 2_000),
        Err(Error::ReceiveSecretConflict)
    ));

    let accepted = FederatedBarkReceiveSecretAcceptedRef {
        operation_id: FederationOperationId::from_bytes([61; 32]),
        operation_index: 7,
    };
    store
        .mark_intent_accepted(binding.action_id, accepted)
        .expect("retain accepted intent");
    assert_eq!(
        store
            .find_by_quote(config.federation_id, &binding.quote)
            .expect("accepted quote recovery")
            .expect("accepted resumable quote")
            .accepted,
        Some(accepted)
    );
    assert_eq!(
        store.cleanup(u64::MAX / 2, 30).expect("accepted cleanup"),
        0
    );
    let terminal_operation_id = FederationOperationId::from_bytes([62; 32]);
    let terminal_operation_index = 12;
    let checkpointed_at = 10_000;
    let checkpoint = terminal_checkpoint(&config, terminal_operation_index);
    store
        .mark_terminal_checkpointed(
            binding.action_id,
            terminal_operation_id,
            terminal_operation_index,
            &checkpoint,
            checkpointed_at,
        )
        .expect("terminal checkpoint");
    assert_eq!(store.cleanup(20_000, 30).expect("retained cleanup"), 0);

    let restore_path = directory.path().join("restored-receive-secrets.redb");
    let restored =
        FederatedBarkReceiveSecretStore::open(&restore_path, std::sync::Arc::clone(&key))
            .expect("open restored store");
    restored
        .import_backup(&backup, &config)
        .expect("restore encrypted backup");
    assert_eq!(
        restored
            .load_secret(&binding)
            .expect("restored secret")
            .as_bytes(),
        &preimage
    );
    restored
        .import_backup(&backup, &config)
        .expect("idempotent backup restore");

    let retention_seconds = 30 * 24 * 60 * 60;
    assert_eq!(
        store
            .cleanup(checkpointed_at + retention_seconds, 30)
            .expect("terminal cleanup"),
        1
    );
    assert!(store
        .status(binding.action_id)
        .expect("deleted status")
        .is_none());
}

#[test]
fn receive_secret_survives_crash_after_persistence_before_acknowledgement() {
    let config = federated_config();
    let directory = tempfile::tempdir().expect("temporary secret store");
    let path = directory.path().join("crash-boundary-receive-secrets.redb");
    let key = std::sync::Arc::new(
        FederatedBarkReceiveSecretEncryptionKey::new([92; 32]).expect("storage key"),
    );
    let store = FederatedBarkReceiveSecretStore::open(&path, std::sync::Arc::clone(&key))
        .expect("open secret store");
    let preimage = [43; 32];
    let binding = receive_binding(&config, 52, &preimage);
    let request =
        FederationBarkPrepareReceiveSecretRequest::new(binding.clone(), member(2), preimage);
    let mut rng = ChaCha20Rng::from_seed([93; 32]);

    assert!(store
        .persist_before_ack_for_test(&request, 3_000, &mut rng)
        .expect("commit encrypted record")
        .is_none());
    assert!(
        !store
            .status(binding.action_id)
            .expect("secret status")
            .expect("stored secret")
            .acknowledged
    );
    drop(store);

    let reopened = FederatedBarkReceiveSecretStore::open(&path, key).expect("reopen secret store");
    assert_eq!(
        reopened
            .load_secret(&binding)
            .expect("recover persisted secret")
            .as_bytes(),
        &preimage
    );
    let acknowledgement = reopened
        .prepare_receive_secret(
            &request,
            member(1),
            &config,
            &private_member(&config, 2),
            4_000,
        )
        .expect("complete acknowledgement after retry");
    acknowledgement
        .verify(&config, &binding)
        .expect("verify recovered acknowledgement");
    let status = reopened
        .status(binding.action_id)
        .expect("secret status")
        .expect("stored secret");
    assert!(status.acknowledged);
    assert_eq!(status.received_at, 3_000);
}

#[test]
fn orphan_cleanup_threshold_acknowledgements_and_replay_bindings_fail_closed() {
    let config = federated_config();
    let directory = tempfile::tempdir().expect("temporary secret stores");
    let preimage = [71; 32];
    let binding = receive_binding(&config, 72, &preimage);
    let mut acknowledgements = Vec::new();
    let mut stores = Vec::new();

    for id in 1..=2 {
        let store = FederatedBarkReceiveSecretStore::open(
            directory.path().join(format!("member-{id}.redb")),
            std::sync::Arc::new(
                FederatedBarkReceiveSecretEncryptionKey::new([id as u8 + 80; 32])
                    .expect("storage key"),
            ),
        )
        .expect("open member store");
        let request =
            FederationBarkPrepareReceiveSecretRequest::new(binding.clone(), member(id), preimage);
        acknowledgements.push(
            store
                .prepare_receive_secret(
                    &request,
                    member(1),
                    &config,
                    &private_member(&config, id),
                    100,
                )
                .expect("prepare member secret"),
        );
        stores.push(store);
    }
    acknowledgements.sort_by_key(|acknowledgement| acknowledgement.member);
    let intent = FederationBarkReceiveIntent {
        version: cdk_federation_bark::FEDERATION_BARK_OPERATION_VERSION,
        action_id: binding.action_id,
        quote: binding.quote.clone(),
        actor: binding.actor,
        cashu_amount: binding.cashu_amount,
        gross_amount: binding.gross_amount,
        receive_fee: binding.receive_fee,
        minimum_net_amount: binding.minimum_net_amount,
        unit: binding.unit,
        description_hash: binding.description_hash,
        description: None,
        payment_hash: binding.payment_hash,
        preimage_commitment: binding.preimage_commitment,
        secret_acknowledgements: acknowledgements.clone(),
        destination: binding.destination,
        mailbox_scope: binding.mailbox_scope,
        mailbox_id: binding.mailbox_id,
        ark_server: binding.ark_server,
        network: binding.network,
        minimum_cltv_delta: binding.minimum_cltv_delta,
        fee_policy_version: binding.fee_policy_version,
        anti_dos_policy_version: binding.anti_dos_policy_version,
        receive_proof: binding.receive_proof,
        expires_at: binding.expires_at,
    };
    intent
        .validate_secret_acknowledgements(&config)
        .expect("signature threshold");
    let accepted = FederatedBarkReceiveSecretAcceptedRef {
        operation_id: FederationOperationId::from_bytes([74; 32]),
        operation_index: 9,
    };
    for store in &stores {
        store
            .mark_intent_accepted(binding.action_id, accepted)
            .expect("retain threshold secret");
    }
    let surviving_member = stores.pop().expect("surviving member store");
    drop(stores);
    assert_eq!(
        surviving_member
            .load_secret(&binding)
            .expect("recover after invoice actor loss")
            .as_bytes(),
        &preimage
    );
    assert_eq!(
        surviving_member
            .cleanup(u64::MAX / 2, 30)
            .expect("accepted secret retention"),
        0
    );

    let orphan_preimage = [75; 32];
    let orphan_binding = receive_binding(&config, 76, &orphan_preimage);
    let orphan_store = FederatedBarkReceiveSecretStore::open(
        directory.path().join("orphan-member-three.redb"),
        std::sync::Arc::new(
            FederatedBarkReceiveSecretEncryptionKey::new([83; 32]).expect("storage key"),
        ),
    )
    .expect("open orphan store");
    orphan_store
        .prepare_receive_secret(
            &FederationBarkPrepareReceiveSecretRequest::new(
                orphan_binding.clone(),
                member(3),
                orphan_preimage,
            ),
            member(1),
            &config,
            &private_member(&config, 3),
            100,
        )
        .expect("prepare orphan secret");
    assert_eq!(
        orphan_store
            .cleanup(
                100 + FEDERATED_BARK_RECEIVE_SECRET_ORPHAN_RETENTION_SECONDS - 1,
                30,
            )
            .expect("pre-expiry cleanup"),
        0
    );
    assert_eq!(
        orphan_store
            .cleanup(
                100 + FEDERATED_BARK_RECEIVE_SECRET_ORPHAN_RETENTION_SECONDS,
                30,
            )
            .expect("orphan cleanup"),
        1
    );

    let mut insufficient = intent.clone();
    insufficient.secret_acknowledgements.pop();
    assert!(insufficient
        .validate_secret_acknowledgements(&config)
        .is_err());
    let mut forged = intent.clone();
    forged.secret_acknowledgements[0].member = member(3);
    forged
        .secret_acknowledgements
        .sort_by_key(|acknowledgement| acknowledgement.member);
    assert!(forged.validate_secret_acknowledgements(&config).is_err());
    let mut duplicated = intent.clone();
    duplicated.secret_acknowledgements[1] = duplicated.secret_acknowledgements[0];
    assert!(duplicated
        .validate_secret_acknowledgements(&config)
        .is_err());
    let mut replayed = intent;
    replayed.destination = FederationBarkVtxoLocator::vtxo_custody(99);
    assert!(replayed.validate_secret_acknowledgements(&config).is_err());
}

#[derive(Debug)]
struct MultiSessionMockCustodyClient {
    recorded_ordinals: std::sync::Mutex<Vec<(FederationBarkActionId, u32)>>,
    fail_action: Option<FederationBarkActionId>,
    aborted_sessions: std::sync::Mutex<Vec<cdk_frost::SigningSessionId>>,
    fail_commit_index: Option<usize>,
    commit_calls: std::sync::atomic::AtomicUsize,
}

impl MultiSessionMockCustodyClient {
    fn new(fail_action: Option<FederationBarkActionId>) -> Self {
        Self {
            recorded_ordinals: std::sync::Mutex::new(Vec::new()),
            fail_action,
            aborted_sessions: std::sync::Mutex::new(Vec::new()),
            fail_commit_index: None,
            commit_calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl crate::FederatedBarkCustodyClient for MultiSessionMockCustodyClient {
    async fn sign_frost(
        &self,
        _context: &cdk_frost::SigningSessionContext,
        _derivation: &cdk_frost::SigningDerivation,
        authorization: &cdk_frost::AuthorizationRequest,
    ) -> anyhow::Result<cdk_frost::AggregateSignature> {
        let auth = cdk_federation_bark::FederationBarkFrostAuthorization::from_bytes(
            authorization.payload(),
        )?;
        self.recorded_ordinals
            .lock()
            .expect("ordinals lock")
            .push((auth.reference.action_id, auth.reference.object_ordinal));
        if self.fail_action == Some(auth.reference.action_id) {
            anyhow::bail!("simulated signer failure");
        }
        let secp = Secp256k1::new();
        let keypair = bitcoin::secp256k1::Keypair::from_seckey_slice(&secp, &[7; 32])?;
        let message = bitcoin::secp256k1::Message::from_digest(auth.message);
        let signature = secp.sign_schnorr_no_aux_rand(&message, &keypair);
        Ok(cdk_frost::AggregateSignature::from_bytes(
            signature.serialize(),
        )?)
    }

    async fn collect_virtual_musig_commitments(
        &self,
        context: &cdk_frost::SigningSessionContext,
        _derivation: &cdk_frost::SigningDerivation,
        _authorization: &cdk_frost::AuthorizationRequest,
    ) -> anyhow::Result<cdk_frost::VirtualMusigNonceCommitmentSet> {
        use sha2::{Digest, Sha256};

        let call = self
            .commit_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail_commit_index == Some(call) {
            anyhow::bail!("simulated commitment failure");
        }
        let secret = SecretKey::from_slice(&[33; 32]).expect("secret");
        let point = secret.public_key(&Secp256k1::new()).serialize();
        let mut public_nonce = [0_u8; 66];
        public_nonce[..33].copy_from_slice(&point);
        public_nonce[33..].copy_from_slice(&point);
        let commitments = context
            .signer_set()
            .iter()
            .map(|signer| {
                let mut hash = Sha256::new();
                hash.update(b"cdk/frost/virtual-musig2-nonce-id/v1");
                hash.update(context.root_epoch().get().to_be_bytes());
                hash.update(context.registration().id().to_bytes());
                hash.update(context.session_id().to_bytes());
                hash.update(context.derivation_binding());
                hash.update(signer.get().to_be_bytes());
                hash.update(public_nonce);
                let nonce_id: [u8; 32] = hash.finalize().into();

                let mut wire = Vec::with_capacity(8 + 8 + 32 + 32 + 32 + 2 + 66);
                wire.extend_from_slice(b"CDKFVM01");
                wire.extend_from_slice(&context.root_epoch().get().to_be_bytes());
                wire.extend_from_slice(&context.session_id().to_bytes());
                wire.extend_from_slice(&context.derivation_binding());
                wire.extend_from_slice(&nonce_id);
                wire.extend_from_slice(&signer.get().to_be_bytes());
                wire.extend_from_slice(&public_nonce);
                cdk_frost::VirtualMusigNonceCommitment::decode(&wire, context)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(cdk_frost::VirtualMusigNonceCommitmentSet::new(commitments)?)
    }

    async fn collect_virtual_musig_partial(
        &self,
        _context: &cdk_frost::SigningSessionContext,
        _derivation: &cdk_frost::SigningDerivation,
        _authorization: &cdk_frost::AuthorizationRequest,
        _commitments: &cdk_frost::VirtualMusigNonceCommitmentSet,
        _transcript: &cdk_frost::VirtualMusigTranscript,
    ) -> anyhow::Result<[u8; 32]> {
        Ok([9; 32])
    }

    async fn abort(
        &self,
        context: &cdk_frost::SigningSessionContext,
        _authorization: &cdk_frost::AuthorizationRequest,
        _reason: cdk_frost::NonceBurnReason,
    ) {
        self.aborted_sessions
            .lock()
            .expect("aborts lock")
            .push(context.session_id());
    }
}

fn applied_revocation_plan_entry(
    config: &FederationConfig,
    seed: u8,
    vtxo_seed: u8,
    locator_index: u32,
) -> (
    cdk_common::federation::FederationJournalEntry,
    FederationBarkActionId,
    Vec<u8>,
) {
    use cdk_common::federation::{
        FederationApplicationState, FederationJournalEntry, FederationOperationEnvelope,
    };
    use cdk_federation_bark::{
        federation_bark_application_operation, federation_bark_digest, FederationBarkActionKind,
        FederationBarkActionPlan, FederationBarkArtifact, FederationBarkArtifactKind,
        FederationBarkDigest, FederationBarkExternalId, FederationBarkOperation,
        FederationBarkVtxoId, FederationBarkVtxoInput, FederationBarkVtxoOutput,
    };

    let action_id = FederationBarkActionId::from_bytes([seed; 32]).expect("action id");
    let predecessor_operation_id = FederationOperationId::from_bytes([seed.saturating_add(50); 32]);
    let vtxo_id = FederationBarkVtxoId::from_bytes([vtxo_seed; 36]).expect("vtxo id");
    let request_bytes = vec![seed; 16];
    let request_hash = federation_bark_digest(&request_bytes).expect("request hash");
    let vtxo_bytes = vec![vtxo_seed; 24];
    let vtxo_hash = federation_bark_digest(&vtxo_bytes).expect("vtxo hash");
    let mut artifacts = vec![
        FederationBarkArtifact {
            kind: FederationBarkArtifactKind::ArkRequest,
            hash: request_hash,
            bytes: request_bytes,
        },
        FederationBarkArtifact {
            kind: FederationBarkArtifactKind::Vtxo,
            hash: vtxo_hash,
            bytes: vtxo_bytes,
        },
    ];
    artifacts.sort();
    let external_id = FederationBarkExternalId::derive_failed_send_revocation(
        action_id,
        predecessor_operation_id,
        1,
    )
    .expect("external id");
    let plan = FederationBarkActionPlan {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id,
        quote: Some(format!("melt-quote-{seed}")),
        kind: FederationBarkActionKind::FailedSendRevocation,
        actor: member(1),
        predecessor_operation_id,
        payment_hash: Some(
            FederationBarkDigest::from_bytes([seed.saturating_add(10); 32]).expect("payment hash"),
        ),
        inputs: vec![FederationBarkVtxoInput {
            vtxo_id,
            locator: FederationBarkVtxoLocator::vtxo_custody(locator_index),
            amount: Amount::from(1_000),
        }],
        outputs: vec![FederationBarkVtxoOutput {
            locator: FederationBarkVtxoLocator::vtxo_custody(locator_index + 100),
            amount: Amount::from(1_000),
            artifact_hash: request_hash,
        }],
        revocation_locator: None,
        external_amount: Amount::ZERO,
        fee_amount: Amount::ZERO,
        fee_bound: Amount::ZERO,
        certified_receive_htlcs: None,
        artifacts,
        external_id,
        signer_set: vec![member(1), member(2)],
        attempt: 1,
        expires_at: 500_000,
    };
    let bark_op = FederationBarkOperation::ActionPlan(plan);
    let commitment = bark_op.commitment().expect("plan commitment");
    let fed_op = federation_bark_application_operation(bark_op).expect("application op");
    let envelope = FederationOperationEnvelope::new(config.federation_id, fed_op)
        .authorize(&private_member(config, 1))
        .expect("signed envelope");
    let operation_id = envelope.operation_id().expect("operation id");
    let conflict_keys = envelope.operation.conflict_keys();
    let entry = FederationJournalEntry {
        index: u64::from(seed),
        operation_id,
        envelope,
        conflict_keys,
        previous_order_digest: FederationJournalDigest::genesis(),
        order_digest: FederationJournalDigest::from_bytes([seed; 32]),
        consensus_evidence: None,
        application: FederationApplicationState::Applied {},
    };
    (entry, action_id, commitment.to_bytes().to_vec())
}

#[tokio::test]
async fn multi_session_custody_allows_disjoint_concurrent_actions_and_blocks_vtxo_overlap() {
    let config = federated_config();
    let validated = ValidatedFederatedBarkConfig::validate(true, &config, &local_config(&config))
        .expect("validated config");
    let (entry_a, action_a, ctx_a) = applied_revocation_plan_entry(&config, 1, 10, 1);
    let (entry_b, action_b, ctx_b) = applied_revocation_plan_entry(&config, 2, 20, 2);
    let (entry_overlap, _, ctx_overlap) = applied_revocation_plan_entry(&config, 3, 10, 3);

    let client = std::sync::Arc::new(MultiSessionMockCustodyClient::new(Some(action_b)));
    let custody = CdkFrostVtxoCustody::with_client(validated, config, client.clone());

    // Activate two disjoint actions concurrently.
    let guard_a = custody
        .activate_plan(
            cdk_federation_bark::FederationBarkActionKind::FailedSendRevocation,
            entry_a.clone(),
            entry_a.clone(),
            None,
            ctx_a.clone(),
        )
        .expect("activate action a");
    let guard_b = custody
        .activate_plan(
            cdk_federation_bark::FederationBarkActionKind::FailedSendRevocation,
            entry_b.clone(),
            entry_b.clone(),
            None,
            ctx_b.clone(),
        )
        .expect("activate action b concurrently");

    // Duplicate action ID must be rejected.
    assert!(
        custody
            .activate_plan(
                cdk_federation_bark::FederationBarkActionKind::FailedSendRevocation,
                entry_a.clone(),
                entry_a.clone(),
                None,
                ctx_a.clone(),
            )
            .is_err(),
        "duplicate active action must fail closed"
    );

    // Overlapping VTXO ID must be rejected even for a distinct action ID.
    assert!(
        custody
            .activate_plan(
                cdk_federation_bark::FederationBarkActionKind::FailedSendRevocation,
                entry_overlap.clone(),
                entry_overlap.clone(),
                None,
                ctx_overlap.clone(),
            )
            .is_err(),
        "overlapping VTXO reservation must fail closed"
    );

    // Sign two objects for action A and one failing object for action B concurrently.
    let req_a0 = SchnorrSigningRequest {
        session_id: CustodySessionId::from_bytes([11; 32]).expect("session a0"),
        locator: VtxoKeyLocator { index: 1 },
        message: [1; 32],
        operation: VtxoSigningOperation::LightningSend,
        authorization: ctx_a.clone(),
    };
    let req_a1 = SchnorrSigningRequest {
        session_id: CustodySessionId::from_bytes([12; 32]).expect("session a1"),
        locator: VtxoKeyLocator { index: 1 },
        message: [2; 32],
        operation: VtxoSigningOperation::LightningSend,
        authorization: ctx_a.clone(),
    };
    let req_b0 = SchnorrSigningRequest {
        session_id: CustodySessionId::from_bytes([21; 32]).expect("session b0"),
        locator: VtxoKeyLocator { index: 2 },
        message: [3; 32],
        operation: VtxoSigningOperation::LightningSend,
        authorization: ctx_b.clone(),
    };

    custody
        .sign_schnorr(req_a0)
        .await
        .expect("action a first signature");
    assert!(
        custody.sign_schnorr(req_b0).await.is_err(),
        "action b simulated signer failure"
    );
    custody
        .sign_schnorr(req_a1)
        .await
        .expect("action a second signature");

    // Signer unavailability is isolated per action.
    assert!(!guard_a.take_signer_unavailable());
    assert!(guard_b.take_signer_unavailable());

    // Object ordinals are isolated per action (A got 0, 1; B got 0).
    let ordinals = client
        .recorded_ordinals
        .lock()
        .expect("ordinals lock")
        .clone();
    assert_eq!(ordinals, vec![(action_a, 0), (action_b, 0), (action_a, 1)]);

    // Dropping guard_a releases VTXO 10 while leaving guard_b active.
    drop(guard_a);
    let guard_overlap = custody
        .activate_plan(
            cdk_federation_bark::FederationBarkActionKind::FailedSendRevocation,
            entry_overlap.clone(),
            entry_overlap,
            None,
            ctx_overlap,
        )
        .expect("VTXO 10 must be free after guard_a dropped");
    drop(guard_overlap);
    guard_b.deactivate();
}

#[tokio::test]
async fn virtual_musig_batch_preserves_order_and_aborts_on_partial_failure() {
    use crate::{FederatedBarkCustodyClient, VirtualMusigCommitmentInput};

    let config = federated_config();
    let validated = ValidatedFederatedBarkConfig::validate(true, &config, &local_config(&config))
        .expect("validated config");
    let registration = validated.public_adapter().application().registration();
    let signers = vec![
        cdk_frost::MemberId::new(1).expect("m1"),
        cdk_frost::MemberId::new(2).expect("m2"),
    ];
    let make_input = |seed: u8| {
        let derived = validated
            .public_adapter()
            .derive(cdk_frost::bark::BarkKeyLocator::vtxo(u32::from(seed)))
            .expect("derived");
        let scope = cdk_frost::SigningAuthorizationScope::new(
            config.federation_id.to_bytes(),
            cdk_frost::RootKeyEpoch::new(1).expect("epoch"),
            registration,
            derived.signing_derivation().binding(),
            [seed; 32],
            [seed.saturating_add(1); 32],
        )
        .expect("scope");
        let context = cdk_frost::SigningSessionContext::new_for_protocol(
            scope,
            1,
            signers.clone(),
            cdk_frost::CustodyProtocol::VirtualMusig2,
        )
        .expect("context");
        let authorization = cdk_frost::AuthorizationRequest::new(
            registration.id(),
            registration.key_epoch(),
            registration.derivation_version(),
            context.session_id(),
            vec![seed],
        )
        .expect("auth");
        VirtualMusigCommitmentInput {
            context,
            derivation: derived.signing_derivation().clone(),
            authorization,
        }
    };
    let inputs = vec![make_input(1), make_input(2), make_input(3)];

    // Happy path: all 3 inputs succeed in order.
    let ok_client = MultiSessionMockCustodyClient::new(None);
    let sets = ok_client
        .collect_virtual_musig_commitments_batch(&inputs)
        .await
        .expect("batch commitments");
    assert_eq!(sets.len(), 3);
    assert!(ok_client
        .aborted_sessions
        .lock()
        .expect("aborts")
        .is_empty());

    // Partial failure: failing 1 input aborts the 2 already-committed sessions.
    let mut failing_client = MultiSessionMockCustodyClient::new(None);
    failing_client.fail_commit_index = Some(1);
    assert!(failing_client
        .collect_virtual_musig_commitments_batch(&inputs)
        .await
        .is_err());
    assert_eq!(
        failing_client
            .aborted_sessions
            .lock()
            .expect("aborts")
            .len(),
        2
    );
}

#[test]
fn concurrent_receive_locator_collision_rebinds_unaccepted_secret_for_retry() {
    let config = federated_config();
    let private = private_member(&config, 2);
    let directory = tempfile::tempdir().expect("temp dir");
    let key = std::sync::Arc::new(
        FederatedBarkReceiveSecretEncryptionKey::new([77; 32]).expect("encryption key"),
    );
    let store = FederatedBarkReceiveSecretStore::open(directory.path().join("rebind.redb"), key)
        .expect("open secret store");

    let preimage = [88u8; 32];
    let mut binding_k = receive_binding(&config, 2, &preimage);
    binding_k.destination = FederationBarkVtxoLocator::vtxo_custody(5);
    let mailbox_k = public_key(5).serialize();
    binding_k.mailbox_id = mailbox_k;
    binding_k.mailbox_scope =
        cdk_federation_bark::federation_bark_mailbox_scope(&mailbox_k).expect("mailbox scope k");

    let req_k =
        FederationBarkPrepareReceiveSecretRequest::new(binding_k.clone(), member(2), preimage);
    let ack_k = store
        .prepare_receive_secret(&req_k, member(1), &config, &private, 1_000)
        .expect("initial prepare at locator 5");
    ack_k.verify(&config, &binding_k).expect("verify ack k");

    // Suppose Q1 won consensus on Locator(5), so Q2's ReceiveIntent was never
    // accepted. On NUT-19 retry, Q2 allocates Locator(6) with the same preimage.
    let mut binding_k_plus_1 = binding_k.clone();
    binding_k_plus_1.destination = FederationBarkVtxoLocator::vtxo_custody(6);
    let mailbox_k_plus_1 = public_key(6).serialize();
    binding_k_plus_1.mailbox_id = mailbox_k_plus_1;
    binding_k_plus_1.mailbox_scope =
        cdk_federation_bark::federation_bark_mailbox_scope(&mailbox_k_plus_1)
            .expect("mailbox scope k+1");
    let req_k_plus_1 = FederationBarkPrepareReceiveSecretRequest::new(
        binding_k_plus_1.clone(),
        member(2),
        preimage,
    );

    let ack_k_plus_1 = store
        .prepare_receive_secret(&req_k_plus_1, member(1), &config, &private, 1_005)
        .expect("unaccepted collided receive secret must re-bind cleanly to locator 6");
    ack_k_plus_1
        .verify(&config, &binding_k_plus_1)
        .expect("verify ack k+1");

    // Replaying the older locator (5) must now fail closed.
    assert!(matches!(
        store.prepare_receive_secret(&req_k, member(1), &config, &private, 1_010),
        Err(Error::ReceiveSecretConflict)
    ));

    // Once accepted in consensus, re-binding even to a higher locator (7) must fail closed.
    store
        .mark_intent_accepted(
            binding_k_plus_1.action_id,
            FederatedBarkReceiveSecretAcceptedRef {
                operation_id: FederationOperationId::from_bytes([66; 32]),
                operation_index: 12,
            },
        )
        .expect("mark accepted");
    let mut binding_k_plus_2 = binding_k_plus_1.clone();
    binding_k_plus_2.destination = FederationBarkVtxoLocator::vtxo_custody(7);
    let mailbox_k_plus_2 = public_key(7).serialize();
    binding_k_plus_2.mailbox_id = mailbox_k_plus_2;
    binding_k_plus_2.mailbox_scope =
        cdk_federation_bark::federation_bark_mailbox_scope(&mailbox_k_plus_2)
            .expect("mailbox scope k+2");
    let req_k_plus_2 =
        FederationBarkPrepareReceiveSecretRequest::new(binding_k_plus_2, member(2), preimage);
    assert!(matches!(
        store.prepare_receive_secret(&req_k_plus_2, member(1), &config, &private, 1_020),
        Err(Error::ReceiveSecretConflict)
    ));
}

#[test]
fn late_accepted_binding_reconciles_after_unaccepted_locator_rebind() {
    let config = federated_config();
    let private = private_member(&config, 2);
    let directory = tempfile::tempdir().expect("temp dir");
    let key = std::sync::Arc::new(
        FederatedBarkReceiveSecretEncryptionKey::new([79; 32]).expect("encryption key"),
    );
    let store =
        FederatedBarkReceiveSecretStore::open(directory.path().join("rebind-race.redb"), key)
            .expect("open secret store");

    let preimage = [89u8; 32];
    let mut binding_k = receive_binding(&config, 2, &preimage);
    binding_k.destination = FederationBarkVtxoLocator::vtxo_custody(5);
    let mailbox_k = public_key(5).serialize();
    binding_k.mailbox_id = mailbox_k;
    binding_k.mailbox_scope =
        cdk_federation_bark::federation_bark_mailbox_scope(&mailbox_k).expect("mailbox scope k");

    let req_k =
        FederationBarkPrepareReceiveSecretRequest::new(binding_k.clone(), member(2), preimage);
    store
        .prepare_receive_secret(&req_k, member(1), &config, &private, 1_000)
        .expect("prepare locator 5");

    // Before reconcile_from observes ReceiveIntent(5), a retry (or Byzantine actor)
    // rebinds the unaccepted local record to locator 6.
    let mut binding_k_plus_1 = binding_k.clone();
    binding_k_plus_1.destination = FederationBarkVtxoLocator::vtxo_custody(6);
    let mailbox_k_plus_1 = public_key(6).serialize();
    binding_k_plus_1.mailbox_id = mailbox_k_plus_1;
    binding_k_plus_1.mailbox_scope =
        cdk_federation_bark::federation_bark_mailbox_scope(&mailbox_k_plus_1)
            .expect("mailbox scope k+1");
    let req_k_plus_1 = FederationBarkPrepareReceiveSecretRequest::new(
        binding_k_plus_1.clone(),
        member(2),
        preimage,
    );
    store
        .prepare_receive_secret(&req_k_plus_1, member(1), &config, &private, 1_005)
        .expect("rebind to locator 6");

    // Consensus actually accepted ReceiveIntent(5). Loading the preimage for binding_k
    // before reconciliation MUST succeed without ReceiveSecretConflict.
    let loaded = store
        .load_secret(&binding_k)
        .expect("prior unaccepted binding_k must remain loadable before reconciliation");
    assert_eq!(loaded.as_bytes(), &preimage);

    // An unrelated locator (99) that was never prepared must fail closed.
    let mut binding_unknown = binding_k.clone();
    binding_unknown.destination = FederationBarkVtxoLocator::vtxo_custody(99);
    let mailbox_unknown = public_key(99).serialize();
    binding_unknown.mailbox_id = mailbox_unknown;
    binding_unknown.mailbox_scope =
        cdk_federation_bark::federation_bark_mailbox_scope(&mailbox_unknown)
            .expect("mailbox scope unknown");
    assert!(matches!(
        store.mark_intent_accepted_binding(
            &binding_unknown,
            FederatedBarkReceiveSecretAcceptedRef {
                operation_id: FederationOperationId::from_bytes([77; 32]),
                operation_index: 20,
            },
        ),
        Err(Error::ReceiveSecretConflict)
    ));

    // Reconciling acceptance of ReceiveIntent(5) restores binding_k as the sole
    // accepted binding and clears the unaccepted rebind to locator 6.
    let accepted = FederatedBarkReceiveSecretAcceptedRef {
        operation_id: FederationOperationId::from_bytes([78; 32]),
        operation_index: 21,
    };
    store
        .mark_intent_accepted_binding(&binding_k, accepted)
        .expect("mark accepted for binding_k");
    assert_eq!(
        store
            .load_secret(&binding_k)
            .expect("accepted binding_k remains loadable")
            .as_bytes(),
        &preimage
    );
    assert!(matches!(
        store.load_secret(&binding_k_plus_1),
        Err(Error::ReceiveSecretConflict)
    ));

    // Once accepted, any further rebind (e.g. locator 7) must fail closed.
    let mut binding_k_plus_2 = binding_k.clone();
    binding_k_plus_2.destination = FederationBarkVtxoLocator::vtxo_custody(7);
    let mailbox_k_plus_2 = public_key(7).serialize();
    binding_k_plus_2.mailbox_id = mailbox_k_plus_2;
    binding_k_plus_2.mailbox_scope =
        cdk_federation_bark::federation_bark_mailbox_scope(&mailbox_k_plus_2)
            .expect("mailbox scope k+2");
    let req_k_plus_2 =
        FederationBarkPrepareReceiveSecretRequest::new(binding_k_plus_2, member(2), preimage);
    assert!(matches!(
        store.prepare_receive_secret(&req_k_plus_2, member(1), &config, &private, 1_020),
        Err(Error::ReceiveSecretConflict)
    ));
}
