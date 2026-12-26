//! Workload against running mintd replicas that share one database.
//!
//! Run by the replica lab; see `misc/replica-lab/README.md`.
//!
//! Set `LIVE_MINT_URLS` to the replicas' URLs, comma separated. The first is
//! the URL wallets use as the mint's identity; every request goes to a
//! randomly chosen replica, like a load balancer that does not pin sessions.
//! `LIVE_DURATION_SECS` sets how long the workload runs (default 60). It ends
//! earlier once the file named by `LIVE_STOP_FILE` exists.
//!
//! While it runs, it prints a `PROGRESS` line every two seconds: the mints,
//! swaps and melts each replica has completed so far.
//!
//! At the end the test recovers every output it ever blinded, through NUT-09
//! restore for the wallets and for the hand-built double-spend swaps, and
//! checks each proof it can unblind with the mint. It prints a JSON summary
//! whose `accounted_unspent` is the value of all of those proofs the mint
//! reports unspent. With no lost value it equals the database's signed total
//! minus its spent total.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use cdk::amount::SplitTarget;
use cdk::dhke::construct_proofs;
use cdk::mint_url::MintUrl;
use cdk::nuts::nut00::ProofsMethods;
use cdk::nuts::{
    CheckStateRequest, CurrencyUnit, Id, Keys, MintQuoteState, PaymentMethod, PreMintSecrets,
    Proof, RestoreRequest, State, SwapRequest,
};
use cdk::wallet::{HttpClient, MintConnector, NUT13Options, ReceiveOptions, SendOptions};
use cdk::Wallet;
use cdk_fake_wallet::create_fake_invoice;
use cdk_sqlite::wallet::memory;
use futures::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type Connector = Arc<dyn MintConnector + Send + Sync>;

/// Longest a single workload operation may take.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);

/// A random number in `range`, without another dependency.
fn random_in(range: std::ops::Range<u64>) -> u64 {
    range.start + (uuid::Uuid::new_v4().as_u128() as u64) % (range.end - range.start)
}

fn random_seed() -> [u8; 64] {
    let mut seed = [0u8; 64];
    for chunk in seed.chunks_mut(16) {
        chunk.copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    seed
}

#[derive(Default)]
struct Stats {
    mints: AtomicU64,
    sends: AtomicU64,
    melts: AtomicU64,
    double_spend_attempts: AtomicU64,
    double_spend_violations: AtomicU64,
    errors: std::sync::Mutex<Vec<String>>,
    /// The previous driver's estimate of value no wallet kept: the inputs of
    /// a double spend nobody won, or one winner's outputs.
    orphaned_estimate: AtomicU64,
}

/// Operations each replica completed, by [`Progress::KINDS`].
struct Progress {
    urls: Vec<String>,
    done: Vec<[AtomicU64; 3]>,
}

impl Progress {
    const KINDS: [&'static str; 3] = ["mint", "swap", "melt"];
    const MINT: usize = 0;
    const SWAP: usize = 1;
    const MELT: usize = 2;

    fn new(urls: &[String]) -> Self {
        Self {
            urls: urls.to_vec(),
            done: urls.iter().map(|_| Default::default()).collect(),
        }
    }

    fn record(&self, replica: usize, kind: usize) {
        self.done[replica][kind].fetch_add(1, Ordering::Relaxed);
    }

    fn summary(&self) -> serde_json::Value {
        self.urls
            .iter()
            .zip(&self.done)
            .map(|(url, done)| {
                let counts: serde_json::Map<String, serde_json::Value> = Self::KINDS
                    .iter()
                    .zip(done)
                    .map(|(kind, count)| (kind.to_string(), count.load(Ordering::Relaxed).into()))
                    .collect();
                (url.clone(), counts.into())
            })
            .collect::<serde_json::Map<String, serde_json::Value>>()
            .into()
    }
}

/// What WebSocket subscribers on one replica saw of operations run on another.
#[derive(Default)]
struct BusStats {
    /// Operations watched from another replica.
    watched: AtomicU64,
    /// The final state arrived as a live notification.
    live: AtomicU64,
    /// The socket was closed (restart notice or replica loss); resubscribing
    /// showed the final state.
    resynced: AtomicU64,
    /// The socket stayed open and the final state never arrived, although the
    /// mint reports it.
    missed: AtomicU64,
    /// The socket was closed and no replica accepted a new subscription in
    /// time, although the mint reports the final state. The client was told to
    /// resynchronize and has to poll.
    refused: AtomicU64,
    /// The operation did not reach its final state, so nothing was expected.
    not_applicable: AtomicU64,
    /// The watch could not be set up.
    setup_failed: AtomicU64,
    latencies_ms: std::sync::Mutex<Vec<u64>>,
    missed_details: std::sync::Mutex<Vec<String>>,
    resync_times: std::sync::Mutex<Vec<String>>,
    refused_times: std::sync::Mutex<Vec<String>>,
}

fn clock() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!(
        "{:02}:{:02}:{:02}Z",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60
    )
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// How long a watcher waits for the final state after the operation returned.
const WATCH_PATIENCE: Duration = Duration::from_secs(15);

fn ws_url(base: &str) -> String {
    let base = base.trim_end_matches('/');
    let base = base
        .strip_prefix("https://")
        .map(|rest| format!("wss://{rest}"))
        .or_else(|| {
            base.strip_prefix("http://")
                .map(|rest| format!("ws://{rest}"))
        })
        .unwrap_or_else(|| base.to_owned());
    format!("{base}/v1/ws")
}

/// The id and state of a notification, if `text` is one.
fn notification(text: &str) -> Option<(String, String)> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let payload = value.get("params")?.get("payload")?;
    let id = payload
        .get("Y")
        .or_else(|| payload.get("quote"))?
        .as_str()?
        .to_owned();
    let state = payload.get("state")?.as_str()?.to_owned();
    Some((id, state))
}

/// Subscribe on `url` and return once every filter has its initial snapshot,
/// with the states the snapshot reported.
async fn open_watch(
    url: &str,
    kind: &str,
    filters: &[String],
) -> Result<(Ws, HashMap<String, String>)> {
    let (mut ws, _) = timeout(Duration::from_secs(10), connect_async(ws_url(url)))
        .await
        .context("connect timed out")??;
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "subscribe",
        "params": {
            "kind": kind,
            "subId": uuid::Uuid::new_v4().to_string(),
            "filters": filters,
        }
    });
    ws.send(WsMessage::Text(request.to_string().into())).await?;
    let mut states = HashMap::new();
    timeout(Duration::from_secs(10), async {
        while states.len() < filters.len() {
            match ws.next().await {
                Some(Ok(WsMessage::Text(text))) => {
                    if let Some((id, state)) = notification(&text) {
                        states.insert(id, state);
                    }
                }
                Some(Ok(WsMessage::Close(_))) | None => bail!("closed during subscribe"),
                Some(Ok(_)) => {}
                Some(Err(err)) => return Err(err.into()),
            }
        }
        Ok(())
    })
    .await
    .context("snapshot timed out")??;
    Ok((ws, states))
}

/// How a watch ended.
enum Seen {
    Live,
    Closed,
    Silent,
}

/// Wait for every filter to reach `final_state` on an open watch.
async fn await_final(
    ws: &mut Ws,
    mut pending: std::collections::HashSet<String>,
    final_state: &str,
    deadline: Instant,
) -> Seen {
    loop {
        if pending.is_empty() {
            return Seen::Live;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        match timeout(remaining, ws.next()).await {
            Err(_) => return Seen::Silent,
            Ok(Some(Ok(WsMessage::Text(text)))) => {
                if let Some((id, state)) = notification(&text) {
                    if state == final_state {
                        pending.remove(&id);
                    }
                }
            }
            Ok(Some(Ok(WsMessage::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => return Seen::Closed,
            Ok(Some(Ok(_))) => {}
        }
    }
}

impl BusStats {
    /// Settle a watch once the operation returned at `started`. `truth`
    /// reports whether the mint holds the final state for every filter.
    #[allow(clippy::too_many_arguments)]
    async fn settle<F, Fut>(
        &self,
        urls: &[String],
        watcher: usize,
        kind: &str,
        filters: &[String],
        final_state: &str,
        mut ws: Ws,
        started: Instant,
        truth: F,
    ) where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let pending: std::collections::HashSet<String> = filters.iter().cloned().collect();
        let deadline = started + WATCH_PATIENCE;
        match await_final(&mut ws, pending.clone(), final_state, deadline).await {
            Seen::Live => {
                self.live.fetch_add(1, Ordering::Relaxed);
                self.latencies_ms
                    .lock()
                    .expect("latencies")
                    .push(started.elapsed().as_millis() as u64);
            }
            Seen::Closed => {
                // Resubscribe, on the same replica if it is still there.
                let mut resynced = None;
                for attempt in 0..urls.len() * 3 {
                    let url = &urls[(watcher + attempt) % urls.len()];
                    if let Ok((_, states)) = open_watch(url, kind, filters).await {
                        resynced = Some(
                            filters
                                .iter()
                                .all(|id| states.get(id).map(String::as_str) == Some(final_state)),
                        );
                        break;
                    }
                    sleep(Duration::from_secs(1)).await;
                }
                let at = format!("{} {kind} on {}", clock(), urls[watcher]);
                match resynced {
                    Some(true) => {
                        self.resynced.fetch_add(1, Ordering::Relaxed);
                        self.resync_times.lock().expect("resyncs").push(at);
                    }
                    Some(false) if truth().await => self.record_missed(format!(
                        "{kind} closed and resubscribe stale on {}",
                        urls[watcher]
                    )),
                    None if truth().await => {
                        self.refused.fetch_add(1, Ordering::Relaxed);
                        self.refused_times.lock().expect("refused").push(at);
                    }
                    _ => {
                        self.not_applicable.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Seen::Silent => {
                if truth().await {
                    self.record_missed(format!(
                        "{kind} silent for {}s on {} ({} filters)",
                        WATCH_PATIENCE.as_secs(),
                        urls[watcher],
                        filters.len()
                    ));
                } else {
                    self.not_applicable.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    fn record_missed(&self, detail: String) {
        let detail = format!("{} {detail}", clock());
        tracing::error!("BUS MISSED: {detail}");
        self.missed.fetch_add(1, Ordering::Relaxed);
        self.missed_details.lock().expect("missed").push(detail);
    }

    fn summary(&self) -> serde_json::Value {
        let mut latencies = self.latencies_ms.lock().expect("latencies").clone();
        latencies.sort_unstable();
        let pct = |p: usize| -> u64 {
            if latencies.is_empty() {
                0
            } else {
                latencies[(latencies.len() - 1) * p / 100]
            }
        };
        serde_json::json!({
            "watched": self.watched.load(Ordering::Relaxed),
            "live": self.live.load(Ordering::Relaxed),
            "resynced": self.resynced.load(Ordering::Relaxed),
            "missed": self.missed.load(Ordering::Relaxed),
            "refused": self.refused.load(Ordering::Relaxed),
            "not_applicable": self.not_applicable.load(Ordering::Relaxed),
            "setup_failed": self.setup_failed.load(Ordering::Relaxed),
            "latency_ms_p50": pct(50),
            "latency_ms_p95": pct(95),
            "latency_ms_p99": pct(99),
            "latency_ms_max": latencies.last().copied().unwrap_or(0),
            "missed_details": self.missed_details.lock().expect("missed").clone(),
            "resync_times": self.resync_times.lock().expect("resyncs").clone(),
            "refused_times": self.refused_times.lock().expect("refused").clone(),
        })
    }
}

impl Stats {
    fn error(&self, op: &str, err: impl std::fmt::Display) {
        let message = format!("{op}: {err}");
        tracing::warn!("{message}");
        self.errors.lock().expect("errors").push(message);
    }
}

struct Worker {
    clients: Vec<Connector>,
    urls: Vec<String>,
    bus: Arc<BusStats>,
    progress: Arc<Progress>,
    wallet: Wallet,
    peer: Wallet,
    /// Seeds of `wallet` and `peer`.
    seeds: [[u8; 64]; 2],
    /// Seeds of the double-spend wallets, recorded before each attempt so the
    /// census can restore them even when an attempt times out.
    scratch_seeds: Vec<[u8; 64]>,
    /// Outputs of every double-spend swap, signed or not.
    swap_outputs: Vec<PreMintSecrets>,
}

impl Worker {
    async fn recover(&mut self, stats: &Stats) {
        for wallet in [&mut self.wallet, &mut self.peer] {
            let index = random_in(0..self.clients.len() as u64) as usize;
            wallet.set_client(self.clients[index].clone());
            match timeout(OPERATION_TIMEOUT, wallet.recover_incomplete_sagas()).await {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => stats.error("recover", err),
                Err(err) => stats.error("recover", err),
            }
        }
    }

    /// Two different replicas: one runs the operation, the other watches it.
    fn pick_pair(&self) -> (usize, usize) {
        let runner = random_in(0..self.clients.len() as u64) as usize;
        let watcher = (runner + 1 + random_in(0..(self.clients.len() as u64 - 1).max(1)) as usize)
            % self.clients.len();
        (runner, watcher)
    }

    fn pick(&self) -> Connector {
        let index = random_in(0..self.clients.len() as u64) as usize;
        self.clients[index].clone()
    }

    fn reroute(&mut self) {
        let client = self.pick();
        self.wallet.set_client(client);
        let client = self.pick();
        self.peer.set_client(client);
    }

    async fn fund(&mut self, amount: u64) -> Result<()> {
        self.reroute();
        let quote = self
            .wallet
            .mint_quote(PaymentMethod::BOLT11, Some(amount.into()), None, None)
            .await?;
        timeout(Duration::from_secs(20), async {
            loop {
                self.reroute();
                if self.wallet.check_mint_quote_status(&quote.id).await?.state
                    == MintQuoteState::Paid
                {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("quote paid")??;
        let (runner, _) = self.pick_pair();
        self.wallet.set_client(self.clients[runner].clone());
        self.wallet
            .mint(&quote.id, SplitTarget::default(), None)
            .await?;
        self.progress.record(runner, Progress::MINT);
        Ok(())
    }

    async fn send_receive(&mut self, amount: u64) -> Result<()> {
        self.reroute();
        let token = self
            .wallet
            .prepare_send(amount.into(), SendOptions::default())
            .await?
            .confirm(None)
            .await?;
        self.reroute();
        let (runner, watcher) = self.pick_pair();
        let keysets = self.clients[runner].get_mint_keysets().await?.keysets;
        let ys: Vec<String> = token
            .proofs(&keysets)?
            .ys()?
            .iter()
            .map(ToString::to_string)
            .collect();
        self.bus.watched.fetch_add(1, Ordering::Relaxed);
        let watch = open_watch(&self.urls[watcher], "proof_state", &ys).await;
        self.peer.set_client(self.clients[runner].clone());
        let received = self
            .peer
            .receive(&token.to_string(), ReceiveOptions::default())
            .await;
        let started = Instant::now();
        match watch {
            Ok((ws, _)) => {
                let client = self.clients[runner].clone();
                let proofs = token.proofs(&keysets)?;
                let truth = || {
                    let client = client.clone();
                    let ys = proofs.ys();
                    async move {
                        let Ok(ys) = ys else { return false };
                        match client.post_check_state(CheckStateRequest { ys }).await {
                            Ok(response) => response.states.iter().all(|s| s.state == State::Spent),
                            Err(_) => false,
                        }
                    }
                };
                self.bus
                    .settle(
                        &self.urls,
                        watcher,
                        "proof_state",
                        &ys,
                        "SPENT",
                        ws,
                        started,
                        truth,
                    )
                    .await;
            }
            Err(err) => {
                tracing::warn!("watch setup failed: {err}");
                self.bus.setup_failed.fetch_add(1, Ordering::Relaxed);
            }
        }
        received?;
        self.progress.record(runner, Progress::SWAP);
        // Hand the value back so the funding wallet keeps working.
        self.reroute();
        let back = self
            .peer
            .prepare_send(self.peer.total_balance().await?, SendOptions::default())
            .await?
            .confirm(None)
            .await?;
        self.reroute();
        self.wallet
            .receive(&back.to_string(), ReceiveOptions::default())
            .await?;
        Ok(())
    }

    async fn melt(&mut self, amount: u64) -> Result<()> {
        self.reroute();
        let invoice = create_fake_invoice(amount * 1_000, String::new());
        let quote = self
            .wallet
            .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
            .await?;
        self.reroute();
        let (runner, watcher) = self.pick_pair();
        self.bus.watched.fetch_add(1, Ordering::Relaxed);
        let filters = vec![quote.id.to_string()];
        let watch = open_watch(&self.urls[watcher], "bolt11_melt_quote", &filters).await;
        self.wallet.set_client(self.clients[runner].clone());
        let melted = async {
            self.wallet
                .prepare_melt(&quote.id, Default::default())
                .await?
                .confirm()
                .await
        }
        .await;
        let started = Instant::now();
        match watch {
            Ok((ws, _)) => {
                let client = self.clients[runner].clone();
                let id = quote.id.to_string();
                let truth = || {
                    let client = client.clone();
                    let id = id.clone();
                    async move {
                        match client
                            .get_melt_quote_status(PaymentMethod::BOLT11, &id)
                            .await
                        {
                            Ok(cdk_common::melt::MeltQuoteResponse::Bolt11(status)) => {
                                status.state == cdk::nuts::MeltQuoteState::Paid
                            }
                            Ok(_) => false,
                            Err(_) => false,
                        }
                    }
                };
                self.bus
                    .settle(
                        &self.urls,
                        watcher,
                        "bolt11_melt_quote",
                        &filters,
                        "PAID",
                        ws,
                        started,
                        truth,
                    )
                    .await;
            }
            Err(err) => {
                tracing::warn!("watch setup failed: {err}");
                self.bus.setup_failed.fetch_add(1, Ordering::Relaxed);
            }
        }
        melted?;
        self.progress.record(runner, Progress::MELT);
        Ok(())
    }

    /// Swap the same proofs at two replicas at once. One swap may succeed.
    async fn double_spend(&mut self, stats: &Stats, amount: u64) -> Result<()> {
        let seed = random_seed();
        // Record the seed first: the operation timeout can drop this future
        // after the scratch wallet has minted.
        self.scratch_seeds.push(seed);
        let mut scratch = Wallet::new(
            &self.wallet.mint_url.to_string(),
            CurrencyUnit::Sat,
            Arc::new(memory::empty().await?),
            seed,
            None,
        )?;
        scratch.set_client(self.pick());
        self.double_spend_with(&scratch, stats, amount).await
    }

    async fn double_spend_with(
        &mut self,
        scratch: &Wallet,
        stats: &Stats,
        amount: u64,
    ) -> Result<()> {
        let quote = scratch
            .mint_quote(PaymentMethod::BOLT11, Some(amount.into()), None, None)
            .await?;
        timeout(Duration::from_secs(20), async {
            loop {
                if scratch.check_mint_quote_status(&quote.id).await?.state == MintQuoteState::Paid {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("scratch quote paid")??;
        let proofs = scratch
            .mint(&quote.id, SplitTarget::default(), None)
            .await?;
        let total = proofs.total_amount()?;
        let keyset = scratch.active_keyset().await?;
        let amounts: Vec<u64> = keyset
            .keys
            .iter()
            .map(|(amount, _)| amount.to_u64())
            .collect();
        let fees = (keyset.input_fee_ppk, amounts).into();
        let mut requests = Vec::new();
        for _ in 0..self.clients.len() {
            let outputs = PreMintSecrets::random(keyset.id, total, &SplitTarget::default(), &fees)?;
            requests.push(SwapRequest::new(proofs.clone(), outputs.blinded_messages()));
            self.swap_outputs.push(outputs);
        }
        let calls = requests
            .into_iter()
            .zip(self.clients.iter().cloned())
            .map(|(request, client)| async move { client.post_swap(request).await });
        let results = futures::future::join_all(calls).await;
        let successes = results.iter().filter(|result| result.is_ok()).count();
        stats.double_spend_attempts.fetch_add(1, Ordering::Relaxed);
        stats.orphaned_estimate.fetch_add(
            u64::from(total) * successes.max(1) as u64,
            Ordering::Relaxed,
        );
        if successes > 1 {
            stats
                .double_spend_violations
                .fetch_add(1, Ordering::Relaxed);
            bail!("{successes} replicas accepted the same inputs");
        }
        Ok(())
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    let urls: Vec<String> = std::env::var("LIVE_MINT_URLS")
        .context("set LIVE_MINT_URLS")?
        .split(',')
        .map(str::to_owned)
        .collect();
    let duration = Duration::from_secs(
        std::env::var("LIVE_DURATION_SECS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(60),
    );
    let stop_file = std::env::var_os("LIVE_STOP_FILE").map(PathBuf::from);
    let workers: usize = std::env::var("LIVE_WORKERS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(6);
    let identity = urls[0].clone();
    let clients: Vec<Connector> = urls
        .iter()
        .map(|url| -> Result<Connector> {
            Ok(Arc::new(HttpClient::new(MintUrl::from_str(url)?, None)))
        })
        .collect::<Result<_>>()?;

    let stats = Arc::new(Stats::default());
    let bus = Arc::new(BusStats::default());
    let progress = Arc::new(Progress::new(&urls));
    let reporter = tokio::spawn({
        let progress = progress.clone();
        async move {
            loop {
                println!("PROGRESS {}", progress.summary());
                sleep(Duration::from_secs(2)).await;
            }
        }
    });
    let deadline = Instant::now() + duration;
    let mut handles = Vec::new();
    for index in 0..workers {
        let stats = stats.clone();
        let clients = clients.clone();
        let identity = identity.clone();
        let urls = urls.clone();
        let bus = bus.clone();
        let progress = progress.clone();
        let stop_file = stop_file.clone();
        handles.push(tokio::spawn(async move {
            let new_wallet = |seed: [u8; 64]| {
                let identity = identity.clone();
                async move {
                    Wallet::new(
                        &identity,
                        CurrencyUnit::Sat,
                        Arc::new(memory::empty().await?),
                        seed,
                        None,
                    )
                    .map_err(anyhow::Error::from)
                }
            };
            let seeds = [random_seed(), random_seed()];
            let mut worker = Worker {
                clients,
                urls,
                bus,
                progress,
                wallet: new_wallet(seeds[0]).await?,
                peer: new_wallet(seeds[1]).await?,
                seeds,
                scratch_seeds: Vec::new(),
                swap_outputs: Vec::new(),
            };
            if let Err(err) = worker.fund(4_096).await {
                stats.error("fund", err);
            }
            while Instant::now() < deadline && !stop_file.as_ref().is_some_and(|file| file.exists())
            {
                let roll = random_in(0..100);
                let amount = random_in(1..64);
                let operation = async {
                    match roll {
                        0..=29 => worker.fund(amount * 4).await.map(|_| &stats.mints),
                        30..=69 => worker.send_receive(amount).await.map(|_| &stats.sends),
                        70..=89 => worker.melt(amount).await.map(|_| &stats.melts),
                        _ => worker
                            .double_spend(&stats, amount)
                            .await
                            .map(|_| &stats.double_spend_attempts),
                    }
                };
                // A melt whose payment the backend cannot confirm stays
                // pending, and waiting for it would never end.
                let result = timeout(OPERATION_TIMEOUT, operation)
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("operation timed out")));
                match result {
                    Ok(counter) => {
                        if !std::ptr::eq(counter, &stats.double_spend_attempts) {
                            counter.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(err) => {
                        stats.error(&format!("worker {index} op {roll}"), err);
                        // A failed request can leave a wallet operation in
                        // doubt. Resolve it, as an app would before retrying,
                        // so its proofs return to the balance.
                        worker.recover(&stats).await;
                    }
                }
            }
            Ok::<_, anyhow::Error>(worker)
        }));
    }

    let mut workers_done = Vec::new();
    for handle in handles {
        workers_done.push(handle.await??);
    }
    reporter.abort();
    println!("PROGRESS {}", progress.summary());
    let census = census(&clients[0], &mut workers_done, &stats).await?;
    let errors = stats.errors.lock().expect("errors").clone();
    let summary = serde_json::json!({
        "accounted_unspent": census.unspent_total(),
        "accounted_pending": census.pending_total(),
        "unspent_by_source": census.unspent,
        "pending_by_source": census.pending,
        "spent_by_source": census.spent,
        "unique_proofs": census.proofs,
        "old_estimate": census.old_held
            + census.old_unsettled
            + stats.orphaned_estimate.load(Ordering::Relaxed),
        "old_held": census.old_held,
        "old_unsettled": census.old_unsettled,
        "orphaned_estimate": stats.orphaned_estimate.load(Ordering::Relaxed),
        "mints": stats.mints.load(Ordering::Relaxed),
        "sends": stats.sends.load(Ordering::Relaxed),
        "melts": stats.melts.load(Ordering::Relaxed),
        "double_spend_attempts": stats.double_spend_attempts.load(Ordering::Relaxed),
        "double_spend_violations": stats.double_spend_violations.load(Ordering::Relaxed),
        "error_count": errors.len(),
        "errors": errors,
    });
    println!("LIVE_SUMMARY {summary}");
    println!("BUS_SUMMARY {}", bus.summary());
    if stats.double_spend_violations.load(Ordering::Relaxed) > 0 {
        bail!("double spend accepted by more than one replica");
    }
    Ok(())
}

/// Value of every proof the driver can unblind, by where it came from and the
/// state the mint reports for it.
#[derive(Default)]
struct Census {
    proofs: usize,
    /// Wallet balances after restore, as the previous driver read them.
    old_held: u64,
    old_unsettled: u64,
    unspent: BTreeMap<&'static str, u64>,
    pending: BTreeMap<&'static str, u64>,
    spent: BTreeMap<&'static str, u64>,
}

impl Census {
    fn unspent_total(&self) -> u64 {
        self.unspent.values().sum()
    }

    fn pending_total(&self) -> u64 {
        self.pending.values().sum()
    }
}

/// Recovers every output the workload blinded and checks each proof's state.
async fn census(client: &Connector, workers: &mut [Worker], stats: &Stats) -> Result<Census> {
    // Y -> (amount, source). A proof seen twice keeps its first source.
    let mut proofs: HashMap<String, (Proof, &'static str)> = HashMap::new();
    let mut add = |proof: Proof, source: &'static str| -> Result<()> {
        let y = proof.y()?.to_string();
        proofs.entry(y).or_insert((proof, source));
        Ok(())
    };

    let sat_keysets: Vec<Id> = client
        .get_mint_keysets()
        .await?
        .keysets
        .into_iter()
        .filter(|keyset| keyset.unit == CurrencyUnit::Sat)
        .map(|keyset| keyset.id)
        .collect();
    // Every blinded message the driver can derive, for `LIVE_BLINDED_DUMP`.
    let mut blinded = Vec::new();

    for worker in workers.iter_mut() {
        // Rebuild the double-spend wallets from their seeds; restore finds
        // everything they minted.
        let mut scratch = Vec::new();
        for seed in &worker.scratch_seeds {
            scratch.push(Wallet::new(
                &worker.wallet.mint_url.to_string(),
                CurrencyUnit::Sat,
                Arc::new(memory::empty().await?),
                *seed,
                None,
            )?);
        }
        let seeds = worker.seeds;
        let wallets = [
            (&mut worker.wallet, seeds[0], "wallets"),
            (&mut worker.peer, seeds[1], "wallets"),
        ]
        .into_iter()
        .chain(
            scratch
                .iter_mut()
                .zip(worker.scratch_seeds.iter().copied())
                .map(|(wallet, seed)| (wallet, seed, "scratch_wallets")),
        );
        for (wallet, seed, source) in wallets {
            wallet.set_client(client.clone());
            match timeout(OPERATION_TIMEOUT, wallet.recover_incomplete_sagas()).await {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => stats.error("census recover", err),
                Err(err) => stats.error("census recover", err),
            }
            match timeout(OPERATION_TIMEOUT, wallet.check_all_pending_proofs()).await {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => stats.error("census check pending", err),
                Err(err) => stats.error("census check pending", err),
            }
            // Recovers outputs whose mint, swap or melt response was lost.
            // Failed requests still use up counters, so scan well past the
            // default gap of three empty batches.
            let opts = NUT13Options::new(NUT13Options::DEFAULT_BATCH_SIZE, 20)?;
            match timeout(OPERATION_TIMEOUT, wallet.restore_with_opts(opts)).await {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => stats.error("census restore", err),
                Err(err) => stats.error("census restore", err),
            }
            for info in wallet
                .localstore
                .get_proofs(
                    Some(wallet.mint_url.clone()),
                    Some(wallet.unit.clone()),
                    None,
                    None,
                )
                .await?
            {
                let source = match (source, info.state) {
                    ("wallets", State::Unspent) => "wallets:unspent",
                    ("wallets", State::Pending) => "wallets:pending",
                    ("wallets", State::Reserved) => "wallets:reserved",
                    ("wallets", State::PendingSpent) => "wallets:pending_spent",
                    ("wallets", State::Spent) => "wallets:spent",
                    (source, _) => source,
                };
                add(info.proof, source)?;
            }
            for keyset_id in &sat_keysets {
                let counter = wallet
                    .localstore
                    .increment_keyset_counter(keyset_id, 0)
                    .await?;
                let derived = PreMintSecrets::restore_batch(*keyset_id, &seed, 0, counter + 1)?;
                blinded.extend(
                    derived
                        .blinded_messages()
                        .iter()
                        .map(|message| message.blinded_secret.to_hex()),
                );
            }
        }
    }

    // What the previous driver summed: wallet balances after restore.
    let mut old_held = 0;
    let mut old_unsettled = 0;
    for worker in workers.iter() {
        for wallet in [&worker.wallet, &worker.peer] {
            old_held += u64::from(wallet.total_balance().await?);
            old_unsettled += u64::from(wallet.total_pending_balance().await?)
                + u64::from(wallet.total_reserved_balance().await?);
        }
    }

    // Outputs of the hand-built double-spend swaps, signed or not.
    let mut keys: HashMap<Id, Keys> = HashMap::new();
    for outputs in workers.iter().flat_map(|worker| worker.swap_outputs.iter()) {
        blinded.extend(
            outputs
                .blinded_messages()
                .iter()
                .map(|message| message.blinded_secret.to_hex()),
        );
        let response = client
            .post_restore(RestoreRequest {
                outputs: outputs.blinded_messages(),
            })
            .await?;
        if response.signatures.is_empty() {
            continue;
        }
        if let Entry::Vacant(entry) = keys.entry(outputs.keyset_id) {
            entry.insert(client.get_mint_keyset(outputs.keyset_id).await?.keys);
        }
        let keyset_keys = &keys[&outputs.keyset_id];
        for (output, signature) in response.outputs.iter().zip(response.signatures) {
            let premint = outputs
                .secrets
                .iter()
                .find(|premint| premint.blinded_message.blinded_secret == output.blinded_secret)
                .context("restore returned an output the driver did not send")?;
            for proof in construct_proofs(
                vec![signature],
                vec![premint.r.clone()],
                vec![premint.secret.clone()],
                keyset_keys,
            )? {
                add(proof, "double_spend_outputs")?;
            }
        }
    }

    // Lets the database list signed outputs that no workload wallet can claim.
    if let Ok(path) = std::env::var("LIVE_BLINDED_DUMP") {
        std::fs::write(&path, blinded.join("\n")).context("write LIVE_BLINDED_DUMP")?;
    }

    let mut census = Census {
        proofs: proofs.len(),
        old_held,
        old_unsettled,
        ..Default::default()
    };
    let entries: Vec<_> = proofs.into_values().collect();
    for chunk in entries.chunks(100) {
        let ys = chunk
            .iter()
            .map(|(proof, _)| proof.y())
            .collect::<Result<Vec<_>, _>>()?;
        let response = client.post_check_state(CheckStateRequest { ys }).await?;
        for ((proof, source), state) in chunk.iter().zip(response.states) {
            let bucket = match state.state {
                State::Unspent => &mut census.unspent,
                State::Spent => &mut census.spent,
                _ => &mut census.pending,
            };
            *bucket.entry(source).or_default() += u64::from(proof.amount);
        }
    }
    Ok(census)
}
