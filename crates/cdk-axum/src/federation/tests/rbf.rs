use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use cdk::federation::{
    federation_wallet_signing_attempt_at, FederationAddressAllocation, FederationAddressKeychain,
    FederationAllocatedAddressRef, FederationChainObservationState,
    FederationChainSourceDescriptor, FederationChainSourceScope, FederationDepositConfirmation,
    FederationDepositObservation, FederationFrostApplicationConfig,
    FederationFrostRootPublicConfig, FederationFrostWalletConfig,
    FederationOnchainConfirmationPolicy, FederationOnchainPaymentBatch,
    FederationOnchainPaymentIntent, FederationOnchainPaymentIntentRecord,
    FederationSignedTransaction, FederationTransactionChangeOutput, FederationTransactionInput,
    FederationTransactionProposal, FederationTransactionProposalId,
    FederationTransactionRecipientOutput, FederationTransactionScope, FederationTransactionState,
    FederationWalletLivenessSchedule,
};
use cdk_common::bitcoin::hashes::Hash;
use cdk_common::bitcoin::{
    absolute, blockdata::constants::genesis_block, transaction, Amount as BitcoinAmount, Block,
    FeeRate, Network as BitcoinNetwork, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut,
    Txid, Witness,
};
use cdk_common::database::mint::FederationIndexRange;
use cdk_federation::test_support::cdk_bitcoin_wallet::{
    ChainSource, EsploraConfig, FederatedBdkWallet, FederatedWalletConfig, FederatedWalletKeychain,
    FederatedWalletScope,
};
use cdk_federation::test_support::cdk_frost::{
    MemoryNonceStore, ParticipantKeyManager, SecretEncryptionKey,
};

use super::super::frost_signing::{
    FederationFrostSigningCoordinator, FederationFrostSigningRuntime,
};
use super::*;

#[derive(Default)]
struct BitcoinBackend {
    fee_rate: AtomicUsize,
    reject: AtomicBool,
    transactions: Mutex<Vec<Transaction>>,
    mempool: Mutex<BTreeSet<Txid>>,
    blocks: Mutex<serde_json::Value>,
}

async fn bitcoin_backend() -> (
    Arc<BitcoinBackend>,
    ChainSource,
    tokio::task::JoinHandle<()>,
) {
    let backend = Arc::new(BitcoinBackend::default());
    backend.fee_rate.store(2, Ordering::SeqCst);
    let genesis = genesis_block(BitcoinNetwork::Regtest);
    let blocks = serde_json::json!([{
        "id": genesis.block_hash(), "height": 0, "version": 1,
        "timestamp": genesis.header.time, "tx_count": 1,
        "size": 285, "weight": 1140, "merkle_root": genesis.header.merkle_root,
        "previousblockhash": null, "mediantime": genesis.header.time,
        "nonce": genesis.header.nonce, "bits": genesis.header.bits.to_consensus(),
        "difficulty": 1.0
    }]);
    *backend.blocks.lock().expect("blocks") = blocks;
    let router = Router::new()
        .route(
            "/blocks",
            get(|State(backend): State<Arc<BitcoinBackend>>| async move {
                axum::Json(backend.blocks.lock().expect("blocks").clone())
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
        .route(
            "/fee-estimates",
            get(|State(backend): State<Arc<BitcoinBackend>>| async move {
                let rate = backend.fee_rate.load(Ordering::SeqCst);
                if rate == 0 {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                axum::Json(serde_json::json!({"1": rate, "6": rate, "144": rate})).into_response()
            }),
        )
        .route(
            "/tx",
            post(
                |State(backend): State<Arc<BitcoinBackend>>, body: String| async move {
                    let transaction: Transaction =
                        cdk_common::bitcoin::consensus::encode::deserialize_hex(&body)
                            .expect("broadcast transaction bytes");
                    let txid = transaction.compute_txid();
                    backend
                        .transactions
                        .lock()
                        .expect("broadcasts")
                        .push(transaction);
                    if backend.reject.load(Ordering::SeqCst) {
                        return (StatusCode::BAD_REQUEST, "insufficient fee".to_string());
                    }
                    match backend.mempool.lock().expect("mempool").insert(txid) {
                        true => (StatusCode::OK, txid.to_string()),
                        false => (
                            StatusCode::BAD_REQUEST,
                            "transaction already in mempool".to_string(),
                        ),
                    }
                },
            ),
        )
        .with_state(backend.clone());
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
    (backend, source, server)
}

struct RbfFederation {
    states: Vec<MintState>,
    wallets: Vec<FederatedBdkWallet>,
    transport: RouterFederationTransportRegistry,
    backend: Arc<BitcoinBackend>,
    server: tokio::task::JoinHandle<()>,
    _directories: Vec<tempfile::TempDir>,
}

impl Drop for RbfFederation {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl RbfFederation {
    async fn new() -> (Self, FederationTransactionProposal) {
        Self::new_with_policy(1, 1).await
    }

    async fn new_with_policy(
        minimum_confirmations: u32,
        required_observers: u16,
    ) -> (Self, FederationTransactionProposal) {
        let (mut config, first, second, third) = transport_config_three();
        if required_observers > 1 {
            config.payment_observation_policy =
                FederationPaymentObservationPolicy::member_quorum(required_observers);
        }
        let roots = super::frost_signing::frost_roots(config.federation_id.to_bytes(), 3, 2);
        let public = roots[0].public();
        let root = FederationFrostRootPublicConfig {
            version: 2,
            federation_id: config.federation_id,
            setup_authorization: config.setup_authorization,
            ceremony_id: FederationDkgCeremonyId::from_bytes([42; 32]),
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
            FederationOnchainConfirmationPolicy::new(minimum_confirmations).expect("confirmations"),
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
        let scope = FederationTransactionScope {
            root_key_epoch: 1,
            application_id: application.application_id,
            application_key_epoch: 1,
            network: BitcoinNetwork::Regtest,
            policy_version: 1,
        };
        let (backend, source, server) = bitcoin_backend().await;
        let transport = RouterFederationTransportRegistry::default();
        let mut states = Vec::new();
        let mut wallets = Vec::new();
        let mut directories = Vec::new();
        for (private, root) in [first, second, third].into_iter().zip(roots) {
            let mut state =
                federation_route_state_for_private(config.clone(), private.clone()).await;
            let mut manager = ParticipantKeyManager::with_nonce_store(
                root,
                SecretEncryptionKey::new([private.member_id.get() as u8; 32]).expect("key"),
                MemoryNonceStore::default(),
            )
            .expect("FROST manager");
            manager
                .register_application(
                    cdk::federation::FederationCdkOnchainFrostAuthorizationAdapter::new(
                        &application,
                    )
                    .expect("authorization adapter"),
                )
                .expect("register application");
            let signing = FederationFrostSigningRuntime::for_test(
                BTreeMap::from([(1, Arc::new(tokio::sync::Mutex::new(manager)))]),
                [],
            );
            state.federation.set_frost_signing_for_test(Some(signing));
            let directory = tempfile::tempdir().expect("member wallet directory");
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
                source.clone(),
                directory.path(),
            )
            .expect("BDK wallet");
            wallet.sync_once().await.expect("initial BDK sync");
            wallet
                .reconcile_revealed_counters(1, 2)
                .await
                .expect("reveal allocations");
            state
                .federation
                .components
                .wallet
                .onchain_wallets
                .push(wallet.clone());
            transport.insert(
                config
                    .member(private.member_id)
                    .expect("member")
                    .federation_api_url
                    .clone(),
                Router::new()
                    .nest("/api/federation/v1", create_federation_router())
                    .with_state(state.clone()),
            );
            wallets.push(wallet);
            states.push(state);
            directories.push(directory);
        }

        let mut chain = FederationChainObservationState::new();
        let mut selected = Vec::new();
        for (keychain, index) in [
            (FederationAddressKeychain::External, 0),
            (FederationAddressKeychain::Internal, 1),
        ] {
            let output = TxOut {
                value: BitcoinAmount::from_sat(50_000),
                script_pubkey: config
                    .frost_wallet
                    .as_ref()
                    .expect("wallet")
                    .derive_cdk_onchain_script(
                        &config,
                        application.application_id,
                        1,
                        keychain,
                        index,
                    )
                    .expect("script"),
            };
            selected.push((keychain, index, output));
        }
        let funding = Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([99; 32]), 0),
                script_sig: ScriptBuf::new(),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: Witness::new(),
            }],
            output: selected
                .iter()
                .map(|(_, _, output)| output.clone())
                .collect(),
        };
        let mut inputs = Vec::new();
        for (vout, (keychain, index, output)) in selected.into_iter().enumerate() {
            let allocation = FederationAddressAllocation {
                quote: format!("rbf-deposit-{vout}"),
                keychain,
                derivation_index: index,
                operation_id: FederationOperationId::from_bytes([vout as u8 + 10; 32]),
                operation_index: vout as u64 + 1,
            };
            let allocation_ref = FederationAllocatedAddressRef {
                application_id: application.application_id,
                application_key_epoch: 1,
                quote: allocation.quote.clone(),
                keychain,
                derivation_index: index,
            };
            let outpoint = OutPoint::new(funding.compute_txid(), vout as u32);
            for observer in [member_id(1), member_id(2)] {
                chain
                    .apply_deposit(
                        &FederationDepositObservation {
                            allocation: allocation_ref.clone(),
                            outpoint,
                            txout: output.clone(),
                            confirmation: Some(FederationDepositConfirmation {
                                block_hash: genesis_block(BitcoinNetwork::Regtest).block_hash(),
                                block_height: 0,
                                confirmation_depth: minimum_confirmations,
                            }),
                            observation_epoch: 0,
                            observer,
                            source: FederationChainSourceDescriptor::new(
                                FederationChainSourceScope::Independent,
                                format!("rbf-source-{observer}"),
                            )
                            .expect("source"),
                        },
                        &allocation,
                        &output.script_pubkey,
                        2,
                        1,
                        FederationOperationId::from_bytes(
                            [observer.get() as u8 + vout as u8 + 20; 32],
                        ),
                        10 + vout as u64,
                    )
                    .expect("confirmed deposit");
            }
            assert_eq!(
                chain.utxo(outpoint).expect("deposit").state,
                cdk::federation::FederationWalletUtxoState::Spendable
            );
            inputs.push(FederationTransactionInput {
                outpoint,
                previous_output: output,
                allocation: allocation_ref,
            });
        }
        for wallet in &wallets {
            wallet
                .engine()
                .apply_accepted_transaction(funding.clone(), 1)
                .await
                .expect("apply funding");
        }
        let recipient = ScriptBuf::from_bytes([vec![0, 32], vec![7; 32]].concat());
        let intent = FederationOnchainPaymentIntent::new(
            "rbf-payment".to_string(),
            FederationOperationId::from_bytes([55; 32]),
            recipient.clone(),
            10_000,
            10_000,
            0,
            1,
            1,
            scope,
        )
        .expect("payment intent");
        let batch = FederationOnchainPaymentBatch::new(vec![intent.clone()], 1).expect("batch");
        let change_script = wallets[0]
            .peek_federated_script(FederatedWalletKeychain::Internal, 0)
            .await;
        let psbt = wallets[0]
            .engine()
            .build_federated_psbt(
                &[(recipient.clone(), 10_000)],
                FeeRate::from_sat_per_vb(2).expect("fee rate"),
                change_script.clone(),
                &inputs
                    .iter()
                    .map(|input| input.outpoint)
                    .collect::<Vec<_>>(),
            )
            .await
            .expect("build original through BDK");
        let fee = psbt.fee().expect("fee").to_sat();
        let recipient_index = psbt
            .unsigned_tx
            .output
            .iter()
            .position(|output| output.script_pubkey == recipient)
            .expect("recipient");
        let change_index = psbt
            .unsigned_tx
            .output
            .iter()
            .position(|output| output.script_pubkey == change_script)
            .expect("change");
        let proposal = FederationTransactionProposal::new(
            &batch,
            member_id(1),
            psbt.unsigned_tx.clone(),
            psbt.unsigned_tx
                .input
                .iter()
                .map(|input| {
                    inputs
                        .iter()
                        .find(|selected| selected.outpoint == input.previous_output)
                        .expect("selected input")
                        .clone()
                })
                .collect(),
            vec![FederationTransactionRecipientOutput {
                intent_id: intent.intent_id().expect("intent id"),
                output_index: recipient_index as u32,
                output: psbt.unsigned_tx.output[recipient_index].clone(),
                fee_contribution_sat: fee,
            }],
            Some(FederationTransactionChangeOutput {
                derivation_index: 0,
                output_index: change_index as u32,
                output: psbt.unsigned_tx.output[change_index].clone(),
            }),
            fee,
            None,
        )
        .expect("proposal");
        let mut transactions = FederationTransactionState::new();
        transactions
            .add_pending_intent(
                FederationOnchainPaymentIntentRecord::pending(intent).expect("intent record"),
            )
            .expect("pending intent");
        for state in &states {
            let mut tx = state
                .mint
                .localstore()
                .begin_transaction()
                .await
                .expect("seed transaction");
            cdk_common::federation::write_federation_state(&mut tx, transactions.clone())
                .await
                .expect("seed intents");
            cdk_common::federation::write_federation_state(&mut tx, chain.clone())
                .await
                .expect("seed deposits");
            tx.commit().await.expect("commit fixture");
        }
        let change_allocation = states[0]
            .mint
            .federation_config()
            .expect("runtime")
            .address_allocation_operation(
                cdk::federation::federation_onchain_change_allocation_key(batch.batch_id),
                application.application_id,
                1,
                FederationAddressKeychain::Internal,
            )
            .expect("change allocation");
        for state in &states {
            state
                .submit_federation_envelope(change_allocation.clone())
                .await
                .expect("submit change allocation")
                .ensure_accepted()
                .expect("allocate change");
        }
        (
            Self {
                states,
                wallets,
                transport,
                backend,
                server,
                _directories: directories,
            },
            proposal,
        )
    }

    async fn replicate(&self, source: usize) {
        let entries = self.states[source]
            .mint
            .localstore()
            .get_federation_journal_entries(FederationIndexRange::ALL)
            .await
            .expect("journal");
        for (index, state) in self.states.iter().enumerate() {
            if index == source {
                continue;
            }
            let retained = state
                .mint
                .localstore()
                .get_federation_journal_entries(FederationIndexRange::ALL)
                .await
                .expect("replica journal");
            assert!(retained.len() <= entries.len());
            for (local, source) in retained.iter().zip(&entries) {
                assert_eq!(local.operation_id, source.operation_id);
            }
            for entry in entries.iter().skip(retained.len()) {
                state
                    .submit_federation_envelope(entry.envelope.clone())
                    .await
                    .expect("replay operation")
                    .ensure_accepted()
                    .expect("accepted replay");
            }
        }
    }

    async fn sign(&self, proposal: &FederationTransactionProposal) -> FederationSignedTransaction {
        let base_runtime = self.states[0].mint.federation_config().expect("runtime");
        let base_config = base_runtime.public_config();
        let attempt = federation_wallet_signing_attempt_at(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_millis(),
        );
        let plan = FederationWalletLivenessSchedule::new(
            proposal.proposal_id().expect("proposal id").to_bytes(),
            base_config.members.keys().copied(),
            2,
        )
        .expect("schedule")
        .signing_plan(attempt)
        .expect("signing plan");
        let coord_idx = usize::from(plan.coordinator.get()) - 1;
        let state = &self.states[coord_idx];
        let runtime = state.mint.federation_config().expect("runtime");
        let config = runtime.public_config();
        let application = config
            .frost_wallet
            .as_ref()
            .expect("wallet")
            .cdk_onchain_application
            .as_ref()
            .expect("application");
        let public = application
            .derived_public_package(config, &config.frost_wallet.as_ref().expect("wallet").root)
            .expect("public package");
        let client = FederationRestPeerClient::new(
            self.transport.clone(),
            config,
            runtime.private_config().clone(),
        )
        .expect("client");
        let signed = FederationFrostSigningCoordinator::new(&client, public)
            .with_local_signer(
                runtime.member_id(),
                state.mint.as_ref(),
                state.federation.frost_signing().expect("signing runtime"),
            )
            .sign_accepted_transaction(
                state,
                &self.wallets[coord_idx],
                proposal.proposal_id().expect("proposal id"),
                attempt,
                plan.signer_set
                    .iter()
                    .map(|member| {
                        cdk_federation::test_support::cdk_frost::MemberId::new(member.get())
                            .expect("signer")
                    })
                    .collect(),
            )
            .await
            .expect("threshold sign and finalize through BDK");
        self.replicate(coord_idx).await;
        signed
    }

    async fn broadcast(
        &self,
        member: usize,
        proposal_id: FederationTransactionProposalId,
    ) -> usize {
        let state = &self.states[member];
        let advanced = state
            .federation
            .transaction_broadcaster
            .run_proposal_now(state, proposal_id)
            .await
            .expect("broadcast round");
        self.replicate(member).await;
        advanced
    }

    async fn propose_replacement(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_millis();
        for (index, state) in self.states.iter().enumerate() {
            let runtime = state.mint.federation_config().expect("runtime");
            let client = FederationRestPeerClient::new(
                self.transport.clone(),
                runtime.public_config(),
                runtime.private_config().clone(),
            )
            .expect("client");
            state
                .federation
                .wallet_liveness
                .run_round(state, &client, now)
                .await
                .expect("liveness round");
            self.replicate(index).await;
            // Only run the proposer phase; signing is driven explicitly below.
            let transactions = self.states[0]
                .mint
                .federation_transaction_state()
                .await
                .expect("transactions");
            if transactions.accepted_transactions().len() > 1 {
                break;
            }
        }
    }
}

#[tokio::test]
async fn rbf_replacement_finalizes_broadcasts_and_confirms_through_bdk() {
    assert_rbf_lifecycle(false).await;
}

#[tokio::test]
async fn rbf_original_can_confirm_after_replacement_broadcast_through_bdk() {
    assert_rbf_lifecycle(true).await;
}

async fn assert_rbf_lifecycle(original_wins: bool) {
    let (federation, original) = RbfFederation::new().await;
    let original_id = original.proposal_id().expect("original id");
    let runtime = federation.states[0]
        .mint
        .federation_config()
        .expect("runtime");
    federation.states[0]
        .submit_federation_envelope(
            runtime
                .transaction_proposal_operation(original.clone())
                .expect("proposal operation"),
        )
        .await
        .expect("submit original")
        .ensure_accepted()
        .expect("accept original");
    federation.replicate(0).await;
    let signed_original = federation.sign(&original).await;
    assert_eq!(
        federation.broadcast(0, original_id).await,
        2,
        "first broadcast wake persists authorization and broadcasts immediately"
    );
    for _ in 0..4 {
        assert_eq!(federation.broadcast(0, original_id).await, 1);
    }
    let transactions = federation.states[0]
        .mint
        .federation_transaction_state()
        .await
        .expect("broadcast state");
    let broadcast = transactions
        .accepted_transaction(original_id)
        .expect("original")
        .broadcast
        .as_ref()
        .expect("broadcast record");
    assert_eq!(
        broadcast
            .first_success
            .as_ref()
            .expect("first success")
            .observation
            .result,
        cdk::federation::FederationTransactionBroadcastResult::Accepted
    );
    assert_eq!(broadcast.observations.len(), 1);
    assert_eq!(broadcast.observations[0].observation.attempt, 5);
    assert_eq!(
        broadcast.observations[0].observation.result,
        cdk::federation::FederationTransactionBroadcastResult::AlreadyKnown
    );
    federation.propose_replacement().await;
    assert_eq!(
        federation.states[0]
            .mint
            .federation_transaction_state()
            .await
            .expect("transactions")
            .accepted_transactions()
            .len(),
        1,
        "healthy rebroadcast attempts must not trigger RBF"
    );
    federation.backend.fee_rate.store(0, Ordering::SeqCst);
    federation.propose_replacement().await;
    assert_eq!(
        federation.states[0]
            .mint
            .federation_transaction_state()
            .await
            .expect("transactions")
            .accepted_transactions()
            .len(),
        1,
        "an unavailable estimator must not trigger RBF with a fallback"
    );
    federation.backend.fee_rate.store(8, Ordering::SeqCst);
    federation.propose_replacement().await;
    let transactions = federation.states[0]
        .mint
        .federation_transaction_state()
        .await
        .expect("transactions");
    let replacement = transactions
        .accepted_transactions()
        .values()
        .find(|accepted| accepted.proposal.replacement_of == Some(original_id))
        .expect("fee increase proposes RBF")
        .proposal
        .clone();
    let replacement_id = replacement.proposal_id().expect("replacement id");
    assert_eq!(replacement.selected_inputs, original.selected_inputs);
    assert_eq!(
        replacement.recipient_outputs[0].output,
        original.recipient_outputs[0].output
    );
    for input in &original.selected_inputs {
        assert_eq!(transactions.reservation(input.outpoint), Some(original_id));
        for wallet in &federation.wallets {
            assert!(wallet
                .engine()
                .list_unspent()
                .await
                .iter()
                .all(|utxo| utxo.outpoint != input.outpoint));
        }
    }
    assert_eq!(
        federation.broadcast(0, original_id).await,
        1,
        "rebroadcast original while replacement is unsigned"
    );
    let signed_replacement = federation.sign(&replacement).await;
    assert_eq!(signed_replacement.input_signatures.len(), 2);
    assert_ne!(
        signed_original.input_signatures[0].session_id,
        signed_replacement.input_signatures[0].session_id
    );
    let replacement_intent = runtime.transaction_broadcast_intent_operation(
        cdk::federation::FederationTransactionBroadcastIntent {
            proposal_id: signed_replacement.proposal_id,
            txid: signed_replacement.txid,
            settlement_policy: runtime
                .onchain_transaction_settlement_policy(replacement.scope)
                .expect("replacement settlement policy"),
        },
    );
    federation.states[0]
        .submit_federation_envelope(replacement_intent)
        .await
        .expect("submit replacement broadcast intent")
        .ensure_accepted()
        .expect("accept replacement broadcast intent");
    federation.replicate(0).await;
    assert_eq!(
        federation.broadcast(0, original_id).await,
        1,
        "authorization alone must not stop the original"
    );
    federation.backend.reject.store(true, Ordering::SeqCst);
    federation.broadcast(0, replacement_id).await;
    federation.backend.reject.store(false, Ordering::SeqCst);
    let transactions = federation.states[0]
        .mint
        .federation_transaction_state()
        .await
        .expect("rejected replacement state");
    let broadcast = transactions
        .accepted_transaction(replacement_id)
        .expect("replacement")
        .broadcast
        .as_ref()
        .expect("broadcast record");
    assert!(broadcast.first_success.is_none());
    assert_eq!(
        broadcast
            .observations
            .last()
            .expect("rejection")
            .observation
            .result,
        cdk::federation::FederationTransactionBroadcastResult::Rejected
    );
    assert_eq!(
        federation.broadcast(0, original_id).await,
        1,
        "failed replacement broadcast must retain original"
    );
    assert_eq!(federation.broadcast(0, replacement_id).await, 1);
    let before = federation
        .backend
        .transactions
        .lock()
        .expect("broadcasts")
        .len();
    assert_eq!(
        federation.broadcast(0, original_id).await,
        0,
        "successful replacement stops original rebroadcast"
    );
    assert_eq!(
        federation
            .backend
            .transactions
            .lock()
            .expect("broadcasts")
            .len(),
        before
    );

    let (winner_id, winner, loser_id) = match original_wins {
        true => (original_id, &signed_original, replacement_id),
        false => (replacement_id, &signed_replacement, original_id),
    };
    let genesis = genesis_block(BitcoinNetwork::Regtest);
    let mut block = Block {
        header: genesis.header,
        txdata: vec![winner.transaction().expect("winner bytes")],
    };
    block.header.prev_blockhash = genesis.block_hash();
    block.header.time += 1;
    block.header.merkle_root = block.compute_merkle_root().expect("merkle root");
    for wallet in &federation.wallets {
        let mut storage = wallet.engine().wallet_with_db.lock().await;
        storage
            .wallet
            .apply_block(&block, 1)
            .expect("confirm winner in BDK");
        storage.persist().expect("persist confirmation");
    }
    federation.broadcast(0, winner_id).await;
    federation.broadcast(1, winner_id).await;
    for state in &federation.states {
        let transactions = state
            .mint
            .federation_transaction_state()
            .await
            .expect("settled state");
        assert_eq!(
            transactions
                .accepted_transaction(winner_id)
                .expect("winner")
                .state,
            cdk::federation::FederationAcceptedTransactionState::Confirmed
        );
        assert_eq!(
            transactions
                .accepted_transaction(loser_id)
                .expect("loser")
                .state,
            cdk::federation::FederationAcceptedTransactionState::Abandoned
        );
        assert_eq!(
            transactions
                .completed_payment_for_quote("rbf-payment")
                .expect("receipt")
                .expect("completed payment")
                .txid,
            winner.txid
        );
        assert_eq!(
            transactions.lineage_head(original.batch_id),
            Some(winner_id)
        );
    }
    assert_eq!(
        federation.broadcast(0, loser_id).await,
        0,
        "terminal loser must remain inactive"
    );
}

#[tokio::test]
async fn broadcaster_confirms_transaction_when_minimum_confirmations_is_two() {
    let (federation, original) = RbfFederation::new_with_policy(2, 2).await;
    let original_id = original.proposal_id().expect("original id");
    let runtime = federation.states[0]
        .mint
        .federation_config()
        .expect("runtime");
    federation.states[0]
        .submit_federation_envelope(
            runtime
                .transaction_proposal_operation(original.clone())
                .expect("proposal operation"),
        )
        .await
        .expect("submit original")
        .ensure_accepted()
        .expect("accept original");
    federation.replicate(0).await;
    let signed = federation.sign(&original).await;
    federation.broadcast(0, original_id).await;

    let genesis = genesis_block(BitcoinNetwork::Regtest);
    let mut block1 = Block {
        header: genesis.header,
        txdata: vec![signed.transaction().expect("signed tx bytes")],
    };
    block1.header.prev_blockhash = genesis.block_hash();
    block1.header.time += 1;
    block1.header.merkle_root = block1.compute_merkle_root().expect("block1 merkle root");
    for wallet in &federation.wallets {
        let mut storage = wallet.engine().wallet_with_db.lock().await;
        storage
            .wallet
            .apply_block(&block1, 1)
            .expect("apply block 1");
        storage.persist().expect("persist block 1");
    }

    // At depth 1 (< minimum_confirmations == 2), broadcaster must not confirm or poison state.
    federation.broadcast(0, original_id).await;
    federation.broadcast(1, original_id).await;
    assert_ne!(
        federation.states[0]
            .mint
            .federation_transaction_state()
            .await
            .expect("tx state at depth 1")
            .accepted_transaction(original_id)
            .expect("accepted tx")
            .state,
        cdk::federation::FederationAcceptedTransactionState::Confirmed
    );

    // Mine block 2 on top of block 1 so confirmation depth reaches 2.
    let mut block2 = Block {
        header: block1.header,
        txdata: Vec::new(),
    };
    block2.header.prev_blockhash = block1.block_hash();
    block2.header.time += 1;
    block2.header.merkle_root = block2
        .compute_merkle_root()
        .unwrap_or(block1.header.merkle_root);
    for wallet in &federation.wallets {
        let mut storage = wallet.engine().wallet_with_db.lock().await;
        storage
            .wallet
            .apply_block(&block2, 2)
            .expect("apply block 2");
        storage.persist().expect("persist block 2");
    }

    federation.broadcast(0, original_id).await;
    federation.broadcast(1, original_id).await;

    for state in &federation.states {
        let transactions = state
            .mint
            .federation_transaction_state()
            .await
            .expect("tx state at depth 2");
        assert_eq!(
            transactions
                .accepted_transaction(original_id)
                .expect("accepted tx")
                .state,
            cdk::federation::FederationAcceptedTransactionState::Confirmed,
            "transaction must reach Confirmed once depth reaches minimum_confirmations=2"
        );
    }
}

#[tokio::test]
async fn broadcaster_resubmits_confirmation_after_one_block_reorg_changes_block_hash() {
    let (federation, original) = RbfFederation::new_with_policy(1, 2).await;
    let original_id = original.proposal_id().expect("original id");
    let runtime = federation.states[0]
        .mint
        .federation_config()
        .expect("runtime");
    federation.states[0]
        .submit_federation_envelope(
            runtime
                .transaction_proposal_operation(original.clone())
                .expect("proposal operation"),
        )
        .await
        .expect("submit original")
        .ensure_accepted()
        .expect("accept original");
    federation.replicate(0).await;
    let signed = federation.sign(&original).await;
    federation.broadcast(0, original_id).await;

    let genesis = genesis_block(BitcoinNetwork::Regtest);
    let tx_bytes = signed.transaction().expect("signed tx bytes");

    // Member 0 initially observes tx in orphan block 1A (height 1) and submits Confirmed(1A).
    let mut orphan_block = Block {
        header: genesis.header,
        txdata: vec![tx_bytes.clone()],
    };
    orphan_block.header.prev_blockhash = genesis.block_hash();
    orphan_block.header.time += 1;
    orphan_block.header.merkle_root = orphan_block.compute_merkle_root().expect("orphan merkle");
    {
        let mut storage = federation.wallets[0].engine().wallet_with_db.lock().await;
        storage
            .wallet
            .apply_block(&orphan_block, 1)
            .expect("apply orphan block 1A");
        storage.persist().expect("persist orphan block 1A");
    }
    assert_eq!(federation.broadcast(0, original_id).await, 1);
    assert_ne!(
        federation.states[0]
            .mint
            .federation_transaction_state()
            .await
            .expect("tx state after single orphan observation")
            .accepted_transaction(original_id)
            .expect("accepted tx")
            .state,
        cdk::federation::FederationAcceptedTransactionState::Confirmed,
        "single orphan observation must not settle without quorum"
    );

    // Reorg: canonical chain has block 1B (different time/hash) + block 2B on top.
    let mut canonical_block1 = Block {
        header: genesis.header,
        txdata: vec![tx_bytes],
    };
    canonical_block1.header.prev_blockhash = genesis.block_hash();
    canonical_block1.header.time += 2;
    canonical_block1.header.merkle_root = canonical_block1
        .compute_merkle_root()
        .expect("canonical1 merkle");
    assert_ne!(canonical_block1.block_hash(), orphan_block.block_hash());

    let mut canonical_block2 = Block {
        header: canonical_block1.header,
        txdata: Vec::new(),
    };
    canonical_block2.header.prev_blockhash = canonical_block1.block_hash();
    canonical_block2.header.time += 1;
    for wallet in &federation.wallets {
        let mut storage = wallet.engine().wallet_with_db.lock().await;
        storage
            .wallet
            .apply_block(&canonical_block1, 1)
            .expect("apply canonical block 1B");
        storage
            .wallet
            .apply_block(&canonical_block2, 2)
            .expect("apply canonical block 2B");
        storage.persist().expect("persist canonical chain");
    }

    // Both member 0 (re-submitting for canonical block 1B) and member 1 confirm cleanly!
    assert_eq!(
        federation.broadcast(0, original_id).await,
        1,
        "member 0 must re-submit Confirmed for canonical block 1B after reorg"
    );
    assert_eq!(federation.broadcast(1, original_id).await, 1);

    for state in &federation.states {
        let transactions = state
            .mint
            .federation_transaction_state()
            .await
            .expect("tx state after reorg");
        let accepted = transactions
            .accepted_transaction(original_id)
            .expect("accepted tx");
        assert_eq!(
            accepted.state,
            cdk::federation::FederationAcceptedTransactionState::Confirmed,
            "transaction must reach Confirmed on canonical block 1B after 1-block reorg"
        );
        assert_eq!(
            accepted
                .broadcast
                .as_ref()
                .and_then(|b| b.settlement.as_ref())
                .map(|s| s.block_hash),
            Some(canonical_block1.block_hash()),
            "settlement must bind to canonical block 1B, not orphan block 1A"
        );
    }
}

#[tokio::test]
async fn transaction_broadcaster_persists_intent_and_broadcasts_immediately_in_one_wake() {
    let (federation, original) = RbfFederation::new().await;
    let original_id = original.proposal_id().expect("original id");
    let runtime = federation.states[0]
        .mint
        .federation_config()
        .expect("runtime");
    federation.states[0]
        .submit_federation_envelope(
            runtime
                .transaction_proposal_operation(original.clone())
                .expect("proposal operation"),
        )
        .await
        .expect("submit original")
        .ensure_accepted()
        .expect("accept original");
    federation.replicate(0).await;
    let signed_original = federation.sign(&original).await;

    let advanced = federation.broadcast(0, original_id).await;
    assert_eq!(
        advanced, 2,
        "a single broadcast wake must authorize and immediately broadcast signed bytes"
    );

    let broadcast_txs = federation
        .backend
        .transactions
        .lock()
        .expect("broadcasts")
        .clone();
    assert_eq!(broadcast_txs.len(), 1);
    assert_eq!(
        broadcast_txs[0],
        signed_original.transaction().expect("signed tx")
    );

    let transactions = federation.states[0]
        .mint
        .federation_transaction_state()
        .await
        .expect("transaction state");
    let accepted = transactions
        .accepted_transaction(original_id)
        .expect("accepted original");
    assert_eq!(
        accepted.state,
        cdk::federation::FederationAcceptedTransactionState::Broadcast
    );
    let broadcast = accepted.broadcast.as_ref().expect("broadcast record");
    assert_eq!(
        broadcast
            .first_success
            .as_ref()
            .expect("first success")
            .observation
            .result,
        cdk::federation::FederationTransactionBroadcastResult::Accepted
    );

    let entries = federation.states[0]
        .mint
        .localstore()
        .get_federation_journal_entries(FederationIndexRange::ALL)
        .await
        .expect("journal entries");
    let intent_entry = entries
        .iter()
        .find(|entry| {
            matches!(
                &entry.envelope.operation,
                FederationOperation::TransactionBroadcastIntent(intent)
                    if intent.proposal_id == original_id
            )
        })
        .expect("broadcast intent journal entry");
    let observation_entry = entries
        .iter()
        .find(|entry| {
            matches!(
                &entry.envelope.operation,
                FederationOperation::TransactionBroadcastObservation(observation)
                    if observation.proposal_id == original_id
            )
        })
        .expect("broadcast observation journal entry");
    assert!(
        intent_entry.index < observation_entry.index,
        "TransactionBroadcastIntent must finalize before TransactionBroadcastObservation"
    );
}

#[tokio::test]
async fn onchain_melt_collapses_change_allocation_and_proposal_into_single_unit_and_coalesces_melts(
) {
    let (federation, original) = RbfFederation::new().await;
    let scope = original.scope;
    let recipient_a = ScriptBuf::from_bytes([vec![0, 32], vec![21; 32]].concat());
    let recipient_b = ScriptBuf::from_bytes([vec![0, 32], vec![22; 32]].concat());
    let intent_a = FederationOnchainPaymentIntent::new(
        "coalesced-melt-a".to_string(),
        FederationOperationId::from_bytes([61; 32]),
        recipient_a,
        10_000,
        10_000,
        0,
        1,
        1,
        scope,
    )
    .expect("intent a");
    let intent_b = FederationOnchainPaymentIntent::new(
        "coalesced-melt-b".to_string(),
        FederationOperationId::from_bytes([62; 32]),
        recipient_b,
        12_000,
        10_000,
        0,
        1,
        2,
        scope,
    )
    .expect("intent b");
    let expected_batch =
        FederationOnchainPaymentBatch::new(vec![intent_a.clone(), intent_b.clone()], 2)
            .expect("expected coalesced batch");
    let mut seeded = FederationTransactionState::new();
    seeded
        .add_pending_intent(
            FederationOnchainPaymentIntentRecord::pending(intent_a).expect("record a"),
        )
        .expect("add intent a");
    seeded
        .add_pending_intent(
            FederationOnchainPaymentIntentRecord::pending(intent_b).expect("record b"),
        )
        .expect("add intent b");
    for state in &federation.states {
        let mut tx = state
            .mint
            .localstore()
            .begin_transaction()
            .await
            .expect("seed transaction");
        cdk_common::federation::write_federation_state(&mut tx, seeded.clone())
            .await
            .expect("write coalesced intents");
        tx.commit().await.expect("commit seeded intents");
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis();
    let mut proposer_index = None;
    for (index, state) in federation.states.iter().enumerate() {
        let runtime = state.mint.federation_config().expect("runtime");
        let client = FederationRestPeerClient::new(
            federation.transport.clone(),
            runtime.public_config(),
            runtime.private_config().clone(),
        )
        .expect("client");
        let advanced = state
            .federation
            .wallet_liveness
            .run_round(state, &client, now)
            .await
            .expect("wallet liveness round");
        if advanced > 0 {
            proposer_index = Some(index);
            break;
        }
    }
    let proposer_index = proposer_index.expect("scheduled proposer must propose coalesced batch");
    federation.replicate(proposer_index).await;

    let transactions = federation.states[proposer_index]
        .mint
        .federation_transaction_state()
        .await
        .expect("transaction state");
    assert_eq!(transactions.accepted_transactions().len(), 1);
    let accepted = transactions
        .accepted_transactions()
        .values()
        .next()
        .expect("accepted proposal");
    assert_eq!(accepted.proposal.batch_id, expected_batch.batch_id);
    assert_eq!(
        accepted.proposal.recipient_outputs.len(),
        2,
        "both pending on-chain melts must coalesce into one multi-output transaction"
    );
    let change_output = accepted
        .proposal
        .change_output
        .as_ref()
        .expect("change output");
    // Fixture pre-allocated index 0 for "rbf-change", so deterministic next change index is 1.
    assert_eq!(change_output.derivation_index, 1);

    let expected_change_key = format!("wallet-change-{}", expected_batch.batch_id);
    let entries = federation.states[proposer_index]
        .mint
        .localstore()
        .get_federation_journal_entries(FederationIndexRange::ALL)
        .await
        .expect("journal entries");
    let allocation_entry = entries
        .iter()
        .find(|entry| {
            matches!(
                &entry.envelope.operation,
                FederationOperation::AddressAllocation(op)
                    if op.quote == expected_change_key
                        && op.keychain == FederationAddressKeychain::Internal
            )
        })
        .expect("change address allocation entry");
    let proposal_id = accepted.proposal.proposal_id().expect("proposal id");
    let proposal_entry = entries
        .iter()
        .find(|entry| {
            matches!(
                &entry.envelope.operation,
                FederationOperation::TransactionProposal(proposal)
                    if proposal.proposal_id().ok() == Some(proposal_id)
            )
        })
        .expect("transaction proposal entry");
    assert_eq!(
        allocation_entry.status(),
        FederationOperationStatus::Applied
    );
    assert_eq!(proposal_entry.status(), FederationOperationStatus::Applied);
    let alloc_evidence = allocation_entry
        .consensus_evidence
        .expect("allocation consensus evidence");
    let proposal_evidence = proposal_entry
        .consensus_evidence
        .expect("proposal consensus evidence");
    assert_eq!(
        alloc_evidence.unit_finalization_index, proposal_evidence.unit_finalization_index,
        "change allocation and transaction proposal must finalize in the same consensus unit"
    );
    assert_eq!(alloc_evidence.unit_index, proposal_evidence.unit_index);
    assert_eq!(
        proposal_evidence.item_index,
        alloc_evidence.item_index + 1,
        "transaction proposal must immediately follow its change allocation in the ordered group"
    );
}

#[tokio::test]
async fn onchain_mint_quote_collapses_address_allocation_and_quote_into_single_unit_and_handles_race(
) {
    let (mut config, first, _, _) = transport_config_three();
    let roots = super::frost_signing::frost_roots(config.federation_id.to_bytes(), 3, 2);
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

    let (_backend, source, server) = bitcoin_backend().await;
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
            federation: crate::federation::FederationNodeRuntime {
                transport: crate::default_federation_transport(),
                membership: crate::federation::FederationMembership::configured(
                    crate::federation::FederationMemberContext::new(
                        mint,
                        Arc::new(tokio::sync::Mutex::new(consensus)),
                        Arc::new(tokio::sync::Mutex::new(
                            cdk::federation::FederationRestSequenceTracker::new(),
                        )),
                        crate::FederationPeerSyncConfig::default(),
                    ),
                ),
                tasks: crate::federation::services::FederationTaskGroup::default(),
                payment_observer: crate::federation::FederationPaymentObserver::default(),
                transaction_broadcaster:
                    crate::federation::FederationTransactionBroadcaster::default(),
                wallet_liveness: crate::federation::FederationWalletLivenessWorker::default(),
                onchain_sync_interval: None,
                components: crate::federation::runtime_components::FederationRuntimeComponents::new(
                    Some(Arc::new(tokio::sync::Mutex::new(
                        crate::FederationSyncState::default(),
                    ))),
                    None,
                    None,
                    vec![wallet.clone()],
                    None,
                    #[cfg(feature = "federation-bark")]
                    None,
                ),
                aleph_bft_network_inbound: Arc::new(tokio::sync::RwLock::new(None)),
                aleph_bft_live_session: Arc::new(tokio::sync::RwLock::new(None)),
                aleph_bft_halt_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                finality: cdk_federation::FederationFinalityMode::Local,
            },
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
        crate::custom_handlers::prepare_federated_onchain_mint_quote_group(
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
        .submit_federation_envelope(interloper)
        .await
        .expect("submit interloper")
        .ensure_accepted()
        .expect("accept interloper");

    let fallback_quote = crate::custom_handlers::submit_federation_onchain_mint_quote_operation(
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

#[tokio::test]
async fn rbf_replacement_attributes_fee_contributions_by_intent_id_when_outputs_are_shuffled() {
    let (federation, base_proposal) = RbfFederation::new().await;
    let scope = base_proposal.scope;
    let runtime = federation.states[0]
        .mint
        .federation_config()
        .expect("runtime");

    // Two intents with asymmetric fee caps: intent_a (batch[0]) has a large
    // cap (2_500 sat) while intent_b (batch[1]) has a tight cap (600 sat).
    let script_a = ScriptBuf::from_bytes([vec![0, 32], vec![11; 32]].concat());
    let script_b = ScriptBuf::from_bytes([vec![0, 32], vec![22; 32]].concat());
    let intent_a = FederationOnchainPaymentIntent::new(
        "rbf-shuffled-a".to_string(),
        FederationOperationId::from_bytes([61; 32]),
        script_a.clone(),
        10_000,
        2_500,
        0,
        1,
        1,
        scope,
    )
    .expect("intent a");
    let intent_b = FederationOnchainPaymentIntent::new(
        "rbf-shuffled-b".to_string(),
        FederationOperationId::from_bytes([62; 32]),
        script_b.clone(),
        10_000,
        600,
        1,
        1,
        1,
        scope,
    )
    .expect("intent b");
    let batch = FederationOnchainPaymentBatch::new(vec![intent_a.clone(), intent_b.clone()], 2)
        .expect("batch");
    let intent_a_id = intent_a.intent_id().expect("intent a id");
    let intent_b_id = intent_b.intent_id().expect("intent b id");
    assert_eq!(batch.intent_ids, vec![intent_a_id, intent_b_id]);

    // Allocate the deterministic change address for this 2-intent batch (index 1,
    // since RbfFederation::new allocated index 0 for its single-intent batch).
    let change_allocation = runtime
        .address_allocation_operation(
            cdk::federation::federation_onchain_change_allocation_key(batch.batch_id),
            scope.application_id,
            1,
            FederationAddressKeychain::Internal,
        )
        .expect("change allocation");
    for state in &federation.states {
        state
            .submit_federation_envelope(change_allocation.clone())
            .await
            .expect("submit change allocation")
            .ensure_accepted()
            .expect("allocate change");
    }
    let change_script = federation.wallets[0]
        .peek_federated_script(FederatedWalletKeychain::Internal, 1)
        .await;

    // Seed pending intents (replacing the single fixture intent) on every member.
    let mut transactions = FederationTransactionState::new();
    transactions
        .add_pending_intent(
            FederationOnchainPaymentIntentRecord::pending(intent_a).expect("intent a record"),
        )
        .expect("add intent a");
    transactions
        .add_pending_intent(
            FederationOnchainPaymentIntentRecord::pending(intent_b).expect("intent b record"),
        )
        .expect("add intent b");
    for state in &federation.states {
        let mut tx = state
            .mint
            .localstore()
            .begin_transaction()
            .await
            .expect("begin tx");
        cdk_common::federation::write_federation_state(&mut tx, transactions.clone())
            .await
            .expect("write two-intent state");
        tx.commit().await.expect("commit two-intent state");
    }

    // Build an unsigned transaction whose outputs are reversed relative to
    // batch.intents: output[0] = intent_b, output[1] = intent_a, output[2] = change.
    let total_input: u64 = base_proposal
        .selected_inputs
        .iter()
        .map(|input| input.previous_output.value.to_sat())
        .sum();
    let initial_fee_sat = 500;
    let change_sat = total_input - 10_000 - 10_000 - initial_fee_sat;
    let unsigned_tx = Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: base_proposal.unsigned_transaction.input.clone(),
        output: vec![
            TxOut {
                value: BitcoinAmount::from_sat(10_000),
                script_pubkey: script_b,
            },
            TxOut {
                value: BitcoinAmount::from_sat(10_000),
                script_pubkey: script_a,
            },
            TxOut {
                value: BitcoinAmount::from_sat(change_sat),
                script_pubkey: change_script,
            },
        ],
    };
    let original = FederationTransactionProposal::new(
        &batch,
        member_id(1),
        unsigned_tx.clone(),
        base_proposal.selected_inputs.clone(),
        vec![
            FederationTransactionRecipientOutput {
                intent_id: intent_b_id,
                output_index: 0,
                output: unsigned_tx.output[0].clone(),
                fee_contribution_sat: 0,
            },
            FederationTransactionRecipientOutput {
                intent_id: intent_a_id,
                output_index: 1,
                output: unsigned_tx.output[1].clone(),
                fee_contribution_sat: initial_fee_sat,
            },
        ],
        Some(FederationTransactionChangeOutput {
            derivation_index: 1,
            output_index: 2,
            output: unsigned_tx.output[2].clone(),
        }),
        initial_fee_sat,
        None,
    )
    .expect("shuffled two-intent proposal");
    // Proposal normalizes recipient_outputs by output_index, putting intent_b first.
    assert_eq!(original.recipient_outputs[0].intent_id, intent_b_id);
    assert_eq!(original.recipient_outputs[1].intent_id, intent_a_id);

    let original_id = original.proposal_id().expect("original id");
    federation.states[0]
        .submit_federation_envelope(
            runtime
                .transaction_proposal_operation(original.clone())
                .expect("proposal operation"),
        )
        .await
        .expect("submit original")
        .ensure_accepted()
        .expect("accept original");
    federation.replicate(0).await;
    federation.sign(&original).await;
    assert_eq!(federation.broadcast(0, original_id).await, 2);

    // Raise the fee rate so replacement fee (~1_800 sat) exceeds intent_b's
    // 600 sat cap while fitting comfortably inside intent_a's 2_500 sat cap.
    federation.backend.fee_rate.store(8, Ordering::SeqCst);
    federation.propose_replacement().await;

    let tx_state = federation.states[0]
        .mint
        .federation_transaction_state()
        .await
        .expect("tx state");
    let replacement = tx_state
        .accepted_transactions()
        .values()
        .find(|accepted| accepted.proposal.replacement_of == Some(original_id))
        .expect("RBF replacement must succeed when recipient_outputs are shuffled")
        .proposal
        .clone();
    let b_out = replacement
        .recipient_outputs
        .iter()
        .find(|out| out.intent_id == intent_b_id)
        .expect("intent b output");
    let a_out = replacement
        .recipient_outputs
        .iter()
        .find(|out| out.intent_id == intent_a_id)
        .expect("intent a output");
    assert_eq!(
        a_out.fee_contribution_sat, replacement.fee_sat,
        "intent_a (first in batch, cap 2500) must absorb the replacement fee"
    );
    assert_eq!(
        b_out.fee_contribution_sat, 0,
        "intent_b (cap 600) must not be charged intent_a's contribution"
    );
}

#[tokio::test]
async fn live_onchain_observer_recovers_reorged_and_byzantine_block_anchors() {
    let (federation, _original) = RbfFederation::new_with_policy(1, 2).await;
    let runtime = federation.states[0]
        .mint
        .federation_config()
        .expect("runtime");
    let application = runtime
        .public_config()
        .frost_wallet
        .as_ref()
        .expect("wallet")
        .cdk_onchain_application
        .as_ref()
        .expect("cdk onchain")
        .clone();
    let scope = cdk::federation::FederationAddressAllocationScope {
        application_id: application.application_id,
        application_key_epoch: application.application_key_epoch,
    };

    // Allocate two external addresses through consensus across all 3 members:
    // quote_reorg (index 0) and quote_byzantine (index 1).
    let quote_reorg = "r2-3-01-reorg-deposit".to_string();
    let quote_byzantine = "r2-3-01-byzantine-deposit".to_string();
    for quote in [&quote_reorg, &quote_byzantine] {
        let alloc_op = runtime
            .address_allocation_operation(
                quote.clone(),
                application.application_id,
                application.application_key_epoch,
                FederationAddressKeychain::External,
            )
            .expect("address allocation op");
        federation.states[0]
            .submit_federation_envelope(alloc_op)
            .await
            .expect("submit allocation")
            .ensure_accepted()
            .expect("accept allocation");
    }
    federation.replicate(0).await;

    let allocations = federation.states[0]
        .mint
        .federation_address_allocation_state()
        .await
        .expect("allocations");
    let wallet_allocs = allocations.wallet(scope).expect("wallet allocations");
    let reorg_alloc = wallet_allocs
        .allocations
        .get(&quote_reorg)
        .expect("reorg alloc")
        .clone();
    let byz_alloc = wallet_allocs
        .allocations
        .get(&quote_byzantine)
        .expect("byz alloc")
        .clone();

    let reorg_script = runtime
        .public_config()
        .frost_wallet
        .as_ref()
        .expect("wallet")
        .derive_cdk_onchain_script(
            runtime.public_config(),
            application.application_id,
            application.application_key_epoch,
            FederationAddressKeychain::External,
            reorg_alloc.derivation_index,
        )
        .expect("reorg script");
    let byz_script = runtime
        .public_config()
        .frost_wallet
        .as_ref()
        .expect("wallet")
        .derive_cdk_onchain_script(
            runtime.public_config(),
            application.application_id,
            application.application_key_epoch,
            FederationAddressKeychain::External,
            byz_alloc.derivation_index,
        )
        .expect("byz script");

    let deposit_tx = Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::new(Txid::from_byte_array([77; 32]), 0),
            script_sig: ScriptBuf::new(),
            sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            witness: Witness::new(),
        }],
        output: vec![
            TxOut {
                value: BitcoinAmount::from_sat(30_000),
                script_pubkey: reorg_script.clone(),
            },
            TxOut {
                value: BitcoinAmount::from_sat(40_000),
                script_pubkey: byz_script.clone(),
            },
        ],
    };
    let reorg_outpoint = OutPoint::new(deposit_tx.compute_txid(), 0);
    let byz_outpoint = OutPoint::new(deposit_tx.compute_txid(), 1);

    let genesis = genesis_block(BitcoinNetwork::Regtest);
    let mut orphan_block_a = Block {
        header: genesis.header,
        txdata: vec![deposit_tx.clone()],
    };
    orphan_block_a.header.prev_blockhash = genesis.block_hash();
    orphan_block_a.header.time += 10;
    orphan_block_a.header.merkle_root = orphan_block_a.compute_merkle_root().expect("merkle A");

    let mut canonical_block_b = Block {
        header: genesis.header,
        txdata: vec![deposit_tx.clone()],
    };
    canonical_block_b.header.prev_blockhash = genesis.block_hash();
    canonical_block_b.header.time += 20;
    canonical_block_b.header.merkle_root =
        canonical_block_b.compute_merkle_root().expect("merkle B");
    assert_ne!(orphan_block_a.block_hash(), canonical_block_b.block_hash());

    let fake_block_hash = cdk_common::bitcoin::BlockHash::from_byte_array([0xAA; 32]);
    assert_ne!(fake_block_hash, canonical_block_b.block_hash());

    // Seed canonical chain observation state on all members:
    // (a) reorg_outpoint is Reorged (pre-liability) with utxo.block = Some((orphan_block_a, 1))
    // (b) byz_outpoint is Confirmed (pre-liability) with single Byzantine vote in fake_block_hash
    let mut chain = federation.states[0]
        .mint
        .federation_chain_observation_state()
        .await
        .expect("chain state");
    let reorg_alloc_ref = FederationAllocatedAddressRef {
        application_id: application.application_id,
        application_key_epoch: application.application_key_epoch,
        quote: reorg_alloc.quote.clone(),
        keychain: FederationAddressKeychain::External,
        derivation_index: reorg_alloc.derivation_index,
    };
    for (idx, observer) in [member_id(1), member_id(2)].into_iter().enumerate() {
        chain
            .apply_deposit(
                &FederationDepositObservation {
                    allocation: reorg_alloc_ref.clone(),
                    outpoint: reorg_outpoint,
                    txout: deposit_tx.output[0].clone(),
                    confirmation: Some(FederationDepositConfirmation {
                        block_hash: orphan_block_a.block_hash(),
                        block_height: 1,
                        confirmation_depth: 1,
                    }),
                    observation_epoch: 0,
                    observer,
                    source: FederationChainSourceDescriptor::new(
                        FederationChainSourceScope::Independent,
                        format!("reorg-src-{observer}"),
                    )
                    .expect("source"),
                },
                &reorg_alloc,
                &reorg_script,
                2,
                1,
                FederationOperationId::from_bytes([100 + idx as u8; 32]),
                200 + idx as u64,
            )
            .expect("seed reorg deposit");
    }
    for (idx, observer) in [member_id(1), member_id(2)].into_iter().enumerate() {
        chain
            .apply_reorg(
                &cdk::federation::FederationDepositReorgObservation {
                    outpoint: reorg_outpoint,
                    disconnected_block_hash: orphan_block_a.block_hash(),
                    disconnected_block_height: 1,
                    observation_epoch: 0,
                    observer,
                    source: FederationChainSourceDescriptor::new(
                        FederationChainSourceScope::Independent,
                        format!("reorg-src-{observer}"),
                    )
                    .expect("source"),
                },
                FederationOperationId::from_bytes([110 + idx as u8; 32]),
                210 + idx as u64,
            )
            .expect("seed reorg");
    }
    assert_eq!(
        chain.utxo(reorg_outpoint).expect("reorg utxo").state,
        cdk::federation::FederationWalletUtxoState::Reorged
    );

    let byz_alloc_ref = FederationAllocatedAddressRef {
        application_id: application.application_id,
        application_key_epoch: application.application_key_epoch,
        quote: byz_alloc.quote.clone(),
        keychain: FederationAddressKeychain::External,
        derivation_index: byz_alloc.derivation_index,
    };
    chain
        .apply_deposit(
            &FederationDepositObservation {
                allocation: byz_alloc_ref,
                outpoint: byz_outpoint,
                txout: deposit_tx.output[1].clone(),
                confirmation: Some(FederationDepositConfirmation {
                    block_hash: fake_block_hash,
                    block_height: 1,
                    confirmation_depth: 1,
                }),
                observation_epoch: 0,
                observer: member_id(3),
                source: FederationChainSourceDescriptor::new(
                    FederationChainSourceScope::Independent,
                    "byz-src-3".to_string(),
                )
                .expect("source"),
            },
            &byz_alloc,
            &byz_script,
            2,
            1,
            FederationOperationId::from_bytes([120; 32]),
            220,
        )
        .expect("seed byzantine deposit");
    assert_eq!(
        chain.utxo(byz_outpoint).expect("byz utxo").block,
        Some((fake_block_hash, 1))
    );

    for state in &federation.states {
        let mut tx = state
            .mint
            .localstore()
            .begin_transaction()
            .await
            .expect("seed chain tx");
        cdk_common::federation::write_federation_state(&mut tx, chain.clone())
            .await
            .expect("write chain");
        tx.commit().await.expect("commit chain");
    }

    // Update mock Esplora tip to height 1 (canonical_block_b) and sync + apply block to honest wallets.
    *federation.backend.blocks.lock().expect("blocks") = serde_json::json!([
        {
            "id": canonical_block_b.block_hash(), "height": 1, "version": 1,
            "timestamp": canonical_block_b.header.time, "tx_count": 1,
            "size": 285, "weight": 1140, "merkle_root": canonical_block_b.header.merkle_root,
            "previousblockhash": genesis.block_hash(), "mediantime": canonical_block_b.header.time,
            "nonce": canonical_block_b.header.nonce, "bits": canonical_block_b.header.bits.to_consensus(),
            "difficulty": 1.0
        },
        {
            "id": genesis.block_hash(), "height": 0, "version": 1,
            "timestamp": genesis.header.time, "tx_count": 1,
            "size": 285, "weight": 1140, "merkle_root": genesis.header.merkle_root,
            "previousblockhash": null, "mediantime": genesis.header.time,
            "nonce": genesis.header.nonce, "bits": genesis.header.bits.to_consensus(),
            "difficulty": 1.0
        }
    ]);
    for wallet in &federation.wallets[..2] {
        wallet.sync_once().await.expect("sync to height 1");
        let mut storage = wallet.engine().wallet_with_db.lock().await;
        storage
            .wallet
            .apply_block(&canonical_block_b, 1)
            .expect("apply canonical block B");
        storage.persist().expect("persist canonical block B");
    }

    let observer = cdk_federation::FederationPaymentObserver::default();
    let submitted_1 = observer
        .observe_onchain_wallets(&federation.states[0])
        .await
        .expect("member 1 observe");
    assert!(
        submitted_1 >= 2,
        "member 1 must submit observations for both reorged and byzantine-anchored deposits, got {submitted_1}"
    );
    federation.replicate(0).await;

    let submitted_2 = observer
        .observe_onchain_wallets(&federation.states[1])
        .await
        .expect("member 2 observe");
    assert!(
        submitted_2 >= 2,
        "member 2 must submit observations for both reorged and byzantine-anchored deposits, got {submitted_2}"
    );
    federation.replicate(1).await;

    let final_chain = federation.states[0]
        .mint
        .federation_chain_observation_state()
        .await
        .expect("final chain state");
    let final_reorg = final_chain.utxo(reorg_outpoint).expect("final reorg utxo");
    assert_eq!(
        final_reorg.state,
        cdk::federation::FederationWalletUtxoState::Spendable,
        "reorged UTXO must recover to Spendable when re-mined in BlockB"
    );
    assert_eq!(
        final_reorg.block,
        Some((canonical_block_b.block_hash(), 1)),
        "recovered UTXO must adopt BlockB"
    );
    assert_eq!(final_reorg.observation_epoch, 1);

    let final_byz = final_chain.utxo(byz_outpoint).expect("final byz utxo");
    assert_eq!(
        final_byz.state,
        cdk::federation::FederationWalletUtxoState::Spendable,
        "honest quorum must override Byzantine first-liar block anchor"
    );
    assert_eq!(
        final_byz.block,
        Some((canonical_block_b.block_hash(), 1)),
        "honest quorum must adopt canonical BlockB over fake_block_hash"
    );
}
