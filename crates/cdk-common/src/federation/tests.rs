use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use bitcoin::base64::engine::general_purpose;
use bitcoin::base64::Engine as _;
use cashu::dhke::verify_bls_blind_signature;
use cashu::nuts::nut01::{
    aggregate_blind_signature_shares, aggregate_public_key_shares,
    evaluate_secret_key_coefficients, trusted_dealer_keygen, verify_blind_signature_share,
    BlsG1PublicKey, BlsSecretKey, BlsSecretKeyShare,
};

use crate::nuts::nut02::KeySetVersion;
use crate::{mint_url::MintUrl, Amount, BlindedMessage, CurrencyUnit, Id, PublicKey, SecretKey};

use super::*;

fn member_id(id: u16) -> MemberId {
    MemberId::new(id).expect("valid member id")
}

fn identity_secret(member_id: MemberId) -> SecretKey {
    let mut bytes = [0u8; 32];
    bytes[31] = member_id.get() as u8;
    SecretKey::from_slice(&bytes).expect("valid secp256k1 secret")
}

fn member(member_id: MemberId) -> MemberConfigPublic {
    let public_mint_url =
        MintUrl::from_str(&format!("https://mint{}.example.com", member_id.get()))
            .expect("public mint url");
    let federation_api_url =
        MintUrl::from_str(&format!("https://fed{}.example.com", member_id.get()))
            .expect("federation api url");
    MemberConfigPublic {
        member_id,
        public_mint_url,
        federation_api_url,
        identity_public_key: identity_secret(member_id).public_key(),
    }
}

fn bls_key(byte: u8) -> BlsSecretKey {
    BlsSecretKey::from_reduced_bytes(&[byte; 32])
}

fn dkg_ceremony_id() -> FederationDkgCeremonyId {
    FederationDkgCeremonyId::from_bytes([77; 32])
}

fn other_dkg_ceremony_id() -> FederationDkgCeremonyId {
    FederationDkgCeremonyId::from_bytes([78; 32])
}

#[test]
fn federation_operator_message_redacts_sensitive_fragments() {
    let message = concat!(
        "peer 2 digest mismatch at operation count 4 ",
        "password=hunter2 token=sync-token ",
        "private_config_path=/home/example/fed/private.json ",
        "database_url=postgresql://status:db-secret@db.example.invalid/cdk ",
        "file=file:///home/example/cdk/config.toml ",
        "relative=../member/private.json ",
        "route=https://fed.example.invalid/federation/v1/local-status ",
        "(secret=quoted-secret),"
    );

    let redacted = redact_federation_operator_message(message);

    assert!(redacted.contains("digest mismatch"));
    assert!(redacted.contains("password=[REDACTED]"));
    assert!(redacted.contains("token=[REDACTED]"));
    assert!(redacted.contains("private_config_path=[REDACTED]"));
    assert!(redacted.contains("database_url=postgresql://redacted:redacted@db.example.invalid/cdk"));
    assert!(redacted.contains("file=[REDACTED_PATH]"));
    assert!(redacted.contains("relative=[REDACTED_PATH]"));
    assert!(redacted.contains("route=https://fed.example.invalid/federation/v1/local-status"));
    assert!(redacted.contains("(secret=[REDACTED]),"));
    for sensitive in [
        "hunter2",
        "sync-token",
        "/home/example",
        "db-secret",
        "file://",
        "../member",
        "quoted-secret",
    ] {
        assert!(!redacted.contains(sensitive));
    }
}

fn dkg_amount_coefficients(seed: u8) -> BTreeMap<Amount, Vec<BlsSecretKey>> {
    BTreeMap::from([(Amount::from(1), vec![bls_key(seed), bls_key(seed + 10)])])
}

fn test_roster() -> BTreeMap<MemberId, MemberConfigPublic> {
    test_roster_with_count(3)
}

fn test_roster_with_count(count: u16) -> BTreeMap<MemberId, MemberConfigPublic> {
    (1..=count)
        .map(member_id)
        .map(|id| (id, member(id)))
        .collect()
}

fn test_keyset(
    members: &BTreeMap<MemberId, MemberConfigPublic>,
) -> (
    FederatedKeyset,
    BTreeMap<MemberId, BTreeMap<Amount, BlsSecretKeyShare>>,
) {
    test_keyset_with_seed(members, 1)
}

fn test_keyset_with_seed(
    members: &BTreeMap<MemberId, MemberConfigPublic>,
    seed: u8,
) -> (
    FederatedKeyset,
    BTreeMap<MemberId, BTreeMap<Amount, BlsSecretKeyShare>>,
) {
    let signer_ids = members
        .keys()
        .map(|member_id| member_id.to_bls_signer_id())
        .collect::<Vec<_>>();
    let amount = Amount::from(1);
    let threshold_keyset = trusted_dealer_keygen(
        &[bls_key(seed), bls_key(seed.saturating_add(1))],
        &signer_ids,
    )
    .expect("keyset");
    let mut aggregate_keys = BTreeMap::new();
    aggregate_keys.insert(amount, threshold_keyset.aggregate_public_key());

    let mut public_shares = BTreeMap::new();
    for share in threshold_keyset.public_shares() {
        public_shares
            .entry(MemberId::new(share.signer_id().get()).expect("member id"))
            .or_insert_with(BTreeMap::new)
            .insert(amount, *share);
    }

    let mut private_shares = BTreeMap::new();
    for share in threshold_keyset.secret_shares() {
        private_shares
            .entry(MemberId::new(share.signer_id().get()).expect("member id"))
            .or_insert_with(BTreeMap::new)
            .insert(amount, share.clone());
    }

    (
        FederatedKeyset::new(
            CurrencyUnit::Sat,
            true,
            0,
            None,
            aggregate_keys,
            public_shares,
        ),
        private_shares,
    )
}

fn test_public_federation_config() -> FederationConfig {
    let members = test_roster();
    let (keyset, _) = test_keyset(&members);
    let params = ThresholdParams::new(3, 2, 3).expect("threshold params");
    FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset],
    )
    .expect("public config")
}

fn raw_invite_code(invite: &FederationInvite) -> String {
    let json = serde_json::to_vec(invite).expect("invite json");
    let encoded = general_purpose::URL_SAFE_NO_PAD.encode(json);
    format!("{FEDERATION_INVITE_PREFIX}{encoded}")
}

#[test]
fn federation_invite_roundtrip_preserves_public_config() {
    let config = test_public_federation_config();
    let invite = FederationInvite::new(config.clone()).expect("invite");
    let invite_code = invite.to_invite_code().expect("invite code");

    assert!(invite_code.starts_with(FEDERATION_INVITE_PREFIX));
    assert_eq!(invite_code, invite.to_string());

    let parsed = FederationInvite::from_str(&invite_code).expect("parse invite");
    assert_eq!(parsed.version, FEDERATION_INVITE_VERSION);
    assert_eq!(parsed.public_config(), &config);
}

#[test]
fn federation_mint_info_advertisement_validates_config_identity() {
    let config = test_public_federation_config();
    let member_id = member_id(2);
    let info = config
        .mint_info_for_member(member_id)
        .expect("mint-info federation advertisement");

    assert_eq!(info.federation_id, config.federation_id.to_string());
    assert_eq!(info.member_id, member_id.get());
    assert_eq!(
        info.config_digest,
        config.config_digest().expect("config digest").to_string()
    );

    config
        .validate_member_mint_info(member_id, &info)
        .expect("member mint-info advertisement");
}

#[test]
fn federation_mint_info_accepts_a_precomputed_validated_digest() {
    let config = test_public_federation_config();
    config.validate().expect("valid federation config");
    let digest = config
        .config_digest_for_validated_config()
        .expect("precomputed config digest");
    let info = config
        .mint_info_for_member_with_config_digest(member_id(2), digest)
        .expect("mint-info federation advertisement");

    assert_eq!(info.config_digest, digest.to_string());
    config
        .validate_member_mint_info_with_config_digest(member_id(2), &info, digest)
        .expect("member mint-info advertisement");
}

#[test]
fn federation_mint_info_validation_rejects_wrong_member_id() {
    let config = test_public_federation_config();
    let mut info = config
        .mint_info_for_member(member_id(2))
        .expect("mint-info federation advertisement");
    info.member_id = member_id(3).get();

    assert!(matches!(
        config.validate_member_mint_info(member_id(2), &info),
        Err(FederationError::MemberIdMismatch {
            expected,
            found,
        }) if expected == member_id(2) && found == member_id(3)
    ));
}

#[test]
fn federation_mint_info_validation_rejects_wrong_federation_id() {
    let config = test_public_federation_config();
    let mut info = config
        .mint_info_for_member(member_id(2))
        .expect("mint-info federation advertisement");
    info.federation_id = FederationId::from_bytes([42u8; 32]).to_string();

    assert!(matches!(
        config.validate_member_mint_info(member_id(2), &info),
        Err(FederationError::FederationIdMismatch { .. })
    ));
}

#[test]
fn federation_mint_info_validation_rejects_wrong_config_digest() {
    let config = test_public_federation_config();
    let mut info = config
        .mint_info_for_member(member_id(2))
        .expect("mint-info federation advertisement");
    info.config_digest = FederationConfigDigest::from_bytes([42u8; 32]).to_string();

    assert!(matches!(
        config.validate_member_mint_info(member_id(2), &info),
        Err(FederationError::FederationConfigDigestMismatch {
            member_id: actual_member_id,
            ..
        }) if actual_member_id == member_id(2)
    ));
}

#[test]
fn federation_mint_info_validation_rejects_unsupported_protocol_version() {
    let config = test_public_federation_config();
    let mut info = config
        .mint_info_for_member(member_id(2))
        .expect("mint-info federation advertisement");
    info.wallet_protocol_version = info.wallet_protocol_version.saturating_add(1);

    assert!(matches!(
        config.validate_member_mint_info(member_id(2), &info),
        Err(FederationError::VersionMismatch {
            kind,
            expected,
            found,
        }) if kind == "wallet"
            && expected == u64::from(FEDERATION_WALLET_PROTOCOL_VERSION)
            && found == u64::from(FEDERATION_WALLET_PROTOCOL_VERSION.saturating_add(1))
    ));
}

#[test]
fn federation_invite_rejects_bad_prefix() {
    let err = FederationInvite::from_str("cashuAunsupported").expect_err("bad prefix");

    assert!(matches!(
        err,
        FederationError::InvalidFederationInvite { .. }
    ));
}

#[test]
fn federation_invite_rejects_unknown_payload_version() {
    let config = test_public_federation_config();
    let mut invite = FederationInvite::new(config).expect("invite");
    invite.version = FEDERATION_INVITE_VERSION.saturating_add(1);
    let invite_code = raw_invite_code(&invite);

    assert!(matches!(
        FederationInvite::from_str(&invite_code),
        Err(FederationError::VersionMismatch {
            kind: "invite",
            expected,
            found,
        }) if expected == u64::from(FEDERATION_INVITE_VERSION)
            && found == u64::from(FEDERATION_INVITE_VERSION.saturating_add(1))
    ));
}

#[test]
fn federation_invite_rejects_missing_payload_version() {
    let config = test_public_federation_config();
    let invite = FederationInvite::new(config).expect("invite");
    let mut json = serde_json::to_value(invite).expect("invite json");
    json.as_object_mut()
        .expect("invite object")
        .remove("version");
    let encoded = general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&json).expect("invite json bytes"));
    let invite_code = format!("{FEDERATION_INVITE_PREFIX}{encoded}");

    assert!(matches!(
        FederationInvite::from_str(&invite_code),
        Err(FederationError::InvalidFederationInvite { .. })
    ));
}

#[test]
fn federation_invite_rejects_tampered_public_config() {
    let config = test_public_federation_config();
    let mut invite = FederationInvite::new(config).expect("invite");
    invite.config.federation_id = FederationId::from_bytes([42u8; 32]);
    let invite_code = raw_invite_code(&invite);

    assert!(matches!(
        FederationInvite::from_str(&invite_code),
        Err(FederationError::FederationIdMismatch { .. })
    ));
}

fn dkg_reveal(
    public_config: &FederationConfig,
    member_id: MemberId,
    seed: u8,
) -> FederationDkgParticipantCommitmentReveal {
    FederationDkgParticipantCommitmentReveal {
        federation_id: public_config.federation_id,
        setup_authorization: public_config.setup_authorization,
        ceremony_id: dkg_ceremony_id(),
        member_id,
        keyset_spec: FederationDkgKeysetSpec::new(
            CurrencyUnit::Sat,
            true,
            0,
            None,
            BTreeSet::from([Amount::from(1)]),
        )
        .expect("DKG keyset spec"),
        coefficient_commitments: dkg_amount_coefficients(seed)
            .into_iter()
            .map(|(amount, coefficients)| {
                (
                    amount,
                    coefficients
                        .iter()
                        .map(BlsSecretKey::public_key_g2)
                        .collect(),
                )
            })
            .collect(),
    }
}

fn dkg_reveals(
    public_config: &FederationConfig,
) -> BTreeMap<MemberId, FederationDkgParticipantCommitmentReveal> {
    [
        (member_id(1), dkg_reveal(public_config, member_id(1), 11)),
        (member_id(2), dkg_reveal(public_config, member_id(2), 21)),
        (member_id(3), dkg_reveal(public_config, member_id(3), 31)),
    ]
    .into_iter()
    .collect()
}

fn dkg_commitments(
    reveals: &BTreeMap<MemberId, FederationDkgParticipantCommitmentReveal>,
) -> BTreeMap<MemberId, FederationDkgParticipantCommitment> {
    reveals
        .iter()
        .map(|(member_id, reveal)| {
            (
                *member_id,
                FederationDkgParticipantCommitment::from_reveal(reveal)
                    .expect("commitment from reveal"),
            )
        })
        .collect()
}

fn assert_protocol_version_mismatch(
    config: FederationConfig,
    component: &'static str,
    expected: u16,
    found: u16,
) {
    assert!(matches!(
        config.validate(),
        Err(FederationError::VersionMismatch {
            kind: actual_component,
            expected: actual_expected,
            found: actual_found,
        }) if actual_component == component
            && actual_expected == u64::from(expected)
            && actual_found == u64::from(found)
    ));
}

fn dkg_member_secret_contributions(
    public_config: &FederationConfig,
    local_member_id: MemberId,
) -> BTreeMap<MemberId, FederationDkgSecretShareRequest> {
    let signer_id = local_member_id.to_bls_signer_id();
    [
        (member_id(1), dkg_amount_coefficients(11)),
        (member_id(2), dkg_amount_coefficients(21)),
        (member_id(3), dkg_amount_coefficients(31)),
    ]
    .into_iter()
    .map(|(participant_id, amount_coefficients)| {
        let shares = amount_coefficients
            .into_iter()
            .map(|(amount, coefficients)| {
                (
                    amount,
                    evaluate_secret_key_coefficients(signer_id, &coefficients)
                        .expect("secret contribution"),
                )
            })
            .collect();
        (
            participant_id,
            FederationDkgSecretShareRequest::new(
                public_config.federation_id,
                public_config.setup_authorization,
                dkg_ceremony_id(),
                participant_id,
                local_member_id,
                shares,
            ),
        )
    })
    .collect()
}

fn dkg_transcript_private_configs(
    public_config: &FederationConfig,
) -> BTreeMap<MemberId, MemberConfigPrivate> {
    public_config
        .members
        .keys()
        .map(|member_id| {
            (
                *member_id,
                MemberConfigPrivate {
                    federation_id: Some(public_config.federation_id),
                    member_id: *member_id,
                    identity_secret_key: identity_secret(*member_id),
                    keyset_secret_shares: BTreeMap::new(),
                    setup_transcript_hash: None,
                },
            )
        })
        .collect()
}

fn dkg_transcript_signature_records(
    public_config: &FederationConfig,
    ceremonies: &[FederationDkgPublicCeremony],
    private_configs: &BTreeMap<MemberId, MemberConfigPrivate>,
) -> Vec<FederationDkgTranscriptSignatureRequest> {
    let transcript_hash = FederationDkgTranscript::hash_for_config(
        FederationDkgSetupMethod::PedersenDkg,
        public_config,
        ceremonies,
    )
    .expect("transcript hash");
    private_configs
        .values()
        .map(|private_config| {
            FederationDkgTranscriptSignatureRequest::new(
                public_config.federation_id,
                public_config.setup_authorization,
                private_config.member_id,
                transcript_hash,
                FederationDkgTranscriptSignature::sign(transcript_hash, private_config)
                    .expect("transcript signature"),
            )
        })
        .collect()
}

#[test]
fn member_id_rejects_zero_and_serializes() {
    assert!(matches!(
        MemberId::new(0),
        Err(FederationError::InvalidMemberId(0))
    ));
    let json = serde_json::to_string(&member_id(42)).expect("member json");
    assert_eq!(json, "42");
    assert_eq!(
        serde_json::from_str::<MemberId>(&json).expect("member from json"),
        member_id(42)
    );
}

#[test]
fn member_id_deserializes_from_decimal_string_and_json_map_keys() {
    assert_eq!(
        serde_json::from_str::<MemberId>(r#""42""#).expect("member from string json"),
        member_id(42)
    );
    let members = serde_json::from_str::<BTreeMap<MemberId, String>>(r#"{"42":"online"}"#)
        .expect("member map from json");

    assert_eq!(members.get(&member_id(42)), Some(&"online".to_string()));
}

#[test]
fn threshold_params_validate_bft_defaults() {
    let params = ThresholdParams::with_bft_consensus(5, 3).expect("params");
    assert_eq!(params.consensus_threshold, 4);
    params.validate_bft_safety().expect("safe BFT profile");
    assert!(matches!(
        ThresholdParams::with_bft_consensus(1, 1),
        Err(FederationError::InsufficientMembers {
            found: 1,
            minimum: FEDERATION_MIN_MEMBERS
        })
    ));
    assert!(matches!(
        ThresholdParams::new(5, 4, 3),
        Err(FederationError::InvalidThresholdParams {
            members: 5,
            signature_threshold: 4,
            consensus_threshold: 3
        })
    ));
}

#[test]
fn threshold_params_reject_byzantine_unsafe_production_profiles() {
    for (members, signature_threshold, consensus_threshold) in [
        (2, 1, 2),
        (3, 1, 3),
        (4, 1, 3),
        (4, 2, 2),
        (5, 1, 4),
        (7, 2, 5),
    ] {
        let params = ThresholdParams::new(members, signature_threshold, consensus_threshold)
            .expect("structurally valid threshold profile");
        assert!(matches!(
            params.validate_bft_safety(),
            Err(FederationError::UnsafeThresholdProfile { .. })
        ));
    }
}

#[test]
fn accepted_bft_profiles_have_honest_quorum_intersection() {
    for members in FEDERATION_MIN_MEMBERS..=64 {
        let max_faulty = members.saturating_sub(1) / 3;
        let consensus_threshold = members.saturating_sub(max_faulty);
        let params = ThresholdParams::new(
            members,
            max_faulty.saturating_add(1).max(2),
            consensus_threshold,
        )
        .expect("structurally valid threshold profile");
        params.validate_bft_safety().expect("safe BFT profile");

        let minimum_quorum_intersection = consensus_threshold
            .saturating_mul(2)
            .saturating_sub(members);
        assert!(
            minimum_quorum_intersection > max_faulty,
            "n={members} q={consensus_threshold} f={max_faulty}"
        );
    }
}

#[test]
fn federation_id_is_deterministic_for_roster() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let setup_authorization = FederationSetupAuthorizationHash::from_bytes([1; 32]);
    let id =
        FederationConfig::derive_federation_id(setup_authorization, params, &members).expect("id");
    let config = FederationConfig::new(setup_authorization, params, members.clone(), Vec::new())
        .expect("config");

    assert_eq!(config.federation_id, id);
    assert_eq!(
        serde_json::from_str::<FederationId>(&serde_json::to_string(&id).expect("id json"))
            .expect("id from json"),
        id
    );
}

#[test]
fn federation_config_advertises_only_current_wallet_protocol_version() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("config");

    assert_eq!(
        config.wallet_protocol_version,
        FEDERATION_WALLET_PROTOCOL_VERSION
    );

    let json = serde_json::to_value(&config).expect("config json");
    assert_eq!(
        json.get("wallet_protocol_version")
            .and_then(serde_json::Value::as_u64),
        Some(u64::from(FEDERATION_WALLET_PROTOCOL_VERSION))
    );
    assert!(json.get("protocol_versions").is_none());
}

#[test]
fn federation_config_rejects_removed_member_protocol_fields() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("config");

    for field in ["protocol_versions", "consensus_item_version"] {
        let mut json = serde_json::to_value(&config).expect("config json");
        json[field] = serde_json::json!({ "operation": 1 });
        serde_json::from_value::<FederationConfig>(json)
            .expect_err("removed member protocol metadata must fail closed");
    }
}

#[test]
fn federation_config_rejects_missing_wallet_protocol_version() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("config");
    let mut json = serde_json::to_value(&config).expect("config json");
    json.as_object_mut()
        .expect("config object")
        .remove("wallet_protocol_version");

    assert!(
        serde_json::from_value::<FederationConfig>(json).is_err(),
        "federation configs must explicitly advertise the wallet protocol version"
    );
}

#[test]
fn federation_config_rejects_unsupported_wallet_protocol_version() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let mut config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("config");
    let expected = config.wallet_protocol_version;
    let found = expected.saturating_add(1);
    config.wallet_protocol_version = found;
    assert_protocol_version_mismatch(config, "wallet", expected, found);
}

#[test]
fn federation_config_validates_keyset_public_and_private_shares() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (keyset, private_shares) = test_keyset(&members);
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members.clone(),
        vec![keyset.clone()],
    )
    .expect("config");
    assert_eq!(keyset.id.get_version(), KeySetVersion::Version02);
    let config_json = serde_json::to_string(&config).expect("config json");
    assert_eq!(
        serde_json::from_str::<FederationConfig>(&config_json).expect("config from json"),
        config
    );

    for member_id in members.keys() {
        let mut keyset_secret_shares = BTreeMap::new();
        keyset_secret_shares.insert(
            keyset.id,
            private_shares
                .get(member_id)
                .expect("member private shares")
                .clone(),
        );
        let private = MemberConfigPrivate {
            federation_id: None,
            member_id: *member_id,
            identity_secret_key: identity_secret(*member_id),
            keyset_secret_shares,
            setup_transcript_hash: None,
        };
        private
            .validate_against_public(&config)
            .expect("private config");
    }
}

#[test]
fn federation_keysets_reject_units_invalid_under_nut02() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (mut keyset, _) = test_keyset(&members);
    keyset.unit = CurrencyUnit::custom("usd cents");
    keyset.id = FederatedKeyset::derive_keyset_id(
        &keyset.unit,
        keyset.input_fee_ppk,
        keyset.final_expiry,
        &keyset.aggregate_keys,
    );
    assert!(matches!(
        keyset.validate(params, &members),
        Err(FederationError::Nut02(
            crate::nuts::nut02::Error::InvalidUnit { .. }
        ))
    ));
    assert!(matches!(
        FederationDkgKeysetSpec::new(keyset.unit, true, 0, None, [Amount::from(1)].into()),
        Err(FederationError::Nut02(
            crate::nuts::nut02::Error::InvalidUnit { .. }
        ))
    ));
}

#[test]
fn federation_config_uses_safe_payment_policy_and_rejects_missing_policy() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (keyset, _) = test_keyset(&members);
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset],
    )
    .expect("config");
    assert_eq!(
        config.payment_observation_policy,
        FederationPaymentObservationPolicy::member_quorum(params.consensus_threshold)
    );
    for context in [
        FederationPaymentObservationContext::MintQuote,
        FederationPaymentObservationContext::MeltQuote,
    ] {
        let policy = *config.payment_verification_policy(context);
        assert!(!policy.permits_single_observation_finality());
        assert_eq!(
            policy.required_matching_observations(),
            params.consensus_threshold
        );
    }

    let mut json = serde_json::to_value(&config).expect("config json");
    json.as_object_mut()
        .expect("config object")
        .remove("payment_observation_policy");

    assert!(
        serde_json::from_value::<FederationConfig>(json).is_err(),
        "federation configs must explicitly declare payment-observation policy"
    );
}

#[test]
fn federation_config_rejects_missing_keyset_fee() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (keyset, _) = test_keyset(&members);
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset],
    )
    .expect("config");
    let mut json = serde_json::to_value(&config).expect("config json");
    json["keysets"][0]
        .as_object_mut()
        .expect("keyset object")
        .remove("input_fee_ppk");

    assert!(serde_json::from_value::<FederationConfig>(json).is_err());
}

#[test]
fn federation_payment_policy_rejects_missing_contexts() {
    assert!(
        serde_json::from_value::<FederationPaymentObservationPolicy>(serde_json::json!({
            "mint_quotes": { "type": "development_single_observation" }
        }))
        .is_err(),
        "payment-observation policy must explicitly cover mint and melt"
    );
}

#[test]
fn federation_payment_policy_rejects_removed_operator_limits() {
    assert!(
        serde_json::from_value::<FederationPaymentObservationPolicy>(serde_json::json!({
            "mint_quotes": { "type": "development_single_observation" },
            "melt_quotes": { "type": "development_single_observation" },
            "max_pending_quotes": 10_000
        }))
        .is_err(),
        "undeployed federation configs must not retain removed operator limits"
    );
}

#[test]
fn federation_payment_policy_rejects_fake_wallet_alias() {
    let json = serde_json::json!({
        "mint_quotes": { "type": "fake_wallet" },
        "melt_quotes": { "type": "fake_wallet" }
    });

    assert!(
        serde_json::from_value::<FederationPaymentObservationPolicy>(json).is_err(),
        "federation configs must use the explicit development_single_observation policy"
    );
}

#[test]
fn federation_payment_policy_rejects_removed_trust_model_field() {
    let json = serde_json::json!({
        "type": "member_quorum",
        "required": 2,
        "trust_model": "shared_backend_read_only"
    });

    assert!(
        serde_json::from_value::<FederationPaymentVerificationPolicy>(json).is_err(),
        "undeployed federation configs must not retain removed trust-model fields"
    );
}

#[test]
fn dkg_commitment_round_validates_pre_reveal_hashes() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("public config");
    let reveals = dkg_reveals(&config);
    let commitments = dkg_commitments(&reveals);
    let round = FederationDkgCommitmentRound::new(&config, commitments).expect("commitment round");

    round
        .validate_reveals(&config, &reveals)
        .expect("reveals match commitments");

    let round_json = serde_json::to_string(&round).expect("round json");
    assert_eq!(
        serde_json::from_str::<FederationDkgCommitmentRound>(&round_json).expect("round from json"),
        round
    );
    let commitment_hash = round
        .commitments
        .get(&member_id(1))
        .expect("member commitment")
        .commitment_hash;
    assert_eq!(
        commitment_hash.to_hex(),
        "88ec968b9ea173d047dd82a8bd398bccd5f725f1947f3bb76fa20e170fb10cf3"
    );
    let hash_json = serde_json::to_string(&commitment_hash).expect("hash json");
    assert_eq!(
        serde_json::from_str::<FederationDkgCommitmentHash>(&hash_json).expect("hash from json"),
        commitment_hash
    );
}

#[test]
fn dkg_ceremony_id_roundtrips_and_rejects_wrong_length() {
    let ceremony_id = dkg_ceremony_id();
    let json = serde_json::to_string(&ceremony_id).expect("ceremony id json");
    assert_eq!(
        serde_json::from_str::<FederationDkgCeremonyId>(&json).expect("ceremony id"),
        ceremony_id
    );
    assert_eq!(
        FederationDkgCeremonyId::from_str(&ceremony_id.to_string())
            .expect("ceremony id from string"),
        ceremony_id
    );
    assert!(matches!(
        FederationDkgCeremonyId::from_slice(&[1; 31]),
        Err(FederationError::InvalidByteLength {
            kind: "federation DKG ceremony id",
            expected: 32,
            found: 31
        })
    ));
}

#[test]
fn dkg_keyset_spec_rejects_more_than_u64_denominations() {
    let amounts = (1..=FEDERATION_MAX_DKG_KEYSET_AMOUNTS + 1)
        .map(|amount| Amount::from(amount as u64))
        .collect();

    assert!(matches!(
        FederationDkgKeysetSpec::new(CurrencyUnit::Sat, true, 0, None, amounts),
        Err(FederationError::Dkg(FederationDkgError::KeysetAmountLimitExceeded { found, max }))
            if found == FEDERATION_MAX_DKG_KEYSET_AMOUNTS + 1
                && max == FEDERATION_MAX_DKG_KEYSET_AMOUNTS
    ));
}

#[test]
fn dkg_keyset_spec_rejects_oversized_federation_roster() {
    let member_count = (FEDERATION_MAX_DKG_MEMBERS + 1) as u16;
    let params = ThresholdParams::with_bft_consensus(member_count, 44).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster_with_count(member_count),
        Vec::new(),
    )
    .expect("oversized public config remains valid outside dealer-free DKG");
    let spec = FederationDkgKeysetSpec::new(
        CurrencyUnit::Sat,
        true,
        0,
        None,
        [Amount::from(1)].into_iter().collect(),
    )
    .expect("bounded keyset spec");

    assert!(matches!(
        spec.validate_for_federation(&config),
        Err(FederationError::Dkg(FederationDkgError::MemberLimitExceeded { found, max }))
            if found == FEDERATION_MAX_DKG_MEMBERS + 1
                && max == FEDERATION_MAX_DKG_MEMBERS
    ));
}

#[test]
fn dkg_commitment_round_rejects_changed_reveal_after_commitment() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("public config");
    let mut reveals = dkg_reveals(&config);
    let commitments = dkg_commitments(&reveals);
    let round = FederationDkgCommitmentRound::new(&config, commitments).expect("commitment round");
    reveals
        .get_mut(&member_id(1))
        .expect("member reveal")
        .coefficient_commitments
        .get_mut(&Amount::from(1))
        .expect("amount commitments")[0] = bls_key(99).public_key_g2();

    assert!(matches!(
        round.validate_reveals(&config, &reveals),
        Err(FederationError::Dkg(FederationDkgError::Commitment { member_id: id, reason }))
            if id == member_id(1) && reason == "reveal hash mismatch"
    ));
}

#[test]
fn dkg_commitment_round_rejects_bad_reveal_coefficient_count() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("public config");
    let mut reveals = dkg_reveals(&config);
    let commitments = dkg_commitments(&reveals);
    let round = FederationDkgCommitmentRound::new(&config, commitments).expect("commitment round");
    reveals
        .get_mut(&member_id(1))
        .expect("member reveal")
        .coefficient_commitments
        .get_mut(&Amount::from(1))
        .expect("amount commitments")
        .pop();

    assert!(matches!(
        round.derive_federated_keyset(&config, &reveals),
        Err(FederationError::Dkg(FederationDkgError::CoefficientCountMismatch { member_id: id, .. }))
            if id == member_id(1)
    ));
}

#[test]
fn dkg_commitment_round_rejects_missing_or_unknown_participants() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("public config");
    let reveals = dkg_reveals(&config);
    let mut commitments = dkg_commitments(&reveals);
    commitments.remove(&member_id(2));

    assert!(matches!(
        FederationDkgCommitmentRound::new(&config, commitments),
        Err(FederationError::Dkg(FederationDkgError::CommitmentRound { reason }))
            if reason == "commitment count mismatch"
    ));

    let mut reveals_with_unknown = dkg_reveals(&config);
    reveals_with_unknown.remove(&member_id(2));
    reveals_with_unknown.insert(member_id(99), dkg_reveal(&config, member_id(99), 41));
    let commitments = dkg_commitments(&reveals_with_unknown);
    assert!(matches!(
        FederationDkgCommitmentRound::new(&config, commitments),
        Err(FederationError::UnknownMember { member_id: id }) if id == member_id(99)
    ));
}

#[test]
fn dkg_setup_state_collects_commitments_and_reveals_idempotently() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("public config");
    let reveals = dkg_reveals(&config);
    let commitments = dkg_commitments(&reveals);
    let mut state = FederationDkgSetupState::new(&config);

    assert!(state
        .complete_round(&config)
        .expect("partial round")
        .is_none());
    for commitment in commitments.values() {
        assert!(state
            .insert_commitment(&config, *commitment)
            .expect("insert commitment"));
        assert!(!state
            .insert_commitment(&config, *commitment)
            .expect("duplicate commitment"));
    }
    assert!(state.commitments_complete(&config));
    assert!(state
        .complete_round(&config)
        .expect("partial round")
        .is_none());

    for reveal in reveals.values() {
        assert!(state
            .insert_reveal(&config, reveal.clone())
            .expect("insert reveal"));
        assert!(!state
            .insert_reveal(&config, reveal.clone())
            .expect("duplicate reveal"));
    }

    assert!(state.reveals_complete(&config));
    let round = state
        .complete_round(&config)
        .expect("complete round")
        .expect("round complete");
    round
        .validate_reveals(&config, &reveals)
        .expect("reveals validate");
    let state_json = serde_json::to_string(&state).expect("state json");
    assert_eq!(
        serde_json::from_str::<FederationDkgSetupState>(&state_json).expect("state from json"),
        state
    );
}

#[test]
fn dkg_setup_state_rejects_conflicting_commitment_or_reveal() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("public config");
    let reveals = dkg_reveals(&config);
    let mut state = FederationDkgSetupState::new(&config);
    let first_reveal = reveals.get(&member_id(1)).expect("first reveal").clone();
    let first_commitment =
        FederationDkgParticipantCommitment::from_reveal(&first_reveal).expect("commitment");
    let conflicting_reveal = dkg_reveal(&config, member_id(1), 91);
    let conflicting_commitment =
        FederationDkgParticipantCommitment::from_reveal(&conflicting_reveal)
            .expect("conflicting commitment");

    state
        .insert_commitment(&config, first_commitment)
        .expect("insert commitment");
    assert!(matches!(
        state.insert_commitment(&config, conflicting_commitment),
        Err(FederationError::Dkg(FederationDkgError::Commitment { member_id: id, reason }))
            if id == member_id(1) && reason == "conflicting commitment"
    ));

    state
        .insert_reveal(&config, first_reveal)
        .expect("insert reveal");
    assert!(matches!(
        state.insert_reveal(&config, conflicting_reveal),
        Err(FederationError::Dkg(FederationDkgError::Commitment { member_id: id, reason }))
            if id == member_id(1) && reason == "conflicting reveal"
    ));
}

#[test]
fn dkg_setup_state_rejects_cross_ceremony_commitment_without_mutation() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("public config");
    let first_reveal = dkg_reveal(&config, member_id(1), 11);
    let first_commitment =
        FederationDkgParticipantCommitment::from_reveal(&first_reveal).expect("commitment");
    let mut other_reveal = dkg_reveal(&config, member_id(2), 21);
    other_reveal.ceremony_id = other_dkg_ceremony_id();
    let other_commitment = FederationDkgParticipantCommitment::from_reveal(&other_reveal)
        .expect("other ceremony commitment");
    let mut state = FederationDkgSetupState::new(&config);
    state
        .insert_commitment(&config, first_commitment)
        .expect("first commitment");

    assert!(matches!(
        state.insert_commitment(&config, other_commitment),
        Err(FederationError::Dkg(FederationDkgError::Commitment { member_id: id, reason }))
            if id == member_id(2) && reason == "commitment belongs to another ceremony"
    ));
    assert_eq!(state.ceremony_id, Some(dkg_ceremony_id()));
    assert_eq!(state.commitments.len(), 1);
    assert!(!state.commitments.contains_key(&member_id(2)));
}

#[test]
fn dkg_setup_state_rejects_reveal_without_prior_commitment() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("public config");
    let reveal = dkg_reveal(&config, member_id(1), 11);
    let mut state = FederationDkgSetupState::new(&config);

    assert!(matches!(
        state.insert_reveal(&config, reveal),
        Err(FederationError::Dkg(FederationDkgError::Commitment { member_id: id, reason }))
            if id == member_id(1) && reason == "missing prior commitment"
    ));
}

#[test]
fn dkg_participant_state_accepts_only_current_v2_shape() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let setup_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members.clone(),
        Vec::new(),
    )
    .expect("setup config");
    let keyset_spec = FederationDkgKeysetSpec::new(
        CurrencyUnit::Sat,
        true,
        7,
        Some(1_900_000_000),
        [Amount::from(1), Amount::from(2), Amount::from(4)]
            .into_iter()
            .collect(),
    )
    .expect("keyset spec");

    let state = FederationDkgParticipantState::generate(
        &setup_config,
        dkg_ceremony_id(),
        member_id(1),
        keyset_spec.clone(),
    )
    .expect("participant state");
    let state_json = serde_json::to_value(&state).expect("participant state json");
    assert_eq!(state_json["version"], serde_json::json!(2));
    for version in [0, 1, u16::MAX] {
        let mut unsupported = state_json.clone();
        unsupported["version"] = serde_json::json!(version);
        let unsupported = serde_json::from_value::<FederationDkgParticipantState>(unsupported)
            .expect("complete non-v2 state decodes before semantic validation");
        unsupported
            .validate(&setup_config)
            .expect_err("non-v2 participant state must fail closed");
    }
    let mut unknown = state_json;
    unknown["unknown_state_field"] = serde_json::json!(true);
    serde_json::from_value::<FederationDkgParticipantState>(unknown)
        .expect_err("unknown participant state fields must fail closed");
}

#[test]
fn dealer_free_dkg_participants_derive_same_five_member_keyset_after_reload() {
    let params = ThresholdParams::with_bft_consensus(5, 3).expect("params");
    let members = test_roster_with_count(5);
    let setup_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members.clone(),
        Vec::new(),
    )
    .expect("setup config");
    let keyset_spec = FederationDkgKeysetSpec::new(
        CurrencyUnit::Sat,
        true,
        7,
        Some(1_900_000_000),
        [Amount::from(1), Amount::from(2), Amount::from(4)]
            .into_iter()
            .collect(),
    )
    .expect("keyset spec");

    let participants = members
        .keys()
        .copied()
        .map(|participant_id| {
            let state = FederationDkgParticipantState::generate(
                &setup_config,
                dkg_ceremony_id(),
                participant_id,
                keyset_spec.clone(),
            )
            .expect("participant state");
            let encoded = serde_json::to_vec(&state).expect("participant state json");
            let reloaded = serde_json::from_slice::<FederationDkgParticipantState>(&encoded)
                .expect("reloaded participant state");
            reloaded
                .validate(&setup_config)
                .expect("reloaded state validates");
            assert_eq!(reloaded.member_id(), participant_id);
            assert_eq!(reloaded.ceremony_id(), dkg_ceremony_id());
            assert_eq!(reloaded.keyset_spec(), &keyset_spec);
            (participant_id, reloaded)
        })
        .collect::<BTreeMap<_, _>>();

    let first_state = participants.get(&member_id(1)).expect("first participant");
    let first_request = first_state
        .secret_share_request(member_id(1))
        .expect("self contribution");
    let first_secret_hex = crate::util::hex::encode(
        first_request
            .secret_shares
            .values()
            .next()
            .expect("first secret contribution")
            .to_secret_bytes(),
    );
    assert!(!format!("{first_state:?}").contains(&first_secret_hex));

    let reveals = participants
        .iter()
        .map(|(participant_id, state)| (*participant_id, state.reveal_request().reveal))
        .collect::<BTreeMap<_, _>>();
    let commitments = participants
        .iter()
        .map(|(participant_id, state)| {
            (
                *participant_id,
                state
                    .commitment_request()
                    .expect("participant commitment")
                    .commitment,
            )
        })
        .collect::<BTreeMap<_, _>>();
    let round = FederationDkgCommitmentRound::new(&setup_config, commitments).expect("DKG round");
    round
        .validate_reveals(&setup_config, &reveals)
        .expect("participant reveals");

    let mut expected_keyset = None;
    let mut member_secret_shares = BTreeMap::new();
    for receiver in members.keys().copied() {
        let participant_secret_shares = participants
            .iter()
            .map(|(participant_id, state)| {
                (
                    *participant_id,
                    state
                        .secret_share_request(receiver)
                        .expect("receiver contribution"),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let material = round
            .derive_member_keyset_share(
                &setup_config,
                &reveals,
                receiver,
                &participant_secret_shares,
            )
            .expect("derived member keyset share");
        assert_eq!(material.secret_shares.len(), keyset_spec.amounts.len());
        match &expected_keyset {
            Some(expected) => assert_eq!(&material.keyset, expected),
            None => expected_keyset = Some(material.keyset.clone()),
        }
        member_secret_shares.insert(receiver, material.secret_shares);
    }

    let keyset = expected_keyset.expect("derived keyset");
    assert_eq!(keyset.unit, keyset_spec.unit);
    assert_eq!(keyset.input_fee_ppk, keyset_spec.input_fee_ppk);
    assert_eq!(keyset.final_expiry, keyset_spec.final_expiry);
    keyset.validate(params, &members).expect("keyset validates");

    let amount = Amount::from(1);
    let blinded_message = BlsG1PublicKey::hash_to_curve(b"dealer-free DKG threshold signing");
    let signature_shares = members
        .keys()
        .map(|member_id| {
            let secret_share = member_secret_shares
                .get(member_id)
                .and_then(|shares| shares.get(&amount))
                .expect("member secret share");
            let signature_share = secret_share.blind_sign_share(&blinded_message);
            let public_share = keyset
                .public_shares
                .get(member_id)
                .and_then(|shares| shares.get(&amount))
                .expect("member public share");
            assert!(
                verify_blind_signature_share(&signature_share, &blinded_message, public_share)
                    .expect("signature share verification")
            );
            signature_share
        })
        .collect::<Vec<_>>();

    let threshold = usize::from(params.signature_threshold);
    let signature_subset = [
        signature_shares[0],
        signature_shares[2],
        signature_shares[4],
    ];
    let aggregate_signature = aggregate_blind_signature_shares(threshold, &signature_subset)
        .expect("aggregate threshold signature");
    let public_subset = [
        *keyset
            .public_shares
            .get(&member_id(1))
            .and_then(|shares| shares.get(&amount))
            .expect("first public share"),
        *keyset
            .public_shares
            .get(&member_id(3))
            .and_then(|shares| shares.get(&amount))
            .expect("third public share"),
        *keyset
            .public_shares
            .get(&member_id(5))
            .and_then(|shares| shares.get(&amount))
            .expect("fifth public share"),
    ];
    let aggregate_public_key = *keyset
        .aggregate_keys
        .get(&amount)
        .expect("aggregate public key");
    assert_eq!(
        aggregate_public_key_shares(threshold, &public_subset)
            .expect("aggregate threshold public key"),
        aggregate_public_key
    );
    verify_bls_blind_signature(
        aggregate_public_key.into(),
        aggregate_signature.into(),
        blinded_message.into(),
    )
    .expect("aggregate DKG signature verifies");
}

#[test]
fn dealer_free_dkg_participant_reload_rejects_tampered_secret_contribution() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let setup_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("setup config");
    let keyset_spec = FederationDkgKeysetSpec::new(
        CurrencyUnit::Sat,
        true,
        0,
        None,
        [Amount::from(1)].into_iter().collect(),
    )
    .expect("keyset spec");
    let mut state = FederationDkgParticipantState::generate(
        &setup_config,
        dkg_ceremony_id(),
        member_id(1),
        keyset_spec,
    )
    .expect("participant state");
    state
        .secret_share_requests
        .get_mut(&member_id(2))
        .expect("receiver contribution")
        .secret_shares
        .insert(
            Amount::from(1),
            evaluate_secret_key_coefficients(
                member_id(2).to_bls_signer_id(),
                &[bls_key(91), bls_key(92)],
            )
            .expect("tampered share"),
        );

    assert!(matches!(
        state.validate(&setup_config),
        Err(FederationError::Dkg(FederationDkgError::CommitmentForAmount { member_id: id, reason, .. }))
            if id == member_id(1)
                && reason.contains("does not match public commitments")
    ));
}

#[test]
fn dealer_free_dkg_rejects_participant_keyset_policy_mismatch() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let setup_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("setup config");
    let base_spec = FederationDkgKeysetSpec::new(
        CurrencyUnit::Sat,
        true,
        0,
        None,
        [Amount::from(1)].into_iter().collect(),
    )
    .expect("keyset spec");
    let mut participants = setup_config
        .members
        .keys()
        .copied()
        .map(|participant_id| {
            (
                participant_id,
                FederationDkgParticipantState::generate(
                    &setup_config,
                    dkg_ceremony_id(),
                    participant_id,
                    base_spec.clone(),
                )
                .expect("participant state"),
            )
        })
        .collect::<BTreeMap<_, _>>();
    participants
        .get_mut(&member_id(2))
        .expect("second participant")
        .reveal
        .keyset_spec
        .input_fee_ppk = 1;

    let reveals = participants
        .iter()
        .map(|(participant_id, state)| (*participant_id, state.reveal_request().reveal))
        .collect::<BTreeMap<_, _>>();
    let commitments = dkg_commitments(&reveals);
    let round = FederationDkgCommitmentRound::new(&setup_config, commitments).expect("DKG round");

    assert!(matches!(
        round.validate_reveals(&setup_config, &reveals),
        Err(FederationError::Dkg(FederationDkgError::Commitment { member_id: id, reason }))
            if id == member_id(2) && reason == "keyset specification mismatch"
    ));
}

#[test]
fn dkg_commitment_round_derives_keyset_and_pedersen_transcript() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let setup_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members.clone(),
        Vec::new(),
    )
    .expect("setup config");
    let reveals = dkg_reveals(&setup_config);
    let commitments = dkg_commitments(&reveals);
    let round = FederationDkgCommitmentRound::new(&setup_config, commitments).expect("round");

    let keyset = round
        .derive_federated_keyset(&setup_config, &reveals)
        .expect("derived federated keyset");
    assert_eq!(keyset.id.get_version(), KeySetVersion::Version02);
    assert_eq!(keyset.aggregate_keys.len(), 1);
    assert_eq!(keyset.public_shares.len(), members.len());
    keyset
        .validate(params, &members)
        .expect("derived keyset validates");

    let mut public_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset.clone()],
    )
    .expect("public config");
    let public_ceremony =
        FederationDkgPublicCeremony::new(&setup_config, round, reveals).expect("ceremony");
    let transcript = FederationDkgTranscript::pedersen_dkg(
        &public_config,
        std::slice::from_ref(&public_ceremony),
        &dkg_transcript_private_configs(&public_config),
    )
    .expect("pedersen DKG transcript");
    assert_eq!(
        transcript.transcript_hash.to_hex(),
        "539207dff801c2e1d3174aa0cba18be33b29cd3fa298598bb821858a2fabe2ac"
    );
    assert_eq!(
        transcript.payload.setup_method,
        FederationDkgSetupMethod::PedersenDkg
    );
    assert_eq!(transcript.payload.keysets.len(), 1);
    assert_eq!(transcript.payload.keysets[0].keyset_id, keyset.id);
    assert_eq!(transcript.payload.keysets[0].unit, keyset.unit);
    assert_eq!(transcript.payload.ceremonies, vec![public_ceremony]);
    assert_eq!(
        transcript.payload.ceremonies[0].ceremony_id(),
        dkg_ceremony_id()
    );
    assert_eq!(transcript.payload.keysets[0].active, keyset.active);
    assert_eq!(
        transcript.payload.keysets[0].input_fee_ppk,
        keyset.input_fee_ppk
    );
    assert_eq!(
        transcript.payload.keysets[0].final_expiry,
        keyset.final_expiry
    );
    transcript
        .validate_against_config(&public_config)
        .expect("transcript validates");

    public_config.setup_transcript = Some(transcript);
    public_config.validate().expect("config with transcript");
}

#[test]
fn dkg_pedersen_transcript_binds_complete_public_ceremony() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let setup_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members.clone(),
        Vec::new(),
    )
    .expect("setup config");
    let reveals = dkg_reveals(&setup_config);
    let commitments = dkg_commitments(&reveals);
    let round = FederationDkgCommitmentRound::new(&setup_config, commitments).expect("round");
    let keyset = round
        .derive_federated_keyset(&setup_config, &reveals)
        .expect("keyset");
    let public_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset.clone()],
    )
    .expect("public config");
    let public_ceremony = FederationDkgPublicCeremony::new(&setup_config, round, reveals.clone())
        .expect("public ceremony");
    let private_configs = dkg_transcript_private_configs(&public_config);
    let transcript = FederationDkgTranscript::pedersen_dkg(
        &public_config,
        std::slice::from_ref(&public_ceremony),
        &private_configs,
    )
    .expect("pedersen transcript");

    assert!(matches!(
        FederationDkgTranscript::hash_for_config(
            FederationDkgSetupMethod::PedersenDkg,
            &public_config,
            &[],
        ),
        Err(FederationError::Dkg(FederationDkgError::Transcript { reason }))
            if reason == "Pedersen DKG transcript is missing public ceremonies"
    ));

    let mut relabeled_reveals = reveals;
    for reveal in relabeled_reveals.values_mut() {
        reveal.ceremony_id = other_dkg_ceremony_id();
    }
    let relabeled_commitments = dkg_commitments(&relabeled_reveals);
    let relabeled_round = FederationDkgCommitmentRound::new(&setup_config, relabeled_commitments)
        .expect("relabeled round");
    let relabeled_ceremony =
        FederationDkgPublicCeremony::new(&setup_config, relabeled_round, relabeled_reveals)
            .expect("relabeled ceremony");
    assert_eq!(
        relabeled_ceremony
            .derive_federated_keyset(&setup_config)
            .expect("relabeled keyset"),
        keyset
    );
    let relabeled_hash = FederationDkgTranscript::hash_for_config(
        FederationDkgSetupMethod::PedersenDkg,
        &public_config,
        std::slice::from_ref(&relabeled_ceremony),
    )
    .expect("relabeled transcript hash");
    assert_ne!(relabeled_hash, transcript.transcript_hash);
    assert!(matches!(
        FederationDkgTranscript::from_signatures(
            FederationDkgSetupMethod::PedersenDkg,
            &public_config,
            std::slice::from_ref(&relabeled_ceremony),
            transcript.signatures.clone(),
        ),
        Err(FederationError::Dkg(
            FederationDkgError::TranscriptSignatureVerificationFailed { .. }
        ))
    ));

    let mut tampered = transcript;
    tampered.payload.ceremonies[0]
        .reveals
        .get_mut(&member_id(1))
        .expect("first reveal")
        .coefficient_commitments
        .get_mut(&Amount::from(1))
        .expect("amount commitments")[0] = bls_key(99).public_key_g2();
    assert!(matches!(
        tampered.validate_against_config(&public_config),
        Err(FederationError::Dkg(FederationDkgError::Transcript { reason }))
            if reason == "transcript hash does not match payload"
    ));
}

#[test]
fn dkg_commitment_round_derives_member_keyset_share() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let setup_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members.clone(),
        Vec::new(),
    )
    .expect("setup config");
    let reveals = dkg_reveals(&setup_config);
    let commitments = dkg_commitments(&reveals);
    let round = FederationDkgCommitmentRound::new(&setup_config, commitments).expect("round");
    let local_member = member_id(2);
    let material = round
        .derive_member_keyset_share(
            &setup_config,
            &reveals,
            local_member,
            &dkg_member_secret_contributions(&setup_config, local_member),
        )
        .expect("local member keyset share");

    assert_eq!(material.keyset.id.get_version(), KeySetVersion::Version02);
    assert_eq!(material.secret_shares.len(), 1);
    let public_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![material.keyset.clone()],
    )
    .expect("public config");
    let private_config = MemberConfigPrivate {
        federation_id: None,
        member_id: local_member,
        identity_secret_key: identity_secret(local_member),
        keyset_secret_shares: BTreeMap::from([(material.keyset.id, material.secret_shares)]),
        setup_transcript_hash: None,
    };
    private_config
        .validate_against_public(&public_config)
        .expect("derived private config validates");
}

#[test]
fn dkg_finalized_member_config_assembles_from_durable_records() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let setup_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members.clone(),
        Vec::new(),
    )
    .expect("setup config");
    let reveals = dkg_reveals(&setup_config);
    let commitments = dkg_commitments(&reveals);
    let round = FederationDkgCommitmentRound::new(&setup_config, commitments).expect("round");
    let local_member = member_id(2);
    let keyset_share = round
        .derive_member_keyset_share(
            &setup_config,
            &reveals,
            local_member,
            &dkg_member_secret_contributions(&setup_config, local_member),
        )
        .expect("local member keyset share");
    let mut public_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset_share.keyset.clone()],
    )
    .expect("public config");
    let private_configs = dkg_transcript_private_configs(&public_config);
    let transcript_signatures = dkg_transcript_signature_records(
        &public_config,
        std::slice::from_ref(&keyset_share.public_ceremony),
        &private_configs,
    );
    let finalized = FederationDkgFinalizedMemberConfig::from_records(
        &setup_config,
        private_configs
            .get(&local_member)
            .expect("local private config"),
        std::slice::from_ref(&keyset_share),
        &transcript_signatures,
    )
    .expect("finalized member config");
    let transcript = finalized
        .public_config
        .setup_transcript
        .as_ref()
        .expect("setup transcript");

    assert_eq!(finalized.public_config.keysets, vec![keyset_share.keyset]);
    assert_eq!(
        finalized.private_config.federation_id,
        Some(finalized.public_config.federation_id)
    );
    assert_eq!(
        finalized.private_config.setup_transcript_hash,
        Some(transcript.transcript_hash)
    );
    finalized
        .private_config
        .validate_against_public(&finalized.public_config)
        .expect("finalized private validates");

    public_config.setup_transcript = Some(transcript.clone());
    assert_eq!(finalized.public_config, public_config);
}

#[test]
fn dkg_finalized_member_config_rejects_missing_transcript_signature() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let setup_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members.clone(),
        Vec::new(),
    )
    .expect("setup config");
    let reveals = dkg_reveals(&setup_config);
    let commitments = dkg_commitments(&reveals);
    let round = FederationDkgCommitmentRound::new(&setup_config, commitments).expect("round");
    let local_member = member_id(2);
    let keyset_share = round
        .derive_member_keyset_share(
            &setup_config,
            &reveals,
            local_member,
            &dkg_member_secret_contributions(&setup_config, local_member),
        )
        .expect("local member keyset share");
    let public_config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset_share.keyset.clone()],
    )
    .expect("public config");
    let private_configs = dkg_transcript_private_configs(&public_config);
    let mut transcript_signatures = dkg_transcript_signature_records(
        &public_config,
        std::slice::from_ref(&keyset_share.public_ceremony),
        &private_configs,
    );
    transcript_signatures.retain(|signature| signature.signer != member_id(3));

    assert!(matches!(
        FederationDkgFinalizedMemberConfig::from_records(
            &setup_config,
            private_configs
                .get(&local_member)
                .expect("local private config"),
            &[keyset_share],
            &transcript_signatures,
        ),
        Err(FederationError::Dkg(FederationDkgError::MissingTranscriptSignature { member_id: missing }))
            if missing == member_id(3)
    ));
}

#[test]
fn dkg_member_keyset_share_rejects_bad_secret_contributions() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("public config");
    let reveals = dkg_reveals(&config);
    let commitments = dkg_commitments(&reveals);
    let round = FederationDkgCommitmentRound::new(&config, commitments).expect("commitment round");
    let local_member = member_id(2);
    let mut contributions = dkg_member_secret_contributions(&config, local_member);
    contributions
        .get_mut(&member_id(1))
        .expect("participant one")
        .secret_shares
        .insert(
            Amount::from(1),
            evaluate_secret_key_coefficients(
                local_member.to_bls_signer_id(),
                &[bls_key(91), bls_key(92)],
            )
            .expect("bad secret contribution"),
        );

    assert!(matches!(
        round.derive_member_keyset_share(
            &config,
            &reveals,
            local_member,
            &contributions,
        ),
        Err(FederationError::Dkg(FederationDkgError::CommitmentForAmount { member_id: id, reason, .. }))
            if id == member_id(1)
                && reason.contains("local secret contribution mismatch")
    ));

    let mut wrong_ceremony = dkg_member_secret_contributions(&config, local_member);
    wrong_ceremony
        .get_mut(&member_id(1))
        .expect("participant one")
        .ceremony_id = other_dkg_ceremony_id();
    assert!(matches!(
        round.derive_member_keyset_share(
            &config,
            &reveals,
            local_member,
            &wrong_ceremony,
        ),
        Err(FederationError::Dkg(FederationDkgError::Commitment { member_id: id, reason }))
            if id == member_id(1)
                && reason == "secret contribution belongs to another ceremony"
    ));

    let mut wrong_signer = dkg_member_secret_contributions(&config, local_member);
    let mut wrong_signer_coefficients = dkg_amount_coefficients(11);
    let wrong_signer_amount_coefficients = wrong_signer_coefficients
        .remove(&Amount::from(1))
        .expect("amount coefficients");
    wrong_signer
        .get_mut(&member_id(1))
        .expect("participant one")
        .secret_shares
        .insert(
            Amount::from(1),
            evaluate_secret_key_coefficients(
                member_id(3).to_bls_signer_id(),
                &wrong_signer_amount_coefficients,
            )
            .expect("wrong-signer contribution"),
        );

    assert!(matches!(
        round.derive_member_keyset_share(
            &config,
            &reveals,
            local_member,
            &wrong_signer,
        ),
        Err(FederationError::Dkg(FederationDkgError::CommitmentForAmount { member_id: id, reason, .. }))
            if id == member_id(1)
                && reason.contains("secret contribution signer mismatch")
    ));
}

#[test]
fn dkg_reveal_rejects_keyset_spec_amount_mismatch() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        test_roster(),
        Vec::new(),
    )
    .expect("public config");
    let mut reveals = dkg_reveals(&config);
    reveals
        .get_mut(&member_id(1))
        .expect("first reveal")
        .coefficient_commitments
        .insert(
            Amount::from(2),
            vec![bls_key(41).public_key_g2(), bls_key(42).public_key_g2()],
        );
    let commitments = dkg_commitments(&reveals);
    let round = FederationDkgCommitmentRound::new(&config, commitments).expect("commitment round");

    assert!(matches!(
        round.derive_federated_keyset(&config, &reveals),
        Err(FederationError::Dkg(FederationDkgError::Commitment { member_id: id, reason }))
            if id == member_id(1)
                && reason == "keyset specification amount set mismatch"
    ));
}

#[test]
fn federation_payment_policy_validates_real_backend_quorum() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (keyset, _) = test_keyset(&members);
    let mut config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset],
    )
    .expect("config");

    config.validate().expect("consensus quorum policy");
    let mint_policy =
        *config.payment_verification_policy(FederationPaymentObservationContext::MintQuote);
    assert!(!mint_policy.permits_single_observation_finality());
    assert_eq!(
        mint_policy.required_matching_observations(),
        params.consensus_threshold
    );

    config.payment_observation_policy =
        FederationPaymentObservationPolicy::member_quorum(params.consensus_threshold - 1);
    assert!(matches!(
        config.validate(),
        Err(FederationError::InvalidPaymentObservationQuorum {
            context: FederationPaymentObservationContext::MintQuote,
            required,
            members: 3,
            consensus_threshold,
        }) if required == params.consensus_threshold - 1
            && consensus_threshold == params.consensus_threshold
    ));

    config.payment_observation_policy =
        FederationPaymentObservationPolicy::member_quorum(params.member_count + 1);
    assert!(matches!(
        config.validate(),
        Err(FederationError::InvalidPaymentObservationQuorum {
            context: FederationPaymentObservationContext::MintQuote,
            required,
            members,
            ..
        }) if required == params.member_count + 1 && members == params.member_count
    ));
}

#[test]
fn federation_payment_policy_evaluates_observation_quorum() {
    let development =
        FederationPaymentVerificationPolicy::development_single_observation_for_testing();
    let real = FederationPaymentVerificationPolicy::member_quorum(2);
    let single = FederationPaymentObservationQuorum {
        context: FederationPaymentObservationContext::MintQuote,
        required: 2,
        matching_observers: vec![member_id(1)],
        conflicting_observers: Vec::new(),
    };
    development
        .evaluate_quorum(&single)
        .expect("development policy accepts one matching observer");

    assert!(matches!(
        real.evaluate_quorum(&single),
        Err(FederationError::PaymentObservationQuorumNotSatisfied {
            context: FederationPaymentObservationContext::MintQuote,
            required: 2,
            found: 1,
        })
    ));

    let matching = FederationPaymentObservationQuorum {
        matching_observers: vec![member_id(1), member_id(2)],
        ..single.clone()
    };
    real.evaluate_quorum(&matching)
        .expect("real policy accepts matching quorum");

    let conflicting = FederationPaymentObservationQuorum {
        matching_observers: vec![member_id(1), member_id(2)],
        conflicting_observers: vec![member_id(3)],
        ..single
    };
    real.evaluate_quorum(&conflicting)
        .expect("minority disagreement does not veto a matching quorum");
}

#[test]
fn federation_config_rejects_v2_aggregate_keyset() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (mut keyset, _) = test_keyset(&members);
    keyset.id = Id::v2_from_data(
        &keyset.keys(),
        &keyset.unit,
        keyset.input_fee_ppk,
        keyset.final_expiry,
    );

    assert!(matches!(
        FederationConfig::new(
            crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
            params,
            members,
            vec![keyset]
        ),
        Err(FederationError::InvalidFederatedKeysetVersion { .. })
    ));
}

#[test]
fn federation_config_rejects_v1_aggregate_keyset() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (mut keyset, _) = test_keyset(&members);
    keyset.id = Id::v1_from_keys(&keyset.keys());

    assert!(matches!(
        FederationConfig::new(
            crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
            params,
            members,
            vec![keyset]
        ),
        Err(FederationError::InvalidFederatedKeysetVersion { .. })
    ));
}

#[test]
fn federation_config_rejects_non_bls_aggregate_keyset_json() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (keyset, _) = test_keyset(&members);
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset],
    )
    .expect("config");
    let mut json = serde_json::to_value(&config).expect("config json");
    let keysets = json
        .get_mut("keysets")
        .and_then(serde_json::Value::as_array_mut)
        .expect("keysets array");
    let aggregate_keys = keysets
        .get_mut(0)
        .and_then(|keyset| keyset.get_mut("aggregate_keys"))
        .and_then(serde_json::Value::as_object_mut)
        .expect("aggregate key map");
    let amount_key = aggregate_keys.keys().next().expect("amount key").to_owned();
    aggregate_keys.insert(
        amount_key,
        serde_json::Value::String(
            "02a8cda4cf448bfce9a9e46e588c06ea1780fcb94e3bbdf3277f42995d403a8b0c".to_string(),
        ),
    );

    assert!(
        serde_json::from_value::<FederationConfig>(json).is_err(),
        "secp-style public key must not deserialize as a BLS aggregate key"
    );
}

#[test]
fn federated_keyset_validates_member_rotation_proof_of_possession() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (keyset, private_shares) = test_keyset_with_seed(&members, 7);
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset.clone()],
    )
    .expect("config");
    let member_id = member_id(1);
    let member_shares = private_shares
        .get(&member_id)
        .expect("member private shares");

    keyset
        .validate_member_rotation_proof_of_possession(
            config.federation_id,
            member_id,
            member_shares,
        )
        .expect("member proves rotation share possession");
}

#[test]
fn federated_keyset_rejects_wrong_member_rotation_secret_share() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (keyset, _) = test_keyset_with_seed(&members, 7);
    let (_, wrong_private_shares) = test_keyset_with_seed(&members, 9);
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset.clone()],
    )
    .expect("config");
    let member_id = member_id(1);
    let member_shares = wrong_private_shares
        .get(&member_id)
        .expect("wrong member private shares");

    assert!(matches!(
        keyset.validate_member_rotation_proof_of_possession(
            config.federation_id,
            member_id,
            member_shares,
        ),
        Err(FederationError::PrivateShareMismatch { .. })
    ));
}

#[test]
fn federation_config_applies_keyset_rotation_to_active_outputs() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (old_keyset, _) = test_keyset_with_seed(&members, 1);
    let (new_keyset, _) = test_keyset_with_seed(&members, 7);
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![old_keyset.clone()],
    )
    .expect("config");
    let old_output = BlindedMessage::new(
        Amount::from(1),
        old_keyset.id,
        PublicKey::from(BlsG1PublicKey::hash_to_curve(b"old rotation output")),
    );
    let new_output = BlindedMessage::new(
        Amount::from(1),
        new_keyset.id,
        PublicKey::from(BlsG1PublicKey::hash_to_curve(b"new rotation output")),
    );

    config
        .validate_blinded_outputs(std::slice::from_ref(&old_output))
        .expect("old keyset active before rotation");
    let rotated = config
        .apply_keyset_rotation(&FederationKeysetRotationOperation {
            keyset: new_keyset.clone(),
        })
        .expect("apply keyset rotation");

    assert_eq!(rotated.keysets.len(), 2);
    assert!(
        !rotated
            .keysets
            .iter()
            .find(|keyset| keyset.id == old_keyset.id)
            .expect("old keyset")
            .active
    );
    assert!(
        rotated
            .keysets
            .iter()
            .find(|keyset| keyset.id == new_keyset.id)
            .expect("new keyset")
            .active
    );
    assert!(matches!(
        rotated.validate_blinded_outputs(std::slice::from_ref(&old_output)),
        Err(FederationError::InactiveFederatedKeyset { .. })
    ));
    rotated
        .validate_blinded_restore_outputs(&[old_output])
        .expect("old keyset remains restorable after rotation");
    rotated
        .validate_blinded_outputs(&[new_output])
        .expect("new keyset active after rotation");
}

#[test]
fn federation_config_rejects_inactive_keyset_rotation_target() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (old_keyset, _) = test_keyset_with_seed(&members, 1);
    let (mut new_keyset, _) = test_keyset_with_seed(&members, 7);
    new_keyset.active = false;
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![old_keyset],
    )
    .expect("config");

    assert!(matches!(
        config.apply_keyset_rotation(&FederationKeysetRotationOperation { keyset: new_keyset }),
        Err(FederationError::InactiveFederatedKeyset { .. })
    ));
}

#[test]
fn federation_config_allows_zero_amount_change_placeholders() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (keyset, _) = test_keyset(&members);
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset.clone()],
    )
    .expect("config");
    let placeholder = BlindedMessage::new(
        Amount::ZERO,
        keyset.id,
        PublicKey::from(BlsG1PublicKey::hash_to_curve(b"change placeholder")),
    );

    assert!(matches!(
        config.validate_blinded_outputs(std::slice::from_ref(&placeholder)),
        Err(FederationError::UnknownFederatedKeysetAmount { .. })
    ));
    config
        .validate_blinded_change_outputs(&[placeholder])
        .expect("change placeholder");
}

#[test]
fn federation_config_rejects_non_v3_change_placeholders() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (keyset, _) = test_keyset(&members);
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        params,
        members,
        vec![keyset.clone()],
    )
    .expect("config");
    let placeholder = BlindedMessage::new(
        Amount::ZERO,
        Id::v2_from_data(
            &keyset.keys(),
            &keyset.unit,
            keyset.input_fee_ppk,
            keyset.final_expiry,
        ),
        PublicKey::from(BlsG1PublicKey::hash_to_curve(b"non-v3 change placeholder")),
    );

    assert!(matches!(
        config.validate_blinded_change_outputs(&[placeholder]),
        Err(FederationError::InvalidFederatedKeysetVersion { .. })
    ));
}

#[test]
fn federation_config_rejects_mismatched_share() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let members = test_roster();
    let (mut keyset, _) = test_keyset(&members);
    let amount = Amount::from(1);
    let wrong_keyset = trusted_dealer_keygen(
        &[bls_key(9), bls_key(10)],
        &[
            member_id(1).to_bls_signer_id(),
            member_id(2).to_bls_signer_id(),
        ],
    )
    .expect("wrong keyset");
    keyset
        .public_shares
        .get_mut(&member_id(1))
        .expect("member shares")
        .insert(amount, wrong_keyset.public_shares()[0]);
    let setup_authorization = FederationSetupAuthorizationHash::from_bytes([1; 32]);

    assert!(matches!(
        FederationConfig::new(setup_authorization, params, members, vec![keyset]),
        Err(FederationError::AggregateKeyMismatch { amount, .. }) if amount == Amount::from(1)
    ));
}

#[test]
fn federation_config_rejects_wrong_identity_key_kind() {
    let params = ThresholdParams::with_bft_consensus(3, 2).expect("params");
    let mut members = test_roster();
    let member_id = member_id(1);
    members
        .get_mut(&member_id)
        .expect("member")
        .identity_public_key = SecretKey::bls_from_reduced_bytes(&[9; 32]).public_key();
    let setup_authorization = FederationSetupAuthorizationHash::from_bytes([1; 32]);

    assert!(matches!(
        FederationConfig::new(setup_authorization, params, members, Vec::new()),
        Err(FederationError::InvalidIdentityKeyKind { member_id: id }) if id == member_id
    ));
}
