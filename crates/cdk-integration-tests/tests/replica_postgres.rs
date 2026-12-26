//! Multi-replica mint tests against a shared PostgreSQL database.
//!
//! Each test opens separate connection pools against one schema, matching how
//! multiple `cdk-mintd` replicas run, and verifies cross-replica coordination.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use cashu::dhke::construct_proofs;
use cashu::nuts::{MeltRequest, MintQuoteState, PreMintSecrets, Proofs, ProofsMethods, State};
use cashu::{Amount, CurrencyUnit, PaymentMethod};
use cdk::amount::{FeeAndAmounts, SplitTarget};
use cdk::mint::{
    Mint, MintBuilder, MintInput, MintMeltLimits, MintPubSubSpec, NotificationBus, UnitConfig,
};
use cdk::nuts::{MeltQuoteState, SwapRequest};
use cdk::types::{FeeReserve, QuoteTTL};
use cdk::wallet::{ReceiveOptions, SendOptions};
use cdk::Wallet;
use cdk_common::database::mint::KeysDatabase;
use cdk_common::mint::{MeltSagaState, OperationKind, SagaStateEnum};
use cdk_common::nuts::{BlindSignature, BlindedMessage};
use cdk_common::payment::{
    self, CreateIncomingPaymentResponse, Event, IncomingPaymentOptions, MakePaymentResponse,
    MintPayment, OutgoingPaymentOptions, PaymentIdentifier, PaymentQuoteResponse, SettingsResponse,
    WaitPaymentResponse,
};
use cdk_common::pub_sub::Bus;
use cdk_common::quote_id::QuoteId;
use cdk_common::work_pool::Admission;
use cdk_common::{
    MeltQuoteBolt11Request, MeltQuoteRequest, MeltQuoteResponse, MintQuoteBolt11Request,
    MintQuoteBolt11Response,
};
use cdk_fake_wallet::{create_fake_invoice, FakeWallet};
use cdk_postgres::{MintPgDatabase, PgBus, PgConfig};
use cdk_signatory::db_signatory::DbSignatory;
use cdk_signatory::embedded;
use cdk_signatory::signatory::{
    ReconstructDleqArguments, RotateKeyArguments, Signatory, SignatoryKeySet, SignatoryKeysets,
};
use cdk_sqlite::wallet::memory;
use futures::Stream;
use tokio::sync::{oneshot, watch, Mutex, Notify};
use tokio::time::{sleep, timeout};

/// Connection string for a fresh schema shared by the replicas of one test.
fn fresh_schema(prefix: &str) -> Result<String> {
    let url = std::env::var("CDK_MINTD_DATABASE_URL")
        .or_else(|_| std::env::var("PG_DB_URL"))
        .context("set CDK_MINTD_DATABASE_URL or PG_DB_URL")?;
    Ok(format!(
        "{url} schema={prefix}_{}",
        uuid::Uuid::new_v4().simple()
    ))
}

fn fake_wallet() -> FakeWallet {
    delayed_fake_wallet(0)
}

/// A fake backend that settles incoming payments after `delay_secs`.
fn delayed_fake_wallet(delay_secs: u64) -> FakeWallet {
    FakeWallet::new(
        FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 1.0,
        },
        HashMap::default(),
        HashSet::default(),
        delay_secs,
        CurrencyUnit::Sat,
    )
}

async fn mint_builder<P>(db: Arc<MintPgDatabase>, url: &str, backend: Arc<P>) -> Result<MintBuilder>
where
    P: MintPayment<Err = payment::Error> + Send + Sync + 'static,
{
    let mut builder = MintBuilder::new(db).with_urls(vec![url.to_owned()]);
    builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::BOLT11,
            MintMeltLimits::new(1, 50_000),
            backend,
        )
        .await?;
    Ok(builder)
}

/// The PostgreSQL bus a replica of the mint in `config` shares its
/// notifications on.
fn postgres_bus(config: &str) -> NotificationBus {
    let config = PgConfig::from(config);
    NotificationBus::new(move |context| {
        let bus = PgBus::start(config, "mint", context);
        let connected = bus.connected();
        let bus: Arc<dyn Bus<MintPubSubSpec>> = bus;
        (bus, connected)
    })
}

async fn build_mint<P>(db: Arc<MintPgDatabase>, url: &str, backend: Arc<P>) -> Result<Arc<Mint>>
where
    P: MintPayment<Err = payment::Error> + Send + Sync + 'static,
{
    Ok(mint_builder(db.clone(), url, backend)
        .await?
        .build_with_seed(db, &[42; 64])
        .await?)
}

async fn test_wallet(mint_url: &str, seed: [u8; 64]) -> Result<Wallet> {
    Ok(Wallet::new(
        mint_url,
        CurrencyUnit::Sat,
        Arc::new(memory::empty().await?),
        seed,
        None,
    )?)
}

async fn fund_wallet(wallet: &Wallet, amount: Amount) -> Result<Proofs> {
    let quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(amount), None, None)
        .await?;
    timeout(Duration::from_secs(10), async {
        loop {
            if wallet.check_mint_quote_status(&quote.id).await?.state == MintQuoteState::Paid {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;
    Ok(wallet.mint(&quote.id, Default::default(), None).await?)
}

async fn mint_proofs(mint: &Arc<Mint>, amount: Amount) -> Result<Proofs> {
    let quote: MintQuoteBolt11Response<_> = mint
        .get_mint_quote(
            MintQuoteBolt11Request {
                amount,
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }
            .into(),
        )
        .await?
        .into();
    let quote_id = QuoteId::from_str(&quote.quote)?;
    timeout(Duration::from_secs(10), async {
        loop {
            let check: MintQuoteBolt11Response<_> = mint
                .check_mint_quotes(std::slice::from_ref(&quote_id), None)
                .await?
                .first()
                .context("quote")?
                .clone()
                .into();
            if check.state == MintQuoteState::Paid {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;

    let keyset_id = *mint
        .get_active_keysets()
        .get(&CurrencyUnit::Sat)
        .context("active keyset")?;
    let keys = mint
        .keyset_pubkeys(&keyset_id)?
        .keysets
        .first()
        .context("keys")?
        .keys
        .clone();
    let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect());
    let premint = PreMintSecrets::random(keyset_id, amount, &SplitTarget::None, &fees.into())?;
    let response = mint
        .process_mint_request(MintInput::Single(
            cashu::nuts::MintRequest {
                quote: quote.quote,
                outputs: premint.blinded_messages(),
                signature: None,
            }
            .try_into()?,
        ))
        .await?;
    Ok(construct_proofs(
        response.signatures,
        premint.rs(),
        premint.secrets(),
        &keys,
    )?)
}

/// Signatory wrapper that parks the next `blind_sign` call on a oneshot gate.
struct SigningGate {
    reached: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

struct PauseSigning {
    inner: Arc<dyn Signatory + Send + Sync>,
    next: Mutex<Option<SigningGate>>,
}

#[async_trait::async_trait]
impl Signatory for PauseSigning {
    fn name(&self) -> String {
        self.inner.name()
    }

    async fn blind_sign(
        &self,
        messages: Vec<BlindedMessage>,
        admission: Admission,
    ) -> Result<Vec<BlindSignature>, cdk_common::Error> {
        if let Some(gate) = self.next.lock().await.take() {
            let _ = gate.reached.send(());
            let _ = gate.release.await;
        }
        self.inner.blind_sign(messages, admission).await
    }

    async fn verify_proofs(&self, proofs: Proofs) -> Result<(), cdk_common::Error> {
        self.inner.verify_proofs(proofs).await
    }

    async fn keysets(&self) -> Result<SignatoryKeysets, cdk_common::Error> {
        self.inner.keysets().await
    }

    async fn subscribe_keysets(
        &self,
    ) -> Result<watch::Receiver<SignatoryKeysets>, cdk_common::Error> {
        self.inner.subscribe_keysets().await
    }

    async fn rotate_keyset(
        &self,
        args: RotateKeyArguments,
    ) -> Result<SignatoryKeySet, cdk_common::Error> {
        self.inner.rotate_keyset(args).await
    }

    async fn reconstruct_dleq(
        &self,
        args: Vec<ReconstructDleqArguments>,
    ) -> Result<Vec<BlindSignature>, cdk_common::Error> {
        self.inner.reconstruct_dleq(args).await
    }
}

/// Melt dispatch held open by a gate, with a controllable status-check result.
struct GatedBackend {
    inner: FakeWallet,
    dispatch_gate: Arc<Notify>,
    dispatch_entered: Arc<Notify>,
    check_status: StdMutex<MeltQuoteState>,
}

#[async_trait::async_trait]
impl MintPayment for GatedBackend {
    type Err = payment::Error;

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
        _unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<MakePaymentResponse, Self::Err> {
        let payment_lookup_id = match &options {
            OutgoingPaymentOptions::Bolt11(bolt11) => {
                PaymentIdentifier::PaymentHash(*bolt11.bolt11.payment_hash().as_ref())
            }
            _ => PaymentIdentifier::CustomId("gated".to_owned()),
        };
        self.dispatch_entered.notify_one();
        self.dispatch_gate.notified().await;
        Ok(MakePaymentResponse {
            payment_lookup_id,
            payment_proof: Some("preimage".to_owned()),
            status: MeltQuoteState::Paid,
            total_spent: Amount::new(100, CurrencyUnit::Sat),
        })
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
        let status = *self.check_status.lock().expect("status lock");
        Ok(MakePaymentResponse {
            payment_lookup_id: payment_identifier.clone(),
            payment_proof: None,
            status,
            total_spent: Amount::ZERO.with_unit(CurrencyUnit::Sat),
        })
    }

    async fn wait_payment_event(
        &self,
    ) -> Result<std::pin::Pin<Box<dyn Stream<Item = Event> + Send>>, Self::Err> {
        self.inner.wait_payment_event().await
    }

    fn is_payment_event_stream_active(&self) -> bool {
        self.inner.is_payment_event_stream_active()
    }

    fn cancel_payment_event_stream(&self) {
        self.inner.cancel_payment_event_stream();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database"]
async fn concurrent_replica_config_updates_preserve_both_changes() -> Result<()> {
    let config = fresh_schema("replica_config")?;
    let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let mint_a = build_mint(db_a, "http://127.0.0.1:8085", Arc::new(fake_wallet())).await?;
    let mint_b = build_mint(db_b, "http://127.0.0.1:8085", Arc::new(fake_wallet())).await?;

    let (arrived_a, await_a) = mpsc::channel();
    let (arrived_b, await_b) = mpsc::channel();
    let spawn_gated = |mint: Arc<Mint>,
                       arrived: mpsc::Sender<()>,
                       await_peer: mpsc::Receiver<()>,
                       apply: fn(&mut cdk::nuts::MintInfo)| {
        let await_peer = StdMutex::new(await_peer);
        tokio::spawn(async move {
            let entered = AtomicBool::new(false);
            mint.update_mint_info(|info| {
                if !entered.swap(true, Ordering::Relaxed) {
                    arrived.send(()).expect("signal first read");
                    // Hand this worker's queued tasks to other workers while
                    // blocked: the peer's update may be waiting in its local slot.
                    tokio::task::block_in_place(|| {
                        await_peer
                            .lock()
                            .expect("gate")
                            .recv_timeout(Duration::from_secs(10))
                            .expect("peer read")
                    });
                }
                apply(info);
            })
            .await
        })
    };

    let update_a = spawn_gated(mint_a.clone(), arrived_a, await_b, |info| {
        info.name = Some("Replica mint".to_owned());
    });
    let update_b = spawn_gated(mint_b.clone(), arrived_b, await_a, |info| {
        info.motd = Some("Concurrent replica update".to_owned());
    });
    let (left, right) = tokio::join!(update_a, update_b);
    left??;
    right??;

    for mint in [&mint_a, &mint_b] {
        let info = mint.mint_info().await?;
        ensure!(info.name.as_deref() == Some("Replica mint"));
        ensure!(info.motd.as_deref() == Some("Concurrent replica update"));
    }
    let (left, right) = tokio::join!(
        mint_a.update_quote_ttl(Some(61), None),
        mint_b.update_quote_ttl(None, Some(62)),
    );
    left?;
    right?;
    ensure!(mint_a.quote_ttl().await? == QuoteTTL::new(61, 62));
    ensure!(mint_b.quote_ttl().await? == QuoteTTL::new(61, 62));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a PostgreSQL test database"]
async fn peer_startup_preserves_a_live_swap() -> Result<()> {
    let config = fresh_schema("replica_swap")?;
    let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mint_url = format!("http://{}", listener.local_addr()?);
    let builder_a = mint_builder(db_a.clone(), &mint_url, Arc::new(fake_wallet())).await?;
    let builder_b = mint_builder(db_b, &mint_url, Arc::new(fake_wallet())).await?;
    let unit = UnitConfig::default();
    let signer = Arc::new(embedded::Service::new(Arc::new(
        DbSignatory::new(
            db_a,
            &[42; 64],
            [(CurrencyUnit::Sat, (unit.input_fee_ppk, unit.amounts))].into(),
            Default::default(),
        )
        .await?,
    )));
    let gate = Arc::new(PauseSigning {
        inner: signer.clone(),
        next: Mutex::new(None),
    });
    let mint_a = builder_a.build_with_signatory(gate.clone()).await?;
    let mint_b = builder_b.build_with_signatory(signer).await?;
    mint_a.set_quote_ttl(QuoteTTL::new(60, 60)).await?;
    mint_a.start().await?;
    let router = cdk_axum::create_mint_router(mint_a.clone(), vec!["bolt11".to_owned()]).await?;
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let alice = test_wallet(&mint_url, [43; 64]).await?;
    let bob = test_wallet(&mint_url, [44; 64]).await?;

    let amount = Amount::from(1024);
    let proofs = fund_wallet(&alice, amount).await?;
    let keys = proofs.ys()?;
    let token = alice
        .prepare_send(amount, SendOptions::default())
        .await?
        .confirm(None)
        .await?
        .to_string();

    let (arrived, parked) = oneshot::channel();
    let (unpark, release) = oneshot::channel();
    *gate.next.lock().await = Some(SigningGate {
        reached: arrived,
        release,
    });
    let receive = tokio::spawn(async move { bob.receive(&token, ReceiveOptions::default()).await });
    timeout(Duration::from_secs(5), parked).await??;
    let storage_a = mint_a.localstore();
    ensure!(storage_a
        .get_proofs_states(&keys)
        .await?
        .iter()
        .all(|state| *state == Some(State::Pending)));
    let live_swap = storage_a
        .get_incomplete_sagas(OperationKind::Swap)
        .await?
        .pop()
        .context("live swap saga")?;
    mint_b.start().await?;
    ensure!(
        storage_a
            .get_proofs_states(&keys)
            .await?
            .iter()
            .all(|state| *state == Some(State::Pending)),
        "startup changed the live swap reservation"
    );
    timeout(Duration::from_secs(22), async {
        loop {
            let sagas = storage_a.get_incomplete_sagas(OperationKind::Swap).await?;
            if sagas.iter().any(|saga| {
                saga.operation_id == live_swap.operation_id
                    && saga.updated_at > live_swap.updated_at
            }) {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("live swap did not renew its recovery lease")??;
    let _ = unpark.send(());
    let receive_result = timeout(Duration::from_secs(5), receive).await??;
    mint_b.stop().await?;
    mint_a.stop().await?;
    server.abort();
    ensure!(receive_result? == amount, "wallet receive did not finish");
    ensure!(storage_a
        .get_proofs_states(&keys)
        .await?
        .iter()
        .all(|state| *state == Some(State::Spent)));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a PostgreSQL test database"]
async fn peer_accepts_rotated_keyset_before_background_refresh() -> Result<()> {
    let config = fresh_schema("replica_keys")?;
    let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url_a = format!("http://{}", listener_a.local_addr()?);
    let url_b = format!("http://{}", listener_b.local_addr()?);
    // The signatory aligns to Unix epoch boundaries. Schedule the first tick an hour away.
    let refresh = Duration::from_secs(cdk_common::util::unix_time() + 3_600);
    let mint_a = mint_builder(db_a.clone(), &url_a, Arc::new(fake_wallet()))
        .await?
        .with_keyset_refresh_interval(Some(refresh))
        .build_with_seed(db_a, &[42; 64])
        .await?;
    let mint_b = mint_builder(db_b.clone(), &url_a, Arc::new(fake_wallet()))
        .await?
        .with_keyset_refresh_interval(Some(refresh))
        .build_with_seed(db_b, &[42; 64])
        .await?;
    mint_a.set_quote_ttl(QuoteTTL::new(60, 60)).await?;
    mint_a.start().await?;
    mint_b.start().await?;
    let router_a = cdk_axum::create_mint_router(mint_a.clone(), vec!["bolt11".to_owned()]).await?;
    let router_b = cdk_axum::create_mint_router(mint_b.clone(), vec!["bolt11".to_owned()]).await?;
    let server_a = tokio::spawn(async move { axum::serve(listener_a, router_a).await });
    let server_b = tokio::spawn(async move { axum::serve(listener_b, router_b).await });
    let wallet_a = test_wallet(&url_a, [43; 64]).await?;
    let wallet_b = test_wallet(&url_b, [44; 64]).await?;

    let amount = Amount::from(1024);
    let proofs = fund_wallet(&wallet_a, amount).await?;
    let old_id = proofs.first().context("pre-rotation proof")?.keyset_id;
    let rotated = mint_a
        .rotate_keyset(CurrencyUnit::Sat, Vec::new(), 0, true, None)
        .await?;
    ensure!(mint_b.get_active_keysets().get(&CurrencyUnit::Sat) == Some(&old_id));
    let amounts = FeeAndAmounts::from((0, rotated.amounts));
    let outputs = PreMintSecrets::random(rotated.id, amount, &Default::default(), &amounts)?;
    let swapped = wallet_b
        .mint_connector()
        .post_swap(SwapRequest::new(proofs, outputs.blinded_messages()))
        .await?;
    ensure!(!swapped.signatures.is_empty());
    ensure!(swapped
        .signatures
        .iter()
        .all(|sig| sig.keyset_id == rotated.id));

    let rotated_again = mint_b
        .rotate_keyset(CurrencyUnit::Sat, Vec::new(), 0, true, None)
        .await?;
    ensure!(mint_a.get_active_keysets().get(&CurrencyUnit::Sat) == Some(&rotated.id));
    let connector = wallet_a.mint_connector();
    let active = connector.get_mint_keys().await?;
    ensure!(active.iter().any(|keys| keys.id == rotated_again.id));
    ensure!(connector.get_mint_keyset(old_id).await?.id == old_id);

    mint_a.stop().await?;
    mint_b.stop().await?;
    server_a.abort();
    server_b.abort();
    Ok(())
}

/// Two replicas start with a unit configuration the database does not match.
///
/// The rotation decision is re-checked under the database keyset lock, so only
/// the first replica rotates.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database"]
async fn concurrent_boot_rotates_mismatched_keyset_once() -> Result<()> {
    const ROUNDS: usize = 10;
    let mut double_rotations = 0;
    for _ in 0..ROUNDS {
        let config = fresh_schema("replica_boot")?;
        let seed_db = Arc::new(MintPgDatabase::new(config.as_str()).await?);
        build_mint(seed_db.clone(), "http://replica", Arc::new(fake_wallet())).await?;

        let boot = |db: Arc<MintPgDatabase>| async move {
            let mut builder = mint_builder(db.clone(), "http://r", Arc::new(fake_wallet())).await?;
            builder.configure_unit(
                CurrencyUnit::Sat,
                UnitConfig {
                    amounts: (0..32).map(|bit| 1u64 << bit).collect(),
                    input_fee_ppk: 100,
                },
            )?;
            Ok::<_, anyhow::Error>(builder.build_with_seed(db, &[42; 64]).await?)
        };
        let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
        let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);
        let (a, b) = tokio::join!(boot(db_a), boot(db_b));
        a?;
        b?;

        let mut tx = KeysDatabase::begin_transaction(seed_db.as_ref()).await?;
        let infos = tx.get_keyset_infos().await?;
        tx.rollback().await?;
        let sat_keysets: Vec<_> = infos
            .into_iter()
            .filter(|info| info.unit == CurrencyUnit::Sat)
            .collect();
        if sat_keysets.len() > 2 {
            double_rotations += 1;
        }
        // One of the replicas must still have replaced the mismatched keyset.
        let active: Vec<_> = sat_keysets.iter().filter(|info| info.active).collect();
        ensure!(
            sat_keysets.len() >= 2 && active.len() == 1,
            "expected one rotation to a single active sat keyset, found {} keysets with {} active",
            sat_keysets.len(),
            active.len()
        );
        ensure!(
            active[0].input_fee_ppk == 100 && active[0].amounts.len() == 32,
            "the active sat keyset does not match the configured fee and amounts"
        );
    }
    ensure!(
        double_rotations == 0,
        "{double_rotations} of {ROUNDS} concurrent boots rotated the sat keyset more than once"
    );
    Ok(())
}

/// A peer polls a melt while its owner is still dispatching the payment,
/// and the backend already reports the payment as unpaid.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database"]
async fn peer_poll_cannot_compensate_a_dispatching_melt() -> Result<()> {
    let config = fresh_schema("replica_melt")?;
    let backend = Arc::new(GatedBackend {
        inner: fake_wallet(),
        dispatch_gate: Arc::new(Notify::new()),
        dispatch_entered: Arc::new(Notify::new()),
        check_status: StdMutex::new(MeltQuoteState::Unpaid),
    });
    let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let owner = build_mint(db_a, "http://replica", backend.clone()).await?;
    let peer = build_mint(db_b, "http://replica", backend.clone()).await?;
    owner.set_quote_ttl(QuoteTTL::new(10_000, 10_000)).await?;
    owner.start().await?;
    peer.start().await?;

    let proofs = mint_proofs(&owner, Amount::from(1_000)).await?;
    let input_ys = proofs.ys()?;
    let quote_id = owner
        .get_melt_quote(MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
            request: create_fake_invoice(100_000, String::new()),
            unit: CurrencyUnit::Sat,
            options: None,
        }))
        .await?
        .quote()
        .context("single quote")?
        .clone();
    let entered = backend.dispatch_entered.notified();
    let melt = owner
        .melt(&MeltRequest::new(quote_id.clone(), proofs, None))
        .await?;
    timeout(Duration::from_secs(10), entered).await?;

    // The peer polls repeatedly and runs its recovery pass while the owner
    // is inside `make_payment`.
    for _ in 0..5 {
        let response = peer.check_melt_quote(&quote_id, None).await?;
        let state = match response {
            MeltQuoteResponse::Bolt11(response) => response.state,
            _ => MeltQuoteState::Unknown,
        };
        ensure!(
            state == MeltQuoteState::Pending,
            "peer resolved a melt that is still dispatching"
        );
    }
    peer.stop().await?;
    peer.start().await?;
    let states = owner.localstore().get_proofs_states(&input_ys).await?;
    ensure!(
        states.iter().all(|state| *state == Some(State::Pending)),
        "peer released the inputs of a dispatching melt: {states:?}"
    );

    backend.dispatch_gate.notify_one();
    let _ = timeout(Duration::from_secs(10), melt).await??;
    let quote = owner
        .localstore()
        .get_melt_quote(&quote_id)
        .await?
        .context("quote")?;
    ensure!(quote.state == MeltQuoteState::Paid);
    let states = owner.localstore().get_proofs_states(&input_ys).await?;
    ensure!(states.iter().all(|state| *state == Some(State::Spent)));
    ensure!(owner
        .localstore()
        .get_incomplete_sagas(OperationKind::Melt)
        .await?
        .iter()
        .all(|saga| saga.state != SagaStateEnum::Melt(MeltSagaState::PaymentAttempted)));
    owner.stop().await?;
    peer.stop().await?;
    Ok(())
}

/// Proof state subscribers on both replicas see each transition of a swap
/// exactly once when the mints share notifications on the PostgreSQL bus.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database"]
async fn notification_bus_delivers_each_swap_transition_once() -> Result<()> {
    let config = fresh_schema("replica_notify")?;
    let mut mints = Vec::new();
    for _ in 0..2 {
        let db = Arc::new(MintPgDatabase::new(config.as_str()).await?);
        let mint = mint_builder(db.clone(), "http://replica", Arc::new(fake_wallet()))
            .await?
            .with_notification_bus(postgres_bus(&config))
            .build_with_seed(db, &[42; 64])
            .await?;
        mints.push(mint);
    }
    let (mint_a, mint_b) = (mints[0].clone(), mints[1].clone());
    mint_a.set_quote_ttl(QuoteTTL::new(10_000, 10_000)).await?;
    for mint in [&mint_a, &mint_b] {
        mint.start().await?;
    }

    let proofs = mint_proofs(&mint_a, Amount::from(1023)).await?;
    let ys: Vec<String> = proofs.ys()?.into_iter().map(|y| y.to_string()).collect();
    let mut subscriptions = Vec::new();
    for (name, mint) in [("a", &mint_a), ("b", &mint_b)] {
        subscriptions.push((
            name,
            mint.pubsub_manager().subscribe(cdk::subscription::Params {
                kind: cdk::nuts::nut17::Kind::ProofState,
                filters: ys.clone(),
                id: Arc::new(format!("dup_{name}").into()),
            })?,
        ));
    }
    // Wait for every initial snapshot before the swap, so a late snapshot
    // cannot report the swapped state a second time.
    let mut seen: Vec<HashMap<(String, State), usize>> = vec![HashMap::new(); subscriptions.len()];
    for ((name, subscription), seen) in subscriptions.iter_mut().zip(seen.iter_mut()) {
        timeout(Duration::from_secs(10), async {
            while !ys
                .iter()
                .all(|y| seen.contains_key(&(y.clone(), State::Unspent)))
            {
                let Some(message) = subscription.recv().await else {
                    break;
                };
                if let cashu::NotificationPayload::ProofState(state) = message.into_inner() {
                    *seen.entry((state.y.to_string(), state.state)).or_default() += 1;
                }
            }
        })
        .await
        .with_context(|| format!("replica {name} sent no initial snapshot"))?;
    }

    let keyset_id = *mint_a
        .get_active_keysets()
        .get(&CurrencyUnit::Sat)
        .context("keyset")?;
    let fees = (0, (0..32).map(|bit| 1u64 << bit).collect::<Vec<_>>()).into();
    let outputs = PreMintSecrets::random(keyset_id, 1023.into(), &SplitTarget::None, &fees)?;
    mint_a
        .process_swap_request(SwapRequest::new(proofs, outputs.blinded_messages()))
        .await?;

    for ((name, subscription), seen) in subscriptions.iter_mut().zip(seen.iter_mut()) {
        timeout(Duration::from_secs(10), async {
            while !ys
                .iter()
                .all(|y| seen.contains_key(&(y.clone(), State::Spent)))
            {
                let Some(message) = subscription.recv().await else {
                    break;
                };
                if let cashu::NotificationPayload::ProofState(state) = message.into_inner() {
                    *seen.entry((state.y.to_string(), state.state)).or_default() += 1;
                }
            }
        })
        .await
        .with_context(|| format!("replica {name} missed a Spent transition"))?;
        // Give a duplicate delivery time to arrive after the last transition.
        while let Ok(Some(message)) = timeout(Duration::from_millis(500), subscription.recv()).await
        {
            if let cashu::NotificationPayload::ProofState(state) = message.into_inner() {
                *seen.entry((state.y.to_string(), state.state)).or_default() += 1;
            }
        }
        for y in &ys {
            ensure!(
                seen.contains_key(&(y.clone(), State::Spent)),
                "replica {name} missed the Spent transition of {y}"
            );
        }
        let duplicated: Vec<_> = seen.iter().filter(|(_, count)| **count > 1).collect();
        ensure!(
            duplicated.is_empty(),
            "replica {name} delivered duplicate transitions: {duplicated:?}"
        );
    }
    mint_a.stop().await?;
    mint_b.stop().await?;
    Ok(())
}

/// A quote paid on one replica reaches a subscriber that only the other
/// replica serves, so a replica forwards its events without local subscribers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database"]
async fn quote_paid_on_one_replica_reaches_a_subscriber_on_another() -> Result<()> {
    let config = fresh_schema("replica_quote_bus")?;
    let mut mints = Vec::new();
    for delay in [2, 0] {
        let db = Arc::new(MintPgDatabase::new(config.as_str()).await?);
        let mint = mint_builder(
            db.clone(),
            "http://replica",
            Arc::new(delayed_fake_wallet(delay)),
        )
        .await?
        .with_notification_bus(postgres_bus(&config))
        .build_with_seed(db, &[42; 64])
        .await?;
        mint.start().await?;
        mints.push(mint);
    }
    let (mint_a, mint_b) = (mints[0].clone(), mints[1].clone());

    let quote: MintQuoteBolt11Response<_> = mint_a
        .get_mint_quote(
            MintQuoteBolt11Request {
                amount: Amount::from(100),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }
            .into(),
        )
        .await?
        .into();
    let mut subscription = mint_b
        .pubsub_manager()
        .subscribe(cdk::subscription::Params {
            kind: cdk::nuts::nut17::Kind::Bolt11MintQuote,
            filters: vec![quote.quote.to_string()],
            id: Arc::new("peer_quote".to_string().into()),
        })?;
    ensure!(
        mint_a.pubsub_manager().active_subscribers() == 0,
        "the paying replica must have no subscriber of its own"
    );

    let states = timeout(Duration::from_secs(15), async {
        let mut states = Vec::new();
        while let Some(message) = subscription.recv().await {
            if let cashu::NotificationPayload::MintQuoteBolt11Response(response) =
                message.into_inner()
            {
                states.push(response.state);
                if response.state == MintQuoteState::Paid {
                    break;
                }
            }
        }
        states
    })
    .await
    .context("the peer subscriber never saw the quote paid")?;
    ensure!(
        states.first() == Some(&MintQuoteState::Unpaid),
        "the subscription has to start before the payment, got {states:?}"
    );
    ensure!(
        states.last() == Some(&MintQuoteState::Paid),
        "got {states:?}"
    );

    mint_a.stop().await?;
    mint_b.stop().await?;
    Ok(())
}

/// A running replica settles a melt whose owner stopped in the middle of the
/// payment, without a restart and without anyone asking for the quote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database"]
async fn running_peer_settles_a_melt_its_owner_abandoned() -> Result<()> {
    let config = fresh_schema("replica_melt_abandoned")?;
    let backend = Arc::new(GatedBackend {
        inner: fake_wallet(),
        dispatch_gate: Arc::new(Notify::new()),
        dispatch_entered: Arc::new(Notify::new()),
        check_status: StdMutex::new(MeltQuoteState::Pending),
    });
    let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let owner = build_mint(db_a, "http://replica", backend.clone()).await?;
    let peer = build_mint(db_b, "http://replica", backend.clone()).await?;
    owner.set_quote_ttl(QuoteTTL::new(10_000, 10_000)).await?;
    owner.start().await?;
    peer.start().await?;

    let proofs = mint_proofs(&owner, Amount::from(1_000)).await?;
    let input_ys = proofs.ys()?;
    let quote_id = owner
        .get_melt_quote(MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
            request: create_fake_invoice(100_000, String::new()),
            unit: CurrencyUnit::Sat,
            options: None,
        }))
        .await?
        .quote()
        .context("single quote")?
        .clone();
    let entered = backend.dispatch_entered.notified();
    let melt = owner
        .melt(&MeltRequest::new(quote_id.clone(), proofs, None))
        .await?;
    timeout(Duration::from_secs(10), entered).await?;

    // The owner stops while the payment is in flight: its drain gives up at
    // once and releases the melt's lease, leaving the saga for a peer.
    owner.stop_with_timeout(Duration::from_millis(100)).await?;
    drop(melt);
    *backend.check_status.lock().expect("status lock") = MeltQuoteState::Failed;

    // Nobody asks the peer about the quote; its periodic recovery has to
    // find the melt, see the failed payment and return the inputs.
    timeout(Duration::from_secs(60), async {
        loop {
            let states = peer.localstore().get_proofs_states(&input_ys).await?;
            if states.iter().all(Option::is_none) {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .context("the running peer never settled the abandoned melt")??;
    let quote = peer
        .localstore()
        .get_melt_quote(&quote_id)
        .await?
        .context("quote")?;
    ensure!(
        quote.state == MeltQuoteState::Unpaid,
        "quote is {}",
        quote.state
    );
    ensure!(peer
        .localstore()
        .get_incomplete_sagas(OperationKind::Melt)
        .await?
        .is_empty());
    peer.stop().await?;
    Ok(())
}
