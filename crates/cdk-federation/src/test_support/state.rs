//! Federation configs, payment backends, and `FederationNode` test builders.

use cdk::federation::test_support::TestFederationBuilder;

use super::fixtures_prelude::*;

pub use cdk::federation::test_support::{member_id, private_member};

pub fn transport_config() -> (FederationConfig, MemberConfigPrivate, MemberConfigPrivate) {
    let (public, mut privates) = TestFederationBuilder::new(2).build();
    let second = privates.pop().expect("second private config");
    let first = privates.pop().expect("first private config");
    (public, first, second)
}

pub fn transport_config_with_federation_api_urls(
    first_federation_api_url: MintUrl,
    second_federation_api_url: MintUrl,
) -> (FederationConfig, MemberConfigPrivate, MemberConfigPrivate) {
    transport_config_with_members_and_federation_api_urls(
        member_id(1),
        member_id(2),
        first_federation_api_url,
        second_federation_api_url,
    )
}

pub fn transport_config_with_members_and_federation_api_urls(
    first_member_id: MemberId,
    second_member_id: MemberId,
    first_federation_api_url: MintUrl,
    second_federation_api_url: MintUrl,
) -> (FederationConfig, MemberConfigPrivate, MemberConfigPrivate) {
    let (public, mut privates) = TestFederationBuilder::new(2)
        .with_member_ids([first_member_id, second_member_id])
        .with_federation_api_urls(vec![first_federation_api_url, second_federation_api_url])
        .build();
    let second = privates.pop().expect("second private config");
    let first = privates.pop().expect("first private config");
    (public, first, second)
}

pub fn transport_config_three() -> (
    FederationConfig,
    MemberConfigPrivate,
    MemberConfigPrivate,
    MemberConfigPrivate,
) {
    transport_config_three_with_threshold(ThresholdParams::new(3, 2, 2).expect("threshold params"))
}

pub fn transport_config_three_with_threshold(
    threshold_params: ThresholdParams,
) -> (
    FederationConfig,
    MemberConfigPrivate,
    MemberConfigPrivate,
    MemberConfigPrivate,
) {
    let (public, mut privates) = TestFederationBuilder::new(3)
        .with_threshold(threshold_params)
        .build();
    let third = privates.pop().expect("third private config");
    let second = privates.pop().expect("second private config");
    let first = privates.pop().expect("first private config");
    (public, first, second, third)
}

pub fn transport_config_with_member_federation_api_urls(
    threshold_params: ThresholdParams,
    federation_api_urls: Vec<MintUrl>,
) -> (FederationConfig, Vec<MemberConfigPrivate>) {
    TestFederationBuilder::new(threshold_params.member_count)
        .with_threshold(threshold_params)
        .with_federation_api_urls(federation_api_urls)
        .with_coefficient_seed(31)
        .build()
}

pub fn transport_config_with_member_federation_api_urls_and_keysets(
    threshold_params: ThresholdParams,
    federation_api_urls: Vec<MintUrl>,
    keysets: Vec<TrustedDealerKeysetSpec>,
) -> (FederationConfig, Vec<MemberConfigPrivate>) {
    TestFederationBuilder::new(threshold_params.member_count)
        .with_threshold(threshold_params)
        .with_federation_api_urls(federation_api_urls)
        .with_keysets(keysets)
        .build()
}

pub fn transport_config_five_with_threshold(
    threshold_params: ThresholdParams,
) -> (FederationConfig, Vec<MemberConfigPrivate>) {
    TestFederationBuilder::new(5)
        .with_threshold(threshold_params)
        .with_coefficient_seed(21)
        .build()
}

#[derive(Debug)]
pub struct CountingFakeWallet {
    pub inner: FakeWallet,
    pub make_payment_calls: Arc<AtomicUsize>,
}

impl CountingFakeWallet {
    pub fn with_call_counter() -> (DynMintPayment, Arc<AtomicUsize>) {
        let make_payment_calls = Arc::new(AtomicUsize::new(0));
        let wallet = Self {
            inner: FakeWallet::new(
                FeeReserve {
                    min_fee_reserve: 1.into(),
                    percent_fee_reserve: 0.0,
                },
                HashMap::default(),
                HashSet::default(),
                0,
                CurrencyUnit::Sat,
            ),
            make_payment_calls: Arc::clone(&make_payment_calls),
        };

        (Arc::new(wallet), make_payment_calls)
    }
}

#[async_trait]
impl MintPayment for CountingFakeWallet {
    type Err = cdk_payment::Error;

    async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
        self.inner.get_settings().await
    }

    async fn create_incoming_payment_request(
        &self,
        options: IncomingPaymentOptions,
    ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
        self.inner.create_incoming_payment_request(options).await
    }

    async fn get_payment_quote(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<PaymentQuoteResponse, Self::Err> {
        self.inner.get_payment_quote(unit, options).await
    }

    async fn make_payment(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<MakePaymentResponse, Self::Err> {
        self.make_payment_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.make_payment(unit, options).await
    }

    async fn wait_payment_event(
        &self,
    ) -> Result<Pin<Box<dyn Stream<Item = Event> + Send>>, Self::Err> {
        self.inner.wait_payment_event().await
    }

    fn is_payment_event_stream_active(&self) -> bool {
        self.inner.is_payment_event_stream_active()
    }

    fn cancel_payment_event_stream(&self) {
        self.inner.cancel_payment_event_stream();
    }

    async fn check_incoming_payment_status(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
        self.inner
            .check_incoming_payment_status(payment_identifier)
            .await
    }

    async fn check_outgoing_payment(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<MakePaymentResponse, Self::Err> {
        self.inner.check_outgoing_payment(payment_identifier).await
    }
}

pub async fn federation_route_state_with_local_private() -> (
    FederationNode,
    FederationConfig,
    MemberConfigPrivate,
    MemberConfigPrivate,
) {
    let (public_config, local_private, peer_private) = transport_config();
    let state =
        federation_route_state_for_private(public_config.clone(), local_private.clone()).await;

    (state, public_config, local_private, peer_private)
}

pub async fn federation_route_state_three_with_local_private() -> (
    FederationNode,
    FederationConfig,
    MemberConfigPrivate,
    MemberConfigPrivate,
    MemberConfigPrivate,
) {
    let (public_config, first_private, second_private, third_private) = transport_config_three();
    let state =
        federation_route_state_for_private(public_config.clone(), first_private.clone()).await;

    (
        state,
        public_config,
        first_private,
        second_private,
        third_private,
    )
}

pub async fn federation_route_state_for_private(
    public_config: FederationConfig,
    local_private: MemberConfigPrivate,
) -> FederationNode {
    let db = Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
    let mnemonic = Mnemonic::generate(12).expect("mnemonic");
    federation_route_state_for_private_with_db(
        public_config,
        local_private,
        db,
        &mnemonic.to_seed_normalized(""),
    )
    .await
}

pub async fn recovery_checkpoint_quorum_for_state(
    state: &FederationNode,
    public_config: &FederationConfig,
    scheduled_checkpoint: Option<&FederationCheckpoint>,
    signers: &[&MemberConfigPrivate],
) -> (FederationCheckpoint, FederationCheckpointQuorum) {
    let checkpoint =
        recovery_checkpoint_for_state(state, public_config, scheduled_checkpoint).await;
    let signatures = signers
        .iter()
        .map(|signer| {
            FederationCheckpointSignature::new_signed(&checkpoint, signer)
                .expect("checkpoint signature")
        })
        .collect();
    let quorum = FederationCheckpointQuorum::new(checkpoint.clone(), signatures);
    quorum
        .verify(public_config)
        .expect("recovery checkpoint quorum");
    (checkpoint, quorum)
}

pub async fn recovery_checkpoint_for_state(
    state: &FederationNode,
    public_config: &FederationConfig,
    scheduled_checkpoint: Option<&FederationCheckpoint>,
) -> FederationCheckpoint {
    let frontier = state
        .mint
        .localstore()
        .get_federation_checkpoint_frontier()
        .await
        .expect("checkpoint frontier");
    let consensus = state
        .federation
        .consensus()
        .expect("consensus")
        .lock()
        .await;
    let status = consensus.status();
    let boundary = FederationCheckpointBoundary::from_complete_unit(
        &frontier,
        status.session,
        status.next_unit_finalization_index,
        consensus.next_unit_index_by_member().clone(),
    )
    .expect("complete checkpoint boundary");
    drop(consensus);
    let materialized_state_digest = state
        .mint
        .federation_materialized_state_snapshot()
        .await
        .expect("materialized state snapshot")
        .digest()
        .expect("materialized state digest");

    boundary
        .recovery_checkpoint(
            public_config,
            scheduled_checkpoint,
            materialized_state_digest,
        )
        .expect("recovery checkpoint")
}

pub fn one_operation_unit_checkpoint_pages(
    runtime: &FederationConsensusRuntime,
    checkpoint: &FederationCheckpoint,
    limit: u16,
) -> Vec<FederationJournalCatchUpResponse> {
    let checkpoint_id = checkpoint.id().expect("checkpoint page target id");
    let mut pages = Vec::new();
    let mut next = 0_usize;
    let target = usize::try_from(checkpoint.journal_next_index)
        .expect("checkpoint journal cursor fits usize");
    assert_eq!(
        checkpoint.journal_next_index, checkpoint.finalized_next_item_index,
        "test helper requires one accepted operation per finalized item"
    );
    while next < target {
        let request = FederationJournalCatchUpRequest::new(next as u64)
            .with_target_checkpoint(checkpoint_id)
            .with_limit(limit)
            .with_aleph_bft_next_item_index(next as u64);
        let response = FederationJournalCatchUpResponse::from_journal(
            checkpoint.federation_id,
            runtime.journal(),
            checkpoint.materialized_state_digest,
            &request,
            limit,
            limit,
        )
        .bound_to_checkpoint(checkpoint)
        .expect("bound one-operation-unit checkpoint page");
        let end = next.saturating_add(response.entries.len());
        pages.push(response.with_aleph_bft_finalized_items(
            runtime.finalized_items()[next..end].to_vec(),
            end == target,
        ));
        next = end;
    }
    pages
}

fn default_fake_wallet() -> DynMintPayment {
    Arc::new(FakeWallet::new(
        FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 0.0,
        },
        HashMap::default(),
        HashSet::default(),
        0,
        CurrencyUnit::Sat,
    ))
}

pub async fn federation_route_state_for_private_with_db(
    public_config: FederationConfig,
    local_private: MemberConfigPrivate,
    db: Arc<cdk_sqlite::MintSqliteDatabase>,
    seed: &[u8],
) -> FederationNode {
    Box::pin(
        federation_route_state_for_private_with_db_payment_and_finality(
            public_config,
            local_private,
            db,
            seed,
            default_fake_wallet(),
            true,
        ),
    )
    .await
}

pub async fn federation_route_state_for_private_with_db_and_aleph_bft(
    public_config: FederationConfig,
    local_private: MemberConfigPrivate,
    db: Arc<cdk_sqlite::MintSqliteDatabase>,
    seed: &[u8],
) -> FederationNode {
    Box::pin(
        federation_route_state_for_private_with_db_payment_and_finality(
            public_config,
            local_private,
            db,
            seed,
            default_fake_wallet(),
            false,
        ),
    )
    .await
}

pub async fn federation_route_state_for_private_with_db_and_aleph_bft_payment_processor(
    public_config: FederationConfig,
    local_private: MemberConfigPrivate,
    db: Arc<cdk_sqlite::MintSqliteDatabase>,
    seed: &[u8],
    payment_processor: DynMintPayment,
) -> FederationNode {
    Box::pin(
        federation_route_state_for_private_with_db_payment_and_finality(
            public_config,
            local_private,
            db,
            seed,
            payment_processor,
            false,
        ),
    )
    .await
}

pub async fn federation_route_state_for_private_with_db_payment_and_finality(
    public_config: FederationConfig,
    local_private: MemberConfigPrivate,
    db: Arc<cdk_sqlite::MintSqliteDatabase>,
    seed: &[u8],
    payment_processor: DynMintPayment,
    local_finality_test: bool,
) -> FederationNode {
    let runtime_config =
        cdk::mint::FederationRuntimeConfig::new(public_config.clone(), local_private.clone())
            .expect("runtime config");
    let mut builder = MintBuilder::new(db.clone())
        .with_batch_minting(Some(10), Some(vec![KnownMethod::Bolt11.to_string()]))
        .with_federation_config(runtime_config.clone());
    #[cfg(feature = "federation-bark")]
    builder.set_federation_bark_store(db.clone());
    builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Bolt11),
            MintMeltLimits::new(1, 10_000),
            payment_processor,
        )
        .await
        .expect("payment processor");
    let mint = builder.build_with_seed(db, seed).await.expect("mint");
    let consensus = FederationConsensusRuntime::authenticated_aleph_bft(
        runtime_config.public_config(),
        runtime_config.member_id(),
        0,
    )
    .expect("AlephBFT consensus runtime");
    let mint = Arc::new(mint);
    FederationNode {
        mint: Arc::clone(&mint),
        federation: crate::FederationNodeRuntime::new(
            crate::default_federation_transport(),
            crate::FederationMembership::configured(crate::FederationMemberContext::new(
                mint,
                Arc::new(tokio::sync::Mutex::new(consensus)),
                Arc::new(tokio::sync::Mutex::new(
                    cdk::federation::FederationRestSequenceTracker::new(),
                )),
                crate::FederationPeerSyncConfig::default(),
            )),
            #[cfg(feature = "federation-bdk")]
            None,
            crate::node::components::FederationRuntimeComponents::new(
                Some(Arc::new(tokio::sync::Mutex::new(if local_finality_test {
                    crate::FederationSyncState::default()
                } else {
                    crate::FederationSyncState::for_aleph_bft()
                }))),
                Some(Arc::new(FederationDkgAutoStartConfig {
                    setup_authorization: public_config.setup_authorization,
                    ceremony_id: FederationDkgCeremonyId::from_bytes([55; 32]),
                    root_key_epoch: 1,
                    keyset_spec: cdk::federation::FederationDkgKeysetSpec::new(
                        CurrencyUnit::Sat,
                        true,
                        0,
                        None,
                        [Amount::from(1)].into_iter().collect(),
                    )
                    .expect("test DKG keyset spec"),
                    driver: FederationDkgDriverRunConfig::default(),
                })),
                Some(crate::federation_dkg_member_admission(
                    &public_config,
                    FederationDkgDriverRunConfig::default().member_request_burst,
                    FederationDkgDriverRunConfig::default().member_request_refill_interval,
                )),
                #[cfg(feature = "federation-bdk")]
                Vec::new(),
                None,
                #[cfg(feature = "federation-bark")]
                None,
            ),
        )
        .with_finality(if local_finality_test {
            crate::FederationFinalityMode::Local
        } else {
            crate::FederationFinalityMode::Live
        }),
    }
}

pub async fn federation_route_state() -> (FederationNode, FederationConfig, MemberConfigPrivate) {
    let (state, public_config, _, peer_private) = federation_route_state_with_local_private().await;
    (state, public_config, peer_private)
}
