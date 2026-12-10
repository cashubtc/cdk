//! Federation startup, configuration, and roster validation tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use cdk::mint::MintBuilder;

use super::configuration::*;
#[cfg(feature = "iroh")]
use crate::iroh_runtime;
use crate::{config, test_utils};

#[cfg(feature = "federation-bdk")]
const TEST_MNEMONIC: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

fn temp_seed_file(name: &str) -> PathBuf {
    test_utils::unique_temp_path(name)
}

/// [`configure_federation`] over the config [`FederationStartup::load`] reads.
#[cfg(feature = "federation")]
fn configure_federation_from_settings(
    settings: &config::Settings,
    builder: MintBuilder,
) -> Result<MintBuilder> {
    Ok(configure_federation(
        FederationStartup::load(settings)?.as_ref(),
        builder,
    ))
}

/// Check the Iroh roster against the member config files `settings` names.
#[cfg(all(feature = "federation", feature = "iroh"))]
fn validate_roster(
    settings: &config::Settings,
    runtime: &iroh_runtime::MintdIrohRuntime,
) -> Result<()> {
    let federation = settings.federation.as_ref().expect("federation settings");
    let public_config = read_public_federation_config(
        federation
            .public_config_path
            .as_deref()
            .expect("public config path"),
    )?;
    let private_config = read_federation_json(
        federation
            .private_config_path
            .as_deref()
            .expect("private config path"),
        "private federation config",
    )?;
    let configured = cdk::mint::FederationRuntimeConfig::new(public_config, private_config)?;
    iroh_runtime::validate_federation_roster(settings, Some(&configured), Some(runtime))
}

#[cfg(all(feature = "federation", feature = "sqlite"))]
fn two_member_trusted_dealer_bundle() -> (
    cdk_common::federation::TrustedDealerConfigBundle,
    cdk_common::federation::MemberId,
) {
    two_member_trusted_dealer_bundle_with_urls(
        "https://mint1.example.com",
        "https://fed1.example.com",
        "https://mint2.example.com",
        "https://fed2.example.com",
    )
}

#[cfg(all(feature = "federation", feature = "sqlite"))]
fn two_member_trusted_dealer_bundle_with_urls(
    local_public_url: &str,
    local_federation_url: &str,
    peer_public_url: &str,
    peer_federation_url: &str,
) -> (
    cdk_common::federation::TrustedDealerConfigBundle,
    cdk_common::federation::MemberId,
) {
    use std::collections::BTreeMap;
    use std::str::FromStr;

    use cdk_common::federation::{
        generate_trusted_dealer_configs, MemberId, ThresholdParams, TrustedDealerKeysetSpec,
        TrustedDealerMember,
    };
    use cdk_common::mint_url::MintUrl;
    use cdk_common::nuts::nut01::BlsSecretKey;
    use cdk_common::{Amount, CurrencyUnit, SecretKey};

    let member_id = MemberId::new(1).expect("member id");
    let member = TrustedDealerMember::new(
        member_id,
        MintUrl::from_str(local_public_url).expect("public mint url"),
        MintUrl::from_str(local_federation_url).expect("federation api url"),
        SecretKey::from_slice(&[1; 32]).expect("identity secret"),
    );
    let peer_id = MemberId::new(2).expect("peer id");
    let peer = TrustedDealerMember::new(
        peer_id,
        MintUrl::from_str(peer_public_url).expect("peer public mint url"),
        MintUrl::from_str(peer_federation_url).expect("peer federation api url"),
        SecretKey::from_slice(&[2; 32]).expect("peer identity secret"),
    );
    let keyset = TrustedDealerKeysetSpec::new(
        CurrencyUnit::Sat,
        true,
        0,
        None,
        BTreeMap::from([(
            Amount::from(1),
            vec![BlsSecretKey::from_reduced_bytes(&[2; 32])],
        )]),
    );
    let bundle = generate_trusted_dealer_configs(
        ThresholdParams::with_bft_consensus(2, 1).expect("params"),
        vec![member, peer],
        vec![keyset],
    )
    .expect("trusted dealer bundle");

    (bundle, member_id)
}

#[cfg(all(
    feature = "federation",
    feature = "sqlite",
    not(feature = "federation-test-utils")
))]
#[test]
fn production_startup_rejects_trusted_dealer_transcript() {
    let (bundle, _) = two_member_trusted_dealer_bundle();
    let err = validate_federation_setup_method_startup_policy(&bundle.public_config)
        .expect_err("production startup must reject trusted-dealer setup");
    assert!(err.to_string().contains("test-only"));
}

#[cfg(all(
    feature = "federation",
    feature = "sqlite",
    feature = "federation-test-utils"
))]
#[test]
fn test_utils_startup_accepts_trusted_dealer_transcript() {
    let (bundle, _) = two_member_trusted_dealer_bundle();
    validate_federation_setup_method_startup_policy(&bundle.public_config)
        .expect("test-utils build accepts trusted-dealer setup");
}

#[cfg(all(
    feature = "federation",
    feature = "sqlite",
    feature = "federation-test-utils"
))]
#[tokio::test]
async fn federation_config_is_read_once_into_the_startup_value() {
    assert!(FederationStartup::load(&config::Settings::default())
        .expect("standalone settings")
        .is_none());
    let disabled = config::Settings {
        federation: Some(config::Federation::default()),
        ..config::Settings::default()
    };
    assert!(FederationStartup::load(&disabled)
        .expect("disabled federation")
        .is_none());

    let (bundle, member_id) = two_member_trusted_dealer_bundle();
    let (public_config_path, private_config_path) = write_federation_config_fixture(
        "read_once",
        serde_json::to_string(&bundle.public_config).expect("public config JSON"),
        serde_json::to_string(
            bundle
                .private_configs
                .get(&member_id)
                .expect("private config"),
        )
        .expect("private config JSON"),
    );
    let settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            allow_development_payment_observation_policy: true,
            public_config_path: Some(public_config_path.clone()),
            private_config_path: Some(private_config_path.clone()),
            ..config::Federation::default()
        }),
        ..config::Settings::default()
    };
    let startup = FederationStartup::load(&settings)
        .expect("member config")
        .expect("federation enabled");
    assert_eq!(startup.runtime.member_id(), member_id);
    assert!(startup.dkg.is_none());

    // Later startup steps use the parsed value, not the files.
    fs::remove_file(&public_config_path).expect("remove public config");
    fs::remove_file(&private_config_path).expect("remove private config");
    let builder = configure_federation(
        Some(&startup),
        MintBuilder::new(Arc::new(
            cdk_sqlite::mint::memory::empty().await.expect("database"),
        )),
    );
    assert_eq!(
        builder
            .federation_config()
            .expect("attached federation config")
            .member_id(),
        member_id
    );
}

#[cfg(feature = "federation")]
#[test]
fn federation_member_config_does_not_restate_consensus_bindings() {
    for (label, document) in [
        (
            "on-chain network",
            "[onchain_wallet]\nnetwork = \"regtest\"\n",
        ),
        (
            "on-chain confirmations",
            "[onchain_wallet]\nminimum_confirmations = 1\n",
        ),
        (
            "on-chain fee policy",
            "[onchain_wallet]\nfee_policy_version = 1\n",
        ),
    ] {
        let error = toml::from_str::<config::Federation>(document)
            .expect_err(label)
            .to_string();
        assert!(error.contains("unknown field"), "{label}: {error}");
    }
    #[cfg(feature = "federation-bark")]
    for (label, document) in [
        ("Bark network", "[bark]\nnetwork = \"regtest\"\n"),
        (
            "Ark server key",
            "[bark]\nark_server_public_key = \"02aa\"\n",
        ),
    ] {
        let error = toml::from_str::<config::Federation>(document)
            .expect_err(label)
            .to_string();
        assert!(error.contains("unknown field"), "{label}: {error}");
    }
}

#[cfg(all(feature = "federation", feature = "sqlite"))]
fn write_federation_config_fixture(
    label: &str,
    public_config_json: String,
    private_config_json: String,
) -> (PathBuf, PathBuf) {
    let public_config_path = temp_seed_file(&format!("fed_public_config_{label}"));
    let private_config_path = temp_seed_file(&format!("fed_private_config_{label}"));
    fs::write(&public_config_path, public_config_json).expect("public config should be written");
    write_private_config_fixture(&private_config_path, &private_config_json);

    (public_config_path, private_config_path)
}

#[cfg(all(feature = "federation", feature = "sqlite"))]
fn write_private_config_fixture(path: &Path, contents: &str) {
    fs::write(path, contents).expect("private config should be written");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .expect("private config permissions");
    }
}

#[cfg(all(
    feature = "federation",
    feature = "sqlite",
    feature = "federation-test-utils"
))]
#[tokio::test]
async fn configure_federation_loads_aleph_bft_runtime_config() {
    use cdk::mint::{FederationMode, MintBuilder};
    use cdk_common::federation::FederationPaymentObservationPolicy;
    use cdk_sqlite::mint::memory;

    let (mut bundle, member_id) = two_member_trusted_dealer_bundle();
    bundle.public_config.payment_observation_policy =
        FederationPaymentObservationPolicy::member_quorum(
            bundle.public_config.threshold_params.consensus_threshold,
        );
    bundle.public_config.validate().expect("public config");

    let public_config_path = temp_seed_file("fed_public_config");
    let private_config_path = temp_seed_file("fed_private_config");
    fs::write(
        &public_config_path,
        serde_json::to_string(&bundle.public_config).expect("public config json"),
    )
    .expect("public config should be written");
    write_private_config_fixture(
        &private_config_path,
        &serde_json::to_string(
            bundle
                .private_configs
                .get(&member_id)
                .expect("private config"),
        )
        .expect("private config json"),
    );

    let settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            allow_development_payment_observation_policy: false,
            setup_config_path: None,
            public_config_path: Some(public_config_path.clone()),
            private_config_path: Some(private_config_path.clone()),
            restore_manifest_path: None,
            peer_sync: config::FederationPeerSync::default(),
            dkg: config::FederationDkg::default(),
            onchain_wallet: config::FederationOnchainWallet::default(),
            #[cfg(feature = "federation-bark")]
            bark: config::FederationBarkWallet::default(),
        }),
        ..Default::default()
    };
    let localstore = Arc::new(memory::empty().await.expect("sqlite memory db"));
    let builder = MintBuilder::new(localstore);
    let builder =
        configure_federation_from_settings(&settings, builder).expect("federation config");

    assert_eq!(builder.federation_mode(), FederationMode::Member);
    let runtime_config = builder.federation_config().expect("runtime config");
    assert_eq!(runtime_config.member_id(), member_id);

    let _ = fs::remove_file(public_config_path);
    let _ = fs::remove_file(private_config_path);
}

#[cfg(all(feature = "federation", feature = "iroh", feature = "sqlite"))]
#[tokio::test]
async fn iroh_roster_validation_binds_local_identity_and_static_peer_tickets() {
    let local_node = cdk_iroh::IrohNode::ephemeral(cdk_iroh::IrohConfig::static_only())
        .await
        .expect("local Iroh node");
    let remote_node = cdk_iroh::IrohNode::ephemeral(cdk_iroh::IrohConfig::static_only())
        .await
        .expect("remote Iroh node");
    let local_url = format!("iroh://{}", local_node.endpoint_id());
    let remote_url = format!("iroh://{}", remote_node.endpoint_id());
    let (bundle, member_id) = two_member_trusted_dealer_bundle_with_urls(
        &local_url,
        &local_url,
        "https://mint2.example.com",
        &remote_url,
    );
    let (public_config_path, private_config_path) = write_federation_config_fixture(
        "iroh_roster",
        serde_json::to_string(&bundle.public_config).expect("public config JSON"),
        serde_json::to_string(
            bundle
                .private_configs
                .get(&member_id)
                .expect("private config"),
        )
        .expect("private config JSON"),
    );
    let mut iroh = config::Iroh {
        enabled: true,
        discovery: config::IrohDiscovery::Static,
        bind_addr: Some("127.0.0.1:0".parse().expect("bind address")),
        ..config::Iroh::default()
    };
    let settings = |iroh: config::Iroh| config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            public_config_path: Some(public_config_path.clone()),
            private_config_path: Some(private_config_path.clone()),
            ..config::Federation::default()
        }),
        iroh: Some(iroh),
        ..config::Settings::default()
    };
    let runtime = iroh_runtime::MintdIrohRuntime {
        node: local_node.clone(),
    };

    let missing = validate_roster(&settings(iroh.clone()), &runtime)
        .expect_err("static discovery requires the remote roster ticket");
    assert!(missing.to_string().contains("missing endpoint tickets"));

    iroh.static_tickets
        .push(remote_node.endpoint_ticket().to_string());
    validate_roster(&settings(iroh.clone()), &runtime)
        .expect("matching local endpoint and exact remote ticket");

    let mut duplicate_ticket = iroh.clone();
    duplicate_ticket
        .static_tickets
        .push(remote_node.endpoint_ticket().to_string());
    let duplicate = validate_roster(&settings(duplicate_ticket), &runtime)
        .expect_err("duplicate static tickets must fail closed");
    assert!(duplicate.to_string().contains("duplicate endpoint ticket"));

    let mismatched_endpoint = cdk_iroh::SecretKey::generate().public();
    let mismatched_url = format!("iroh://{mismatched_endpoint}");
    let (mismatched_bundle, mismatched_member_id) = two_member_trusted_dealer_bundle_with_urls(
        &mismatched_url,
        &mismatched_url,
        "https://mint2.example.com",
        &remote_url,
    );
    fs::write(
        &public_config_path,
        serde_json::to_string(&mismatched_bundle.public_config)
            .expect("mismatched public config JSON"),
    )
    .expect("mismatched public config should be written");
    fs::write(
        &private_config_path,
        serde_json::to_string(
            mismatched_bundle
                .private_configs
                .get(&mismatched_member_id)
                .expect("mismatched private config"),
        )
        .expect("mismatched private config JSON"),
    )
    .expect("mismatched private config should be written");
    let mismatch = validate_roster(&settings(iroh), &runtime)
        .expect_err("the local Iroh URL must bind to the protected endpoint key");
    assert!(
        mismatch
            .to_string()
            .contains("does not match the protected mint endpoint key"),
        "unexpected mismatch error: {mismatch:#}"
    );

    local_node.close().await;
    remote_node.close().await;
    let _ = fs::remove_file(public_config_path);
    let _ = fs::remove_file(private_config_path);
}

#[cfg(all(feature = "federation", feature = "sqlite"))]
#[tokio::test]
async fn configure_federation_rejects_one_member_before_router_startup() {
    use cdk::mint::MintBuilder;
    use cdk_common::federation::{MemberId, ThresholdParams};
    use cdk_sqlite::mint::memory;

    let (mut bundle, member_id) = two_member_trusted_dealer_bundle();
    bundle
        .public_config
        .members
        .remove(&MemberId::new(2).expect("peer member ID"));
    bundle.public_config.threshold_params = ThresholdParams {
        member_count: 1,
        signature_threshold: 1,
        consensus_threshold: 1,
    };
    bundle.public_config.setup_transcript = None;
    let private_config = bundle
        .private_configs
        .get(&member_id)
        .expect("private config");
    let (public_config_path, private_config_path) = write_federation_config_fixture(
        "one_member",
        serde_json::to_string(&bundle.public_config).expect("public config JSON"),
        serde_json::to_string(private_config).expect("private config JSON"),
    );
    let settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            allow_development_payment_observation_policy: true,
            setup_config_path: None,
            public_config_path: Some(public_config_path.clone()),
            private_config_path: Some(private_config_path.clone()),
            restore_manifest_path: None,
            peer_sync: config::FederationPeerSync::default(),
            dkg: config::FederationDkg::default(),
            onchain_wallet: config::FederationOnchainWallet::default(),
            #[cfg(feature = "federation-bark")]
            bark: config::FederationBarkWallet::default(),
        }),
        ..Default::default()
    };
    let localstore = Arc::new(memory::empty().await.expect("sqlite memory db"));

    let err = configure_federation_from_settings(&settings, MintBuilder::new(localstore))
        .expect_err("one-member federation must fail before router startup");

    assert!(
        err.chain()
            .any(|cause| cause.to_string().contains("at least 2 members")),
        "operator error should explain the federation member minimum: {err}"
    );

    let _ = fs::remove_file(public_config_path);
    let _ = fs::remove_file(private_config_path);
}

#[cfg(all(feature = "federation", feature = "sqlite"))]
#[test]
fn threshold_startup_policy_requires_explicit_development_override() {
    use cdk_common::federation::ThresholdParams;

    let (mut bundle, _) = two_member_trusted_dealer_bundle();
    bundle.public_config.threshold_params =
        ThresholdParams::new(2, 1, 1).expect("structurally valid thresholds");

    let error = validate_federation_threshold_startup_policy(&bundle.public_config, false)
        .expect_err("unsafe production profile rejected");
    assert!(error.to_string().contains("unsafe production"));
    validate_federation_threshold_startup_policy(&bundle.public_config, true)
        .expect("explicit development override accepted");
}

#[cfg(feature = "federation")]
#[test]
fn federation_peer_sync_config_maps_mintd_settings() {
    let settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            allow_development_payment_observation_policy: false,
            setup_config_path: None,
            public_config_path: None,
            private_config_path: None,
            restore_manifest_path: None,
            peer_sync: config::FederationPeerSync {
                peer_sync_interval_secs: 7,
                peer_request_timeout_secs: 11,
                operation_submission_timeout_secs: 13,
                catch_up_limit: 17,
                reconnect_initial_backoff_secs: 31,
                reconnect_max_backoff_secs: 37,
                private_rest_inbound_concurrency_limit: 41,
                private_rest_outbound_concurrency_limit: 43,
                pending_mempool_item_limit: 53,
                response_waiter_limit: 59,
                response_cache_limit: 61,
                aleph_bft_active_unit_interval_ms: 63,
                aleph_bft_network_pump_max_messages_per_tick: 65,
                aleph_bft_live_session_max_round: Some(67),
                aleph_bft_live_session_rotation_limit: Some(71),
            },
            dkg: config::FederationDkg::default(),
            onchain_wallet: config::FederationOnchainWallet::default(),
            #[cfg(feature = "federation-bark")]
            bark: config::FederationBarkWallet::default(),
        }),
        ..Default::default()
    };

    let sync_config = federation_peer_sync_config(&settings);

    assert_eq!(
        sync_config.peer_sync_interval,
        std::time::Duration::from_secs(7)
    );
    assert_eq!(
        sync_config.peer_request_timeout,
        std::time::Duration::from_secs(11)
    );
    assert_eq!(
        sync_config.operation_submission_timeout,
        std::time::Duration::from_secs(13)
    );
    assert_eq!(sync_config.catch_up_limit, 17);
    assert_eq!(
        sync_config.reconnect_initial_backoff,
        std::time::Duration::from_secs(31)
    );
    assert_eq!(
        sync_config.reconnect_max_backoff,
        std::time::Duration::from_secs(37)
    );
    assert_eq!(sync_config.private_rest_inbound_concurrency_limit, 41);
    assert_eq!(sync_config.private_rest_outbound_concurrency_limit, 43);
    assert_eq!(sync_config.pending_mempool_item_limit, 53);
    assert_eq!(sync_config.response_waiter_limit, 59);
    assert_eq!(sync_config.response_cache_limit, 61);
    assert_eq!(
        sync_config.aleph_bft_active_unit_interval,
        std::time::Duration::from_millis(63)
    );
    assert_eq!(sync_config.aleph_bft_network_pump_max_messages_per_tick, 65);
    assert_eq!(sync_config.aleph_bft_live_session_max_round, Some(67));
    assert_eq!(sync_config.aleph_bft_live_session_rotation_limit, Some(71));
    sync_config.validate().expect("valid sync config");
}

#[cfg(feature = "federation-bdk")]
#[test]
fn federation_bdk_config_is_local_redacted_and_fail_closed() {
    let work_dir = tempfile::tempdir().expect("work dir");
    let mut settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            onchain_wallet: config::FederationOnchainWallet {
                enabled: true,
                chain_source_type: "esplora".to_string(),
                esplora_url: Some(
                    "https://wallet-source.example.invalid/private-token".to_string(),
                ),
                esplora_parallel_requests: 3,
                ..config::FederationOnchainWallet::default()
            },
            ..config::Federation::default()
        }),
        ..config::Settings::default()
    };
    let local = federation_bdk_local_config(&settings, work_dir.path())
        .expect("valid local config")
        .expect("enabled local config");
    assert_eq!(local.chain_source.kind(), cdk_bdk::ChainSourceKind::Esplora);
    assert_eq!(
        local.observation_source.scope,
        cdk_bdk::FederatedChainSourceScope::Independent
    );
    assert!(!local.observation_source.source_id.contains("private-token"));
    let debug = format!("{local:?}");
    assert!(!debug.contains("private-token"));
    assert!(!debug.contains(&work_dir.path().to_string_lossy().to_string()));
    let settings_debug = format!(
        "{:?}",
        settings
            .federation
            .as_ref()
            .expect("federation")
            .onchain_wallet
    );
    assert!(!settings_debug.contains("private-token"));

    settings
        .federation
        .as_mut()
        .expect("federation")
        .onchain_wallet
        .chain_source_scope = "unknown".to_string();
    assert!(federation_bdk_local_config(&settings, work_dir.path())
        .expect_err("unknown source scope must fail")
        .to_string()
        .contains("chain_source_scope"));
    settings
        .federation
        .as_mut()
        .expect("federation")
        .onchain_wallet
        .chain_source_scope = "independent".to_string();

    settings
        .federation
        .as_mut()
        .expect("federation")
        .onchain_wallet
        .esplora_url = None;
    assert!(federation_bdk_local_config(&settings, work_dir.path())
        .expect_err("missing endpoint must fail")
        .to_string()
        .contains("esplora_url"));

    settings
        .federation
        .as_mut()
        .expect("federation")
        .onchain_wallet
        .enabled = false;
    assert!(federation_bdk_local_config(&settings, work_dir.path())
        .expect("disabled config")
        .is_none());
}

#[cfg(feature = "federation-bdk")]
#[test]
fn federated_bdk_startup_rejects_mixed_or_incomplete_custody_config() {
    use crate::config::{Bdk, Onchain, OnchainBackend};

    let (bundle, _) = two_member_trusted_dealer_bundle();
    let mut settings = config::Settings {
        onchain: Some(Onchain {
            onchain_backend: OnchainBackend::FederatedBdk,
            ..Onchain::default()
        }),
        federation: Some(config::Federation {
            enabled: true,
            onchain_wallet: config::FederationOnchainWallet {
                enabled: true,
                chain_source_type: "esplora".to_string(),
                esplora_url: Some("http://127.0.0.1:3002".to_string()),
                ..config::FederationOnchainWallet::default()
            },
            ..config::Federation::default()
        }),
        bdk: Some(Bdk {
            mnemonic: Some(TEST_MNEMONIC.to_string()),
            ..Bdk::default()
        }),
        ..config::Settings::default()
    };

    let mixed = validate_federated_bdk_startup(&settings, &bundle.public_config)
        .expect_err("standalone mnemonic must be rejected");
    assert!(mixed.to_string().contains("standalone [bdk]"));

    settings.bdk = None;
    let missing_wallet = validate_federated_bdk_startup(&settings, &bundle.public_config)
        .expect_err("missing public FROST wallet must be rejected");
    assert!(missing_wallet.to_string().contains("public FROST wallet"));

    settings
        .federation
        .as_mut()
        .expect("federation")
        .onchain_wallet
        .enabled = false;
    let disabled = validate_federated_bdk_startup(&settings, &bundle.public_config)
        .expect_err("selected backend with disabled wallet must be rejected");
    assert!(disabled.to_string().contains("enabled=true"));
}

#[cfg(feature = "federation-bdk")]
#[test]
fn federation_public_esplora_config_is_compatible_and_bounded() {
    let work_dir = tempfile::tempdir().expect("work dir");
    let mut settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            onchain_wallet: config::FederationOnchainWallet {
                enabled: true,
                chain_source_type: "esplora".to_string(),
                chain_source_scope: "shared".to_string(),
                chain_source_id: Some("public-mempool-space".to_string()),
                esplora_url: Some("https://mempool.space/api".to_string()),
                esplora_parallel_requests: 1,
                request_timeout_secs: 15,
                esplora_max_retries: 3,
                ..config::FederationOnchainWallet::default()
            },
            ..config::Federation::default()
        }),
        ..config::Settings::default()
    };

    let local = federation_bdk_local_config(&settings, work_dir.path())
        .expect("compatible Esplora config")
        .expect("enabled local config");
    assert_eq!(
        local.observation_source.scope,
        cdk_bdk::FederatedChainSourceScope::Shared
    );
    assert_eq!(local.observation_source.source_id, "public-mempool-space");

    settings
        .federation
        .as_mut()
        .expect("federation")
        .onchain_wallet
        .esplora_parallel_requests = cdk_bdk::MAX_ESPLORA_PARALLEL_REQUESTS + 1;
    assert!(federation_bdk_local_config(&settings, work_dir.path())
        .expect_err("excessive Esplora concurrency")
        .to_string()
        .contains("parallel requests"));
    {
        let wallet = &mut settings
            .federation
            .as_mut()
            .expect("federation")
            .onchain_wallet;
        wallet.esplora_parallel_requests = 1;
        wallet.request_timeout_secs = cdk_bdk::MAX_CHAIN_REQUEST_TIMEOUT_SECS + 1;
    }
    assert!(federation_bdk_local_config(&settings, work_dir.path())
        .expect_err("excessive request timeout")
        .to_string()
        .contains("request timeout"));
    {
        let wallet = &mut settings
            .federation
            .as_mut()
            .expect("federation")
            .onchain_wallet;
        wallet.request_timeout_secs = 15;
        wallet.esplora_max_retries = cdk_bdk::MAX_ESPLORA_MAX_RETRIES + 1;
    }
    assert!(federation_bdk_local_config(&settings, work_dir.path())
        .expect_err("excessive Esplora retries")
        .to_string()
        .contains("max retries"));
}

#[cfg(feature = "federation")]
#[test]
fn federation_peer_sync_config_rejects_invalid_mintd_settings() {
    let settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            allow_development_payment_observation_policy: false,
            setup_config_path: None,
            public_config_path: None,
            private_config_path: None,
            restore_manifest_path: None,
            peer_sync: config::FederationPeerSync {
                reconnect_initial_backoff_secs: 10,
                reconnect_max_backoff_secs: 5,
                ..config::FederationPeerSync::default()
            },
            dkg: config::FederationDkg::default(),
            onchain_wallet: config::FederationOnchainWallet::default(),
            #[cfg(feature = "federation-bark")]
            bark: config::FederationBarkWallet::default(),
        }),
        ..Default::default()
    };

    let err = federation_peer_sync_config(&settings)
        .validate()
        .expect_err("max backoff below initial backoff must fail");

    assert!(
        err.to_string()
            .contains("max backoff must be greater than or equal"),
        "error should explain invalid reconnect backoff: {err}"
    );
}

#[cfg(feature = "federation")]
#[test]
fn federation_dkg_config_schema_rejects_removed_raw_setup_fields() {
    for field in [
        "ceremony_id",
        "replaces_ceremony_id",
        "unit",
        "active",
        "input_fee_ppk",
        "expiry",
        "amounts",
        "allow_insecure_localhost",
    ] {
        let mut dkg =
            serde_json::Map::from_iter([("enabled".to_string(), serde_json::Value::Bool(true))]);
        dkg.insert(
            field.to_string(),
            serde_json::Value::String("removed".to_string()),
        );
        let error = serde_json::from_value::<config::FederationDkg>(serde_json::Value::Object(dkg))
            .expect_err("removed raw DKG setup field must not deserialize");
        assert!(error.to_string().contains("unknown field"));
    }
}

#[cfg(feature = "federation")]
#[test]
fn federation_dkg_auto_start_requires_enabled_federation_and_manifest() {
    let settings = config::Settings {
        federation: Some(config::Federation {
            enabled: false,
            dkg: config::FederationDkg {
                enabled: true,
                ..config::FederationDkg::default()
            },
            ..config::Federation::default()
        }),
        ..Default::default()
    };
    assert!(FederationStartup::load(&settings)
        .expect_err("DKG requires federation mode")
        .to_string()
        .contains("federation.enabled=true"));

    let settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            dkg: config::FederationDkg {
                enabled: true,
                ..config::FederationDkg::default()
            },
            ..config::Federation::default()
        }),
        ..Default::default()
    };
    assert!(FederationStartup::load(&settings)
        .expect_err("DKG requires a certified manifest")
        .to_string()
        .contains("setup_config_path"));
}

#[cfg(feature = "federation")]
#[test]
fn federation_dkg_auto_start_rejects_unbounded_or_ambiguous_policy() {
    for (label, dkg, expected) in [
        (
            "zero ticks",
            config::FederationDkg {
                enabled: true,
                max_ticks: 0,
                ..config::FederationDkg::default()
            },
            "max_ticks",
        ),
        (
            "zero retry delay",
            config::FederationDkg {
                enabled: true,
                retry_delay_ms: 0,
                ..config::FederationDkg::default()
            },
            "retry_delay_ms",
        ),
        (
            "zero member request burst",
            config::FederationDkg {
                enabled: true,
                member_request_burst: 0,
                ..config::FederationDkg::default()
            },
            "member_request_burst",
        ),
        (
            "zero ceremony timeout",
            config::FederationDkg {
                enabled: true,
                ceremony_timeout_secs: 0,
                ..config::FederationDkg::default()
            },
            "ceremony_timeout_secs",
        ),
        (
            "excessive member request burst",
            config::FederationDkg {
                enabled: true,
                member_request_burst: 65,
                ..config::FederationDkg::default()
            },
            "member_request_burst",
        ),
        (
            "member request refill below minimum",
            config::FederationDkg {
                enabled: true,
                member_request_refill_ms: 9,
                ..config::FederationDkg::default()
            },
            "member_request_refill_ms",
        ),
    ] {
        let settings = config::Settings {
            federation: Some(config::Federation {
                enabled: true,
                dkg,
                ..config::Federation::default()
            }),
            ..Default::default()
        };
        let err = FederationStartup::load(&settings).expect_err(label);
        assert!(
            err.to_string().contains(expected),
            "{label} should mention {expected}: {err}"
        );
    }
}

#[cfg(all(feature = "federation", feature = "sqlite"))]
#[tokio::test]
async fn configure_federation_rejects_implicit_payment_observation_policy() {
    use cdk::mint::MintBuilder;
    use cdk_sqlite::mint::memory;

    let (bundle, member_id) = two_member_trusted_dealer_bundle();
    let mut public_config_json =
        serde_json::to_value(&bundle.public_config).expect("public config json");
    public_config_json
        .as_object_mut()
        .expect("public config object")
        .remove("payment_observation_policy");
    let private_config_json = serde_json::to_string(
        bundle
            .private_configs
            .get(&member_id)
            .expect("private config"),
    )
    .expect("private config json");
    let (public_config_path, private_config_path) = write_federation_config_fixture(
        "implicit_payment_policy",
        serde_json::to_string(&public_config_json).expect("public config json"),
        private_config_json,
    );

    let settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            allow_development_payment_observation_policy: false,
            setup_config_path: None,
            public_config_path: Some(public_config_path.clone()),
            private_config_path: Some(private_config_path.clone()),
            restore_manifest_path: None,
            peer_sync: config::FederationPeerSync::default(),
            dkg: config::FederationDkg::default(),
            onchain_wallet: config::FederationOnchainWallet::default(),
            #[cfg(feature = "federation-bark")]
            bark: config::FederationBarkWallet::default(),
        }),
        ..Default::default()
    };
    let localstore = Arc::new(memory::empty().await.expect("sqlite memory db"));
    let builder = MintBuilder::new(localstore);
    let err = configure_federation_from_settings(&settings, builder)
        .expect_err("implicit payment-observation policy should fail startup");

    assert!(
        err.to_string()
            .contains("must explicitly set payment_observation_policy"),
        "error should require explicit policy: {err}"
    );

    let _ = fs::remove_file(public_config_path);
    let _ = fs::remove_file(private_config_path);
}

#[cfg(all(
    feature = "federation",
    feature = "sqlite",
    feature = "federation-test-utils"
))]
#[tokio::test]
async fn configure_federation_requires_override_for_development_payment_policy() {
    use cdk::mint::{FederationMode, MintBuilder};
    use cdk_sqlite::mint::memory;

    let (bundle, member_id) = two_member_trusted_dealer_bundle();
    let private_config_json = serde_json::to_string(
        bundle
            .private_configs
            .get(&member_id)
            .expect("private config"),
    )
    .expect("private config json");
    let (public_config_path, private_config_path) = write_federation_config_fixture(
        "development_payment_policy",
        serde_json::to_string(&bundle.public_config).expect("public config json"),
        private_config_json,
    );

    let settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            allow_development_payment_observation_policy: false,
            setup_config_path: None,
            public_config_path: Some(public_config_path.clone()),
            private_config_path: Some(private_config_path.clone()),
            restore_manifest_path: None,
            peer_sync: config::FederationPeerSync::default(),
            dkg: config::FederationDkg::default(),
            onchain_wallet: config::FederationOnchainWallet::default(),
            #[cfg(feature = "federation-bark")]
            bark: config::FederationBarkWallet::default(),
        }),
        ..Default::default()
    };
    let localstore = Arc::new(memory::empty().await.expect("sqlite memory db"));
    let builder = MintBuilder::new(localstore);
    let err = configure_federation_from_settings(&settings, builder)
        .expect_err("development payment policy without override should fail startup");

    assert!(
        err.to_string()
            .contains("development-only single-observation finality"),
        "error should explain development-only policy: {err}"
    );

    let settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            allow_development_payment_observation_policy: true,
            setup_config_path: None,
            public_config_path: Some(public_config_path.clone()),
            private_config_path: Some(private_config_path.clone()),
            restore_manifest_path: None,
            peer_sync: config::FederationPeerSync::default(),
            dkg: config::FederationDkg::default(),
            onchain_wallet: config::FederationOnchainWallet::default(),
            #[cfg(feature = "federation-bark")]
            bark: config::FederationBarkWallet::default(),
        }),
        ..Default::default()
    };
    let localstore = Arc::new(memory::empty().await.expect("sqlite memory db"));
    let builder = MintBuilder::new(localstore);
    let builder = configure_federation_from_settings(&settings, builder)
        .expect("dev override should allow startup");

    assert_eq!(builder.federation_mode(), FederationMode::Member);

    let _ = fs::remove_file(public_config_path);
    let _ = fs::remove_file(private_config_path);
}

#[cfg(all(feature = "federation", feature = "sqlite", unix))]
#[tokio::test]
async fn configure_federation_rejects_permissive_private_config_file() {
    use std::os::unix::fs::PermissionsExt;

    use cdk::mint::MintBuilder;
    use cdk_sqlite::mint::memory;

    let (bundle, member_id) = two_member_trusted_dealer_bundle();
    let private_config_json = serde_json::to_string(
        bundle
            .private_configs
            .get(&member_id)
            .expect("private config"),
    )
    .expect("private config json");
    let (public_config_path, private_config_path) = write_federation_config_fixture(
        "permissive_private_config",
        serde_json::to_string(&bundle.public_config).expect("public config json"),
        private_config_json,
    );
    fs::set_permissions(&private_config_path, fs::Permissions::from_mode(0o644))
        .expect("make private config permissive");
    let settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            allow_development_payment_observation_policy: true,
            setup_config_path: None,
            public_config_path: Some(public_config_path.clone()),
            private_config_path: Some(private_config_path.clone()),
            restore_manifest_path: None,
            peer_sync: config::FederationPeerSync::default(),
            dkg: config::FederationDkg::default(),
            onchain_wallet: config::FederationOnchainWallet::default(),
            #[cfg(feature = "federation-bark")]
            bark: config::FederationBarkWallet::default(),
        }),
        ..Default::default()
    };
    let localstore = Arc::new(memory::empty().await.expect("sqlite memory db"));
    let builder = MintBuilder::new(localstore);

    let err = configure_federation_from_settings(&settings, builder)
        .expect_err("permissive private config must fail startup");
    assert!(
        err.to_string()
            .contains("must not grant group or other access"),
        "startup error should explain private config permissions: {err}"
    );

    let _ = fs::remove_file(public_config_path);
    let _ = fs::remove_file(private_config_path);
}

#[cfg(all(feature = "federation", feature = "sqlite"))]
#[tokio::test]
async fn configure_federation_requires_paths_when_enabled() {
    use cdk::mint::MintBuilder;
    use cdk_sqlite::mint::memory;

    let settings = config::Settings {
        federation: Some(config::Federation {
            enabled: true,
            allow_development_payment_observation_policy: false,
            setup_config_path: None,
            public_config_path: None,
            private_config_path: None,
            restore_manifest_path: None,
            peer_sync: config::FederationPeerSync::default(),
            dkg: config::FederationDkg::default(),
            onchain_wallet: config::FederationOnchainWallet::default(),
            #[cfg(feature = "federation-bark")]
            bark: config::FederationBarkWallet::default(),
        }),
        ..Default::default()
    };
    let localstore = Arc::new(memory::empty().await.expect("sqlite memory db"));
    let builder = MintBuilder::new(localstore);
    let err = configure_federation_from_settings(&settings, builder)
        .expect_err("enabled federation without paths should fail");

    assert!(
        err.to_string().contains("public_config_path"),
        "error should mention missing public path: {err}"
    );
}

#[cfg(all(feature = "federation", feature = "sqlite"))]
#[tokio::test]
async fn configure_federation_rejects_non_v3_keysets() {
    use cdk::mint::MintBuilder;
    use cdk_common::Id;
    use cdk_sqlite::mint::memory;

    let (bundle, member_id) = two_member_trusted_dealer_bundle();
    let private_config_json = serde_json::to_string(
        bundle
            .private_configs
            .get(&member_id)
            .expect("private config"),
    )
    .expect("private config json");

    let mut v1_bundle = bundle.clone();
    let keyset = &mut v1_bundle.public_config.keysets[0];
    keyset.id = Id::v1_from_keys(&keyset.keys());

    let mut v2_bundle = bundle.clone();
    let keyset = &mut v2_bundle.public_config.keysets[0];
    keyset.id = Id::v2_from_data(
        &keyset.keys(),
        &keyset.unit,
        keyset.input_fee_ppk,
        keyset.final_expiry,
    );

    let mut non_bls_json = serde_json::to_value(&bundle.public_config).expect("public config json");
    let aggregate_keys = non_bls_json
        .get_mut("keysets")
        .and_then(serde_json::Value::as_array_mut)
        .and_then(|keysets| keysets.get_mut(0))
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

    let cases = [
        (
            "v1",
            serde_json::to_string(&v1_bundle.public_config).expect("v1 public config json"),
            "Cashu keyset v3",
        ),
        (
            "v2",
            serde_json::to_string(&v2_bundle.public_config).expect("v2 public config json"),
            "Cashu keyset v3",
        ),
        (
            "non_bls",
            serde_json::to_string(&non_bls_json).expect("non-bls public config json"),
            "failed to parse public federation config JSON",
        ),
    ];

    for (case, public_config_json, expected_error) in cases {
        let public_config_path = temp_seed_file(&format!("fed_public_config_{case}"));
        let private_config_path = temp_seed_file(&format!("fed_private_config_{case}"));
        fs::write(&public_config_path, public_config_json)
            .expect("public config should be written");
        write_private_config_fixture(&private_config_path, &private_config_json);

        let settings = config::Settings {
            federation: Some(config::Federation {
                enabled: true,
                allow_development_payment_observation_policy: true,
                setup_config_path: None,
                public_config_path: Some(public_config_path.clone()),
                private_config_path: Some(private_config_path.clone()),
                restore_manifest_path: None,
                peer_sync: config::FederationPeerSync::default(),
                dkg: config::FederationDkg::default(),
                onchain_wallet: config::FederationOnchainWallet::default(),
                #[cfg(feature = "federation-bark")]
                bark: config::FederationBarkWallet::default(),
            }),
            ..Default::default()
        };
        let localstore = Arc::new(memory::empty().await.expect("sqlite memory db"));
        let builder = MintBuilder::new(localstore);
        let err = configure_federation_from_settings(&settings, builder)
            .expect_err("invalid federation keyset should fail startup");

        assert!(
            err.chain()
                .any(|cause| cause.to_string().contains(expected_error)),
            "error chain for {case} should mention {expected_error}: {err:?}"
        );

        let _ = fs::remove_file(public_config_path);
        let _ = fs::remove_file(private_config_path);
    }
}
