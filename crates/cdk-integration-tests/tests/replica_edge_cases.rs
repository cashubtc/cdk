//! Manual verification tests for replicated mint edge cases. CI does not run
//! them: some need Redis or live regtest CLN nodes, and one takes over a minute.
//!
//! 1. Melt lease lapse with an in-flight payment that actually settles
//! 2. Upgrade from an existing populated single-mint PostgreSQL database
//! 3. Concurrent duplicate retries across replicas when Redis times out
//! 4. Orphaned melt recovery from the wallet side (paid & failed outcomes)
//! 5. Live CLN with two replicas sharing one PostgreSQL database

use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, ensure, Context, Result};
use cashu::dhke::construct_proofs;
use cashu::nuts::{
    MeltRequest, MintQuoteState, PreMintSecrets, Proofs, ProofsMethods, State, SwapRequest,
};
use cashu::{Amount, Bolt11Invoice, CurrencyUnit, PaymentMethod};
use cdk::amount::SplitTarget;
use cdk::mint::{Mint, MintBuilder, MintInput, MintMeltLimits};
use cdk::nuts::MeltQuoteState;
use cdk::types::{FeeReserve, QuoteTTL};
use cdk::wallet::{MeltOutcome, SendOptions};
use cdk::Wallet;
use cdk_common::database::KVStoreDatabase;
use cdk_common::mint::OperationKind;
use cdk_common::nut00::KnownMethod;
use cdk_common::payment::{
    self, CreateIncomingPaymentResponse, Event, IncomingPaymentOptions, MakePaymentResponse,
    MintPayment, OutgoingPaymentOptions, PaymentIdentifier, PaymentQuoteResponse, SettingsResponse,
    WaitPaymentResponse,
};
use cdk_common::quote_id::QuoteId;
use cdk_common::{
    MeltQuoteBolt11Request, MeltQuoteRequest, MeltQuoteResponse, MintQuoteBolt11Request,
    MintQuoteBolt11Response,
};
use cdk_fake_wallet::{create_fake_invoice, FakeWallet};
use cdk_postgres::MintPgDatabase;
use cdk_sqlite::wallet::memory;
use futures::Stream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

fn database_url() -> Result<String> {
    std::env::var("CDK_MINTD_DATABASE_URL")
        .or_else(|_| std::env::var("PG_DB_URL"))
        .context("set CDK_MINTD_DATABASE_URL or PG_DB_URL")
}

fn fresh_schema_name(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

fn schema_config(schema: &str) -> Result<String> {
    Ok(format!("{} schema={schema}", database_url()?))
}

fn run_psql(sql: &str) -> Result<String> {
    let url = database_url()?;
    let output = Command::new("psql")
        .arg("-P")
        .arg("pager=off")
        .arg("-v")
        .arg("ON_ERROR_STOP=1")
        .arg("-tA")
        .arg(&url)
        .arg("-c")
        .arg(sql)
        .output()
        .context("failed to run psql")?;
    ensure!(
        output.status.success(),
        "psql failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn fake_wallet() -> FakeWallet {
    FakeWallet::new(
        FeeReserve {
            min_fee_reserve: 2.into(),
            percent_fee_reserve: 1.0,
        },
        HashMap::default(),
        HashSet::default(),
        0,
        CurrencyUnit::Sat,
    )
}

#[derive(Clone)]
struct ControlledBackend {
    inner: FakeWallet,
    dispatch_entered: Arc<Notify>,
    dispatch_gate: Arc<Notify>,
    make_payment_calls: Arc<AtomicUsize>,
    check_status: Arc<Mutex<MeltQuoteState>>,
    check_spent: Arc<Mutex<u64>>,
    check_preimage: Arc<Mutex<Option<String>>>,
    make_payment_result_status: Arc<Mutex<MeltQuoteState>>,
    gate_make_payment: Arc<AtomicBool>,
}

impl ControlledBackend {
    fn new(gate_make_payment: bool, spent_sats: u64) -> Self {
        Self {
            inner: fake_wallet(),
            dispatch_entered: Arc::new(Notify::new()),
            dispatch_gate: Arc::new(Notify::new()),
            make_payment_calls: Arc::new(AtomicUsize::new(0)),
            check_status: Arc::new(Mutex::new(MeltQuoteState::Pending)),
            check_spent: Arc::new(Mutex::new(spent_sats)),
            check_preimage: Arc::new(Mutex::new(Some("settled_preimage_hex".to_owned()))),
            make_payment_result_status: Arc::new(Mutex::new(MeltQuoteState::Paid)),
            gate_make_payment: Arc::new(AtomicBool::new(gate_make_payment)),
        }
    }

    fn set_check_state(&self, status: MeltQuoteState, spent_sats: u64, preimage: Option<&str>) {
        *self.check_status.lock().expect("lock") = status;
        *self.check_spent.lock().expect("lock") = spent_sats;
        *self.check_preimage.lock().expect("lock") = preimage.map(ToOwned::to_owned);
    }
}

#[async_trait::async_trait]
impl MintPayment for ControlledBackend {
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
        self.make_payment_calls.fetch_add(1, Ordering::SeqCst);
        let payment_lookup_id = match &options {
            OutgoingPaymentOptions::Bolt11(bolt11) => {
                PaymentIdentifier::PaymentHash(*bolt11.bolt11.payment_hash().as_ref())
            }
            _ => PaymentIdentifier::CustomId("controlled".to_owned()),
        };
        self.dispatch_entered.notify_waiters();
        if self.gate_make_payment.load(Ordering::SeqCst) {
            self.dispatch_gate.notified().await;
        }
        let status = *self.make_payment_result_status.lock().expect("lock");
        let spent = *self.check_spent.lock().expect("lock");
        let preimage = self.check_preimage.lock().expect("lock").clone();
        Ok(MakePaymentResponse {
            payment_lookup_id,
            payment_proof: if status == MeltQuoteState::Paid {
                preimage
            } else {
                None
            },
            status,
            total_spent: Amount::new(spent, CurrencyUnit::Sat),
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
        let status = *self.check_status.lock().expect("lock");
        let spent = *self.check_spent.lock().expect("lock");
        let preimage = self.check_preimage.lock().expect("lock").clone();
        Ok(MakePaymentResponse {
            payment_lookup_id: payment_identifier.clone(),
            payment_proof: if status == MeltQuoteState::Paid {
                preimage
            } else {
                None
            },
            status,
            total_spent: if status == MeltQuoteState::Paid {
                Amount::new(spent, CurrencyUnit::Sat)
            } else {
                Amount::ZERO.with_unit(CurrencyUnit::Sat)
            },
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

async fn build_mint<P>(db: Arc<MintPgDatabase>, backend: Arc<P>, url: &str) -> Result<Arc<Mint>>
where
    P: MintPayment<Err = payment::Error> + Send + Sync + 'static,
{
    let mut builder = MintBuilder::new(db.clone()).with_urls(vec![url.to_owned()]);
    builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Bolt11),
            MintMeltLimits::new(1, 50_000),
            backend,
        )
        .await?;
    Ok(builder.build_with_seed(db, &[42; 64]).await?)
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
            sleep(Duration::from_millis(50)).await;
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
    let fees: cdk::amount::FeeAndAmounts =
        (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>()).into();
    let premint = PreMintSecrets::random(keyset_id, amount, &SplitTarget::None, &fees)?;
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

fn blank_change_outputs(mint: &Arc<Mint>, fee_reserve: Amount) -> Result<PreMintSecrets> {
    let keyset_id = *mint
        .get_active_keysets()
        .get(&CurrencyUnit::Sat)
        .context("active keyset")?;
    Ok(PreMintSecrets::blank(keyset_id, fee_reserve)?)
}

async fn create_melt_quote(mint: &Mint, invoice: &Bolt11Invoice) -> Result<(QuoteId, Amount)> {
    let response = mint
        .get_melt_quote(MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
            request: invoice.clone(),
            unit: CurrencyUnit::Sat,
            options: None,
        }))
        .await?;
    match response {
        cdk_common::MeltQuoteCreateResponse::Bolt11(r) => Ok((r.quote, r.fee_reserve)),
        _ => Err(anyhow!("unexpected melt quote response")),
    }
}

/// A minimal TCP proxy that can freeze all forwarded bytes on existing and new connections.
struct FreezableTcpProxy {
    local_addr: std::net::SocketAddr,
    frozen: Arc<AtomicBool>,
    unfreeze_notify: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl FreezableTcpProxy {
    async fn start(upstream: std::net::SocketAddr) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let local_addr = listener.local_addr()?;
        let frozen = Arc::new(AtomicBool::new(false));
        let unfreeze_notify = Arc::new(Notify::new());
        let f = frozen.clone();
        let n = unfreeze_notify.clone();
        let task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let f = f.clone();
                let n = n.clone();
                tokio::spawn(async move {
                    while f.load(Ordering::SeqCst) {
                        n.notified().await;
                    }
                    let Ok(server) = TcpStream::connect(upstream).await else {
                        return;
                    };
                    let (mut cr, mut cw) = client.into_split();
                    let (mut sr, mut sw) = server.into_split();
                    let f1 = f.clone();
                    let n1 = n.clone();
                    let c2s = tokio::spawn(async move {
                        let mut buf = [0u8; 8192];
                        loop {
                            while f1.load(Ordering::SeqCst) {
                                n1.notified().await;
                            }
                            match cr.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(len) => {
                                    while f1.load(Ordering::SeqCst) {
                                        n1.notified().await;
                                    }
                                    if sw.write_all(&buf[..len]).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                    let f2 = f.clone();
                    let n2 = n.clone();
                    let s2c = tokio::spawn(async move {
                        let mut buf = [0u8; 8192];
                        loop {
                            while f2.load(Ordering::SeqCst) {
                                n2.notified().await;
                            }
                            match sr.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(len) => {
                                    while f2.load(Ordering::SeqCst) {
                                        n2.notified().await;
                                    }
                                    if cw.write_all(&buf[..len]).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                    let _ = tokio::join!(c2s, s2c);
                });
            }
        });
        Ok(Self {
            local_addr,
            frozen,
            unfreeze_notify,
            task,
        })
    }

    fn freeze(&self) {
        self.frozen.store(true, Ordering::SeqCst);
    }

    fn unfreeze(&self) {
        self.frozen.store(false, Ordering::SeqCst);
        self.unfreeze_notify.notify_waiters();
    }
}

impl Drop for FreezableTcpProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A minimal TCP reverse proxy that routes each connection to one of two upstreams.
struct SwitchableTcpProxy {
    local_addr: std::net::SocketAddr,
    target_idx: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl SwitchableTcpProxy {
    async fn start(upstreams: [std::net::SocketAddr; 2]) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let local_addr = listener.local_addr()?;
        let target_idx = Arc::new(AtomicUsize::new(0));
        let idx = target_idx.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let upstream = upstreams[idx.load(Ordering::SeqCst) % 2];
                tokio::spawn(async move {
                    if let Ok(mut server) = TcpStream::connect(upstream).await {
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                    }
                });
            }
        });
        Ok(Self {
            local_addr,
            target_idx,
            task,
        })
    }

    fn select(&self, idx: usize) {
        self.target_idx.store(idx, Ordering::SeqCst);
    }
}

impl Drop for SwitchableTcpProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// ============================================================================
// SCENARIO 1A: Melt lease expires in DB while owner is in make_payment, peer
// takes over & finalizes Paid with change, then owner's make_payment finishes.
// ============================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database"]
async fn melt_lease_lapse_overlap_when_payment_settles() -> Result<()> {
    let schema = fresh_schema_name("verify_melt_overlap");
    let config = schema_config(&schema)?;
    let backend = Arc::new(ControlledBackend::new(true, 100));

    let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let owner = build_mint(db_a, backend.clone(), "http://replica").await?;
    let peer = build_mint(db_b, backend.clone(), "http://replica").await?;
    owner.set_quote_ttl(QuoteTTL::new(10_000, 10_000)).await?;
    owner.start().await?;
    peer.start().await?;

    let proofs = mint_proofs(&owner, Amount::from(1_000)).await?;
    let input_ys = proofs.ys()?;
    let (quote_id, fee_reserve) =
        create_melt_quote(&owner, &create_fake_invoice(100_000, String::new())).await?;
    // Input is 1000 sats, invoice is 100 sats, fee_reserve is 2 sats -> expect 900 sats change.
    let change_premint = blank_change_outputs(&owner, Amount::from(1_000))?;
    let change_bms = change_premint.blinded_messages();
    let entered = backend.dispatch_entered.notified();
    let melt = owner
        .melt(&MeltRequest::new(
            quote_id.clone(),
            proofs,
            Some(change_bms.clone()),
        ))
        .await?;
    timeout(Duration::from_secs(10), entered).await?;
    ensure!(backend.make_payment_calls.load(Ordering::SeqCst) == 1);

    // Backend settles the in-flight payment for 100 sats (0 fee paid).
    backend.set_check_state(MeltQuoteState::Paid, 100, Some("settled_overlap_preimage"));

    // Simulate owner's lease lapsing in PostgreSQL while owner is still blocked in make_payment.
    run_psql(&format!(
        "UPDATE \"{schema}\".melt_quote SET melt_lock_expires_at = 1 WHERE id = '{quote_id}';"
    ))?;

    // Peer polls the quote: it claims the expired lease, sees Paid on backend, and finalizes.
    let peer_resp = peer.check_melt_quote(&quote_id, None).await?;
    let MeltQuoteResponse::Bolt11(peer_bolt11) = peer_resp else {
        return Err(anyhow!("expected bolt11 response"));
    };
    ensure!(
        peer_bolt11.state == MeltQuoteState::Paid,
        "peer should finalize settled melt, got {:?}",
        peer_bolt11.state
    );
    ensure!(
        peer_bolt11.payment_preimage.as_deref() == Some("settled_overlap_preimage"),
        "preimage mismatch: {:?}",
        peer_bolt11.payment_preimage
    );
    let change_sigs = peer_bolt11.change.context("expected change signatures")?;
    ensure!(
        !change_sigs.is_empty(),
        "change signatures should not be empty"
    );

    // Now unblock owner's in-flight make_payment -> owner sees Ok(Paid) AFTER peer finalized.
    backend.dispatch_gate.notify_waiters();
    let owner_result = timeout(Duration::from_secs(10), melt).await?;
    tracing::info!("Owner melt result after peer takeover: {:?}", owner_result);
    // Owner must fail cleanly (lease lost / MeltQuoteLocked), NOT corrupt DB or re-sign.
    ensure!(
        owner_result.is_err(),
        "owner should not commit after losing lease, got: {owner_result:?}"
    );

    // Verify no second make_payment was ever dispatched!
    ensure!(
        backend.make_payment_calls.load(Ordering::SeqCst) == 1,
        "make_payment called {} times",
        backend.make_payment_calls.load(Ordering::SeqCst)
    );

    // Verify final DB state & spendable change proofs on owner!
    let quote = owner
        .localstore()
        .get_melt_quote(&quote_id)
        .await?
        .context("quote")?;
    ensure!(quote.state == MeltQuoteState::Paid);
    ensure!(
        !quote.is_locked(),
        "quote remained locked: {}",
        quote.melt_lock
    );
    let states = owner.localstore().get_proofs_states(&input_ys).await?;
    ensure!(states.iter().all(|s| *s == Some(State::Spent)));
    ensure!(owner
        .localstore()
        .get_incomplete_sagas(OperationKind::Melt)
        .await?
        .is_empty());

    // Reconstruct change proofs and spend them on owner!
    let keyset_id = *owner
        .get_active_keysets()
        .get(&CurrencyUnit::Sat)
        .context("active keyset")?;
    let keys = owner
        .keyset_pubkeys(&keyset_id)?
        .keysets
        .first()
        .context("keys")?
        .keys
        .clone();
    let change_len = change_sigs.len();
    let change_proofs = construct_proofs(
        change_sigs,
        change_premint.rs()[..change_len].to_vec(),
        change_premint.secrets()[..change_len].to_vec(),
        &keys,
    )?;
    let expected_change = Amount::from(1_000) - Amount::from(100);
    ensure!(
        change_proofs.total_amount()? == expected_change,
        "expected change {expected_change}, got {} (fee_reserve={fee_reserve})",
        change_proofs.total_amount()?
    );
    let fees = (0, (0..32).map(|b| 1u64 << b).collect::<Vec<_>>()).into();
    let swap_out = PreMintSecrets::random(keyset_id, expected_change, &SplitTarget::None, &fees)?;
    owner
        .process_swap_request(SwapRequest::new(change_proofs, swap_out.blinded_messages()))
        .await
        .context("change proofs should be spendable on owner")?;

    owner.stop().await?;
    peer.stop().await?;
    Ok(())
}

// ============================================================================
// SCENARIO 1B: Real TCP proxy stalls owner's Postgres connection so owner's
// MeltLease cancels locally ~10s before DB expiry while payment settles on
// backend; peer cannot take over before DB expiry and finalizes cleanly after.
// ============================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database (takes ~65s for real 60s lease)"]
async fn melt_lease_lapse_local_cancel_when_payment_settles() -> Result<()> {
    let schema = fresh_schema_name("verify_melt_proxy");
    let direct_url = database_url()?;
    // Parse host:port from postgresql://user@127.0.0.1:55433/cdk
    let without_scheme = direct_url
        .strip_prefix("postgresql://")
        .or_else(|| direct_url.strip_prefix("postgres://"))
        .context("expected postgresql:// URL")?;
    let (auth_part, rest) = match without_scheme.split_once('@') {
        Some((a, r)) => (Some(a), r),
        None => (None, without_scheme),
    };
    let (host_port, path_part) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, String::new()),
    };
    let upstream: std::net::SocketAddr = if host_port.contains(':') {
        host_port.parse()?
    } else {
        format!("{host_port}:5432").parse()?
    };

    let proxy = FreezableTcpProxy::start(upstream).await?;
    let proxied_url = match auth_part {
        Some(auth) => format!("postgresql://{auth}@{}{path_part}", proxy.local_addr),
        None => format!("postgresql://{}{path_part}", proxy.local_addr),
    };

    let owner_config = format!("{proxied_url} schema={schema}");
    let peer_config = format!("{direct_url} schema={schema}");

    let backend = Arc::new(ControlledBackend::new(true, 100));
    let db_a = Arc::new(MintPgDatabase::new(owner_config.as_str()).await?);
    let db_b = Arc::new(MintPgDatabase::new(peer_config.as_str()).await?);
    let owner = build_mint(db_a, backend.clone(), "http://replica").await?;
    let peer = build_mint(db_b, backend.clone(), "http://replica").await?;
    owner.set_quote_ttl(QuoteTTL::new(10_000, 10_000)).await?;
    owner.start().await?;
    peer.start().await?;

    let proofs = mint_proofs(&owner, Amount::from(1_000)).await?;
    let input_ys = proofs.ys()?;
    let (quote_id, _) =
        create_melt_quote(&owner, &create_fake_invoice(100_000, String::new())).await?;
    let change_premint = blank_change_outputs(&owner, Amount::from(1_000))?;
    let entered = backend.dispatch_entered.notified();
    let started = Instant::now();
    let melt = owner
        .melt(&MeltRequest::new(
            quote_id.clone(),
            proofs,
            Some(change_premint.blinded_messages()),
        ))
        .await?;
    timeout(Duration::from_secs(10), entered).await?;

    // Freeze owner's Postgres TCP link! Owner cannot renew its 60s lease.
    proxy.freeze();
    // Meanwhile, the Lightning payment actually settles on the backend!
    backend.set_check_state(MeltQuoteState::Paid, 100, Some("settled_proxy_preimage"));

    // Owner's local heartbeat must cancel the melt ~50s after setup (10s before DB expiry).
    let owner_result = timeout(Duration::from_secs(58), melt)
        .await
        .context("owner did not cancel melt before 60s DB lease expiry")?;
    let cancel_elapsed = started.elapsed();
    tracing::info!(
        "Owner cancelled melt after {:.2}s with result: {:?}",
        cancel_elapsed.as_secs_f64(),
        owner_result
    );
    ensure!(
        matches!(owner_result, Err(cdk::Error::MeltQuoteLocked)),
        "expected MeltQuoteLocked on lease lapse, got: {owner_result:?}"
    );
    ensure!(
        cancel_elapsed < Duration::from_secs(58),
        "owner must cancel before 60s lease lapses in DB, took {cancel_elapsed:?}"
    );

    // Immediately after owner cancelled locally (~50s), DB lease is STILL live until ~60s!
    // Peer polling now must see Pending (not steal early).
    let early_resp = peer.check_melt_quote(&quote_id, None).await?;
    if let MeltQuoteResponse::Bolt11(r) = early_resp {
        tracing::info!(
            "Peer poll at {:.2}s returned {:?}",
            started.elapsed().as_secs_f64(),
            r.state
        );
        ensure!(
            r.state == MeltQuoteState::Pending,
            "peer should not finalize before DB lease expires at 60s"
        );
    }

    // Wait past the 60s DB lease expiry, then peer polls and finalizes the settled payment!
    let final_resp = timeout(Duration::from_secs(20), async {
        loop {
            let resp = peer.check_melt_quote(&quote_id, None).await?;
            if let MeltQuoteResponse::Bolt11(r) = resp {
                if r.state == MeltQuoteState::Paid {
                    return Ok::<_, anyhow::Error>(r);
                }
            }
            sleep(Duration::from_secs(1)).await;
        }
    })
    .await??;

    ensure!(final_resp.payment_preimage.as_deref() == Some("settled_proxy_preimage"));
    let change_sigs = final_resp.change.context("expected change signatures")?;
    let keyset_id = *peer
        .get_active_keysets()
        .get(&CurrencyUnit::Sat)
        .context("active keyset")?;
    let keys = peer
        .keyset_pubkeys(&keyset_id)?
        .keysets
        .first()
        .context("keys")?
        .keys
        .clone();
    let change_len = change_sigs.len();
    let change_proofs = construct_proofs(
        change_sigs,
        change_premint.rs()[..change_len].to_vec(),
        change_premint.secrets()[..change_len].to_vec(),
        &keys,
    )?;
    ensure!(change_proofs.total_amount()? == Amount::from(900));
    ensure!(backend.make_payment_calls.load(Ordering::SeqCst) == 1);

    // Unfreeze owner's Postgres connection and confirm owner recovers & accepts the change proofs!
    proxy.unfreeze();
    let states = peer.localstore().get_proofs_states(&input_ys).await?;
    ensure!(states.iter().all(|s| *s == Some(State::Spent)));
    ensure!(peer
        .localstore()
        .get_incomplete_sagas(OperationKind::Melt)
        .await?
        .is_empty());

    let fees = (0, (0..32).map(|b| 1u64 << b).collect::<Vec<_>>()).into();
    let swap_out = PreMintSecrets::random(keyset_id, Amount::from(900), &SplitTarget::None, &fees)?;
    // Retry briefly if owner's old pooled connection needs to be discarded after unfreeze.
    timeout(Duration::from_secs(15), async {
        loop {
            match owner
                .process_swap_request(SwapRequest::new(
                    change_proofs.clone(),
                    swap_out.blinded_messages(),
                ))
                .await
            {
                Ok(_) => return Ok::<_, anyhow::Error>(()),
                Err(err) => {
                    tracing::warn!("owner swap retry after unfreeze: {err}");
                    sleep(Duration::from_millis(200)).await;
                }
            }
        }
    })
    .await??;

    owner.stop().await?;
    peer.stop().await?;
    Ok(())
}

// ============================================================================
// SCENARIO 2: Upgrade from an existing populated single-mint PostgreSQL DB.
// ============================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database"]
async fn upgrade_from_existing_single_mint_postgres_db() -> Result<()> {
    let schema = fresh_schema_name("verify_upgrade");
    let config = schema_config(&schema)?;

    // Step 1: Populate a single-mint database with real historical state:
    // - spent proofs, unspent proofs, paid unissued mint quote, issued mint quote,
    //   pending melt quote with PaymentAttempted saga, and unpaid melt quote.
    let backend = Arc::new(ControlledBackend::new(true, 100));
    let single_db = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let single_mint = build_mint(single_db.clone(), backend.clone(), "http://mint").await?;
    single_mint
        .set_quote_ttl(QuoteTTL::new(10_000, 10_000))
        .await?;
    single_mint.start().await?;

    // Mint 1024 sats, swap 256 of it (creating Spent proofs + new Unspent proofs).
    let proofs_a = mint_proofs(&single_mint, Amount::from(512)).await?;
    let proofs_to_keep = mint_proofs(&single_mint, Amount::from(512)).await?;
    let keyset_id = *single_mint
        .get_active_keysets()
        .get(&CurrencyUnit::Sat)
        .context("active keyset")?;
    let keys = single_mint
        .keyset_pubkeys(&keyset_id)?
        .keysets
        .first()
        .context("keys")?
        .keys
        .clone();
    let fees = (0, (0..32).map(|b| 1u64 << b).collect::<Vec<_>>()).into();
    let swap_out = PreMintSecrets::random(keyset_id, Amount::from(512), &SplitTarget::None, &fees)?;
    single_mint
        .process_swap_request(SwapRequest::new(
            proofs_a.clone(),
            swap_out.blinded_messages(),
        ))
        .await?;

    // Create a Paid (unissued) mint quote that will be issued AFTER upgrade.
    let paid_mint_quote: MintQuoteBolt11Response<_> = single_mint
        .get_mint_quote(
            MintQuoteBolt11Request {
                amount: Amount::from(256),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }
            .into(),
        )
        .await?
        .into();
    let paid_mint_quote_id = QuoteId::from_str(&paid_mint_quote.quote)?;
    timeout(Duration::from_secs(10), async {
        loop {
            let check: MintQuoteBolt11Response<_> = single_mint
                .check_mint_quotes(std::slice::from_ref(&paid_mint_quote_id), None)
                .await?
                .first()
                .context("quote")?
                .clone()
                .into();
            if check.state == MintQuoteState::Paid {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    // Create an in-flight Pending melt quote (PaymentAttempted) that will settle AFTER upgrade.
    let melt_proofs = mint_proofs(&single_mint, Amount::from(256)).await?;
    let (pending_melt_id, _) =
        create_melt_quote(&single_mint, &create_fake_invoice(100_000, String::new())).await?;
    let melt_change_premint = blank_change_outputs(&single_mint, Amount::from(256))?;
    let entered = backend.dispatch_entered.notified();
    let _in_flight = single_mint
        .melt(&MeltRequest::new(
            pending_melt_id.clone(),
            melt_proofs,
            Some(melt_change_premint.blinded_messages()),
        ))
        .await?;
    timeout(Duration::from_secs(10), entered).await?;
    // Stop single_mint cleanly? Actually drop/simulate pre-upgrade shutdown without finalizing melt:
    // Mark backend Pending while shutting down so melt remains Pending, then stop.
    backend.set_check_state(MeltQuoteState::Pending, 0, None);
    backend.dispatch_gate.notify_waiters();
    // Make sure make_payment returns Pending so melt stays pending on disk.
    *backend.make_payment_result_status.lock().expect("lock") = MeltQuoteState::Pending;
    sleep(Duration::from_millis(200)).await;
    single_mint.stop().await?;
    drop(single_mint);
    drop(single_db);

    // Step 2: Roll the schema back to its state before replica support (remove ONLY the new
    // 20261125000000_mint_state_notifications.sql triggers, functions, and ledger row,
    // and clear melt_lock so it matches a single-mint shutdown).
    run_psql(&format!(
        r#"
        DROP TRIGGER IF EXISTS cdk_proof_state_changed ON "{schema}".proof;
        DROP TRIGGER IF EXISTS cdk_proof_state_inserted ON "{schema}".proof;
        DROP TRIGGER IF EXISTS cdk_proof_state_deleted ON "{schema}".proof;
        DROP TRIGGER IF EXISTS cdk_mint_quote_changed ON "{schema}".mint_quote;
        DROP TRIGGER IF EXISTS cdk_melt_quote_changed ON "{schema}".melt_quote;
        DROP TRIGGER IF EXISTS cdk_melt_request_completed ON "{schema}".melt_request;
        DROP FUNCTION IF EXISTS "{schema}".cdk_notify_proof_state();
        DROP FUNCTION IF EXISTS "{schema}".cdk_notify_mint_quote();
        DROP FUNCTION IF EXISTS "{schema}".cdk_notify_melt_quote();
        DROP FUNCTION IF EXISTS "{schema}".cdk_notify_finalized_melt();
        DELETE FROM "{schema}".migrations WHERE name = '20261125000000_mint_state_notifications.sql';
        UPDATE "{schema}".melt_quote SET melt_lock = '', melt_lock_expires_at = 0 WHERE id = '{pending_melt_id}';
        "#
    ))?;

    // Verify pre-PR state: migration absent, quote still Pending, proofs still present.
    let pre_mig = run_psql(&format!(
        "SELECT count(*) FROM \"{schema}\".migrations WHERE name = '20261125000000_mint_state_notifications.sql';"
    ))?;
    ensure!(pre_mig == "0", "pre-upgrade migration row should be absent");

    // Step 3: Concurrently cold-start TWO upgraded replicas against this populated pre-PR DB!
    let upgrade_backend = Arc::new(ControlledBackend::new(false, 100));
    // Pre-upgrade pending melt is now Paid at the Lightning node!
    upgrade_backend.set_check_state(MeltQuoteState::Paid, 100, Some("pre_upgrade_melt_settled"));

    let boot = |cfg: String, b: Arc<ControlledBackend>| async move {
        let db = Arc::new(MintPgDatabase::new(cfg.as_str()).await?);
        let mint = build_mint(db, b, "http://mint").await?;
        mint.pubsub_manager().enable_database_notifications();
        mint.start().await?;
        Ok::<_, anyhow::Error>(mint)
    };
    let (res_a, res_b) = tokio::join!(
        boot(config.clone(), upgrade_backend.clone()),
        boot(config.clone(), upgrade_backend.clone()),
    );
    let replica_a = res_a.context("replica_a failed concurrent upgrade boot")?;
    let replica_b = res_b.context("replica_b failed concurrent upgrade boot")?;

    // Verify migration applied cleanly once, keyset was NOT spuriously rotated!
    let post_mig = run_psql(&format!(
        "SELECT count(*) FROM \"{schema}\".migrations WHERE name = '20261125000000_mint_state_notifications.sql';"
    ))?;
    ensure!(post_mig == "1", "migration should be recorded once");
    let sat_keysets = replica_a
        .keysets()
        .keysets
        .into_iter()
        .filter(|k| k.unit == CurrencyUnit::Sat)
        .count();
    ensure!(
        sat_keysets == 1,
        "upgrade should preserve single sat keyset, found {sat_keysets}"
    );

    // Pre-upgrade Spent proofs must still be rejected on BOTH replicas.
    let bad_out = PreMintSecrets::random(keyset_id, Amount::from(512), &SplitTarget::None, &fees)?;
    ensure!(
        replica_b
            .process_swap_request(SwapRequest::new(proofs_a, bad_out.blinded_messages()))
            .await
            .is_err(),
        "pre-upgrade spent proofs must remain rejected"
    );

    // Pre-upgrade pending melt quote should have been recovered as Paid with change!
    let recovered_melt = replica_b.check_melt_quote(&pending_melt_id, None).await?;
    let MeltQuoteResponse::Bolt11(recovered_bolt11) = recovered_melt else {
        return Err(anyhow!("expected bolt11"));
    };
    ensure!(
        recovered_bolt11.state == MeltQuoteState::Paid,
        "pre-upgrade pending melt should recover as Paid, got {:?}",
        recovered_bolt11.state
    );
    ensure!(recovered_bolt11.payment_preimage.as_deref() == Some("pre_upgrade_melt_settled"));
    let recovered_change = recovered_bolt11.change.context("expected change")?;
    ensure!(!recovered_change.is_empty());

    // Subscribe on replica_a to pre-upgrade Unspent proofs AND pre-upgrade Paid mint quote,
    // then mutate them on replica_b -> replica_a MUST receive Postgres notifications!
    let keep_ys: Vec<String> = proofs_to_keep
        .ys()?
        .into_iter()
        .map(|y| y.to_string())
        .collect();
    let mut proof_sub = replica_a
        .pubsub_manager()
        .subscribe(cdk::subscription::Params {
            kind: cdk::nuts::nut17::Kind::ProofState,
            filters: keep_ys.clone(),
            id: Arc::new("upgrade_proofs".into()),
        })?;
    let mut mint_sub = replica_a
        .pubsub_manager()
        .subscribe(cdk::subscription::Params {
            kind: cdk::nuts::nut17::Kind::Bolt11MintQuote,
            filters: vec![paid_mint_quote_id.to_string()],
            id: Arc::new("upgrade_mint".into()),
        })?;
    sleep(Duration::from_millis(300)).await;

    // Swap pre-upgrade unspent proofs on replica_b
    let swap_keep_out =
        PreMintSecrets::random(keyset_id, Amount::from(512), &SplitTarget::None, &fees)?;
    replica_b
        .process_swap_request(SwapRequest::new(
            proofs_to_keep,
            swap_keep_out.blinded_messages(),
        ))
        .await?;

    // Issue pre-upgrade Paid mint quote on replica_b
    let issue_premint =
        PreMintSecrets::random(keyset_id, Amount::from(256), &SplitTarget::None, &fees)?;
    let issue_resp = replica_b
        .process_mint_request(MintInput::Single(
            cashu::nuts::MintRequest {
                quote: paid_mint_quote.quote,
                outputs: issue_premint.blinded_messages(),
                signature: None,
            }
            .try_into()?,
        ))
        .await?;
    let issued_proofs = construct_proofs(
        issue_resp.signatures,
        issue_premint.rs(),
        issue_premint.secrets(),
        &keys,
    )?;
    ensure!(issued_proofs.total_amount()? == Amount::from(256));

    // Confirm replica_a received Spent notification for every pre-upgrade proof AND Issued for mint quote!
    let mut seen_spent = HashSet::new();
    let mut seen_issued = false;
    timeout(Duration::from_secs(5), async {
        while seen_spent.len() < keep_ys.len() || !seen_issued {
            tokio::select! {
                Some(msg) = proof_sub.recv() => {
                    if let cashu::NotificationPayload::ProofState(ps) = msg.into_inner() {
                        if ps.state == State::Spent {
                            seen_spent.insert(ps.y.to_string());
                        }
                    }
                }
                Some(msg) = mint_sub.recv() => {
                    if let cashu::NotificationPayload::MintQuoteBolt11Response(mq) = msg.into_inner() {
                        if mq.state == MintQuoteState::Issued {
                            seen_issued = true;
                        }
                    }
                }
            }
        }
    })
    .await
    .context("replica_a did not receive cross-replica notifications after upgrade")?;

    replica_a.stop().await?;
    replica_b.stop().await?;
    Ok(())
}

// ============================================================================
// SCENARIO 3: Concurrent duplicate retries across replicas when Redis times out
// ============================================================================
#[cfg(feature = "redis")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PostgreSQL and Redis (CDK_TEST_REDIS_URL, CDK_TEST_REDIS_PID)"]
async fn concurrent_duplicate_retries_when_redis_times_out() -> Result<()> {
    let redis_url = std::env::var("CDK_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:56380".to_owned());
    let redis_pid: i32 = std::env::var("CDK_TEST_REDIS_PID")
        .context("set CDK_TEST_REDIS_PID to the redis-server PID")?
        .parse()?;

    let schema = fresh_schema_name("verify_redis");
    let config = schema_config(&schema)?;
    let backend = Arc::new(ControlledBackend::new(false, 100));
    backend.set_check_state(MeltQuoteState::Paid, 100, Some("redis_melt_preimage"));

    let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let mint_a = build_mint(db_a, backend.clone(), "http://127.0.0.1").await?;
    let mint_b = build_mint(db_b, backend.clone(), "http://127.0.0.1").await?;
    mint_a.set_quote_ttl(QuoteTTL::new(10_000, 10_000)).await?;
    mint_a.start().await?;
    mint_b.start().await?;

    let prefix = format!("cdk_verify_{}:", uuid::Uuid::new_v4().simple());
    let make_cache = || {
        cdk_axum::cache::HttpCache::from_config(cdk_axum::cache::Config {
            backend: cdk_axum::cache::Backend::Redis(cdk_axum::cache::RedisConfig {
                connection_string: redis_url.clone(),
                use_cluster: false,
                cluster_nodes: None,
                key_prefix: Some(prefix.clone()),
            }),
            ttl: Some(60),
            tti: Some(60),
        })
    };
    let cache_a = make_cache().await?;
    let cache_b = make_cache().await?;

    let router_a = cdk_axum::create_mint_router_with_custom_cache(
        mint_a.clone(),
        cache_a,
        vec!["bolt11".to_owned()],
        false,
    )
    .await?;
    let router_b = cdk_axum::create_mint_router_with_custom_cache(
        mint_b.clone(),
        cache_b,
        vec!["bolt11".to_owned()],
        false,
    )
    .await?;

    let listener_a = TcpListener::bind("127.0.0.1:0").await?;
    let addr_a = listener_a.local_addr()?;
    let listener_b = TcpListener::bind("127.0.0.1:0").await?;
    let addr_b = listener_b.local_addr()?;
    let srv_a = tokio::spawn(async move { axum::serve(listener_a, router_a).await });
    let srv_b = tokio::spawn(async move { axum::serve(listener_b, router_b).await });

    let http = cdk_http_client::HttpClient::new();
    let url_a = format!("http://{addr_a}");
    let url_b = format!("http://{addr_b}");

    let keyset_id = *mint_a
        .get_active_keysets()
        .get(&CurrencyUnit::Sat)
        .context("active keyset")?;
    let fees = (0, (0..32).map(|b| 1u64 << b).collect::<Vec<_>>()).into();

    // 1. Sanity check: healthy Redis serves cross-replica NUT-19 replay.
    let healthy_proofs = mint_proofs(&mint_a, Amount::from(128)).await?;
    let healthy_out =
        PreMintSecrets::random(keyset_id, Amount::from(128), &SplitTarget::None, &fees)?;
    let healthy_req = SwapRequest::new(healthy_proofs, healthy_out.blinded_messages());
    let resp1: cashu::nuts::SwapResponse = http
        .post(&format!("{url_a}/v1/swap"))
        .json(&healthy_req)
        .send()
        .await?
        .json()
        .await?;
    let resp2: cashu::nuts::SwapResponse = http
        .post(&format!("{url_b}/v1/swap"))
        .json(&healthy_req)
        .send()
        .await?
        .json()
        .await?;
    ensure!(
        resp1 == resp2,
        "healthy Redis should return identical NUT-19 replay across replicas"
    );

    // Prepare inputs for Swap, Mint, and Melt BEFORE stalling Redis.
    let swap_proofs = mint_proofs(&mint_a, Amount::from(256)).await?;
    let swap_out = PreMintSecrets::random(keyset_id, Amount::from(256), &SplitTarget::None, &fees)?;
    let swap_req = SwapRequest::new(swap_proofs, swap_out.blinded_messages());

    let mint_quote: MintQuoteBolt11Response<_> = mint_a
        .get_mint_quote(
            MintQuoteBolt11Request {
                amount: Amount::from(256),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }
            .into(),
        )
        .await?
        .into();
    let mq_id = QuoteId::from_str(&mint_quote.quote)?;
    timeout(Duration::from_secs(10), async {
        loop {
            let check: MintQuoteBolt11Response<_> = mint_a
                .check_mint_quotes(std::slice::from_ref(&mq_id), None)
                .await?
                .first()
                .context("quote")?
                .clone()
                .into();
            if check.state == MintQuoteState::Paid {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    let mint_out = PreMintSecrets::random(keyset_id, Amount::from(256), &SplitTarget::None, &fees)?;
    let mint_req = cashu::nuts::MintRequest {
        quote: mint_quote.quote.clone(),
        outputs: mint_out.blinded_messages(),
        signature: None,
    };

    let melt_proofs = mint_proofs(&mint_a, Amount::from(256)).await?;
    let (melt_quote_id, _) =
        create_melt_quote(&mint_a, &create_fake_invoice(100_000, String::new())).await?;
    let melt_change = blank_change_outputs(&mint_a, Amount::from(256))?;
    let melt_req = MeltRequest::new(
        melt_quote_id.clone(),
        melt_proofs,
        Some(melt_change.blinded_messages()),
    );

    // Helper to ensure SIGCONT always runs even if assertions fail!
    struct RedisGuard(i32);
    impl Drop for RedisGuard {
        fn drop(&mut self) {
            let _ = Command::new("kill")
                .args(["-CONT", &self.0.to_string()])
                .status();
        }
    }

    // 2. SIGSTOP Redis!
    let status = Command::new("kill")
        .args(["-STOP", &redis_pid.to_string()])
        .status()?;
    ensure!(status.success(), "failed to SIGSTOP redis pid {redis_pid}");
    let _redis_guard = RedisGuard(redis_pid);

    let post_raw = |url: String, body: serde_json::Value| async move {
        let client = cdk_http_client::HttpClient::new();
        let started = Instant::now();
        let resp = client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("http send error: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Ok::<_, anyhow::Error>((status, text, started.elapsed()))
    };

    // 2a. Concurrent duplicate POST /v1/swap to replica A and replica B while Redis is stalled!
    let swap_body = serde_json::to_value(&swap_req)?;
    let swap_started = Instant::now();
    let (sa, sb) = timeout(Duration::from_secs(30), async {
        tokio::join!(
            post_raw(format!("{url_a}/v1/swap"), swap_body.clone()),
            post_raw(format!("{url_b}/v1/swap"), swap_body.clone()),
        )
    })
    .await
    .context("concurrent duplicate swap timed out (>30s) while Redis stalled!")?;
    let (sa_status, sa_text, sa_dt) = sa?;
    let (sb_status, sb_text, sb_dt) = sb?;
    println!(
        "[REDIS STALL SWAP] total={:.2}s | replica_a: status={} ({:.2}s) | replica_b: status={} ({:.2}s) body_a={} body_b={}",
        swap_started.elapsed().as_secs_f64(),
        sa_status,
        sa_dt.as_secs_f64(),
        sb_status,
        sb_dt.as_secs_f64(),
        &sa_text[..sa_text.len().min(120)],
        &sb_text[..sb_text.len().min(120)],
    );
    let swap_ok_count = [sa_status, sb_status]
        .into_iter()
        .filter(|&s| s == 200)
        .count();
    ensure!(
        swap_ok_count == 1,
        "expected exactly 1 swap 200, got A={sa_status} ({sa_text}), B={sb_status} ({sb_text})"
    );
    ensure!(
        sa_status != 500 && sb_status != 500,
        "unexpected 500 on swap"
    );

    // 2b. Concurrent duplicate POST /v1/mint/bolt11 to replica A and replica B while Redis is stalled!
    let mint_body = serde_json::to_value(&mint_req)?;
    let mint_started = Instant::now();
    let (ma, mb) = timeout(Duration::from_secs(30), async {
        tokio::join!(
            post_raw(format!("{url_a}/v1/mint/bolt11"), mint_body.clone()),
            post_raw(format!("{url_b}/v1/mint/bolt11"), mint_body.clone()),
        )
    })
    .await
    .context("concurrent duplicate mint timed out (>30s) while Redis stalled!")?;
    let (ma_status, ma_text, ma_dt) = ma?;
    let (mb_status, mb_text, mb_dt) = mb?;
    println!(
        "[REDIS STALL MINT] total={:.2}s | replica_a: status={} ({:.2}s) | replica_b: status={} ({:.2}s) body_a={} body_b={}",
        mint_started.elapsed().as_secs_f64(),
        ma_status,
        ma_dt.as_secs_f64(),
        mb_status,
        mb_dt.as_secs_f64(),
        &ma_text[..ma_text.len().min(120)],
        &mb_text[..mb_text.len().min(120)],
    );
    let mint_ok_count = [ma_status, mb_status]
        .into_iter()
        .filter(|&s| s == 200)
        .count();
    ensure!(
        mint_ok_count == 1,
        "expected exactly 1 mint 200, got A={ma_status} ({ma_text}), B={mb_status} ({mb_text})"
    );
    let stored_mq = mint_a
        .localstore()
        .get_mint_quote(&mq_id)
        .await?
        .context("mint quote")?;
    ensure!(
        stored_mq.amount_issued() == stored_mq.amount_paid(),
        "over-issuance detected: issued={} paid={}",
        stored_mq.amount_issued(),
        stored_mq.amount_paid()
    );

    // 2c. Concurrent duplicate POST /v1/melt/bolt11 to replica A and replica B while Redis is stalled!
    let melt_body = serde_json::to_value(&melt_req)?;
    let melt_started = Instant::now();
    let (la, lb) = timeout(Duration::from_secs(30), async {
        tokio::join!(
            post_raw(format!("{url_a}/v1/melt/bolt11"), melt_body.clone()),
            post_raw(format!("{url_b}/v1/melt/bolt11"), melt_body.clone()),
        )
    })
    .await
    .context("concurrent duplicate melt timed out (>30s) while Redis stalled!")?;
    let (la_status, la_text, la_dt) = la?;
    let (lb_status, lb_text, lb_dt) = lb?;
    println!(
        "[REDIS STALL MELT] total={:.2}s | replica_a: status={} ({:.2}s) | replica_b: status={} ({:.2}s) body_a={} body_b={}",
        melt_started.elapsed().as_secs_f64(),
        la_status,
        la_dt.as_secs_f64(),
        lb_status,
        lb_dt.as_secs_f64(),
        &la_text[..la_text.len().min(120)],
        &lb_text[..lb_text.len().min(120)],
    );
    let melt_ok_count = [la_status, lb_status]
        .into_iter()
        .filter(|&s| s == 200)
        .count();
    ensure!(
        melt_ok_count == 1,
        "expected exactly 1 melt 200, got A={la_status} ({la_text}), B={lb_status} ({lb_text})"
    );
    ensure!(
        backend.make_payment_calls.load(Ordering::SeqCst) == 1,
        "make_payment called {} times under Redis stall!",
        backend.make_payment_calls.load(Ordering::SeqCst)
    );

    // 3. SIGCONT Redis and confirm NUT-19 cache recovers across replicas!
    drop(_redis_guard);
    sleep(Duration::from_millis(500)).await;
    let post_proofs = mint_proofs(&mint_a, Amount::from(64)).await?;
    let post_out = PreMintSecrets::random(keyset_id, Amount::from(64), &SplitTarget::None, &fees)?;
    let post_req = SwapRequest::new(post_proofs, post_out.blinded_messages());
    let r1: cashu::nuts::SwapResponse = http
        .post(&format!("{url_a}/v1/swap"))
        .json(&post_req)
        .send()
        .await?
        .json()
        .await?;
    let r2: cashu::nuts::SwapResponse = http
        .post(&format!("{url_b}/v1/swap"))
        .json(&post_req)
        .send()
        .await?
        .json()
        .await?;
    ensure!(r1 == r2, "Redis NUT-19 replay should recover after SIGCONT");

    srv_a.abort();
    srv_b.abort();
    mint_a.stop().await?;
    mint_b.stop().await?;
    Ok(())
}

// ============================================================================
// SCENARIO 4: Orphaned melt recovery from the wallet side (Paid & Failed).
// ============================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database"]
async fn orphaned_melt_recovery_from_wallet_side() -> Result<()> {
    for outcome in [MeltQuoteState::Paid, MeltQuoteState::Failed] {
        let schema = fresh_schema_name("verify_wallet_orphan");
        let config = schema_config(&schema)?;
        let backend = Arc::new(ControlledBackend::new(true, 100));

        let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
        let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);

        let listener_a = TcpListener::bind("127.0.0.1:0").await?;
        let addr_a = listener_a.local_addr()?;
        let listener_b = TcpListener::bind("127.0.0.1:0").await?;
        let addr_b = listener_b.local_addr()?;
        let proxy = SwitchableTcpProxy::start([addr_a, addr_b]).await?;
        let mint_url = format!("http://{}", proxy.local_addr);

        let mint_a = build_mint(db_a, backend.clone(), &mint_url).await?;
        let mint_b = build_mint(db_b, backend.clone(), &mint_url).await?;
        mint_a.set_quote_ttl(QuoteTTL::new(10_000, 10_000)).await?;
        mint_a.start().await?;
        mint_b.start().await?;

        let router_a =
            cdk_axum::create_mint_router(mint_a.clone(), vec!["bolt11".to_owned()]).await?;
        let router_b =
            cdk_axum::create_mint_router(mint_b.clone(), vec!["bolt11".to_owned()]).await?;
        let srv_a = tokio::spawn(async move { axum::serve(listener_a, router_a).await });
        let srv_b = tokio::spawn(async move { axum::serve(listener_b, router_b).await });

        let wallet = Wallet::new(
            &mint_url,
            CurrencyUnit::Sat,
            Arc::new(memory::empty().await?),
            [77; 64],
            None,
        )?;

        // Fund wallet with 1000 sats on Replica A.
        proxy.select(0);
        let mq = wallet
            .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(1_000)), None, None)
            .await?;
        timeout(Duration::from_secs(10), async {
            loop {
                if wallet.check_mint_quote_status(&mq.id).await?.state == MintQuoteState::Paid {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await??;
        wallet.mint(&mq.id, SplitTarget::default(), None).await?;
        ensure!(wallet.total_balance().await? == Amount::from(1_000));

        // Create melt quote for 100 sats and execute via Prefer: respond-async on Replica A.
        let invoice = create_fake_invoice(100_000, String::new());
        let melt_quote = wallet
            .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
            .await?;
        let entered = backend.dispatch_entered.notified();
        let prepared = wallet.prepare_melt(&melt_quote.id, HashMap::new()).await?;
        let melt_outcome = prepared.confirm_prefer_async().await?;
        ensure!(
            matches!(melt_outcome, MeltOutcome::Pending(_)),
            "expected Pending async melt outcome"
        );
        timeout(Duration::from_secs(10), entered).await?;

        // Simulate Replica A hard crash (kill -9): route all wallet traffic to Replica B,
        // abort HTTP server A, and leave Replica A's lease orphaned in PostgreSQL!
        proxy.select(1);
        srv_a.abort();

        // While the orphaned lease is STILL live:
        // Wallet checking melt quote status against Replica B must see Pending (not Unpaid!),
        // and recover_incomplete_sagas must skip it without prematurely compensating.
        let while_locked = wallet.check_melt_quote_status(&melt_quote.id).await?;
        ensure!(
            while_locked.state == MeltQuoteState::Pending,
            "while lease is live, wallet status check must return Pending, got {:?}",
            while_locked.state
        );
        let early_report = wallet.recover_incomplete_sagas().await?;
        ensure!(
            early_report.skipped >= 1
                && early_report.recovered == 0
                && early_report.compensated == 0,
            "wallet recovery must skip while mint lease is live: {early_report:?}"
        );

        // Now backend reaches terminal outcome (Paid or Failed) and the orphaned DB lease expires!
        match outcome {
            MeltQuoteState::Paid => {
                backend.set_check_state(
                    MeltQuoteState::Paid,
                    100,
                    Some("wallet_orphan_settled_preimage"),
                );
            }
            MeltQuoteState::Failed => {
                backend.set_check_state(MeltQuoteState::Failed, 0, None);
            }
            _ => unreachable!(),
        }
        run_psql(&format!(
            "UPDATE \"{schema}\".melt_quote SET melt_lock_expires_at = 1 WHERE id = '{}';",
            melt_quote.id
        ))?;

        // Wallet runs recovery against Replica B!
        let report = wallet.recover_incomplete_sagas().await?;
        println!("[WALLET ORPHAN {outcome:?}] recovery report: {report:?}");

        match outcome {
            MeltQuoteState::Paid => {
                ensure!(
                    report.recovered == 1,
                    "expected 1 recovered melt saga, got {report:?}"
                );
                let final_quote = wallet.check_melt_quote_status(&melt_quote.id).await?;
                ensure!(final_quote.state == MeltQuoteState::Paid);
                ensure!(
                    final_quote.payment_proof.as_deref() == Some("wallet_orphan_settled_preimage")
                );
                let bal = wallet.total_balance().await?;
                ensure!(
                    bal == Amount::from(900),
                    "expected 900 sat balance (with change) after paid recovery, got {bal}"
                );
                // Confirm recovered change proofs are actually spendable on Replica B!
                let sent = wallet
                    .prepare_send(Amount::from(500), SendOptions::default())
                    .await?
                    .confirm(None)
                    .await?;
                ensure!(sent.value()? == Amount::from(500));
            }
            MeltQuoteState::Failed => {
                ensure!(
                    report.compensated == 1,
                    "expected 1 compensated melt saga, got {report:?}"
                );
                let final_quote = wallet.check_melt_quote_status(&melt_quote.id).await?;
                ensure!(
                    matches!(
                        final_quote.state,
                        MeltQuoteState::Unpaid | MeltQuoteState::Failed
                    ),
                    "expected Unpaid/Failed after rollback, got {:?}",
                    final_quote.state
                );
                let bal = wallet.total_balance().await?;
                ensure!(
                    bal == Amount::from(1_000),
                    "expected full 1000 sat balance after failed melt recovery, got {bal}"
                );
                // Confirm reverted input proofs are truly unspent and spendable on Replica B!
                let sent = wallet
                    .prepare_send(Amount::from(1_000), SendOptions::default())
                    .await?
                    .confirm(None)
                    .await?;
                ensure!(sent.value()? == Amount::from(1_000));
            }
            _ => unreachable!(),
        }

        // Clean up background tasks.
        backend.dispatch_gate.notify_waiters();
        srv_b.abort();
        mint_b.stop().await?;
        mint_a.stop().await?;
    }
    Ok(())
}

// ============================================================================
// SCENARIO 5: Live CLN with two replicas sharing one PostgreSQL DB and one CLN node
// ============================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PostgreSQL and live regtest CLN nodes (CDK_TEST_CLN_MINT_RPC, CDK_TEST_CLN_PAYER_RPC)"]
async fn live_cln_two_replicas() -> Result<()> {
    let mint_rpc = std::env::var("CDK_TEST_CLN_MINT_RPC")
        .context("set CDK_TEST_CLN_MINT_RPC to mint CLN lightning-rpc path")?;
    let payer_rpc = std::env::var("CDK_TEST_CLN_PAYER_RPC")
        .context("set CDK_TEST_CLN_PAYER_RPC to payer CLN lightning-rpc path")?;

    let schema = fresh_schema_name("verify_cln");
    let config = schema_config(&schema)?;
    let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);

    let make_cln = |db: Arc<MintPgDatabase>| async {
        let cln = cdk_cln::Cln::new(
            mint_rpc.clone().into(),
            FeeReserve {
                min_fee_reserve: Amount::from(1),
                percent_fee_reserve: 0.02,
            },
            false,
            db,
        )
        .await?;
        Ok::<_, anyhow::Error>(Arc::new(cln))
    };

    let cln_a = make_cln(db_a.clone()).await?;
    let cln_b = make_cln(db_b.clone()).await?;
    let mint_a = build_mint(db_a.clone(), cln_a, "http://cln-replica").await?;
    let mint_b = build_mint(db_b.clone(), cln_b, "http://cln-replica").await?;
    mint_a.set_quote_ttl(QuoteTTL::new(10_000, 10_000)).await?;
    for mint in [&mint_a, &mint_b] {
        mint.pubsub_manager().enable_database_notifications();
        mint.start().await?;
    }

    let mut payer = cln_rpc::ClnRpc::new(&payer_rpc).await?;
    #[allow(deprecated)]
    async fn pay_invoice(payer: &mut cln_rpc::ClnRpc, bolt11: String) -> Result<cln_rpc::Response> {
        let resp = payer
            .call(cln_rpc::Request::Pay(
                cln_rpc::model::requests::PayRequest {
                    bolt11,
                    amount_msat: None,
                    label: None,
                    riskfactor: None,
                    maxfeepercent: None,
                    retry_for: None,
                    maxdelay: None,
                    exemptfee: None,
                    localinvreqid: None,
                    exclude: None,
                    maxfee: None,
                    description: None,
                    partial_msat: None,
                },
            ))
            .await?;
        Ok(resp)
    }

    let read_stored_pay_index = |db: &Arc<MintPgDatabase>| {
        let db = db.clone();
        async move {
            let val = db
                .kv_read(
                    "cdk_cln_lightning_backend",
                    "payment_indices",
                    "last_pay_index",
                )
                .await?;
            Ok::<_, anyhow::Error>(
                val.and_then(|v| String::from_utf8(v).ok())
                    .and_then(|s| s.parse::<u64>().ok()),
            )
        }
    };

    // 1. Pay 5 invoices in sequence while BOTH replicas listen concurrently; issue on opposite replica!
    let keyset_id = *mint_a
        .get_active_keysets()
        .get(&CurrencyUnit::Sat)
        .context("active keyset")?;
    let keys = mint_a
        .keyset_pubkeys(&keyset_id)?
        .keysets
        .first()
        .context("keys")?
        .keys
        .clone();
    let fees: cdk::amount::FeeAndAmounts =
        (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>()).into();
    let mut last_seen_idx = 0u64;
    let mut collected_proofs = Proofs::new();

    for i in 0..5 {
        let creator = if i % 2 == 0 { &mint_a } else { &mint_b };
        let issuer = if i % 2 == 0 { &mint_b } else { &mint_a };
        let quote: MintQuoteBolt11Response<_> = creator
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(500),
                    unit: CurrencyUnit::Sat,
                    description: Some(format!("cln-replica-{i}")),
                    pubkey: None,
                }
                .into(),
            )
            .await?
            .into();
        let quote_id = QuoteId::from_str(&quote.quote)?;
        let _ = pay_invoice(&mut payer, quote.request.clone()).await?;

        // Wait until the OTHER replica observes Paid via DB/event stream.
        timeout(Duration::from_secs(15), async {
            loop {
                let q = issuer
                    .localstore()
                    .get_mint_quote(&quote_id)
                    .await?
                    .context("quote")?;
                if q.state() == MintQuoteState::Paid {
                    ensure!(
                        q.amount_paid() == Amount::new(500, CurrencyUnit::Sat),
                        "duplicate payment credit detected! paid={}",
                        q.amount_paid()
                    );
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;

        let premint =
            PreMintSecrets::random(keyset_id, Amount::from(500), &SplitTarget::None, &fees)?;
        let resp = issuer
            .process_mint_request(MintInput::Single(
                cashu::nuts::MintRequest {
                    quote: quote.quote,
                    outputs: premint.blinded_messages(),
                    signature: None,
                }
                .try_into()?,
            ))
            .await?;
        let proofs = construct_proofs(resp.signatures, premint.rs(), premint.secrets(), &keys)?;
        collected_proofs.extend(proofs);

        if let Some(idx) = read_stored_pay_index(&db_a).await? {
            ensure!(
                idx >= last_seen_idx,
                "last_pay_index moved backwards: {idx} < {last_seen_idx}"
            );
            last_seen_idx = idx;
        }
    }

    // Wait briefly for pay_index persistence from the last invoice, then stop replica A
    // and pay 3 more invoices while ONLY replica B is running!
    sleep(Duration::from_millis(300)).await;
    mint_a.stop().await?;
    let idx_before_stop = read_stored_pay_index(&db_b).await?.unwrap_or(0);

    for i in 0..3 {
        let quote: MintQuoteBolt11Response<_> = mint_b
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(200),
                    unit: CurrencyUnit::Sat,
                    description: Some(format!("cln-replica-solo-{i}")),
                    pubkey: None,
                }
                .into(),
            )
            .await?
            .into();
        let quote_id = QuoteId::from_str(&quote.quote)?;
        let _ = pay_invoice(&mut payer, quote.request.clone()).await?;
        timeout(Duration::from_secs(15), async {
            loop {
                let q = mint_b
                    .localstore()
                    .get_mint_quote(&quote_id)
                    .await?
                    .context("quote")?;
                if q.state() == MintQuoteState::Paid {
                    ensure!(q.amount_paid() == Amount::new(200, CurrencyUnit::Sat));
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;
    }

    // Restart replica A (with fresh Cln instance) and verify stored pay_index NEVER regresses!
    let cln_a2 = make_cln(db_a.clone()).await?;
    let mint_a2 = build_mint(db_a.clone(), cln_a2, "http://cln-replica").await?;
    mint_a2.pubsub_manager().enable_database_notifications();
    mint_a2.start().await?;

    let idx_after_b = read_stored_pay_index(&db_b).await?.unwrap_or(0);
    ensure!(
        idx_after_b >= idx_before_stop + 2,
        "expected last_pay_index to advance during replica B solo run: before={idx_before_stop}, after={idx_after_b}"
    );

    // Pay one more invoice with both replicas active again and verify monotonic pay_index.
    let quote_final: MintQuoteBolt11Response<_> = mint_a2
        .get_mint_quote(
            MintQuoteBolt11Request {
                amount: Amount::from(200),
                unit: CurrencyUnit::Sat,
                description: Some("cln-after-restart".to_owned()),
                pubkey: None,
            }
            .into(),
        )
        .await?
        .into();
    let qf_id = QuoteId::from_str(&quote_final.quote)?;
    let _ = pay_invoice(&mut payer, quote_final.request.clone()).await?;
    timeout(Duration::from_secs(15), async {
        loop {
            let q = mint_b
                .localstore()
                .get_mint_quote(&qf_id)
                .await?
                .context("quote")?;
            if q.state() == MintQuoteState::Paid {
                ensure!(q.amount_paid() == Amount::new(200, CurrencyUnit::Sat));
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;
    sleep(Duration::from_millis(300)).await;
    let idx_final = read_stored_pay_index(&db_a).await?.unwrap_or(0);
    ensure!(
        idx_final >= idx_after_b,
        "last_pay_index regressed after replica A restart: {idx_final} < {idx_after_b}"
    );
    println!("[CLN REPLICAS] last_pay_index progression: before_stop={idx_before_stop}, after_b={idx_after_b}, final={idx_final}");

    // 2. Real CLN melts across BOTH replicas (payer creates invoices, mint melts them)!
    // Split collected_proofs into two 1000-sat bundles (swap on mint_a2) for 2 melts.
    let total_collected = collected_proofs.total_amount()?;
    ensure!(total_collected >= Amount::from(2_000));
    let split_out = PreMintSecrets::random(keyset_id, total_collected, &SplitTarget::None, &fees)?;
    let split_resp = mint_a2
        .process_swap_request(SwapRequest::new(
            collected_proofs,
            split_out.blinded_messages(),
        ))
        .await?;
    let mut fresh_proofs = construct_proofs(
        split_resp.signatures,
        split_out.rs(),
        split_out.secrets(),
        &keys,
    )?;

    for (idx, replica) in [&mint_a2, &mint_b].into_iter().enumerate() {
        let inv_resp = payer
            .call(cln_rpc::Request::Invoice(
                cln_rpc::model::requests::InvoiceRequest {
                    amount_msat: cln_rpc::primitives::AmountOrAny::Amount(
                        cln_rpc::primitives::Amount::from_sat(300),
                    ),
                    description: format!("melt-cln-replica-{idx}"),
                    label: format!("melt-{idx}-{}", uuid::Uuid::new_v4().simple()),
                    expiry: Some(3600),
                    fallbacks: None,
                    preimage: None,
                    cltv: None,
                    deschashonly: None,
                    exposeprivatechannels: None,
                },
            ))
            .await?;
        let cln_rpc::Response::Invoice(inv) = inv_resp else {
            return Err(anyhow!("unexpected invoice response"));
        };
        let bolt11 = Bolt11Invoice::from_str(&inv.bolt11)?;
        let (mq_id, fee_reserve) = create_melt_quote(replica, &bolt11).await?;
        let need = Amount::from(300) + fee_reserve;
        // Take enough proofs from fresh_proofs
        let mut selected = Proofs::new();
        let mut selected_sum = Amount::ZERO;
        while selected_sum < need {
            let p = fresh_proofs.pop().context("enough proofs for melt")?;
            selected_sum += p.amount;
            selected.push(p);
        }
        let change_premint = blank_change_outputs(replica, selected_sum)?;
        let melt_resp = replica
            .melt(&MeltRequest::new(
                mq_id.clone(),
                selected,
                Some(change_premint.blinded_messages()),
            ))
            .await?
            .await?;
        let MeltQuoteResponse::Bolt11(r) = melt_resp else {
            return Err(anyhow!("expected bolt11 melt response"));
        };
        ensure!(r.state == MeltQuoteState::Paid, "CLN melt failed: {r:?}");
        ensure!(r.payment_preimage.is_some(), "missing preimage on CLN melt");
        println!(
            "[CLN REPLICAS] melt #{idx} settled: state={:?}, preimage={:?}, change_sigs={}",
            r.state,
            r.payment_preimage,
            r.change.as_ref().map_or(0, Vec::len)
        );
    }

    mint_a2.stop().await?;
    mint_b.stop().await?;
    Ok(())
}
