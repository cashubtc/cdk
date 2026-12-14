use std::collections::{BTreeMap, HashMap, HashSet};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use cdk_common::common::FeeReserve;
use cdk_common::database::mint::{
    CompletedOperationsDatabase, FederationApplicationDatabase, FederationSignatureShareKey,
    SagaDatabase,
};
use cdk_common::database::{
    MintDatabase, MintFederationJournalDatabase, MintProofsDatabase, MintQuotesDatabase,
    MintSignaturesDatabase,
};
use cdk_common::error::Error;
use cdk_common::federation::{
    generate_trusted_dealer_configs, FederatedKeyset, FederationApplicationState, FederationError,
    FederationJournalConsensusEvidence, FederationJournalDigest, FederationJournalEntry,
    FederationKeysetRotationOperation, FederationMeltOperation, FederationMeltQuoteMetadata,
    FederationMeltQuoteOperation, FederationMeltQuotePaymentObservation, FederationMintOperation,
    FederationMintQuoteOperation, FederationMintQuotePaymentObservation, FederationMintRequest,
    FederationOperation, FederationOperationEnvelope, FederationOperationId,
    FederationOperationStatus, FederationPaymentObservation, FederationPaymentObservationContext,
    FederationPaymentObservationPolicy, FederationSwapOperation, InMemoryFederationJournal,
    MemberId, ThresholdParams, TrustedDealerKeysetSpec, TrustedDealerMember,
};
use cdk_common::mint::{MeltSagaState, SagaStateEnum};
use cdk_common::mint_url::MintUrl;
use cdk_common::nuts::nut00::KnownMethod;
use cdk_common::nuts::nut01::{
    verify_blind_signature_share, BlsG1PublicKey, BlsPublicKeyShare, BlsSecretKey,
};
use cdk_common::nuts::nut05::MeltQuoteCustomRequest;
use cdk_common::payment::{
    self, Bolt11Settings, CreateIncomingPaymentResponse, DynMintPayment, Event,
    IncomingPaymentOptions, MakePaymentResponse, MintPayment, OutgoingPaymentOptions,
    PaymentIdentifier, PaymentQuoteResponse, SettingsResponse, WaitPaymentResponse,
};
use cdk_common::quote_id::QuoteId;
use cdk_common::secret::Secret;
use cdk_common::{
    Amount, BatchMintRequest, BlindSignature, BlindedMessage, Conditions, CurrencyUnit, Id,
    MeltQuoteBolt11Request, MeltQuoteBolt11Response, MeltQuoteCreateResponse,
    MeltQuoteCustomResponse, MeltQuoteRequest, MeltQuoteState, MeltRequest, MintQuoteBolt11Request,
    MintQuoteBolt11Response, MintQuoteRequest, MintQuoteResponse, MintQuoteState, MintRequest,
    PaymentMethod, Proof, ProofsMethods, PublicKey, RestoreRequest, SecretKey, SigFlag,
    SpendingConditions, State, SwapRequest,
};
use cdk_sqlite::mint::{memory, MintSqliteDatabase};
use tokio::sync::{Mutex, Semaphore};

mod address_allocation;
mod admission;
mod chain_observation;
mod keyset;
mod melt;
mod mint;
mod onchain_state_perf;
mod parity;
mod payment_observation;
mod quote;
mod replay_window;
mod runtime;
mod swap;
mod transaction_policy;
mod transaction_signing;

use crate::mint::{Mint, MintBuilder, MintInput, MintMeltLimits};

#[cfg(feature = "federation-bark")]
use super::bark::{
    federation_bark_matching_result_observers, federation_bark_result_payment_records,
    FederationBarkPaymentObservationTemplate, FederationBarkResultObservationKey,
};
use super::FederationRuntimeConfig;

fn runtime_configs_with_signature_threshold(
    signature_threshold: u16,
) -> Vec<FederationRuntimeConfig> {
    runtime_configs_for_members(2, signature_threshold)
}

fn runtime_configs_for_members(
    member_count: u16,
    signature_threshold: u16,
) -> Vec<FederationRuntimeConfig> {
    let (public_config, private_configs) =
        cdk_common::federation::test_support::TestFederationBuilder::new(member_count)
            .with_threshold(
                ThresholdParams::with_bft_consensus(member_count, signature_threshold)
                    .expect("params"),
            )
            .with_api_url_suffix("")
            .with_coefficient_seed(2)
            .build();
    private_configs
        .into_iter()
        .map(|private_config| {
            FederationRuntimeConfig::new(public_config.clone(), private_config)
                .expect("runtime config")
        })
        .collect()
}

fn runtime_configs() -> Vec<FederationRuntimeConfig> {
    runtime_configs_with_signature_threshold(1)
}

fn runtime_config() -> FederationRuntimeConfig {
    runtime_configs().remove(0)
}

#[test]
fn external_action_lease_replay_uses_the_accepted_decision_index() {
    let config = runtime_config();
    let author = MemberId::new(1).expect("author");
    let accepted_actor =
        Mint::federation_external_action_lease_actor_at_index(&config, author, 40, 41)
            .expect("accepted lease actor");
    let later_actor =
        Mint::federation_external_action_lease_actor_at_index(&config, author, 40, 49)
            .expect("later lease actor");

    assert_eq!(accepted_actor, author);
    assert_eq!(later_actor, MemberId::new(2).expect("rotated actor"));
    assert_eq!(
        Mint::federation_external_action_lease_actor_at_index(&config, author, 40, 41)
            .expect("replayed accepted actor"),
        accepted_actor
    );
}

fn runtime_config_with_inactive_rotation_keyset() -> FederationRuntimeConfig {
    let members = (1..=2)
        .map(|id| {
            TrustedDealerMember::new(
                cdk_common::federation::MemberId::new(id).expect("member id"),
                MintUrl::from_str(&format!("https://mint{id}.example.com"))
                    .expect("public mint url"),
                MintUrl::from_str(&format!("https://fed{id}.example.com"))
                    .expect("federation api url"),
                SecretKey::from_slice(&[id as u8; 32]).expect("identity secret"),
            )
        })
        .collect();
    let old_keyset = TrustedDealerKeysetSpec::new(
        CurrencyUnit::Sat,
        true,
        0,
        None,
        BTreeMap::from([(
            Amount::from(1),
            vec![BlsSecretKey::from_reduced_bytes(&[2; 32])],
        )]),
    );
    let next_keyset = TrustedDealerKeysetSpec::new(
        CurrencyUnit::Sat,
        false,
        0,
        None,
        BTreeMap::from([(
            Amount::from(1),
            vec![BlsSecretKey::from_reduced_bytes(&[7; 32])],
        )]),
    );
    let bundle = generate_trusted_dealer_configs(
        ThresholdParams::with_bft_consensus(2, 1).expect("params"),
        members,
        vec![old_keyset, next_keyset],
    )
    .expect("trusted dealer bundle");
    let private_config = bundle
        .private_configs
        .get(&cdk_common::federation::MemberId::new(1).expect("member id"))
        .expect("private config")
        .clone();

    FederationRuntimeConfig::new(bundle.public_config.clone(), private_config)
        .expect("runtime config")
}

fn runtime_config_with_payment_policy(
    policy: FederationPaymentObservationPolicy,
) -> FederationRuntimeConfig {
    let members = (1..=3)
        .map(|id| {
            TrustedDealerMember::new(
                MemberId::new(id).expect("member id"),
                MintUrl::from_str(&format!("https://mint{id}.example.com"))
                    .expect("public mint url"),
                MintUrl::from_str(&format!("https://fed{id}.example.com"))
                    .expect("federation api url"),
                SecretKey::from_slice(&[id as u8; 32]).expect("identity secret"),
            )
        })
        .collect::<Vec<_>>();
    let keyset = TrustedDealerKeysetSpec::new(
        CurrencyUnit::Sat,
        true,
        0,
        None,
        BTreeMap::from([(
            Amount::from(1),
            vec![
                BlsSecretKey::from_reduced_bytes(&[2; 32]),
                BlsSecretKey::from_reduced_bytes(&[3; 32]),
            ],
        )]),
    );
    let mut bundle = generate_trusted_dealer_configs(
        ThresholdParams::new(3, 2, 2).expect("params"),
        members,
        vec![keyset],
    )
    .expect("trusted dealer bundle");
    bundle.public_config.payment_observation_policy = policy;
    let private_config = bundle
        .private_configs
        .get(&MemberId::new(1).expect("member id"))
        .expect("private config")
        .clone();

    FederationRuntimeConfig::new(bundle.public_config, private_config).expect("runtime config")
}

async fn federated_test_mint(
    runtime_config: FederationRuntimeConfig,
) -> (Mint, Arc<MintSqliteDatabase>) {
    let fake_wallet = cdk_fake_wallet::FakeWallet::new(
        FeeReserve {
            min_fee_reserve: Amount::from(1),
            percent_fee_reserve: 1.0,
        },
        HashMap::new(),
        HashSet::new(),
        0,
        CurrencyUnit::Sat,
    );
    federated_test_mint_with_payment_processor(runtime_config, Arc::new(fake_wallet)).await
}

async fn restart_federated_test_mint(
    runtime_config: FederationRuntimeConfig,
    localstore: Arc<MintSqliteDatabase>,
) -> Mint {
    let fake_wallet = cdk_fake_wallet::FakeWallet::new(
        FeeReserve {
            min_fee_reserve: Amount::from(1),
            percent_fee_reserve: 1.0,
        },
        HashMap::new(),
        HashSet::new(),
        0,
        CurrencyUnit::Sat,
    );
    let mut builder = MintBuilder::new(localstore.clone()).with_federation_config(runtime_config);
    #[cfg(feature = "federation-bark")]
    builder.set_federation_bark_store(localstore.clone());
    builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Bolt11),
            MintMeltLimits::new(1, 10_000),
            Arc::new(fake_wallet),
        )
        .await
        .expect("payment processor");
    builder
        .build_with_seed(localstore, &[9; 64])
        .await
        .expect("restarted mint")
}

async fn federated_test_mint_with_payment_processor(
    runtime_config: FederationRuntimeConfig,
    payment_processor: DynMintPayment,
) -> (Mint, Arc<MintSqliteDatabase>) {
    let localstore = Arc::new(memory::empty().await.expect("mint db"));
    let mut builder = MintBuilder::new(localstore.clone()).with_federation_config(runtime_config);
    #[cfg(feature = "federation-bark")]
    builder.set_federation_bark_store(localstore.clone());
    builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Bolt11),
            MintMeltLimits::new(1, 10_000),
            payment_processor,
        )
        .await
        .expect("payment processor");
    let mint = builder
        .build_with_seed(localstore.clone(), &[9; 64])
        .await
        .expect("mint");

    (mint, localstore)
}

#[derive(Debug, Clone)]
struct ExpectedMeltReserve {
    quote: QuoteId,
    input_ys: Vec<PublicKey>,
}

#[derive(Debug)]
enum MockIncomingMode {
    Unsupported,
    Fixed(Vec<WaitPaymentResponse>),
    Scripted(std::sync::Mutex<HashMap<String, WaitPaymentResponse>>),
}

#[derive(Debug)]
enum MockOutgoingMode {
    Fixed {
        state: MeltQuoteState,
        total_spent: u64,
    },
    ScriptedPaid {
        routing_fee: u64,
        proof: &'static str,
        outgoing: std::sync::Mutex<HashMap<String, MakePaymentResponse>>,
    },
}

#[derive(Debug)]
struct MockReserveCheck {
    localstore: Arc<MintSqliteDatabase>,
    expected: Arc<Mutex<Option<ExpectedMeltReserve>>>,
}

/// Configurable Bolt11 `MintPayment` double shared across federation tests.
#[derive(Debug)]
struct MockMintPayment {
    fee_reserve: u64,
    quote_calls: Option<Arc<AtomicUsize>>,
    make_payment_calls: Option<Arc<AtomicUsize>>,
    first_payment_gate: Option<(Arc<Semaphore>, Arc<Semaphore>)>,
    reserve_check: Option<MockReserveCheck>,
    incoming: MockIncomingMode,
    outgoing: MockOutgoingMode,
}

impl Default for MockMintPayment {
    fn default() -> Self {
        Self {
            fee_reserve: 1,
            quote_calls: None,
            make_payment_calls: None,
            first_payment_gate: None,
            reserve_check: None,
            incoming: MockIncomingMode::Unsupported,
            outgoing: MockOutgoingMode::Fixed {
                state: MeltQuoteState::Pending,
                total_spent: 0,
            },
        }
    }
}

impl MockMintPayment {
    fn with_quote_calls(mut self, quote_calls: Arc<AtomicUsize>) -> Self {
        self.quote_calls = Some(quote_calls);
        self
    }

    fn with_make_payment_calls(mut self, make_payment_calls: Arc<AtomicUsize>) -> Self {
        self.make_payment_calls = Some(make_payment_calls);
        self
    }

    fn with_first_payment_gate(mut self, started: Arc<Semaphore>, release: Arc<Semaphore>) -> Self {
        self.first_payment_gate = Some((started, release));
        self
    }

    fn with_reserve_check(
        mut self,
        localstore: Arc<MintSqliteDatabase>,
        expected: Arc<Mutex<Option<ExpectedMeltReserve>>>,
        state: MeltQuoteState,
        total_spent: u64,
    ) -> Self {
        self.reserve_check = Some(MockReserveCheck {
            localstore,
            expected,
        });
        self.outgoing = MockOutgoingMode::Fixed { state, total_spent };
        self
    }

    fn with_fixed_incoming(payments: Vec<WaitPaymentResponse>) -> Self {
        Self {
            incoming: MockIncomingMode::Fixed(payments),
            ..Self::default()
        }
    }

    fn scripted_parity(fee_reserve: u64, routing_fee: u64, proof: &'static str) -> Self {
        Self {
            fee_reserve,
            incoming: MockIncomingMode::Scripted(std::sync::Mutex::new(HashMap::new())),
            outgoing: MockOutgoingMode::ScriptedPaid {
                routing_fee,
                proof,
                outgoing: std::sync::Mutex::new(HashMap::new()),
            },
            ..Self::default()
        }
    }

    fn mark_paid(&self, lookup_id: &PaymentIdentifier, amount: u64) {
        let MockIncomingMode::Scripted(incoming) = &self.incoming else {
            panic!("mark_paid requires scripted incoming mode");
        };
        incoming.lock().expect("incoming payments lock").insert(
            lookup_id.to_string(),
            WaitPaymentResponse {
                payment_identifier: lookup_id.clone(),
                payment_amount: Amount::new(amount, CurrencyUnit::Sat),
                payment_id: format!("parity-payment-{lookup_id}"),
            },
        );
    }

    fn bolt11_amount(
        options: &cdk_common::payment::Bolt11OutgoingPaymentOptions,
        unit: &CurrencyUnit,
    ) -> Result<Amount<CurrencyUnit>, payment::Error> {
        let amount_msat = options.bolt11.amount_milli_satoshis().ok_or_else(|| {
            payment::Error::Custom(
                "test backend requires amount-bearing Bolt11 invoices".to_string(),
            )
        })?;
        Ok(Amount::new(amount_msat, CurrencyUnit::Msat).convert_to(unit)?)
    }

    async fn assert_reserve_persisted_before_payment(&self) -> Result<(), payment::Error> {
        let Some(MockReserveCheck {
            localstore,
            expected: expected_slot,
        }) = &self.reserve_check
        else {
            return Ok(());
        };
        let expected = expected_slot.lock().await.clone().ok_or_else(|| {
            payment::Error::Custom("missing melt reserve expectation".to_string())
        })?;

        let quote = localstore
            .get_melt_quote(&expected.quote)
            .await
            .map_err(|err| payment::Error::Custom(format!("melt quote lookup failed: {err}")))?
            .ok_or_else(|| payment::Error::Custom("melt quote missing".to_string()))?;
        if quote.state != MeltQuoteState::Pending {
            return Err(payment::Error::Custom(format!(
                "melt quote was not pending before payment attempt: {}",
                quote.state
            )));
        }

        let saga = localstore
            .get_melt_saga_by_quote_id(&expected.quote)
            .await
            .map_err(|err| payment::Error::Custom(format!("melt saga lookup failed: {err}")))?
            .ok_or_else(|| payment::Error::Custom("melt saga missing".to_string()))?;
        if saga.state != SagaStateEnum::Melt(MeltSagaState::PaymentAttempted) {
            return Err(payment::Error::Custom(format!(
                "melt saga did not record payment attempt before backend call: {}",
                saga.state.state()
            )));
        }

        let proof_states = localstore
            .get_proofs_states(&expected.input_ys)
            .await
            .map_err(|err| payment::Error::Custom(format!("proof state lookup failed: {err}")))?;
        let expected_states = vec![Some(State::Pending); expected.input_ys.len()];
        if proof_states != expected_states {
            return Err(payment::Error::Custom(format!(
                "proofs were not pending before payment attempt: {proof_states:?}"
            )));
        }

        Ok(())
    }
}

#[async_trait]
impl MintPayment for MockMintPayment {
    type Err = payment::Error;

    async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
        Ok(SettingsResponse {
            unit: CurrencyUnit::Sat.to_string(),
            bolt11: Some(Bolt11Settings {
                mpp: false,
                amountless: false,
                invoice_description: false,
            }),
            bolt12: None,
            onchain: None,
            custom: HashMap::new(),
        })
    }

    async fn create_incoming_payment_request(
        &self,
        options: IncomingPaymentOptions,
    ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
        match (&self.incoming, options) {
            (MockIncomingMode::Scripted(_), IncomingPaymentOptions::Bolt11(options)) => {
                let amount_msat = options.amount.convert_to(&CurrencyUnit::Msat)?.value();
                let invoice =
                    cdk_fake_wallet::create_fake_invoice(amount_msat, "parity".to_string());
                Ok(CreateIncomingPaymentResponse {
                    request_lookup_id: PaymentIdentifier::PaymentHash(
                        *invoice.payment_hash().as_ref(),
                    ),
                    request: invoice.to_string(),
                    expiry: None,
                    extra_json: None,
                })
            }
            _ => Err(payment::Error::UnsupportedPaymentOption),
        }
    }

    async fn get_payment_quote(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<PaymentQuoteResponse, Self::Err> {
        if let Some(quote_calls) = &self.quote_calls {
            quote_calls.fetch_add(1, Ordering::Relaxed);
        }
        match options {
            OutgoingPaymentOptions::Bolt11(options) => Ok(PaymentQuoteResponse {
                request_lookup_id: Some(PaymentIdentifier::PaymentHash(
                    *options.bolt11.payment_hash().as_ref(),
                )),
                amount: Self::bolt11_amount(&options, unit)?,
                fee: Amount::new(self.fee_reserve, unit.clone()),
                state: MeltQuoteState::Unpaid,
                extra_json: None,
                estimated_blocks: None,
                fee_options: None,
            }),
            _ => Err(payment::Error::UnsupportedPaymentOption),
        }
    }

    async fn make_payment(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<MakePaymentResponse, Self::Err> {
        self.assert_reserve_persisted_before_payment().await?;
        let call_index = self
            .make_payment_calls
            .as_ref()
            .map(|calls| calls.fetch_add(1, Ordering::Relaxed))
            .unwrap_or(0);
        if call_index == 0 {
            if let Some((started, release)) = &self.first_payment_gate {
                started.add_permits(1);
                release
                    .acquire()
                    .await
                    .map_err(|_| payment::Error::Custom("payment release closed".to_string()))?
                    .forget();
            }
        }
        let OutgoingPaymentOptions::Bolt11(options) = options else {
            return Err(payment::Error::UnsupportedPaymentOption);
        };
        let lookup_id = PaymentIdentifier::PaymentHash(*options.bolt11.payment_hash().as_ref());
        match &self.outgoing {
            MockOutgoingMode::Fixed { state, total_spent } => Ok(MakePaymentResponse {
                payment_lookup_id: lookup_id,
                payment_proof: None,
                status: *state,
                total_spent: Amount::new(*total_spent, unit.clone()),
            }),
            MockOutgoingMode::ScriptedPaid {
                routing_fee,
                proof,
                outgoing,
            } => {
                let amount = Self::bolt11_amount(&options, unit)?;
                let response = MakePaymentResponse {
                    payment_lookup_id: lookup_id.clone(),
                    payment_proof: Some((*proof).to_string()),
                    status: MeltQuoteState::Paid,
                    total_spent: Amount::new(amount.value() + routing_fee, unit.clone()),
                };
                outgoing
                    .lock()
                    .expect("outgoing payments lock")
                    .insert(lookup_id.to_string(), response.clone());
                Ok(response)
            }
        }
    }

    async fn wait_payment_event(
        &self,
    ) -> Result<Pin<Box<dyn futures::Stream<Item = Event> + Send>>, Self::Err> {
        Ok(Box::pin(futures::stream::pending()))
    }

    fn is_payment_event_stream_active(&self) -> bool {
        false
    }

    fn cancel_payment_event_stream(&self) {}

    async fn check_incoming_payment_status(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
        match &self.incoming {
            MockIncomingMode::Unsupported => Err(payment::Error::UnsupportedPaymentOption),
            MockIncomingMode::Fixed(payments) => Ok(payments.clone()),
            MockIncomingMode::Scripted(incoming) => Ok(incoming
                .lock()
                .expect("incoming payments lock")
                .get(&payment_identifier.to_string())
                .cloned()
                .into_iter()
                .collect()),
        }
    }

    async fn check_outgoing_payment(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<MakePaymentResponse, Self::Err> {
        match &self.outgoing {
            MockOutgoingMode::Fixed { .. } => Ok(MakePaymentResponse {
                payment_lookup_id: payment_identifier.clone(),
                payment_proof: None,
                status: MeltQuoteState::Pending,
                total_spent: Amount::new(0, CurrencyUnit::Sat),
            }),
            MockOutgoingMode::ScriptedPaid { outgoing, .. } => Ok(outgoing
                .lock()
                .expect("outgoing payments lock")
                .get(&payment_identifier.to_string())
                .cloned()
                .unwrap_or_else(|| MakePaymentResponse {
                    payment_lookup_id: payment_identifier.clone(),
                    payment_proof: None,
                    status: MeltQuoteState::Unpaid,
                    total_spent: Amount::new(0, CurrencyUnit::Sat),
                })),
        }
    }
}

async fn federated_test_mint_with_backend_agnostic_payment(
    runtime_config: FederationRuntimeConfig,
) -> (Mint, Arc<MintSqliteDatabase>) {
    federated_test_mint_with_payment_processor(runtime_config, Arc::new(MockMintPayment::default()))
        .await
}

async fn standalone_test_mint_with_backend_agnostic_payment() -> (Mint, Arc<MintSqliteDatabase>) {
    let localstore = Arc::new(memory::empty().await.expect("mint db"));
    let mut builder = MintBuilder::new(localstore.clone());
    builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Bolt11),
            MintMeltLimits::new(1, 10_000),
            Arc::new(MockMintPayment::default()),
        )
        .await
        .expect("payment processor");
    let mint = builder
        .build_with_seed(localstore.clone(), &[9; 64])
        .await
        .expect("mint");
    (mint, localstore)
}

async fn federated_test_mint_with_counting_payment_processor(
    runtime_config: FederationRuntimeConfig,
) -> (Mint, Arc<MintSqliteDatabase>, Arc<AtomicUsize>) {
    let make_payment_calls = Arc::new(AtomicUsize::new(0));
    let payment_processor = Arc::new(
        MockMintPayment::default().with_make_payment_calls(Arc::clone(&make_payment_calls)),
    );
    let (mint, localstore) =
        federated_test_mint_with_payment_processor(runtime_config, payment_processor).await;

    (mint, localstore, make_payment_calls)
}

async fn federated_test_mint_with_blocking_payment_processor(
    runtime_config: FederationRuntimeConfig,
) -> (
    Mint,
    Arc<MintSqliteDatabase>,
    Arc<AtomicUsize>,
    Arc<Semaphore>,
    Arc<Semaphore>,
) {
    let make_payment_calls = Arc::new(AtomicUsize::new(0));
    let first_payment_started = Arc::new(Semaphore::new(0));
    let release_first_payment = Arc::new(Semaphore::new(0));
    let payment_processor = Arc::new(
        MockMintPayment::default()
            .with_make_payment_calls(Arc::clone(&make_payment_calls))
            .with_first_payment_gate(
                Arc::clone(&first_payment_started),
                Arc::clone(&release_first_payment),
            ),
    );
    let (mint, localstore) =
        federated_test_mint_with_payment_processor(runtime_config, payment_processor).await;

    (
        mint,
        localstore,
        make_payment_calls,
        first_payment_started,
        release_first_payment,
    )
}

async fn federated_test_mint_with_reserve_checking_payment_processor(
    runtime_config: FederationRuntimeConfig,
) -> (
    Mint,
    Arc<MintSqliteDatabase>,
    Arc<Mutex<Option<ExpectedMeltReserve>>>,
    Arc<AtomicUsize>,
) {
    federated_test_mint_with_reserve_checking_payment_response(
        runtime_config,
        MeltQuoteState::Pending,
        0,
    )
    .await
}

async fn federated_test_mint_with_reserve_checking_payment_response(
    runtime_config: FederationRuntimeConfig,
    payment_state: MeltQuoteState,
    payment_total_spent: u64,
) -> (
    Mint,
    Arc<MintSqliteDatabase>,
    Arc<Mutex<Option<ExpectedMeltReserve>>>,
    Arc<AtomicUsize>,
) {
    let localstore = Arc::new(memory::empty().await.expect("mint db"));
    let expected = Arc::new(Mutex::new(None));
    let make_payment_calls = Arc::new(AtomicUsize::new(0));
    let payment_processor = Arc::new(
        MockMintPayment::default()
            .with_make_payment_calls(Arc::clone(&make_payment_calls))
            .with_reserve_check(
                Arc::clone(&localstore),
                Arc::clone(&expected),
                payment_state,
                payment_total_spent,
            ),
    );
    let mut builder = MintBuilder::new(localstore.clone()).with_federation_config(runtime_config);
    #[cfg(feature = "federation-bark")]
    builder.set_federation_bark_store(localstore.clone());
    builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Bolt11),
            MintMeltLimits::new(1, 10_000),
            payment_processor,
        )
        .await
        .expect("payment processor");
    let mint = builder
        .build_with_seed(localstore.clone(), &[9; 64])
        .await
        .expect("mint");

    (mint, localstore, expected, make_payment_calls)
}

fn appended_entry(
    journal: &mut InMemoryFederationJournal,
    envelope: FederationOperationEnvelope,
) -> FederationJournalEntry {
    journal.append(envelope).expect("append").entry().clone()
}

fn accepted_entry_without_journal(
    index: u64,
    envelope: FederationOperationEnvelope,
) -> FederationJournalEntry {
    let operation_id = envelope.operation_id().expect("operation id");
    let conflict_keys = envelope.operation.conflict_keys();
    let previous_order_digest = FederationJournalDigest::from_bytes([index as u8; 32]);
    let order_digest = FederationJournalDigest::from_bytes([(index + 1) as u8; 32]);
    FederationJournalEntry {
        index,
        operation_id,
        conflict_keys,
        envelope,
        previous_order_digest,
        order_digest,
        consensus_evidence: None,
        application: FederationApplicationState::Accepted {},
    }
}

async fn persist_and_apply_entry(mint: &Mint, entry: &FederationJournalEntry) {
    let localstore = mint.localstore();
    let mut tx = localstore.begin_transaction().await.expect("begin");
    tx.add_federation_journal_entry(entry)
        .await
        .expect("persist journal entry");
    tx.commit().await.expect("commit journal entry");

    mint.apply_federation_journal_entries(std::slice::from_ref(entry))
        .await
        .expect("apply journal entry");
}

async fn persist_journal_entry(
    localstore: &Arc<MintSqliteDatabase>,
    entry: &FederationJournalEntry,
) {
    let mut tx = localstore.begin_transaction().await.expect("begin");
    tx.add_federation_journal_entry(entry)
        .await
        .expect("persist journal entry");
    tx.commit().await.expect("commit journal entry");
}

#[derive(Debug, Clone)]
struct MeltPaymentObservationFixture<'a> {
    observer: u16,
    state: MeltQuoteState,
    amount: Amount,
    fee_reserve: Amount,
    payment_id: Option<PaymentIdentifier>,
    payment_proof: Option<&'a str>,
}

fn melt_payment_observation_envelope(
    runtime_config: &FederationRuntimeConfig,
    quote: &QuoteId,
    fixture: MeltPaymentObservationFixture<'_>,
) -> FederationOperationEnvelope {
    runtime_config.operation_envelope(FederationOperation::MeltQuotePayment(
        FederationMeltQuotePaymentObservation {
            quote: quote.to_string(),
            observer: MemberId::new(fixture.observer).expect("observer"),
            method: PaymentMethod::Known(KnownMethod::Bolt11),
            state: fixture.state,
            amount: fixture.amount,
            fee_reserve: fixture.fee_reserve,
            total_spent: match fixture.state {
                MeltQuoteState::Paid => Some(
                    fixture
                        .amount
                        .checked_add(fixture.fee_reserve)
                        .expect("fixture amount plus fee reserve"),
                ),
                _ => None,
            },
            payment_id: fixture.payment_id,
            payment_proof: fixture.payment_proof.map(str::to_string),
        },
    ))
}

fn fake_melt_quote_request(amount_msat: u64, payment_state: MeltQuoteState) -> MeltQuoteRequest {
    let description = cdk_fake_wallet::FakeInvoiceDescription {
        pay_invoice_state: payment_state,
        check_payment_state: payment_state,
        pay_err: false,
        check_err: false,
    };
    let invoice = cdk_fake_wallet::create_fake_invoice(
        amount_msat,
        serde_json::to_string(&description).expect("fake invoice description"),
    );

    MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
        request: invoice,
        unit: CurrencyUnit::Sat,
        options: None,
    })
}

fn pending_melt_quote_request(amount_msat: u64) -> MeltQuoteRequest {
    fake_melt_quote_request(amount_msat, MeltQuoteState::Pending)
}

fn test_melt_quote_response(
    quote: &QuoteId,
    request: &MeltQuoteRequest,
) -> MeltQuoteCreateResponse<QuoteId> {
    match request {
        MeltQuoteRequest::Bolt11(request) => {
            MeltQuoteCreateResponse::Bolt11(MeltQuoteBolt11Response {
                quote: quote.clone(),
                amount: Amount::from(
                    request
                        .request
                        .amount_milli_satoshis()
                        .unwrap_or(1_000)
                        .div_ceil(1_000),
                ),
                fee_reserve: Amount::from(1),
                state: MeltQuoteState::Unpaid,
                expiry: 4_000_000_000,
                payment_preimage: None,
                change: None,
                request: Some(request.request.to_string()),
                unit: Some(request.unit.clone()),
                method: PaymentMethod::Known(KnownMethod::Bolt11),
            })
        }
        MeltQuoteRequest::Custom(request) => MeltQuoteCreateResponse::Custom((
            PaymentMethod::from(request.method.as_str()),
            MeltQuoteCustomResponse {
                quote: quote.clone(),
                method: PaymentMethod::from(request.method.as_str()),
                amount: Amount::from(1),
                fee_reserve: Some(Amount::from(1)),
                state: MeltQuoteState::Unpaid,
                expiry: 4_000_000_000,
                payment_preimage: None,
                change: None,
                request: Some(request.request.clone()),
                unit: Some(request.unit.clone()),
                extra: serde_json::Value::Null,
            },
        )),
        _ => panic!("unsupported federation melt quote test fixture"),
    }
}

fn melt_quote_op(
    runtime_config: &FederationRuntimeConfig,
    quote: QuoteId,
    request: MeltQuoteRequest,
) -> FederationOperationEnvelope {
    let response = test_melt_quote_response(&quote, &request);
    runtime_config.melt_quote_operation(
        quote,
        request,
        response,
        FederationMeltQuoteMetadata::default(),
    )
}

fn locally_authored_melt_operation<T>(
    runtime_config: &FederationRuntimeConfig,
    candidate: impl FnOnce(u16) -> (MeltRequest<QuoteId>, T),
) -> (FederationOperationEnvelope, T) {
    let (request, fixture) = candidate(0);
    let envelope = runtime_config
        .melt_operation(request)
        .expect("melt operation");
    (envelope, fixture)
}

async fn setup_pending_federated_melt(
    mint: &Mint,
    localstore: &Arc<MintSqliteDatabase>,
    runtime_config: &FederationRuntimeConfig,
    journal: &mut InMemoryFederationJournal,
) -> (QuoteId, Vec<PublicKey>) {
    setup_pending_federated_melt_with_label(mint, localstore, runtime_config, journal, "melt").await
}

async fn setup_pending_federated_melt_with_label(
    mint: &Mint,
    localstore: &Arc<MintSqliteDatabase>,
    runtime_config: &FederationRuntimeConfig,
    journal: &mut InMemoryFederationJournal,
    label: &str,
) -> (QuoteId, Vec<PublicKey>) {
    let quote = QuoteId::new();
    let quote_entry = appended_entry(
        journal,
        melt_quote_op(
            runtime_config,
            quote.clone(),
            pending_melt_quote_request(1_000),
        ),
    );
    persist_and_apply_entry(mint, &quote_entry).await;

    let proofs = vec![
        proof_for_runtime(runtime_config, &format!("{label}-input-one")),
        proof_for_runtime(runtime_config, &format!("{label}-input-two")),
    ];
    let input_ys = proofs.ys().expect("melt input ys");
    let melt_envelope = runtime_config
        .melt_operation(MeltRequest::new(quote.clone(), proofs, None))
        .expect("melt operation");
    let melt_entry = appended_entry(journal, melt_envelope);
    persist_and_apply_entry(mint, &melt_entry).await;

    let pending_quote = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(pending_quote.state, MeltQuoteState::Pending);
    assert_eq!(pending_quote.amount(), Amount::new(1, CurrencyUnit::Sat));
    assert_eq!(
        pending_quote.fee_reserve(),
        Amount::new(1, CurrencyUnit::Sat)
    );
    assert!(
        localstore
            .get_melt_saga_by_quote_id(&quote)
            .await
            .expect("melt saga lookup")
            .is_some(),
        "pending federated melt should keep saga metadata"
    );

    let proof_states = localstore
        .get_proofs_states(&input_ys)
        .await
        .expect("proof states");
    assert_eq!(
        proof_states,
        vec![Some(State::Pending), Some(State::Pending)]
    );

    (quote, input_ys)
}

async fn apply_paid_melt_observation_quorum(
    mint: &Mint,
    runtime_config: &FederationRuntimeConfig,
    journal: &mut InMemoryFederationJournal,
    quote: &QuoteId,
    payment_proof: &str,
) {
    for observer in [1, 2] {
        let observation = appended_entry(
            journal,
            melt_payment_observation_envelope(
                runtime_config,
                quote,
                MeltPaymentObservationFixture {
                    observer,
                    state: MeltQuoteState::Paid,
                    amount: Amount::from(1),
                    fee_reserve: Amount::from(1),
                    payment_id: None,
                    payment_proof: Some(payment_proof),
                },
            ),
        );
        persist_and_apply_entry(mint, &observation).await;
    }
}

async fn set_melt_quote_state(
    localstore: &Arc<MintSqliteDatabase>,
    quote: &QuoteId,
    state: MeltQuoteState,
) {
    let mut tx = localstore.begin_transaction().await.expect("begin");
    let mut stored_quote = tx
        .get_melt_quote(quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    tx.update_melt_quote_state(&mut stored_quote, state, None)
        .await
        .expect("update melt quote state");
    tx.commit().await.expect("commit melt quote state");
}

fn output_for_runtime(runtime_config: &FederationRuntimeConfig, label: &[u8]) -> BlindedMessage {
    let keyset = &runtime_config.public_config().keysets[0];
    output_for_keyset(keyset, label)
}

fn output_for_keyset(keyset: &FederatedKeyset, label: &[u8]) -> BlindedMessage {
    BlindedMessage::new(
        Amount::from(1),
        keyset.id,
        PublicKey::from(BlsG1PublicKey::hash_to_curve(label)),
    )
}

fn proof_for_runtime(runtime_config: &FederationRuntimeConfig, label: &str) -> Proof {
    proof_for_runtime_amount(runtime_config, 1, label)
}

fn proof_for_runtime_amount(
    runtime_config: &FederationRuntimeConfig,
    amount: u64,
    label: &str,
) -> Proof {
    let keyset = &runtime_config.public_config().keysets[0];
    proof_for_keyset_amount(keyset, 2, amount, label)
}

fn proof_for_keyset(keyset: &FederatedKeyset, aggregate_secret_seed: u8, label: &str) -> Proof {
    proof_for_keyset_amount(keyset, aggregate_secret_seed, 1, label)
}

fn proof_for_keyset_amount(
    keyset: &FederatedKeyset,
    aggregate_secret_seed: u8,
    amount: u64,
    label: &str,
) -> Proof {
    let secret = Secret::new(format!("federated-proof-{label}"));
    proof_for_secret_amount(keyset, aggregate_secret_seed, amount, secret)
}

fn proof_for_secret(keyset: &FederatedKeyset, aggregate_secret_seed: u8, secret: Secret) -> Proof {
    proof_for_secret_amount(keyset, aggregate_secret_seed, 1, secret)
}

fn proof_for_secret_amount(
    keyset: &FederatedKeyset,
    aggregate_secret_seed: u8,
    amount: u64,
    secret: Secret,
) -> Proof {
    let aggregate_secret = BlsSecretKey::from_reduced_bytes(&[aggregate_secret_seed; 32]);
    let signature = BlsG1PublicKey::hash_to_curve(secret.as_bytes()).mul(&aggregate_secret);

    Proof::new(
        Amount::from(amount),
        keyset.id,
        secret,
        PublicKey::from(signature),
    )
}

async fn assert_rejected_swap_left_no_materialization(
    localstore: &MintSqliteDatabase,
    operation_id: FederationOperationId,
    input_ys: &[PublicKey],
    outputs: &[BlindedMessage],
    context: &str,
) {
    let expected_empty_states = vec![None; input_ys.len()];
    assert_eq!(
        localstore
            .get_proofs_states(input_ys)
            .await
            .expect("rejected swap proof states"),
        expected_empty_states,
        "{context}: rejected swap must fail before proof state storage"
    );

    let blinded_secrets = outputs
        .iter()
        .map(|output| output.blinded_secret)
        .collect::<Vec<_>>();
    let expected_empty_signatures = vec![None; blinded_secrets.len()];
    assert_eq!(
        localstore
            .get_blind_signatures(&blinded_secrets)
            .await
            .expect("rejected swap blind signatures"),
        expected_empty_signatures,
        "{context}: rejected swap must fail before blind signature storage"
    );

    for output_index in 0..outputs.len() {
        assert!(
            localstore
                .get_federation_signature_shares(FederationSignatureShareKey::Output {
                    operation_id,
                    output_index: output_index as u32
                })
                .await
                .expect("rejected swap output share lookup")
                .is_empty(),
            "{context}: rejected swap must fail before output share storage"
        );
    }

    for blinded_secret in blinded_secrets {
        assert!(
            localstore
                .get_federation_signature_shares(FederationSignatureShareKey::BlindedMessage(
                    blinded_secret
                ))
                .await
                .expect("rejected swap blinded-message share lookup")
                .is_empty(),
            "{context}: rejected swap must fail before blinded-message share storage"
        );
    }

    assert!(
        localstore
            .get_completed_operation(&super::federation_operation_uuid(operation_id))
            .await
            .expect("rejected swap completed operation lookup")
            .is_none(),
        "{context}: rejected swap must fail before completed-operation storage"
    );
}

async fn assert_rejected_melt_left_no_materialization(
    localstore: &MintSqliteDatabase,
    operation_id: FederationOperationId,
    quote: &QuoteId,
    input_ys: &[PublicKey],
    change_outputs: &[BlindedMessage],
    make_payment_calls: &AtomicUsize,
    context: &str,
) {
    let expected_empty_states = vec![None; input_ys.len()];
    assert_eq!(
        localstore
            .get_proofs_states(input_ys)
            .await
            .expect("rejected melt proof states"),
        expected_empty_states,
        "{context}: rejected melt must fail before proof state storage"
    );
    assert!(
        localstore
            .get_melt_saga_by_quote_id(quote)
            .await
            .expect("rejected melt saga lookup")
            .is_none(),
        "{context}: rejected melt must fail before saga storage"
    );

    let stored_quote = localstore
        .get_melt_quote(quote)
        .await
        .expect("rejected melt quote lookup")
        .expect("melt quote should remain stored");
    assert_eq!(
        stored_quote.state,
        MeltQuoteState::Unpaid,
        "{context}: rejected melt must leave the quote unpaid"
    );

    let blinded_secrets = change_outputs
        .iter()
        .map(|output| output.blinded_secret)
        .collect::<Vec<_>>();
    if !blinded_secrets.is_empty() {
        let expected_empty_signatures = vec![None; blinded_secrets.len()];
        assert_eq!(
            localstore
                .get_blind_signatures(&blinded_secrets)
                .await
                .expect("rejected melt change signatures"),
            expected_empty_signatures,
            "{context}: rejected melt must fail before change signature storage"
        );
    }

    for output_index in 0..change_outputs.len() {
        assert!(
            localstore
                .get_federation_signature_shares(FederationSignatureShareKey::Output {
                    operation_id,
                    output_index: output_index as u32
                })
                .await
                .expect("rejected melt output share lookup")
                .is_empty(),
            "{context}: rejected melt must fail before output share storage"
        );
    }

    for blinded_secret in blinded_secrets {
        assert!(
            localstore
                .get_federation_signature_shares(FederationSignatureShareKey::BlindedMessage(
                    blinded_secret
                ))
                .await
                .expect("rejected melt blinded-message share lookup")
                .is_empty(),
            "{context}: rejected melt must fail before blinded-message share storage"
        );
    }

    assert_eq!(
        make_payment_calls.load(Ordering::Relaxed),
        0,
        "{context}: rejected melt must fail before payment attempt"
    );
}

fn p2pk_locked_proof_for_runtime(
    runtime_config: &FederationRuntimeConfig,
    sig_flag: SigFlag,
) -> (Proof, SecretKey) {
    let signing_key = SecretKey::generate();
    let secret: Secret = SpendingConditions::new_p2pk(
        signing_key.public_key(),
        Some(Conditions {
            sig_flag,
            ..Default::default()
        }),
    )
    .try_into()
    .expect("p2pk locked secret");

    (
        proof_for_secret(&runtime_config.public_config().keysets[0], 2, secret),
        signing_key,
    )
}

fn htlc_locked_proof_for_runtime(
    runtime_config: &FederationRuntimeConfig,
    preimage: &str,
    signing_key: &SecretKey,
    sig_flag: SigFlag,
) -> Proof {
    let secret: Secret = SpendingConditions::new_htlc(
        preimage.to_string(),
        Some(Conditions {
            pubkeys: Some(vec![signing_key.public_key()]),
            sig_flag,
            ..Default::default()
        }),
    )
    .expect("htlc locked condition")
    .try_into()
    .expect("htlc locked secret");

    proof_for_secret(&runtime_config.public_config().keysets[0], 2, secret)
}

fn non_v3_output_for_runtime(runtime_config: &FederationRuntimeConfig) -> BlindedMessage {
    let keyset = &runtime_config.public_config().keysets[0];
    let non_v3_keyset_id = Id::v2_from_data(
        &keyset.keys(),
        &keyset.unit,
        keyset.input_fee_ppk,
        keyset.final_expiry,
    );
    BlindedMessage::new(
        Amount::from(1),
        non_v3_keyset_id,
        PublicKey::from(BlsG1PublicKey::hash_to_curve(b"non-v3 mint output")),
    )
}

fn bolt11_quote_request(amount: u64) -> MintQuoteRequest {
    MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
        amount: Amount::from(amount),
        unit: CurrencyUnit::Sat,
        description: None,
        pubkey: None,
    })
}

fn locked_bolt11_quote_request(amount: u64, pubkey: PublicKey) -> MintQuoteRequest {
    MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
        amount: Amount::from(amount),
        unit: CurrencyUnit::Sat,
        description: None,
        pubkey: Some(pubkey),
    })
}

fn bolt11_quote_response(quote: &QuoteId, amount: u64) -> MintQuoteResponse<String> {
    MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
        quote: quote.to_string(),
        request: format!("invoice-{quote}"),
        amount: Some(Amount::from(amount)),
        unit: Some(CurrencyUnit::Sat),
        method: PaymentMethod::Known(KnownMethod::Bolt11),
        amount_paid: Amount::ZERO,
        amount_issued: Amount::ZERO,
        updated_at: 0,
        state: MintQuoteState::Unpaid,
        expiry: None,
        pubkey: None,
    })
}

fn locked_bolt11_quote_response(
    quote: &QuoteId,
    amount: u64,
    pubkey: PublicKey,
) -> MintQuoteResponse<String> {
    MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
        quote: quote.to_string(),
        request: format!("invoice-{quote}"),
        amount: Some(Amount::from(amount)),
        unit: Some(CurrencyUnit::Sat),
        method: PaymentMethod::Known(KnownMethod::Bolt11),
        amount_paid: Amount::ZERO,
        amount_issued: Amount::ZERO,
        updated_at: 0,
        state: MintQuoteState::Unpaid,
        expiry: None,
        pubkey: Some(pubkey),
    })
}

async fn persist_paid_locked_mint_quote(
    mint: &Mint,
    journal: &mut InMemoryFederationJournal,
    runtime_config: &FederationRuntimeConfig,
    quote: &QuoteId,
    pubkey: PublicKey,
    payment_proof: &str,
) {
    persist_paid_locked_mint_quote_amount(
        mint,
        journal,
        runtime_config,
        quote,
        1,
        pubkey,
        payment_proof,
    )
    .await;
}

async fn persist_paid_locked_mint_quote_amount(
    mint: &Mint,
    journal: &mut InMemoryFederationJournal,
    runtime_config: &FederationRuntimeConfig,
    quote: &QuoteId,
    amount: u64,
    pubkey: PublicKey,
    payment_proof: &str,
) {
    let quote_entry = appended_entry(
        journal,
        runtime_config.mint_quote_operation(
            quote.clone(),
            locked_bolt11_quote_request(amount, pubkey),
            locked_bolt11_quote_response(quote, amount, pubkey),
        ),
    );
    persist_and_apply_entry(mint, &quote_entry).await;

    let paid_entry = appended_entry(
        journal,
        runtime_config.mint_quote_payment_observation(
            quote.clone(),
            PaymentMethod::Known(KnownMethod::Bolt11),
            MintQuoteState::Paid,
            Amount::from(amount),
            Amount::ZERO,
            Some(payment_proof.to_string()),
        ),
    );
    persist_and_apply_entry(mint, &paid_entry).await;
}

fn sign_batch_mint_request_for_quotes(
    request: &mut BatchMintRequest<QuoteId>,
    signing_keys: &[SecretKey],
) {
    let signatures = request
        .quotes
        .iter()
        .zip(signing_keys)
        .map(|(quote, signing_key)| {
            Some(
                request
                    .sign_quote(quote, signing_key)
                    .expect("batch NUT-20 quote signature"),
            )
        })
        .collect();
    request.signatures = Some(signatures);
}
