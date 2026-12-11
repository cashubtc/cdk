use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use super::super::*;
use super::dkg::dkg_activation_signing_hash;
use super::envelope::FEDERATION_REST_SEQUENCE_REORDER_MAX_ENTRIES;
use super::*;
use crate::{
    mint_url::MintUrl, Amount, BlindedMessage, CurrencyUnit, Id, MintQuoteBolt11Request,
    MintQuoteBolt11Response, MintQuoteRequest, MintQuoteResponse, MintRequest, PublicKey,
    SecretKey,
};
use cashu::nuts::nut01::{evaluate_secret_key_coefficients, BlsSecretKey, BlsSecretKeyShare};

fn federation_id() -> FederationId {
    FederationId::from_bytes([11; 32])
}

fn dkg_ceremony_id() -> FederationDkgCeremonyId {
    FederationDkgCeremonyId::from_bytes([12; 32])
}

fn member_id() -> MemberId {
    MemberId::new(1).expect("member id")
}

fn roster_member_id(id: u16) -> MemberId {
    MemberId::new(id).expect("member id")
}

fn identity_secret(id: u8) -> SecretKey {
    SecretKey::from_slice(&[id; 32]).expect("identity secret")
}

fn member_config(id: u16, identity_secret: &SecretKey) -> MemberConfigPublic {
    MemberConfigPublic {
        member_id: roster_member_id(id),
        public_mint_url: MintUrl::from_str(&format!("https://mint{}.example.com", id))
            .expect("public mint url"),
        federation_api_url: MintUrl::from_str(&format!("https://fed{}.example.com", id))
            .expect("federation api url"),
        identity_public_key: identity_secret.public_key(),
    }
}

fn private_member(id: u16, identity_secret: SecretKey) -> MemberConfigPrivate {
    MemberConfigPrivate {
        federation_id: None,
        member_id: roster_member_id(id),
        identity_secret_key: identity_secret,
        keyset_secret_shares: BTreeMap::new(),
        setup_transcript_hash: None,
    }
}

fn transport_config() -> (FederationConfig, MemberConfigPrivate, MemberConfigPrivate) {
    let first_secret = identity_secret(1);
    let second_secret = identity_secret(2);
    let members = BTreeMap::from([
        (roster_member_id(1), member_config(1, &first_secret)),
        (roster_member_id(2), member_config(2, &second_secret)),
    ]);
    let threshold_params = ThresholdParams::new(2, 2, 2).expect("threshold params");
    let config = FederationConfig::new(
        crate::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
        threshold_params,
        members,
        Vec::new(),
    )
    .expect("federation config");
    let first_private = private_member(1, first_secret);
    let second_private = private_member(2, second_secret);
    (config, first_private, second_private)
}

fn keyset_id() -> Id {
    Id::from_str("00bfa73302d12ffd").expect("keyset id")
}

fn output(hex: &str) -> BlindedMessage {
    BlindedMessage::new(
        Amount::from(1),
        keyset_id(),
        PublicKey::from_hex(hex).expect("public key"),
    )
}

fn bls_key(byte: u8) -> BlsSecretKey {
    BlsSecretKey::from_reduced_bytes(&[byte; 32])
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
            [Amount::from(1)].into_iter().collect(),
        )
        .expect("DKG keyset spec"),
        coefficient_commitments: BTreeMap::from([(
            Amount::from(1),
            vec![
                bls_key(seed).public_key_g2(),
                bls_key(seed + 10).public_key_g2(),
            ],
        )]),
    }
}

fn dkg_secret_share(receiver: MemberId, seed: u8) -> BlsSecretKeyShare {
    evaluate_secret_key_coefficients(
        receiver.to_bls_signer_id(),
        &[bls_key(seed), bls_key(seed + 10)],
    )
    .expect("dkg secret share")
}

fn mint_envelope(quote: &str, hex: &str) -> FederationOperationEnvelope {
    FederationOperationEnvelope::new(
        federation_id(),
        super::super::FederationOperation::Mint(super::super::FederationMintOperation {
            request: super::super::FederationMintRequest::Single(MintRequest {
                quote: quote.to_string(),
                outputs: vec![output(hex)],
                signature: None,
            }),
        }),
    )
}

fn mint_quote_envelope() -> FederationOperationEnvelope {
    FederationOperationEnvelope::new(
        federation_id(),
        super::super::FederationOperation::MintQuote(super::super::FederationMintQuoteOperation {
            quote: "quote-1".to_string(),
            request_lookup_id: crate::payment::PaymentIdentifier::CustomId("quote-1".to_string()),
            request: MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
                amount: Amount::from(1),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }),
            response: MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
                quote: "quote-1".to_string(),
                request: "invoice-quote-1".to_string(),
                amount: Some(Amount::from(1)),
                unit: Some(CurrencyUnit::Sat),
                method: crate::PaymentMethod::BOLT11,
                amount_paid: Amount::ZERO,
                amount_issued: Amount::ZERO,
                updated_at: 0,
                state: crate::MintQuoteState::Unpaid,
                expiry: None,
                pubkey: None,
            }),
        }),
    )
}

fn set_submit_response_status(
    response: &mut FederationSubmitOperationResponse,
    status: FederationOperationStatus,
) {
    match &mut response.outcome {
        FederationJournalAppendOutcome::Appended(entry)
        | FederationJournalAppendOutcome::Duplicate(entry) => {
            entry.application = FederationApplicationState::from_status(status);
        }
    }
}

#[test]
fn peer_status_serializes_with_journal_digest() {
    let mut journal = InMemoryFederationJournal::new();
    let entry = journal
        .append(mint_quote_envelope())
        .expect("append")
        .entry()
        .clone();
    let status = FederationPeerStatus::from_journal(federation_id(), member_id(), &journal);
    let json = serde_json::to_string(&status).expect("status json");
    let decoded: FederationPeerStatus = serde_json::from_str(&json).expect("status");

    assert_eq!(decoded.version, FEDERATION_REST_API_VERSION);
    assert_eq!(decoded.latest_index, Some(entry.index));
    assert_eq!(decoded.operation_count, 1);
    assert_eq!(decoded.latest_order_digest, entry.order_digest);
    assert_eq!(decoded.materialized_state_digest, None);
}

#[test]
fn peer_status_round_trips_aleph_bft_cursor() {
    let status = FederationPeerStatus::new(
        federation_id(),
        member_id(),
        0,
        None,
        FederationJournalDigest::genesis(),
    )
    .with_aleph_bft_next_item_index(7)
    .with_aleph_bft_next_unit_index_by_member(BTreeMap::from([
        (member_id(), 5),
        (MemberId::new(2).expect("member id"), 8),
    ]));

    let json = serde_json::to_string(&status).expect("status json");
    let decoded: FederationPeerStatus = serde_json::from_str(&json).expect("status");

    assert_eq!(decoded.aleph_bft_next_item_index, Some(7));
    assert_eq!(
        decoded.aleph_bft_next_unit_index_by_member,
        BTreeMap::from([(member_id(), 5), (MemberId::new(2).expect("member id"), 8),])
    );
}

#[test]
fn peer_status_round_trips_aleph_bft_session() {
    let status = FederationPeerStatus::new(
        federation_id(),
        member_id(),
        0,
        None,
        FederationJournalDigest::genesis(),
    )
    .with_aleph_bft_session(3);

    let json = serde_json::to_string(&status).expect("status json");
    let decoded: FederationPeerStatus = serde_json::from_str(&json).expect("status");

    assert_eq!(decoded.aleph_bft_session, 3);
}

#[test]
fn application_state_ignores_finality_and_local_audit_provenance() {
    let local = FederationPeerStatus::new(
        federation_id(),
        member_id(),
        4,
        Some(3),
        FederationJournalDigest::genesis(),
    )
    .with_aleph_bft_next_item_index(7)
    .with_aleph_bft_session(2);
    let mut peer = local.clone();
    peer.aleph_bft_next_item_index = Some(11);
    peer.latest_audited_checkpoint_id = Some(FederationCheckpointId::from_bytes([41; 32]));
    peer.materialized_state_digest = Some(FederationMaterializedStateDigest::from_bytes([42; 32]));

    assert!(local.has_same_application_state(&peer));
    assert!(!local.has_same_committed_history_and_audit(&peer));
}

#[test]
fn local_status_wire_fixture_round_trips_every_current_field() {
    let member = member_id();
    let mut status = FederationLocalStatusResponse {
        version: FEDERATION_REST_API_VERSION,
        peer_status: FederationPeerStatus::new(
            federation_id(),
            member,
            4,
            Some(3),
            FederationJournalDigest::genesis(),
        ),
        sync_state: "catching_up".to_string(),
        sync_ready: false,
        sync_message: "catching up from federation member 1".to_string(),
        sync_peer: Some(member),
        sync_local_operation_count: Some(2),
        sync_peer_operation_count: Some(4),
        sync_operation_count: Some(4),
        pending_mempool_items: 1,
        pending_response_waiters: 2,
        response_cache_items: 3,
        response_cache_lookups: 5,
        response_cache_hits: 4,
        response_cache_hit_rate_bps: 8_000,
        duplicate_submissions: 6,
        duplicate_pending_waiter_joins: 7,
        checkpoint: FederationCheckpointStatus::default(),
        payment_observation_reports: Vec::new(),
        aleph_bft_status: Some(FederationConsensusRuntimeStatus {
            federation_id: federation_id(),
            local_member: member,
            session: 1,
            next_unit_index: 2,
            next_unit_finalization_index: 3,
            next_item_index: 4,
            queued_item_count: 5,
            pending_finalization_item_count: 6,
            finalized_item_count: 7,
            accepted_operation_count: 4,
            retained_finalized_item_from_index: 0,
            retained_finalized_item_count: 4,
            retained_finalized_canonical_bytes: 256,
            retained_operation_from_index: 0,
            retained_operation_count: 4,
            latest_accepted_operation_index: Some(3),
            allowed_member_count: Some(3),
        }),
        aleph_bft_live_session_active: true,
        aleph_bft_network_inbound_active: true,
        materialized_state_rows: vec![FederationMaterializedStateRowFingerprint {
            table: "mint_quotes".to_string(),
            key_digest: FederationMaterializedStateDigest::genesis(),
            row_digest: FederationMaterializedStateDigest::genesis(),
        }],
        invalid_operation_alerts: vec![FederationInvalidOperationAlertSummary {
            source: "auth_token".to_string(),
            alerting_buckets: 1,
            max_count: 20,
            threshold: 20,
            window_secs: 60,
        }],
        onchain_wallets: vec![FederationOnchainWalletStatus {
            source: "bitcoin_rpc".to_string(),
            source_scope: "shared".to_string(),
            source_id: "shared-regtest-source".to_string(),
            correlated_source_warning: true,
            health: "healthy".to_string(),
            local_tip_height: 101,
            local_tip_hash: "00".repeat(32),
            last_success_unix: Some(1_700_000_000),
            consecutive_failures: 0,
        }],
        wallet_recovery: Some(
            FederationWalletRecoveryStatus::from_states(
                &crate::federation::FederationAddressAllocationState::new(),
                &crate::federation::FederationChainObservationState::new(),
                &crate::federation::FederationTransactionState::new(),
            )
            .expect("wallet recovery fixture"),
        ),
        wallet_liveness: Some(crate::federation::FederationWalletLivenessStatus::default()),
        wallet_operator: None,
        application_operators: BTreeMap::new(),
    };
    status.application_operators.insert(
        "example".to_string(),
        serde_json::json!({"readiness": "ready"}),
    );

    let value = serde_json::to_value(&status).expect("local status json");
    let fields = value
        .as_object()
        .expect("local status object")
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        fields,
        BTreeSet::from([
            "aleph_bft_live_session_active",
            "aleph_bft_network_inbound_active",
            "aleph_bft_status",
            "checkpoint",
            "duplicate_pending_waiter_joins",
            "duplicate_submissions",
            "application_operators",
            "invalid_operation_alerts",
            "materialized_state_rows",
            "onchain_wallets",
            "payment_observation_reports",
            "peer_status",
            "pending_mempool_items",
            "pending_response_waiters",
            "response_cache_hit_rate_bps",
            "response_cache_hits",
            "response_cache_items",
            "response_cache_lookups",
            "sync_local_operation_count",
            "sync_message",
            "sync_operation_count",
            "sync_peer",
            "sync_peer_operation_count",
            "sync_ready",
            "sync_state",
            "version",
            "wallet_recovery",
            "wallet_liveness",
        ])
    );
    assert!(value["application_operators"].get("example").is_some());
    let wallet_status = value["onchain_wallets"][0]
        .as_object()
        .expect("on-chain wallet status");
    assert_eq!(wallet_status["source_scope"], "shared");
    assert_eq!(wallet_status["source_id"], "shared-regtest-source");
    assert_eq!(wallet_status["correlated_source_warning"], true);
    let decoded: FederationLocalStatusResponse =
        serde_json::from_value(value.clone()).expect("local status round trip");
    assert_eq!(decoded, status);

    let mut legacy_value = value.clone();
    let object = legacy_value.as_object_mut().expect("status object");
    let applications = object
        .remove("application_operators")
        .expect("applications");
    object.insert(
        "example_operator".to_string(),
        applications["example"].clone(),
    );
    assert!(serde_json::from_value::<FederationLocalStatusResponse>(legacy_value).is_err());
    let mut current_value = value;

    current_value
        .as_object_mut()
        .expect("local status wire object")
        .insert("unexpected".to_string(), serde_json::Value::Null);
    assert!(serde_json::from_value::<FederationLocalStatusResponse>(current_value).is_err());
}

#[test]
fn submit_response_uses_append_outcome_operation_id() {
    let mut journal = InMemoryFederationJournal::new();
    let outcome = journal.append(mint_quote_envelope()).expect("append");
    let response = FederationSubmitOperationResponse::from_outcome(outcome.clone());

    assert_eq!(response.operation_id, outcome.entry().operation_id);
    serde_json::to_string(&response).expect("submit response json");
}

#[test]
fn submit_response_acceptance_allows_success_statuses() {
    let mut journal = InMemoryFederationJournal::new();
    let outcome = journal.append(mint_quote_envelope()).expect("append");

    for status in [
        FederationOperationStatus::Accepted,
        FederationOperationStatus::Applied,
    ] {
        let mut response = FederationSubmitOperationResponse::from_outcome(outcome.clone());
        set_submit_response_status(&mut response, status);

        response.ensure_accepted().expect("status accepted");
    }
}

#[test]
fn submit_response_acceptance_rejects_terminal_failure_statuses() {
    let mut journal = InMemoryFederationJournal::new();
    let outcome = journal.append(mint_quote_envelope()).expect("append");

    for status in [
        FederationOperationStatus::Rejected,
        FederationOperationStatus::Failed,
    ] {
        let mut response = FederationSubmitOperationResponse::from_outcome(outcome.clone());
        set_submit_response_status(&mut response, status);
        let operation_id = response.operation_id;

        assert!(matches!(
            response.ensure_accepted(),
            Err(FederationError::RejectedOperation {
                operation_id: found_operation_id,
                status: found_status,
            }) if found_operation_id == operation_id && found_status == status
        ));
    }
}

#[test]
fn catch_up_response_applies_limits_and_reports_completeness() {
    let mut journal = InMemoryFederationJournal::new();
    journal.append(mint_quote_envelope()).expect("append quote");
    journal
        .append(mint_envelope(
            "quote-1",
            "0204bbffa045f28ec836117a29ea0a00d77f1d692e38cf94f72a5145bfda6d8f41",
        ))
        .expect("append mint");
    journal
        .append(mint_envelope(
            "quote-2",
            "025f0615ccba96f810582a6885ffdb04bd57c96dbc590f5aa560447b31258988d7",
        ))
        .expect("append second mint");

    let request = FederationJournalCatchUpRequest::new(1)
        .with_limit(1)
        .with_known_order_digest(journal.entries()[0].order_digest);
    let response = FederationJournalCatchUpResponse::from_journal(
        federation_id(),
        &journal,
        FederationMaterializedStateDigest::genesis(),
        &request,
        50,
        100,
    );

    assert_eq!(request.effective_limit(50, 100), 1);
    assert_eq!(response.from_index, 1);
    assert_eq!(response.entries.len(), 1);
    assert!(!response.complete);
    assert_eq!(response.latest_index, Some(2));
    assert_eq!(response.latest_order_digest, journal.latest_order_digest());
    assert_eq!(
        response.materialized_state_digest,
        FederationMaterializedStateDigest::genesis()
    );
    assert!(response.aleph_bft_finalized_items.is_empty());
    assert!(response.aleph_bft_finalized_items_complete);
}

#[test]
fn catch_up_response_is_bounded_by_exact_checkpoint() {
    let (config, _, _) = transport_config();
    let mut journal = InMemoryFederationJournal::new();
    journal.append(mint_quote_envelope()).expect("append quote");
    journal
        .append(mint_envelope(
            "quote-1",
            "0204bbffa045f28ec836117a29ea0a00d77f1d692e38cf94f72a5145bfda6d8f41",
        ))
        .expect("append mint");
    let target_order_digest = journal.latest_order_digest();
    journal
        .append(mint_envelope(
            "quote-2",
            "025f0615ccba96f810582a6885ffdb04bd57c96dbc590f5aa560447b31258988d7",
        ))
        .expect("append later mint");
    let boundary = FederationCheckpointBoundary {
        journal_next_index: 2,
        journal_order_digest: target_order_digest,
        finalized_next_item_index: 2,
        finalized_item_digest: FederationFinalizedItemDigest::genesis(),
        application_digest: FederationApplicationDigest::genesis(),
        aleph_bft_session: 0,
        next_unit_finalization_index: 2,
        next_unit_index_by_member: config
            .members
            .keys()
            .copied()
            .map(|member_id| (member_id, 1))
            .collect(),
    };
    let checkpoint = boundary
        .recovery_checkpoint(
            &config,
            None,
            FederationMaterializedStateDigest::from_bytes([42; 32]),
        )
        .expect("recovery checkpoint");
    let checkpoint_id = checkpoint.id().expect("checkpoint id");
    let request = FederationJournalCatchUpRequest::new(0)
        .with_target_checkpoint(checkpoint_id)
        .with_aleph_bft_next_item_index(2);
    let response = FederationJournalCatchUpResponse::from_journal(
        config.federation_id,
        &journal,
        FederationMaterializedStateDigest::genesis(),
        &request,
        50,
        100,
    )
    .bound_to_checkpoint(&checkpoint)
    .expect("bounded checkpoint response");

    assert_eq!(response.target_checkpoint_id, Some(checkpoint_id));
    assert_eq!(response.entries.len(), 2);
    assert!(response.complete);
    assert_eq!(response.latest_index, Some(1));
    assert_eq!(response.latest_order_digest, target_order_digest);
    assert_eq!(
        response.materialized_state_digest,
        checkpoint.materialized_state_digest
    );
    response
        .validate_checkpoint_binding(&checkpoint)
        .expect("checkpoint binding validates");

    let partial_request = FederationJournalCatchUpRequest::new(0)
        .with_target_checkpoint(checkpoint_id)
        .with_aleph_bft_next_item_index(2)
        .with_limit(1);
    let partial = FederationJournalCatchUpResponse::from_journal(
        config.federation_id,
        &journal,
        FederationMaterializedStateDigest::genesis(),
        &partial_request,
        50,
        100,
    )
    .bound_to_checkpoint(&checkpoint)
    .expect("partial checkpoint response");
    assert_eq!(partial.entries.len(), 1);
    assert!(!partial.complete);
    partial
        .validate_checkpoint_binding(&checkpoint)
        .expect("partial checkpoint binding validates");
}

#[test]
fn catch_up_and_aleph_bft_backup_use_separate_wire_types() {
    let request = FederationJournalCatchUpRequest::new(3).with_aleph_bft_next_item_index(7);
    assert_eq!(request.aleph_bft_next_item_index, 7);
    let encoded_request = serde_json::to_value(&request).expect("request json");
    assert_eq!(encoded_request["aleph_bft_next_item_index"], 7);
    assert!(encoded_request.get("aleph_bft_backup").is_none());
    let mut contaminated_request = encoded_request.clone();
    contaminated_request["aleph_bft_backup"] = serde_json::json!({
        "version": FEDERATION_REST_API_VERSION,
        "session": 2,
        "next_chunk": 11,
    });
    assert!(
        serde_json::from_value::<FederationJournalCatchUpRequest>(contaminated_request).is_err()
    );

    let mut journal = InMemoryFederationJournal::new();
    journal.append(mint_quote_envelope()).expect("append quote");
    let response = FederationJournalCatchUpResponse::from_journal(
        federation_id(),
        &journal,
        FederationMaterializedStateDigest::genesis(),
        &FederationJournalCatchUpRequest::new(0),
        50,
        100,
    )
    .with_aleph_bft_finalized_items(Vec::new(), false);
    let encoded_response = serde_json::to_value(&response).expect("response json");
    let operation = encoded_response["entries"][0]
        .as_object()
        .expect("compact catch-up operation");
    assert!(operation.contains_key("operation_id"));
    assert!(operation.contains_key("application"));
    assert!(!operation.contains_key("status"));
    assert!(!operation.contains_key("rejection"));
    assert!(!operation.contains_key("envelope"));
    assert!(!operation.contains_key("conflict_keys"));
    assert!(!operation.contains_key("consensus_evidence"));
    let mut obsolete_response = encoded_response.clone();
    obsolete_response["entries"][0]["envelope"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<FederationJournalCatchUpResponse>(obsolete_response).is_err());
    let mut obsolete_response = encoded_response.clone();
    obsolete_response["session_outcome"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<FederationJournalCatchUpResponse>(obsolete_response).is_err());
    assert!(encoded_response["aleph_bft_finalized_items"]
        .as_array()
        .expect("finalized items array")
        .is_empty());
    assert_eq!(
        encoded_response["aleph_bft_finalized_items_complete"],
        false
    );
    assert!(encoded_response.get("aleph_bft_backup").is_none());
    let mut contaminated_response = encoded_response.clone();
    contaminated_response["aleph_bft_backup"] = serde_json::json!({
        "version": FEDERATION_REST_API_VERSION,
        "federation_id": federation_id(),
        "member_id": member_id(),
        "session": 2,
        "from_chunk": 11,
        "chunks": [],
        "complete": true,
    });
    assert!(
        serde_json::from_value::<FederationJournalCatchUpResponse>(contaminated_response).is_err()
    );

    let backup_request = FederationAlephBftBackupRequest::new(2, 11);
    backup_request.validate().expect("backup request");
    let backup_response = FederationAlephBftBackupResponse::new(
        federation_id(),
        member_id(),
        backup_request,
        vec![b"backup".to_vec()],
        true,
    );
    backup_response
        .validate(federation_id(), member_id(), backup_request)
        .expect("backup response");
    let encoded_backup = serde_json::to_value(backup_response).expect("backup response json");
    assert_eq!(encoded_backup["session"], 2);
    assert_eq!(encoded_backup["from_chunk"], 11);
    assert_eq!(encoded_backup["complete"], true);
    assert!(encoded_backup.get("entries").is_none());
}

#[test]
fn aleph_bft_backup_page_rejects_wrong_binding_and_independent_bounds() {
    let request = FederationAlephBftBackupRequest::new(4, 7);
    let response = FederationAlephBftBackupResponse::new(
        federation_id(),
        member_id(),
        request,
        vec![vec![1, 2, 3]],
        true,
    );
    response
        .validate(federation_id(), member_id(), request)
        .expect("valid backup response");
    assert!(response
        .validate(federation_id(), roster_member_id(2), request)
        .is_err());
    assert!(response
        .validate(
            federation_id(),
            member_id(),
            FederationAlephBftBackupRequest::new(4, 8),
        )
        .is_err());

    let too_many_chunks = FederationAlephBftBackupResponse::new(
        federation_id(),
        member_id(),
        request,
        vec![vec![1]; FEDERATION_MAX_ALEPH_BFT_BACKUP_CHUNKS_PER_PAGE + 1],
        true,
    );
    assert!(matches!(
        too_many_chunks.validate(federation_id(), member_id(), request),
        Err(FederationError::Checkpoint(
            FederationCheckpointError::CatchUpTooLarge { .. }
        ))
    ));
    let too_many_bytes = FederationAlephBftBackupResponse::new(
        federation_id(),
        member_id(),
        request,
        vec![vec![
            1;
            FEDERATION_MAX_ALEPH_BFT_BACKUP_RAW_BYTES_PER_PAGE + 1
        ]],
        true,
    );
    assert!(matches!(
        too_many_bytes.validate(federation_id(), member_id(), request),
        Err(FederationError::Checkpoint(
            FederationCheckpointError::CatchUpTooLarge { .. }
        ))
    ));
    let no_progress = FederationAlephBftBackupResponse::new(
        federation_id(),
        member_id(),
        request,
        Vec::new(),
        false,
    );
    assert!(matches!(
        no_progress.validate(federation_id(), member_id(), request),
        Err(FederationError::Checkpoint(
            FederationCheckpointError::Invalid { .. }
        ))
    ));
}

#[test]
fn signed_aleph_bft_backup_transport_binds_kind_receiver_sequence_and_body() {
    let (config, first_private, second_private) = transport_config();
    let receiver = second_private.member_id;
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        17,
        FederationRestMessageKind::AlephBftBackup,
        FederationAlephBftBackupRequest::new(4, 7),
        &first_private,
    )
    .expect("signed backup request");
    request
        .verify(&config, receiver)
        .expect("backup request verifies");
    assert!(request.verify(&config, first_private.member_id).is_err());

    let mut altered = request.clone();
    altered.payload.next_chunk = 8;
    assert!(altered.verify(&config, receiver).is_err());

    let response = FederationAlephBftBackupResponse::new(
        config.federation_id,
        receiver,
        request.payload,
        vec![vec![1, 2, 3]],
        true,
    );
    let response = FederationSignedRequest::new_signed(
        config.federation_id,
        first_private.member_id,
        request.sequence,
        FederationRestMessageKind::AlephBftBackup,
        response,
        &second_private,
    )
    .expect("signed backup response");
    response
        .verify(&config, first_private.member_id)
        .expect("backup response verifies");
    assert_eq!(response.sequence, request.sequence);
}

#[test]
fn catch_up_messages_require_replay_fields_and_order_status_omits_materialized_digest() {
    let mut request_value =
        serde_json::to_value(FederationJournalCatchUpRequest::new(3)).expect("request json");
    request_value
        .as_object_mut()
        .expect("request object")
        .remove("aleph_bft_next_item_index");
    assert!(serde_json::from_value::<FederationJournalCatchUpRequest>(request_value).is_err());

    let status_value = serde_json::to_value(FederationPeerStatus::new(
        federation_id(),
        member_id(),
        0,
        None,
        FederationJournalDigest::genesis(),
    ))
    .expect("status json");
    assert!(status_value.get("materialized_state_digest").is_none());
    assert_eq!(
        serde_json::from_value::<FederationPeerStatus>(status_value)
            .expect("order-only status")
            .materialized_state_digest,
        None
    );

    let mut journal = InMemoryFederationJournal::new();
    journal.append(mint_quote_envelope()).expect("append quote");
    let response = FederationJournalCatchUpResponse::from_journal(
        federation_id(),
        &journal,
        FederationMaterializedStateDigest::genesis(),
        &FederationJournalCatchUpRequest::new(0),
        50,
        100,
    );
    let mut response_without_items =
        serde_json::to_value(&response).expect("response json without items");
    response_without_items
        .as_object_mut()
        .expect("response object")
        .remove("aleph_bft_finalized_items");
    assert!(
        serde_json::from_value::<FederationJournalCatchUpResponse>(response_without_items).is_err()
    );

    let mut response_without_state_digest =
        serde_json::to_value(&response).expect("response json without state digest");
    response_without_state_digest
        .as_object_mut()
        .expect("response object")
        .remove("materialized_state_digest");
    assert!(serde_json::from_value::<FederationJournalCatchUpResponse>(
        response_without_state_digest
    )
    .is_err());

    let mut response_without_complete =
        serde_json::to_value(&response).expect("response json without completeness");
    response_without_complete
        .as_object_mut()
        .expect("response object")
        .remove("aleph_bft_finalized_items_complete");
    assert!(
        serde_json::from_value::<FederationJournalCatchUpResponse>(response_without_complete)
            .is_err()
    );
}

#[test]
fn catch_up_response_rejects_tampered_operation_commitment() {
    let mut journal = InMemoryFederationJournal::new();
    journal.append(mint_quote_envelope()).expect("append quote");
    let request = FederationJournalCatchUpRequest::new(0);
    let mut response = FederationJournalCatchUpResponse::from_journal(
        federation_id(),
        &journal,
        FederationMaterializedStateDigest::genesis(),
        &request,
        50,
        100,
    );
    response.entries[0].operation_id = FederationOperationId::from_bytes([42; 32]);

    assert!(matches!(
        response.validate_entries(),
        Err(FederationError::CatchUpDigestMismatch { .. })
    ));
}

#[test]
fn signed_request_verifies_sender_and_payload_hash() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let payload = FederationPeerStatusRequest::default();
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        1,
        FederationRestMessageKind::Status,
        payload,
        &first_private,
    )
    .expect("signed request");

    request.verify(&config, receiver).expect("verified request");
    let json = serde_json::to_string(&request).expect("signed request json");
    let decoded: FederationSignedRequest<FederationPeerStatusRequest> =
        serde_json::from_str(&json).expect("decoded request");
    decoded.verify(&config, receiver).expect("decoded verifies");
}

#[test]
fn checkpoint_transport_messages_are_bound_and_bounded() {
    let (config, first_private, second_private) = transport_config();
    let receiver = roster_member_id(2);
    let checkpoint_id = FederationCheckpointId::from_bytes([41; 32]);

    let summary_request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        1,
        FederationRestMessageKind::CheckpointSummary,
        FederationCheckpointSummaryRequest::new(),
        &first_private,
    )
    .expect("signed checkpoint summary request");
    summary_request
        .verify(&config, receiver)
        .expect("checkpoint summary request verifies");
    summary_request
        .payload
        .validate()
        .expect("checkpoint summary payload validates");
    assert!(!summary_request.payload.request_recovery_checkpoint);
    let recovery_request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        4,
        FederationRestMessageKind::CheckpointSummary,
        FederationCheckpointSummaryRequest::new().with_recovery_checkpoint(),
        &first_private,
    )
    .expect("signed recovery checkpoint request");
    recovery_request
        .verify(&config, receiver)
        .expect("recovery checkpoint request verifies");
    assert!(recovery_request.payload.request_recovery_checkpoint);
    let next_request =
        FederationCheckpointSummaryRequest::new().with_next_scheduled_quorum_after(7);
    assert_eq!(next_request.next_scheduled_quorum_after, Some(7));

    let fetch_request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        2,
        FederationRestMessageKind::CheckpointFetch,
        FederationCheckpointFetchRequest::new(checkpoint_id),
        &first_private,
    )
    .expect("signed checkpoint fetch request");
    fetch_request
        .verify(&config, receiver)
        .expect("checkpoint fetch request verifies");

    let signature_request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        3,
        FederationRestMessageKind::CheckpointSignature,
        FederationCheckpointSignatureRequest::new(checkpoint_id),
        &first_private,
    )
    .expect("signed checkpoint signature request");
    signature_request
        .verify(&config, receiver)
        .expect("checkpoint signature request verifies");

    let summary_response = FederationCheckpointSummaryResponse {
        version: FEDERATION_REST_API_VERSION,
        federation_id: config.federation_id,
        member_id: receiver,
        latest_scheduled_candidate: None,
        latest_recovery_candidate: None,
        latest_scheduled_quorum: None,
        latest_recovery_quorum: None,
        next_scheduled_quorum: None,
    };
    summary_response
        .validate(&config, receiver)
        .expect("checkpoint summary response validates");
    let signed_summary_response = FederationSignedRequest::new_signed(
        config.federation_id,
        first_private.member_id,
        summary_request.sequence,
        FederationRestMessageKind::CheckpointSummary,
        summary_response.clone(),
        &second_private,
    )
    .expect("signed checkpoint summary response");
    signed_summary_response
        .verify(&config, first_private.member_id)
        .expect("checkpoint summary response signature verifies");
    let encoded = serde_json::to_value(&summary_response).expect("checkpoint summary json");
    assert!(encoded.get("latest_scheduled_candidate").is_none());
    assert!(encoded.get("latest_recovery_candidate").is_none());
    assert!(encoded.get("latest_scheduled_quorum").is_none());
    assert!(encoded.get("latest_recovery_quorum").is_none());

    FederationCheckpointFetchResponse {
        version: FEDERATION_REST_API_VERSION,
        federation_id: config.federation_id,
        member_id: receiver,
        checkpoint: None,
        quorum: None,
    }
    .validate(&config, receiver, checkpoint_id)
    .expect("empty checkpoint fetch response validates");

    let boundary = FederationCheckpointBoundary {
        journal_next_index: 1,
        journal_order_digest: FederationJournalDigest::genesis(),
        finalized_next_item_index: 1,
        finalized_item_digest: FederationFinalizedItemDigest::genesis(),
        application_digest: FederationApplicationDigest::genesis(),
        aleph_bft_session: 0,
        next_unit_finalization_index: 1,
        next_unit_index_by_member: config
            .members
            .keys()
            .copied()
            .map(|member_id| (member_id, 1))
            .collect(),
    };
    let checkpoint = boundary
        .recovery_checkpoint(&config, None, FederationMaterializedStateDigest::genesis())
        .expect("checkpoint");
    let checkpoint_id = checkpoint.id().expect("checkpoint id");
    let signatures = [&first_private, &second_private]
        .into_iter()
        .map(|private| {
            FederationCheckpointSignature::new_signed_no_aux_rand(&checkpoint, private)
                .expect("checkpoint signature")
        })
        .collect::<Vec<_>>();
    let response = FederationCheckpointFetchResponse {
        version: FEDERATION_REST_API_VERSION,
        federation_id: config.federation_id,
        member_id: receiver,
        checkpoint: Some(checkpoint.clone()),
        quorum: Some(FederationCheckpointQuorum::new(
            checkpoint.clone(),
            signatures.clone(),
        )),
    };
    response
        .validate_for_validated_config(&config, receiver, checkpoint_id)
        .expect("validated-config fetch response verifies all evidence");
    assert!(response
        .validate_for_validated_config(
            &config,
            receiver,
            FederationCheckpointId::from_bytes([42; 32]),
        )
        .is_err());

    let mut corrupted_bytes = signatures[0].to_bytes();
    corrupted_bytes[0] ^= 1;
    let corrupted_signature = FederationCheckpointSignature::from_slice(
        checkpoint_id,
        signatures[0].signer,
        &corrupted_bytes,
    )
    .expect("corrupted signature bytes");
    let corrupted_response = FederationCheckpointFetchResponse {
        quorum: Some(FederationCheckpointQuorum::new(
            checkpoint,
            vec![corrupted_signature, signatures[1]],
        )),
        ..response
    };
    assert!(corrupted_response
        .validate_for_validated_config(&config, receiver, checkpoint_id)
        .is_err());
}

#[test]
fn signed_aleph_bft_activity_request_verifies_and_response_is_bound() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let operation_id = mint_quote_envelope()
        .operation_id()
        .expect("activity operation id");
    let payload = FederationAlephBftActivityRequest::new(3, operation_id);
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        6,
        FederationRestMessageKind::AlephBftActivity,
        payload,
        &first_private,
    )
    .expect("signed AlephBFT activity request");

    request.verify(&config, receiver).expect("verified request");
    let decoded: FederationSignedRequest<FederationAlephBftActivityRequest> = serde_json::from_str(
        &serde_json::to_string(&request).expect("AlephBFT activity request json"),
    )
    .expect("decoded request");
    assert_eq!(decoded.kind, FederationRestMessageKind::AlephBftActivity);
    decoded.verify(&config, receiver).expect("decoded verifies");

    let response = FederationAlephBftActivityResponse::new(
        config.federation_id,
        payload.session_id,
        operation_id,
    );
    response
        .validate(config.federation_id, payload.session_id, operation_id)
        .expect("response validates");
    assert!(matches!(
        response.validate(
            config.federation_id,
            payload.session_id,
            FederationOperationId::from_bytes([42; 32]),
        ),
        Err(FederationError::AlephBft(FederationAlephBftError::ActivityOperationMismatch { expected, found }))
            if expected == FederationOperationId::from_bytes([42; 32])
                && found == operation_id
    ));
    assert!(matches!(
        response.validate(config.federation_id, payload.session_id + 1, operation_id),
        Err(FederationError::AlephBft(
            FederationAlephBftError::UnitSessionMismatch {
                expected: 4,
                found: 3
            }
        ))
    ));
}

#[test]
fn signed_aleph_bft_network_message_request_verifies_and_response_validates() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let payload = FederationAlephBftNetworkMessageRequest::new(3, vec![1, 2, 3, 4]);
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        8,
        FederationRestMessageKind::AlephBftNetworkMessage,
        payload,
        &first_private,
    )
    .expect("signed AlephBFT network-message request");

    request.verify(&config, receiver).expect("verified request");
    assert_eq!(
        request.payload.message_bytes().expect("message bytes"),
        vec![1, 2, 3, 4]
    );
    request
        .payload
        .ensure_admissible_size()
        .expect("admissible network message");
    let decoded: FederationSignedRequest<FederationAlephBftNetworkMessageRequest> =
        serde_json::from_str(
            &serde_json::to_string(&request).expect("AlephBFT network-message json"),
        )
        .expect("decoded request");
    assert_eq!(
        decoded.kind,
        FederationRestMessageKind::AlephBftNetworkMessage
    );
    decoded.verify(&config, receiver).expect("decoded verifies");

    let response = FederationAlephBftNetworkMessageResponse::new(config.federation_id, 3);
    response
        .validate(config.federation_id, 3)
        .expect("response validates");
    assert!(matches!(
        response.validate(config.federation_id, 4),
        Err(FederationError::AlephBft(
            FederationAlephBftError::UnitSessionMismatch {
                expected: 4,
                found: 3
            }
        ))
    ));
}

#[test]
fn submit_operation_response_validation_rejects_mismatched_outcome_operation_id() {
    let expected = mint_quote_envelope();
    let expected_operation_id = expected.operation_id().expect("expected operation id");
    let other = mint_envelope(
        "quote-2",
        "0204bbffa045f28ec836117a29ea0a00d77f1d692e38cf94f72a5145bfda6d8f41",
    );
    let mut journal = InMemoryFederationJournal::new();
    let mut response = FederationSubmitOperationResponse::from_outcome(
        journal.append(other).expect("journal append"),
    );
    let found_operation_id = response.operation_id;
    assert_ne!(expected_operation_id, found_operation_id);

    response.operation_id = expected_operation_id;

    assert!(matches!(
        response.validate(expected_operation_id),
        Err(FederationError::SubmitOperationResponseMismatch { expected, found })
            if expected == expected_operation_id && found == found_operation_id
    ));
}

#[test]
fn submit_operation_response_validation_rejects_tampered_embedded_envelope() {
    let expected = mint_quote_envelope();
    let expected_operation_id = expected.operation_id().expect("expected operation id");
    let tampered = mint_envelope(
        "quote-2",
        "0204bbffa045f28ec836117a29ea0a00d77f1d692e38cf94f72a5145bfda6d8f41",
    );
    let found_operation_id = tampered.operation_id().expect("tampered operation id");
    assert_ne!(expected_operation_id, found_operation_id);
    let mut journal = InMemoryFederationJournal::new();
    let mut response = FederationSubmitOperationResponse::from_outcome(
        journal.append(expected).expect("journal append"),
    );
    match &mut response.outcome {
        FederationJournalAppendOutcome::Appended(entry)
        | FederationJournalAppendOutcome::Duplicate(entry) => {
            entry.envelope = tampered;
        }
    }

    assert!(matches!(
        response.validate(expected_operation_id),
        Err(FederationError::SubmitOperationResponseMismatch { expected, found })
            if expected == expected_operation_id && found == found_operation_id
    ));
}

#[test]
fn peer_status_request_materialized_rows_are_opt_in() {
    let default_json =
        serde_json::to_string(&FederationPeerStatusRequest::default()).expect("default json");
    assert_eq!(default_json, r#"{"include_materialized_rows":false}"#);

    let opt_in_json = serde_json::to_string(&FederationPeerStatusRequest::with_materialized_rows())
        .expect("opt-in json");
    assert_eq!(opt_in_json, r#"{"include_materialized_rows":true}"#);

    assert!(serde_json::from_str::<FederationPeerStatusRequest>("{}").is_err());
}

#[test]
fn signed_request_rejects_tampered_payload() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let payload = FederationJournalCatchUpRequest::new(1);
    let mut request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        1,
        FederationRestMessageKind::CatchUp,
        payload,
        &first_private,
    )
    .expect("signed request");

    request.payload.next_index = 2;
    assert!(matches!(
        request.verify(&config, receiver),
        Err(FederationError::RestBodyHashMismatch { .. })
    ));
}

#[test]
fn signed_request_rejects_wrong_federation() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let request = FederationSignedRequest::new_signed(
        FederationId::from_bytes([99; 32]),
        receiver,
        1,
        FederationRestMessageKind::Status,
        FederationPeerStatusRequest::default(),
        &first_private,
    )
    .expect("signed request");

    assert!(matches!(
        request.verify(&config, receiver),
        Err(FederationError::FederationIdMismatch { .. })
    ));
}

#[test]
fn signed_request_rejects_wrong_receiver() {
    let (config, first_private, _) = transport_config();
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        roster_member_id(2),
        1,
        FederationRestMessageKind::Status,
        FederationPeerStatusRequest::default(),
        &first_private,
    )
    .expect("signed request");

    assert!(matches!(
        request.verify(&config, roster_member_id(1)),
        Err(FederationError::RestReceiverMismatch { .. })
    ));
}

#[test]
fn signed_request_rejects_unknown_sender() {
    let (config, _, _) = transport_config();
    let unknown_private = private_member(3, identity_secret(3));
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        roster_member_id(2),
        1,
        FederationRestMessageKind::Status,
        FederationPeerStatusRequest::default(),
        &unknown_private,
    )
    .expect("signed request");

    assert!(matches!(
        request.verify(&config, roster_member_id(2)),
        Err(FederationError::UnknownMember { member_id }) if member_id == roster_member_id(3)
    ));
}

#[test]
fn signed_request_rejects_signature_for_different_sender() {
    let (config, _, second_private) = transport_config();
    let mut request = FederationSignedRequest::new_signed(
        config.federation_id,
        roster_member_id(1),
        1,
        FederationRestMessageKind::Status,
        FederationPeerStatusRequest::default(),
        &second_private,
    )
    .expect("signed request");
    request.sender = roster_member_id(1);

    assert!(matches!(
        request.verify(&config, roster_member_id(1)),
        Err(FederationError::RestSignatureVerificationFailed { member_id })
            if member_id == roster_member_id(1)
    ));
}

#[test]
fn signed_dkg_commitment_request_verifies_sender_and_payload_owner() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let reveal = dkg_reveal(&config, first_private.member_id, 11);
    let commitment = FederationDkgParticipantCommitment::from_reveal(&reveal).expect("commitment");
    let payload = FederationDkgCommitmentRequest::new(commitment);
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        7,
        FederationRestMessageKind::DkgCommitment,
        payload,
        &first_private,
    )
    .expect("signed dkg commitment");

    request.verify(&config, receiver).expect("verified request");
    request
        .payload
        .validate_sender_for_ceremony(&config, request.sender, dkg_ceremony_id())
        .expect("payload owner");
    assert!(request
        .payload
        .validate_sender_for_ceremony(
            &config,
            request.sender,
            FederationDkgCeremonyId::from_bytes([99; 32]),
        )
        .is_err());
    let json = serde_json::to_string(&request).expect("dkg commitment json");
    let decoded: FederationSignedRequest<FederationDkgCommitmentRequest> =
        serde_json::from_str(&json).expect("decoded request");
    assert_eq!(decoded.kind, FederationRestMessageKind::DkgCommitment);
    decoded.verify(&config, receiver).expect("decoded verifies");
    decoded
        .payload
        .validate_sender_for_ceremony(&config, decoded.sender, dkg_ceremony_id())
        .expect("decoded payload owner");
}

#[test]
fn signed_dkg_readiness_request_binds_exact_ceremony_policy() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let keyset_spec = dkg_reveal(&config, first_private.member_id, 11).keyset_spec;
    let payload = FederationDkgReadinessRequest::new(
        config.federation_id,
        config.setup_authorization,
        dkg_ceremony_id(),
        keyset_spec.clone(),
    );
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        7,
        FederationRestMessageKind::DkgReadiness,
        payload,
        &first_private,
    )
    .expect("signed DKG readiness request");

    request.verify(&config, receiver).expect("verified request");
    request
        .payload
        .validate(&config, dkg_ceremony_id(), &keyset_spec)
        .expect("matching readiness request");
    let cross_setup = FederationDkgReadinessRequest::new(
        config.federation_id,
        FederationSetupAuthorizationHash::from_bytes([99; 32]),
        dkg_ceremony_id(),
        keyset_spec.clone(),
    );
    assert!(matches!(
        cross_setup.validate(&config, dkg_ceremony_id(), &keyset_spec),
        Err(FederationError::Dkg(FederationDkgError::Transcript { reason }))
            if reason.contains("setup authorization")
    ));
    assert!(request
        .payload
        .validate(
            &config,
            FederationDkgCeremonyId::from_bytes([99; 32]),
            &keyset_spec,
        )
        .is_err());
    let mut changed_spec = keyset_spec.clone();
    changed_spec.input_fee_ppk = 1;
    assert!(request
        .payload
        .validate(&config, dkg_ceremony_id(), &changed_spec)
        .is_err());

    let json = serde_json::to_string(&request).expect("DKG readiness JSON");
    let decoded: FederationSignedRequest<FederationDkgReadinessRequest> =
        serde_json::from_str(&json).expect("decoded DKG readiness request");
    assert_eq!(decoded.kind, FederationRestMessageKind::DkgReadiness);
    decoded.verify(&config, receiver).expect("decoded verifies");
}

#[test]
fn dkg_activation_signature_hash_binds_setup_authorization() {
    let federation_id = FederationId::from_bytes([1; 32]);
    let ceremony_id = FederationDkgCeremonyId::from_bytes([2; 32]);
    let signer = roster_member_id(1);
    let transcript_hash = FederationDkgTranscriptHash::from_bytes([3; 32]);
    let final_config_digest = FederationConfigDigest::from_bytes([4; 32]);

    assert_ne!(
        dkg_activation_signing_hash(
            federation_id,
            ceremony_id,
            signer,
            transcript_hash,
            final_config_digest,
            FederationSetupAuthorizationHash::from_bytes([5; 32]),
        ),
        dkg_activation_signing_hash(
            federation_id,
            ceremony_id,
            signer,
            transcript_hash,
            final_config_digest,
            FederationSetupAuthorizationHash::from_bytes([6; 32]),
        )
    );
}

#[test]
fn signed_dkg_reveal_request_verifies_sender_and_payload_owner() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let payload = FederationDkgRevealRequest::new(dkg_reveal(&config, first_private.member_id, 11));
    let keyset_spec = payload.reveal.keyset_spec.clone();
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        8,
        FederationRestMessageKind::DkgReveal,
        payload,
        &first_private,
    )
    .expect("signed dkg reveal");

    request.verify(&config, receiver).expect("verified request");
    request
        .payload
        .validate_sender_for_ceremony(&config, request.sender, dkg_ceremony_id(), &keyset_spec)
        .expect("payload owner");
    let mut changed_spec = keyset_spec.clone();
    changed_spec.input_fee_ppk = 1;
    assert!(request
        .payload
        .validate_sender_for_ceremony(&config, request.sender, dkg_ceremony_id(), &changed_spec,)
        .is_err());
    let json = serde_json::to_string(&request).expect("dkg reveal json");
    let decoded: FederationSignedRequest<FederationDkgRevealRequest> =
        serde_json::from_str(&json).expect("decoded request");
    assert_eq!(decoded.kind, FederationRestMessageKind::DkgReveal);
    decoded.verify(&config, receiver).expect("decoded verifies");
    decoded
        .payload
        .validate_sender_for_ceremony(&config, decoded.sender, dkg_ceremony_id(), &keyset_spec)
        .expect("decoded payload owner");
}

#[test]
fn signed_dkg_transcript_signature_request_verifies_sender_and_signature() {
    let (config, first_private, second_private) = transport_config();
    let receiver = roster_member_id(2);
    let transcript_hash = FederationDkgTranscriptHash::from_bytes([42; 32]);
    let signature = FederationDkgTranscriptSignature::sign(transcript_hash, &first_private)
        .expect("transcript signature");
    let payload = FederationDkgTranscriptSignatureRequest::new(
        config.federation_id,
        config.setup_authorization,
        first_private.member_id,
        transcript_hash,
        signature,
    );
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        9,
        FederationRestMessageKind::DkgTranscriptSignature,
        payload,
        &first_private,
    )
    .expect("signed dkg transcript signature");

    request.verify(&config, receiver).expect("verified request");
    request
        .payload
        .validate_sender(&config, request.sender)
        .expect("payload owner");
    let json = serde_json::to_string(&request).expect("dkg transcript signature json");
    let decoded: FederationSignedRequest<FederationDkgTranscriptSignatureRequest> =
        serde_json::from_str(&json).expect("decoded request");
    assert_eq!(
        decoded.kind,
        FederationRestMessageKind::DkgTranscriptSignature
    );
    decoded.verify(&config, receiver).expect("decoded verifies");
    decoded
        .payload
        .validate_sender(&config, decoded.sender)
        .expect("decoded payload owner");

    let bad_signature = FederationDkgTranscriptSignature::sign(transcript_hash, &second_private)
        .expect("bad transcript signature");
    let bad_payload = FederationDkgTranscriptSignatureRequest::new(
        config.federation_id,
        config.setup_authorization,
        first_private.member_id,
        transcript_hash,
        bad_signature,
    );
    assert!(matches!(
        bad_payload.validate_sender(&config, first_private.member_id),
        Err(FederationError::Dkg(FederationDkgError::TranscriptSignatureVerificationFailed { member_id }))
            if member_id == first_private.member_id
    ));
}

#[test]
fn signed_dkg_secret_share_request_verifies_sender_receiver_and_payload() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let payload = FederationDkgSecretShareRequest::new(
        config.federation_id,
        config.setup_authorization,
        dkg_ceremony_id(),
        first_private.member_id,
        receiver,
        BTreeMap::from([(Amount::from(1), dkg_secret_share(receiver, 11))]),
    );
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        10,
        FederationRestMessageKind::DkgSecretShare,
        payload,
        &first_private,
    )
    .expect("signed dkg secret share");

    request.verify(&config, receiver).expect("verified request");
    request
        .payload
        .validate_sender_receiver_for_ceremony(
            &config,
            request.sender,
            receiver,
            dkg_ceremony_id(),
            &FederationDkgKeysetSpec::new(
                CurrencyUnit::Sat,
                true,
                0,
                None,
                [Amount::from(1)].into_iter().collect(),
            )
            .expect("keyset spec"),
        )
        .expect("payload owner and receiver");
    let json = serde_json::to_string(&request).expect("dkg secret share json");
    let decoded: FederationSignedRequest<FederationDkgSecretShareRequest> =
        serde_json::from_str(&json).expect("decoded request");
    assert_eq!(decoded.kind, FederationRestMessageKind::DkgSecretShare);
    decoded.verify(&config, receiver).expect("decoded verifies");
    decoded
        .payload
        .validate_sender_receiver_for_ceremony(
            &config,
            decoded.sender,
            receiver,
            dkg_ceremony_id(),
            &FederationDkgKeysetSpec::new(
                CurrencyUnit::Sat,
                true,
                0,
                None,
                [Amount::from(1)].into_iter().collect(),
            )
            .expect("keyset spec"),
        )
        .expect("decoded payload owner and receiver");
}

#[test]
fn maximum_supported_dkg_reveal_fits_private_rest_body_limit() {
    let (config, first_private, _) = transport_config();
    let amounts = (1..=FEDERATION_MAX_DKG_KEYSET_AMOUNTS)
        .map(|amount| Amount::from(amount as u64))
        .collect::<std::collections::BTreeSet<_>>();
    let keyset_spec =
        FederationDkgKeysetSpec::new(CurrencyUnit::Sat, true, 0, None, amounts.clone())
            .expect("maximum keyset spec");
    let commitment = bls_key(11).public_key_g2();
    let coefficient_commitments = amounts
        .into_iter()
        .map(|amount| (amount, vec![commitment; FEDERATION_MAX_DKG_MEMBERS]))
        .collect();
    let payload = FederationDkgRevealRequest::new(FederationDkgParticipantCommitmentReveal {
        federation_id: config.federation_id,
        setup_authorization: config.setup_authorization,
        ceremony_id: dkg_ceremony_id(),
        member_id: first_private.member_id,
        keyset_spec,
        coefficient_commitments,
    });
    let request = FederationSignedRequest::new_signed_no_aux_rand(
        config.federation_id,
        roster_member_id(2),
        1,
        FederationRestMessageKind::DkgReveal,
        payload,
        &first_private,
    )
    .expect("maximum signed DKG reveal");
    let encoded = serde_json::to_vec(&request).expect("maximum DKG reveal JSON");

    assert!(
        encoded.len() <= FEDERATION_MAX_DKG_REQUEST_BODY_BYTES,
        "maximum supported DKG reveal is {} bytes, limit is {}",
        encoded.len(),
        FEDERATION_MAX_DKG_REQUEST_BODY_BYTES
    );
}

#[test]
fn signed_dkg_secret_share_request_rejects_sender_receiver_or_signer_mismatch() {
    let (config, first_private, second_private) = transport_config();
    let receiver = roster_member_id(2);
    let sender_mismatch = FederationDkgSecretShareRequest::new(
        config.federation_id,
        config.setup_authorization,
        dkg_ceremony_id(),
        second_private.member_id,
        receiver,
        BTreeMap::from([(Amount::from(1), dkg_secret_share(receiver, 11))]),
    );
    let receiver_mismatch = FederationDkgSecretShareRequest::new(
        config.federation_id,
        config.setup_authorization,
        dkg_ceremony_id(),
        first_private.member_id,
        first_private.member_id,
        BTreeMap::from([(
            Amount::from(1),
            dkg_secret_share(first_private.member_id, 11),
        )]),
    );
    let signer_mismatch = FederationDkgSecretShareRequest::new(
        config.federation_id,
        config.setup_authorization,
        dkg_ceremony_id(),
        first_private.member_id,
        receiver,
        BTreeMap::from([(
            Amount::from(1),
            dkg_secret_share(first_private.member_id, 11),
        )]),
    );

    assert!(matches!(
        sender_mismatch.validate_sender_receiver(&config, first_private.member_id, receiver),
        Err(FederationError::Dkg(FederationDkgError::Commitment { member_id, reason }))
            if member_id == second_private.member_id && reason == "request sender mismatch"
    ));
    assert!(matches!(
        receiver_mismatch.validate_sender_receiver(&config, first_private.member_id, receiver),
        Err(FederationError::RestReceiverMismatch { expected, found })
            if expected == receiver && found == first_private.member_id
    ));
    assert!(matches!(
        signer_mismatch.validate_sender_receiver(&config, first_private.member_id, receiver),
        Err(FederationError::Dkg(FederationDkgError::CommitmentForAmount { member_id, reason, .. }))
            if member_id == first_private.member_id
                && reason.contains("secret contribution signer mismatch")
    ));
}

#[test]
fn signed_dkg_setup_requests_reject_sender_body_mismatch() {
    let (config, first_private, second_private) = transport_config();
    let receiver = roster_member_id(2);
    let reveal = dkg_reveal(&config, second_private.member_id, 21);
    let commitment = FederationDkgParticipantCommitment::from_reveal(&reveal).expect("commitment");
    let commitment_request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        9,
        FederationRestMessageKind::DkgCommitment,
        FederationDkgCommitmentRequest::new(commitment),
        &first_private,
    )
    .expect("signed mismatched commitment");
    let reveal_request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        10,
        FederationRestMessageKind::DkgReveal,
        FederationDkgRevealRequest::new(reveal),
        &first_private,
    )
    .expect("signed mismatched reveal");

    commitment_request
        .verify(&config, receiver)
        .expect("signature verifies");
    reveal_request
        .verify(&config, receiver)
        .expect("signature verifies");
    assert!(matches!(
        commitment_request
            .payload
            .validate_sender(&config, commitment_request.sender),
        Err(FederationError::Dkg(FederationDkgError::Commitment { member_id, reason }))
            if member_id == second_private.member_id && reason == "request sender mismatch"
    ));
    assert!(matches!(
        reveal_request
            .payload
            .validate_sender(&config, reveal_request.sender),
        Err(FederationError::Dkg(FederationDkgError::Commitment { member_id, reason }))
            if member_id == second_private.member_id && reason == "request sender mismatch"
    ));
}

#[test]
fn signed_dkg_reveal_request_rejects_invalid_threshold_shape() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let mut reveal = dkg_reveal(&config, first_private.member_id, 11);
    reveal
        .coefficient_commitments
        .get_mut(&Amount::from(1))
        .expect("amount commitments")
        .pop();
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        11,
        FederationRestMessageKind::DkgReveal,
        FederationDkgRevealRequest::new(reveal),
        &first_private,
    )
    .expect("signed invalid reveal");

    request
        .verify(&config, receiver)
        .expect("signature verifies");
    assert!(matches!(
        request.payload.validate_sender(&config, request.sender),
        Err(FederationError::Dkg(FederationDkgError::CoefficientCountMismatch { member_id, .. }))
            if member_id == first_private.member_id
    ));
}

#[test]
fn sequence_tracker_rejects_replayed_or_stale_request() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let first = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        5,
        FederationRestMessageKind::Status,
        FederationPeerStatusRequest::default(),
        &first_private,
    )
    .expect("first request");
    let replay = first.clone();
    let second = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        6,
        FederationRestMessageKind::Status,
        FederationPeerStatusRequest::default(),
        &first_private,
    )
    .expect("second request");

    let mut tracker = FederationRestSequenceTracker::new();
    tracker
        .verify_and_record(&first, &config, receiver)
        .expect("first accepted");
    assert!(matches!(
        tracker.verify_and_record(&replay, &config, receiver),
        Err(FederationError::RestStaleSequence {
            member_id,
            last: 5,
            found: 5,
        }) if member_id == roster_member_id(1)
    ));
    tracker
        .verify_and_record(&second, &config, receiver)
        .expect("higher sequence accepted");
}

#[test]
fn sequence_tracker_verifies_authenticated_sequence_without_rechecking_request() {
    let first_member = roster_member_id(1);
    let second_member = roster_member_id(2);
    let mut tracker = FederationRestSequenceTracker::new();

    tracker.record_sequence(FederationRestMessageKind::Status, first_member, 5);
    tracker
        .verify_next_sequence(FederationRestMessageKind::Status, first_member, 6)
        .expect("higher authenticated sequence accepted");
    assert!(matches!(
        tracker.verify_next_sequence(FederationRestMessageKind::Status, first_member, 5),
        Err(FederationError::RestStaleSequence {
            member_id,
            last: 5,
            found: 5,
        }) if member_id == first_member
    ));
    tracker
        .verify_next_sequence(FederationRestMessageKind::Status, second_member, 1)
        .expect("independent sender sequence accepted");
}

#[test]
fn sequence_tracker_accepts_out_of_order_request_once() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let later_sequence = 1_000_000_000_100;
    let earlier_sequence = later_sequence - 50;
    let later = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        later_sequence,
        FederationRestMessageKind::Status,
        FederationPeerStatusRequest::default(),
        &first_private,
    )
    .expect("later request");
    let earlier = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        earlier_sequence,
        FederationRestMessageKind::Status,
        FederationPeerStatusRequest::default(),
        &first_private,
    )
    .expect("earlier request");

    let mut tracker = FederationRestSequenceTracker::new();
    tracker
        .verify_and_record(&later, &config, receiver)
        .expect("later request arrived first");
    tracker
        .verify_and_record(&earlier, &config, receiver)
        .expect("earlier in-flight request still accepted");
    assert!(matches!(
        tracker.verify_and_record(&earlier, &config, receiver),
        Err(FederationError::RestStaleSequence {
            member_id,
            last,
            found
        }) if member_id == roster_member_id(1)
            && last == later_sequence
            && found == earlier_sequence
    ));
}

#[test]
fn sequence_tracker_restores_only_durable_dkg_replay_state() {
    let (_, first_private, _) = transport_config();
    let last_sequence = 1_000_000_000_100;
    let stale_sequence = last_sequence - 50;
    let mut persisted = BTreeMap::new();
    persisted.insert(first_private.member_id, last_sequence);
    let mut tracker = FederationRestSequenceTracker::from_dkg_sequences(persisted);

    assert!(matches!(
        tracker.verify_next_sequence(
            FederationRestMessageKind::DkgActivation,
            first_private.member_id,
            stale_sequence,
        ),
        Err(FederationError::RestStaleSequence {
            member_id,
            last,
            found
        }) if member_id == roster_member_id(1)
            && last == last_sequence
            && found == stale_sequence
    ));
    for kind in [
        FederationRestMessageKind::Status,
        FederationRestMessageKind::CheckpointSummary,
        FederationRestMessageKind::CheckpointFetch,
        FederationRestMessageKind::CheckpointSignature,
        FederationRestMessageKind::CheckpointQuorum,
        FederationRestMessageKind::CheckpointAudit,
        FederationRestMessageKind::CatchUp,
        FederationRestMessageKind::DkgReadiness,
        FederationRestMessageKind::SubmitOperation,
        FederationRestMessageKind::AlephBftActivity,
        FederationRestMessageKind::AlephBftNetworkMessage,
        FederationRestMessageKind::AlephBftNetworkMessageBatch,
        FederationRestMessageKind::ApplicationEvidenceAttestation,
    ] {
        tracker
            .verify_next_sequence(kind, first_private.member_id, 1)
            .expect("volatile replay state starts empty after restart");
    }
    tracker.record_sequence(
        FederationRestMessageKind::Status,
        first_private.member_id,
        last_sequence + 1,
    );
    assert_eq!(
        tracker.dkg_sequences().get(&first_private.member_id),
        Some(&last_sequence),
        "volatile traffic must not alter the durable DKG watermark"
    );
}

#[test]
fn sequence_tracker_rejects_pre_restart_dkg_replay_after_newer_sequence() {
    let member = roster_member_id(1);
    let restored_watermark = 1_000_000_000_000;
    let persisted = BTreeMap::from([(member, restored_watermark)]);
    let mut tracker = FederationRestSequenceTracker::from_dkg_sequences(persisted);

    // One post-restart DKG message advances the tracker above the restored watermark.
    tracker
        .verify_next_sequence(
            FederationRestMessageKind::DkgCommitment,
            member,
            restored_watermark + 2,
        )
        .expect("first post-restart DKG message above restored watermark must succeed");
    tracker.record_sequence(
        FederationRestMessageKind::DkgCommitment,
        member,
        restored_watermark + 2,
    );

    // Replaying the exact restored watermark or an earlier pre-restart sequence within
    // the 600s reorder window MUST still be rejected.
    for replayed in [restored_watermark, restored_watermark - 1] {
        assert!(
            matches!(
                tracker.verify_next_sequence(
                    FederationRestMessageKind::DkgReveal,
                    member,
                    replayed,
                ),
                Err(FederationError::RestStaleSequence {
                    member_id,
                    last,
                    found,
                }) if member_id == member
                    && last == restored_watermark + 2
                    && found == replayed
            ),
            "pre-restart DKG sequence {replayed} <= restored watermark {restored_watermark} must be rejected"
        );
    }

    // Legitimate out-of-order post-restart messages strictly above the restored watermark
    // must still be accepted once, then rejected on replay.
    tracker
        .verify_next_sequence(
            FederationRestMessageKind::DkgReveal,
            member,
            restored_watermark + 1,
        )
        .expect("out-of-order post-restart sequence above restored watermark must succeed");
    tracker.record_sequence(
        FederationRestMessageKind::DkgReveal,
        member,
        restored_watermark + 1,
    );
    assert!(matches!(
        tracker.verify_next_sequence(
            FederationRestMessageKind::DkgReveal,
            member,
            restored_watermark + 1,
        ),
        Err(FederationError::RestStaleSequence {
            member_id,
            last,
            found,
        }) if member_id == member
            && last == restored_watermark + 2
            && found == restored_watermark + 1
    ));
}

#[test]
fn sequence_tracker_reservation_blocks_concurrent_duplicate_and_releases_on_abort() {
    let (config, first_private, _) = transport_config();
    let receiver = roster_member_id(2);
    let request = FederationSignedRequest::new_signed(
        config.federation_id,
        receiver,
        42,
        FederationRestMessageKind::Status,
        FederationPeerStatusRequest::default(),
        &first_private,
    )
    .expect("signed status request");

    let mut tracker = FederationRestSequenceTracker::new();
    assert!(
        tracker
            .verify_and_reserve(&request, &config, receiver)
            .expect("first reservation must succeed"),
        "status request uses replay state and must create a reservation"
    );
    assert!(matches!(
        tracker.verify_and_reserve(&request, &config, receiver),
        Err(FederationError::RestStaleSequence {
            member_id,
            last: 42,
            found: 42,
        }) if member_id == first_private.member_id
    ));

    // Aborting releases the reservation so a retry can proceed.
    tracker.release_sequence_reservation(
        FederationRestMessageKind::Status,
        first_private.member_id,
        42,
    );
    assert!(tracker
        .verify_and_reserve(&request, &config, receiver)
        .expect("retry after release must succeed"));

    // Committing transitions the reservation into durable/recent replay state.
    tracker.record_sequence(
        FederationRestMessageKind::Status,
        first_private.member_id,
        42,
    );
    assert!(matches!(
        tracker.verify_and_reserve(&request, &config, receiver),
        Err(FederationError::RestStaleSequence {
            member_id,
            last: 42,
            found: 42,
        }) if member_id == first_private.member_id
    ));
}

#[test]
fn sequence_tracker_isolates_volatile_kinds_and_shares_dkg_state() {
    let member = roster_member_id(1);
    let mut tracker = FederationRestSequenceTracker::new();

    tracker.record_sequence(FederationRestMessageKind::Status, member, 10_000);
    tracker
        .verify_next_sequence(FederationRestMessageKind::CatchUp, member, 1)
        .expect("status traffic must not advance catch-up replay state");
    tracker
        .verify_next_sequence(FederationRestMessageKind::SubmitOperation, member, 1)
        .expect("status traffic must not advance operation replay state");
    tracker
        .verify_next_sequence(FederationRestMessageKind::DkgCommitment, member, 1)
        .expect("status traffic must not advance durable DKG replay state");

    tracker.record_sequence(FederationRestMessageKind::DkgCommitment, member, 1);
    assert!(matches!(
        tracker.verify_next_sequence(FederationRestMessageKind::DkgReveal, member, 1),
        Err(FederationError::RestStaleSequence {
            member_id,
            last: 1,
            found: 1,
        }) if member_id == member
    ));
    tracker
        .verify_next_sequence(FederationRestMessageKind::DkgSecretShare, member, 2)
        .expect("effectful DKG kinds share one advancing durable stream");
    assert_eq!(tracker.dkg_sequences().get(&member), Some(&1));
}

#[test]
fn sequence_tracker_keeps_submit_operation_sequence_informational() {
    let member = roster_member_id(1);
    let mut tracker = FederationRestSequenceTracker::new();

    tracker.record_sequence(FederationRestMessageKind::SubmitOperation, member, 5);
    tracker
        .verify_next_sequence(FederationRestMessageKind::SubmitOperation, member, 5)
        .expect("operation replay is governed by its canonical operation ID");
    assert!(
        tracker
            .window(FederationRestMessageKind::SubmitOperation)
            .is_none(),
        "operation submissions must never allocate transport replay state"
    );
}

#[test]
fn sequence_tracker_bounds_high_rate_volatile_history() {
    let member = roster_member_id(1);
    let first = 1_000_000_000_000;
    let count = FEDERATION_REST_SEQUENCE_REORDER_MAX_ENTRIES + 100;
    let mut tracker = FederationRestSequenceTracker::new();

    for offset in 0..count {
        tracker.record_sequence(
            FederationRestMessageKind::AlephBftNetworkMessage,
            member,
            first + u64::try_from(offset).expect("test offset fits u64"),
        );
    }

    let window = tracker
        .window(FederationRestMessageKind::AlephBftNetworkMessage)
        .expect("network-message replay window");
    assert_eq!(
        window
            .recent_by_sender
            .get(&member)
            .expect("member replay history")
            .len(),
        FEDERATION_REST_SEQUENCE_REORDER_MAX_ENTRIES
    );
    assert!(matches!(
        tracker.verify_next_sequence(
            FederationRestMessageKind::AlephBftNetworkMessage,
            member,
            first,
        ),
        Err(FederationError::RestStaleSequence { member_id, .. }) if member_id == member
    ));
    tracker
        .verify_next_sequence(FederationRestMessageKind::AlephBftActivity, member, first)
        .expect("high-rate network gossip must not advance activity replay state");
}

#[test]
fn signed_request_and_tracker_reject_sequence_exceeding_i64_max() {
    let (public, first, second) = transport_config();
    for invalid_seq in [(i64::MAX as u64) + 1, u64::MAX] {
        let request = FederationSignedRequest::new_signed(
            public.federation_id,
            second.member_id,
            invalid_seq,
            FederationRestMessageKind::DkgCommitment,
            FederationAlephBftBackupRequest::new(0, 0),
            &first,
        )
        .expect("sign request");
        assert!(
            matches!(
                request.verify(&public, second.member_id),
                Err(FederationError::RestStaleSequence { found, .. }) if found == invalid_seq
            ),
            "sequence {invalid_seq} > i64::MAX must fail verify"
        );
        let tracker = FederationRestSequenceTracker::new();
        assert!(
            matches!(
                tracker.verify_next_sequence(
                    FederationRestMessageKind::DkgCommitment,
                    first.member_id,
                    invalid_seq,
                ),
                Err(FederationError::RestStaleSequence { found, .. }) if found == invalid_seq
            ),
            "sequence {invalid_seq} > i64::MAX must fail sequence tracker"
        );
    }

    // Exact i64::MAX boundary remains valid.
    let max_valid = FederationSignedRequest::new_signed(
        public.federation_id,
        second.member_id,
        i64::MAX as u64,
        FederationRestMessageKind::DkgCommitment,
        FederationAlephBftBackupRequest::new(0, 0),
        &first,
    )
    .expect("sign max valid");
    max_valid
        .verify(&public, second.member_id)
        .expect("i64::MAX must verify");
}

#[test]
fn only_effectful_dkg_messages_have_durable_replay_state() {
    for kind in [
        FederationRestMessageKind::Status,
        FederationRestMessageKind::CheckpointSummary,
        FederationRestMessageKind::CheckpointFetch,
        FederationRestMessageKind::CheckpointSignature,
        FederationRestMessageKind::CheckpointQuorum,
        FederationRestMessageKind::CheckpointAudit,
        FederationRestMessageKind::CatchUp,
        FederationRestMessageKind::DkgReadiness,
        FederationRestMessageKind::SubmitOperation,
        FederationRestMessageKind::AlephBftActivity,
        FederationRestMessageKind::AlephBftNetworkMessage,
        FederationRestMessageKind::AlephBftNetworkMessageBatch,
        FederationRestMessageKind::FrostSigningCommitment,
        FederationRestMessageKind::FrostSigningPackage,
        FederationRestMessageKind::FrostSigningAbort,
        FederationRestMessageKind::FrostAggregateResult,
        FederationRestMessageKind::ApplicationSecretPrepare,
        FederationRestMessageKind::ApplicationEvidenceAttestation,
    ] {
        assert!(!kind.has_durable_replay_state(), "unexpected durable kind");
    }
    for kind in [
        FederationRestMessageKind::DkgCommitment,
        FederationRestMessageKind::DkgReveal,
        FederationRestMessageKind::DkgSecretShare,
        FederationRestMessageKind::DkgTranscriptSignature,
        FederationRestMessageKind::DkgActivation,
    ] {
        assert!(
            kind.has_durable_replay_state(),
            "DKG mutation must be durable"
        );
    }
}

#[test]
fn frost_commitment_transport_binds_federation_signer_application_attempt_and_derivation() {
    let registration =
        cdk_frost::bip32::application_registration().expect("application registration");
    let derivation = cdk_frost::SigningDerivation::application_key();
    let scope = cdk_frost::SigningAuthorizationScope::new(
        federation_id().to_bytes(),
        cdk_frost::RootKeyEpoch::new(1).expect("root epoch"),
        registration,
        derivation.binding(),
        [31; 32],
        [32; 32],
    )
    .expect("authorization scope");
    let context = cdk_frost::SigningSessionContext::new(
        scope,
        7,
        [
            cdk_frost::MemberId::new(1).expect("first signer"),
            cdk_frost::MemberId::new(2).expect("second signer"),
        ],
    )
    .expect("signing context");
    let authorization = cdk_frost::AuthorizationRequest::new(
        registration.id(),
        registration.key_epoch(),
        registration.derivation_version(),
        context.session_id(),
        b"typed authorization".to_vec(),
    )
    .expect("authorization request");
    let request = FederationFrostCommitmentRequest::new(&context, &derivation, &authorization);
    request
        .decode(federation_id(), roster_member_id(1))
        .expect("valid request");
    assert!(request
        .decode(FederationId::from_bytes([99; 32]), roster_member_id(1))
        .is_err());
    assert!(request
        .decode(federation_id(), roster_member_id(3))
        .is_err());

    let wrong_context = cdk_frost::SigningSessionContext::new(
        cdk_frost::SigningAuthorizationScope::new(
            federation_id().to_bytes(),
            cdk_frost::RootKeyEpoch::new(1).expect("root epoch"),
            registration,
            derivation.binding(),
            [31; 32],
            [32; 32],
        )
        .expect("authorization scope"),
        8,
        [
            cdk_frost::MemberId::new(1).expect("first signer"),
            cdk_frost::MemberId::new(2).expect("second signer"),
        ],
    )
    .expect("wrong attempt context");
    let mut cross_attempt = request;
    cross_attempt.context = wrong_context.encode();
    assert!(cross_attempt
        .decode(federation_id(), roster_member_id(1))
        .is_err());
}

#[test]
fn aleph_bft_network_message_batch_request_enforces_count_and_byte_limits() {
    let empty = FederationAlephBftNetworkMessageBatchRequest::new(7, Vec::new());
    assert!(matches!(
        empty.decoded_messages(),
        Err(FederationError::AlephBft(
            FederationAlephBftError::InvalidNetworkMessage { .. }
        ))
    ));

    let too_many = FederationAlephBftNetworkMessageBatchRequest::new(
        7,
        vec![vec![1u8]; FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_MESSAGES + 1],
    );
    assert!(matches!(
        too_many.decoded_messages(),
        Err(FederationError::AlephBft(
            FederationAlephBftError::InvalidNetworkMessage { .. }
        ))
    ));

    let oversized_batch = FederationAlephBftNetworkMessageBatchRequest::new(
        7,
        vec![
            vec![0u8; FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_BYTES / 2 + 1],
            vec![0u8; FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_BYTES / 2 + 1],
        ],
    );
    assert!(matches!(
        oversized_batch.ensure_admissible_size(),
        Err(FederationError::TooLarge { max, .. })
            if max == FEDERATION_MAX_ALEPH_BFT_NETWORK_BATCH_BYTES
    ));

    let valid =
        FederationAlephBftNetworkMessageBatchRequest::new(7, vec![vec![1, 2], vec![3, 4, 5]]);
    assert_eq!(
        valid.decoded_messages().expect("decoded"),
        vec![vec![1, 2], vec![3, 4, 5]]
    );
    assert_eq!(valid.ensure_admissible_size().expect("size"), 5);

    let response = FederationAlephBftNetworkMessageBatchResponse::new(federation_id(), 7, 2);
    response
        .validate(federation_id(), 7, 2)
        .expect("matching batch response");
    assert!(matches!(
        response.validate(federation_id(), 7, 1),
        Err(FederationError::AlephBft(
            FederationAlephBftError::InvalidNetworkMessage { .. }
        ))
    ));
}
