use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use bip39::Mnemonic;
use cdk::cdk_payment::DynMintPayment;
use cdk::federation::{
    FederationAddressKeychain, FederationConsensusRuntime, FederationDkgCeremonyId,
    FederationFrostApplicationConfig, FederationFrostRootPublicConfig, FederationFrostWalletConfig,
    FederationOnchainConfirmationPolicy, FederationOperation, FederationOperationStatus, MemberId,
};
use cdk::mint::{MintBuilder, MintMeltLimits, QuoteId};
use cdk::nuts::nut00::KnownMethod;
use cdk::nuts::{CurrencyUnit, PaymentMethod, SecretKey};
use cdk::types::FeeReserve;
use cdk_common::bitcoin::{blockdata::constants::genesis_block, Network as BitcoinNetwork};
use cdk_common::database::mint::FederationIndexRange;
use cdk_fake_wallet::FakeWallet;
use cdk_federation::test_support::cdk_bitcoin_wallet::{
    ChainSource, EsploraConfig, FederatedBdkWallet, FederatedWalletConfig, FederatedWalletKeychain,
    FederatedWalletScope,
};
use cdk_federation::test_support::cdk_frost::{
    advance_dkg, finish_dkg, start_dkg, CanonicalRootKeyPackage, DkgContext, DkgRound1Package,
    DkgRound2Package, RootKeyEpoch,
};

use super::*;

fn frost_roots(
    federation_id: [u8; 32],
    members: u16,
    threshold: u16,
) -> Vec<CanonicalRootKeyPackage> {
    let participants = (1..=members)
        .map(|member| {
            cdk_federation::test_support::cdk_frost::MemberId::new(member).expect("member")
        })
        .collect::<BTreeSet<_>>();
    let context = DkgContext::new(
        federation_id,
        [42; 32],
        RootKeyEpoch::new(1).expect("root epoch"),
        threshold,
        participants.clone(),
    )
    .expect("DKG context");
    let round1 = participants
        .iter()
        .copied()
        .map(|participant| {
            start_dkg(
                context.clone(),
                participant,
                cdk_federation::test_support::cdk_frost::rand_core::OsRng,
            )
            .expect("start DKG")
        })
        .collect::<Vec<_>>();
    let public_round1 = round1
        .iter()
        .map(|(_, package)| package.clone())
        .collect::<Vec<DkgRound1Package>>();
    let mut round2 = round1
        .into_iter()
        .map(|(secret, own)| {
            let others = public_round1
                .iter()
                .filter(|package| package.sender() != own.sender())
                .cloned();
            let (secret, outgoing) = advance_dkg(secret, others).expect("advance DKG");
            (Some(secret), outgoing)
        })
        .collect::<Vec<_>>();
    let mut roots = Vec::with_capacity(round2.len());
    for local_index in 0..round2.len() {
        let local = cdk_federation::test_support::cdk_frost::MemberId::new(
            u16::try_from(local_index + 1).expect("member index"),
        )
        .expect("member");
        let incoming = round2
            .iter()
            .enumerate()
            .filter(|(sender_index, _)| *sender_index != local_index)
            .map(|(_, (_, outgoing))| outgoing.get(&local).expect("incoming package").clone())
            .collect::<Vec<DkgRound2Package>>();
        let secret = round2[local_index].0.take().expect("round two secret");
        let others = public_round1
            .iter()
            .filter(|package| package.sender() != local)
            .cloned();
        roots.push(finish_dkg(secret, others, incoming).expect("finish DKG"));
    }
    roots
}

async fn mock_esplora_chain_source() -> (ChainSource, tokio::task::JoinHandle<()>) {
    let genesis = genesis_block(BitcoinNetwork::Regtest);
    let blocks = Arc::new(serde_json::json!([{
        "id": genesis.block_hash(), "height": 0, "version": 1,
        "timestamp": genesis.header.time, "tx_count": 1,
        "size": 285, "weight": 1140, "merkle_root": genesis.header.merkle_root,
        "previousblockhash": null, "mediantime": genesis.header.time,
        "nonce": genesis.header.nonce, "bits": genesis.header.bits.to_consensus(),
        "difficulty": 1.0
    }]));
    let router = Router::new()
        .route(
            "/blocks",
            get(|State(blocks): State<Arc<serde_json::Value>>| async move {
                axum::Json((*blocks).clone())
            }),
        )
        .route(
            "/scripthash/{scripthash}/txs",
            get(|| async move { axum::Json(serde_json::json!([])) }),
        )
        .route(
            "/tx/{txid}/outspends",
            get(|| async move { axum::Json(serde_json::json!([])) }),
        )
        .route(
            "/tx/{txid}/status",
            get(|| async move { axum::Json(serde_json::json!({"confirmed": false})) }),
        )
        .with_state(blocks);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mock Bitcoin backend");
    let source = ChainSource::Esplora(EsploraConfig {
        url: format!("http://{}", listener.local_addr().expect("mock address")),
        parallel_requests: 1,
        request_timeout_secs: 2,
        max_retries: 0,
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("mock Bitcoin server");
    });
    (source, server)
}

#[tokio::test]
async fn onchain_mint_quote_collapses_address_allocation_and_quote_into_single_unit_and_handles_race(
) {
    let (mut config, first, _, _) = transport_config_three();
    let roots = frost_roots(config.federation_id.to_bytes(), 3, 2);
    let public = roots[0].public();
    let root = FederationFrostRootPublicConfig {
        version: 2,
        federation_id: config.federation_id,
        setup_authorization: config.setup_authorization,
        ceremony_id: FederationDkgCeremonyId::from_bytes([43; 32]),
        root_key_epoch: 1,
        dkg_protocol_version: public.dkg_protocol_version(),
        ciphersuite_version: 1,
        threshold: 2,
        participant_mapping: config
            .members
            .keys()
            .map(|member| (*member, member.get()))
            .collect(),
        verification_shares: public
            .verifying_shares()
            .iter()
            .map(|(member, share)| (MemberId::new(member.get()).expect("member"), *share))
            .collect(),
        untweaked_group_key: public.group_key(),
        transcript_binding: public.transcript_binding(),
        canonical_public_package: public.encode(),
    };
    let application = FederationFrostApplicationConfig::new_cdk_onchain(
        &config,
        &root,
        1,
        BitcoinNetwork::Regtest,
        FederationOnchainConfirmationPolicy::new(1).expect("confirmations"),
        1,
    )
    .expect("application");
    config.frost_wallet = Some(
        FederationFrostWalletConfig::new(
            &config,
            root,
            Some(application.clone()),
            Default::default(),
        )
        .expect("wallet config"),
    );

    let (source, server) = mock_esplora_chain_source().await;
    let db = Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
    let mnemonic = Mnemonic::generate(12).expect("mnemonic");
    let seed = mnemonic.to_seed_normalized("");
    let runtime_config = cdk::mint::FederationRuntimeConfig::new(config.clone(), first.clone())
        .expect("runtime config");
    let fake: DynMintPayment = Arc::new(FakeWallet::new(
        FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 0.0,
        },
        HashMap::default(),
        HashSet::default(),
        0,
        CurrencyUnit::Sat,
    ));
    let mut builder = MintBuilder::new(db.clone()).with_federation_config(runtime_config.clone());
    #[cfg(feature = "federation-bark")]
    builder.set_federation_bark_store(db.clone());
    builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Onchain),
            MintMeltLimits::new(1, 100_000),
            fake,
        )
        .await
        .expect("onchain payment processor");
    let mint = Arc::new(builder.build_with_seed(db, &seed).await.expect("mint"));
    let consensus = FederationConsensusRuntime::authenticated_aleph_bft(
        runtime_config.public_config(),
        runtime_config.member_id(),
        0,
    )
    .expect("consensus");

    let directory = tempfile::tempdir().expect("wallet dir");
    let wallet_scope = FederatedWalletScope::new(
        config.federation_id.to_bytes(),
        application.application_id.to_bytes(),
        1,
        1,
        application.descriptor_commitment,
    )
    .expect("wallet scope");
    let wallet = FederatedBdkWallet::open(
        FederatedWalletConfig::new(
            wallet_scope,
            &application.external_descriptor,
            &application.internal_descriptor,
            BitcoinNetwork::Regtest,
        )
        .expect("descriptors"),
        source,
        directory.path(),
    )
    .expect("BDK wallet");
    wallet.sync_once().await.expect("initial sync");

    let state = MintState {
        mint: Arc::clone(&mint),
        cache: Arc::new(crate::cache::HttpCache::default()),
        node: cdk_federation::FederationNode {
            mint: Arc::clone(&mint),
            federation: cdk_federation::FederationNodeRuntime::new(
                cdk_federation::default_federation_transport(),
                cdk_federation::FederationMembership::configured(
                    cdk_federation::FederationMemberContext::new(
                        mint,
                        Arc::new(tokio::sync::Mutex::new(consensus)),
                        Arc::new(tokio::sync::Mutex::new(
                            cdk::federation::FederationRestSequenceTracker::new(),
                        )),
                        cdk_federation::FederationPeerSyncConfig::default(),
                    ),
                ),
                None,
                cdk_federation::node::components::FederationRuntimeComponents::new(
                    Some(Arc::new(tokio::sync::Mutex::new(
                        cdk_federation::FederationSyncState::default(),
                    ))),
                    None,
                    None,
                    vec![wallet.clone()],
                    None,
                    #[cfg(feature = "federation-bark")]
                    None,
                ),
            )
            .with_finality(cdk_federation::FederationFinalityMode::Local),
        },
    };

    let pubkey = SecretKey::generate().public_key();
    let payload = serde_json::to_value(cdk::nuts::MintQuoteOnchainRequest {
        unit: CurrencyUnit::Sat,
        pubkey,
    })
    .expect("onchain quote payload");
    let response = crate::custom_handlers::post_mint_custom_quote(
        AuthHeader::None,
        State(state.clone()),
        axum::extract::Path("onchain".to_string()),
        axum::Json(payload),
    )
    .await
    .expect("onchain mint quote response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    let quote: cdk::nuts::MintQuoteOnchainResponse<QuoteId> =
        serde_json::from_slice(&body).expect("parse onchain quote response");

    let entries = state
        .mint
        .localstore()
        .get_federation_journal_entries(FederationIndexRange::ALL)
        .await
        .expect("journal entries");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].status(), FederationOperationStatus::Applied);
    assert_eq!(entries[1].status(), FederationOperationStatus::Applied);
    assert!(matches!(
        &entries[0].envelope.operation,
        FederationOperation::AddressAllocation(op)
            if op.quote == quote.quote.to_string()
                && op.keychain == FederationAddressKeychain::External
    ));
    assert!(matches!(
        &entries[1].envelope.operation,
        FederationOperation::MintQuote(op) if op.quote == quote.quote.to_string()
    ));
    let alloc_evidence = entries[0].consensus_evidence.expect("allocation evidence");
    let quote_evidence = entries[1].consensus_evidence.expect("quote evidence");
    assert_eq!(
        alloc_evidence.unit_finalization_index, quote_evidence.unit_finalization_index,
        "address allocation and mint quote must finalize in a single consensus unit"
    );
    assert_eq!(alloc_evidence.unit_index, quote_evidence.unit_index);
    assert_eq!(quote_evidence.item_index, alloc_evidence.item_index + 1);
    assert_eq!(
        wallet
            .reveal_address(FederatedWalletKeychain::External, 0)
            .await
            .expect("revealed external address"),
        quote.request
    );

    // Concurrent external-allocation race: prepare a speculative group
    // predicting index 1, then let another external allocation claim index 1
    // before the group submits. The handler must detect the race and fall back
    // cleanly to a fresh quote with a valid allocated address.
    let quote_request = cdk::mint::MintQuoteRequest::Onchain(cdk::nuts::MintQuoteOnchainRequest {
        unit: CurrencyUnit::Sat,
        pubkey,
    });
    let (speculative_quote, lookup_id, predecessor) =
        crate::federation::public_handlers::prepare_federated_onchain_mint_quote_group(
            &state,
            quote_request.clone(),
        )
        .await
        .expect("prepare speculative onchain mint quote");
    let interloper = runtime_config
        .address_allocation_operation(
            "interloper-external-quote",
            application.application_id,
            application.application_key_epoch,
            FederationAddressKeychain::External,
        )
        .expect("interloper allocation");
    state
        .node
        .submit_federation_envelope(interloper)
        .await
        .expect("submit interloper")
        .ensure_accepted()
        .expect("accept interloper");

    let fallback_quote =
        crate::federation::public_handlers::submit_federation_onchain_mint_quote_operation(
            &state,
            quote_request,
            speculative_quote.clone(),
            lookup_id,
            predecessor,
        )
        .await
        .expect("raced speculative quote must recover via fallback");
    assert_ne!(fallback_quote.quote(), speculative_quote.quote());
    assert_ne!(fallback_quote.request(), speculative_quote.request());
    let persisted = state
        .mint
        .localstore()
        .get_mint_quote(fallback_quote.quote())
        .await
        .expect("load fallback quote")
        .expect("fallback quote persisted");
    assert_eq!(persisted.request, fallback_quote.request());

    server.abort();
}
