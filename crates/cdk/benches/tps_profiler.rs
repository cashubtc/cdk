#![allow(missing_docs)]
#![allow(clippy::unwrap_used)]
#![allow(clippy::use_debug)]

#[path = "tps_profiler/sqlite_history.rs"]
mod sqlite_history;

use std::collections::{HashMap, HashSet};
use std::fmt::{Debug, Formatter};
use std::hint::black_box;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, fs};

use async_trait::async_trait;
use bip39::Mnemonic;
use cdk::amount::SplitTarget;
use cdk::cdk_database::{MintDatabase, WalletDatabase};
use cdk::dhke::{
    blind_message, construct_proofs, hash_e, hash_to_curve, sign_message, unblind_message,
    verify_message,
};
use cdk::mint::{Admission, Mint, MintBuilder, MintInput, MintMeltLimits, MintServer};
use cdk::nuts::nut00::{KnownMethod, ProofsMethods};
use cdk::nuts::nut10::SpendingConditionVerification;
use cdk::nuts::nut23::MintQuoteBolt11Request;
use cdk::nuts::{
    BatchCheckMintQuoteRequest, BatchMintRequest, BlindSignature, BlindedMessage,
    CheckStateRequest, CheckStateResponse, CurrencyUnit, Id, KeySet, KeysetResponse,
    MeltQuoteBolt11Request, MeltRequest, MintInfo, MintRequest, MintResponse, PaymentMethod,
    PreMintSecrets, Proof, RestoreRequest, RestoreResponse, SecretKey, State, SwapRequest,
    SwapResponse,
};
use cdk::secret::Secret;
use cdk::types::{FeeReserve, ProofInfo, QuoteTTL};
use cdk::wallet::{
    AuthWallet, LnurlPayInvoiceResponse, LnurlPayResponse, MintConnector, WalletBuilder,
};
use cdk::{Amount, Error};
use cdk_common::payment::WaitPaymentResponse;
use cdk_common::{
    MeltQuoteCreateResponse, MeltQuoteRequest, MeltQuoteResponse, MintQuoteRequest,
    MintQuoteResponse,
};
use cdk_fake_wallet::{create_fake_invoice, FakeWallet};
use cdk_signatory::db_signatory::DbSignatory;
use cdk_signatory::embedded::Service as EmbeddedSignatory;
use cdk_signatory::signatory::Signatory;
use tokio::sync::RwLock;
use tracing::span::{Attributes, Id as SpanId};
use tracing::Subscriber;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Tracing Span Profiler (measures both wall time and active poll/CPU time)
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct SpanStats {
    count: u64,
    total_wall_ns: u128,
    total_busy_ns: u128,
    max_wall_ns: u128,
}

struct SpanTiming {
    created_at: Instant,
    entered_at: Option<Instant>,
    busy_ns: u128,
}

#[derive(Clone, Default)]
struct ProfilingCollector {
    stats: Arc<Mutex<HashMap<String, SpanStats>>>,
}

impl ProfilingCollector {
    fn reset(&self) {
        self.stats.lock().unwrap().clear();
    }

    fn print_report(&self, title: &str, total_ops: u64) {
        let guard = self.stats.lock().unwrap();
        let mut entries: Vec<(String, SpanStats)> =
            guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        entries.sort_by_key(|a| std::cmp::Reverse(a.1.total_wall_ns));

        println!("\n=== Span Profile: {} ({} ops) ===", title, total_ops);
        println!(
            "{:<45} {:>8} {:>11} {:>11} {:>11} {:>11}",
            "span", "calls", "wall/op µs", "busy/op µs", "wall/call", "busy/call"
        );
        println!("{}", "-".repeat(102));
        for (name, st) in entries.into_iter().take(35) {
            let wall_per_op = (st.total_wall_ns as f64) / (total_ops.max(1) as f64) / 1000.0;
            let busy_per_op = (st.total_busy_ns as f64) / (total_ops.max(1) as f64) / 1000.0;
            let wall_per_call = (st.total_wall_ns as f64) / (st.count.max(1) as f64) / 1000.0;
            let busy_per_call = (st.total_busy_ns as f64) / (st.count.max(1) as f64) / 1000.0;
            println!(
                "{:<45} {:>8} {:>11.1} {:>11.1} {:>11.1} {:>11.1}",
                name, st.count, wall_per_op, busy_per_op, wall_per_call, busy_per_call
            );
        }
    }
}

struct TracingProfilerLayer {
    collector: ProfilingCollector,
}

impl<S> Layer<S> for TracingProfilerLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, _attrs: &Attributes<'_>, id: &SpanId, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(SpanTiming {
                created_at: Instant::now(),
                entered_at: None,
                busy_ns: 0,
            });
        }
    }

    fn on_enter(&self, id: &SpanId, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            if let Some(timing) = span.extensions_mut().get_mut::<SpanTiming>() {
                timing.entered_at = Some(Instant::now());
            }
        }
    }

    fn on_exit(&self, id: &SpanId, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            if let Some(timing) = span.extensions_mut().get_mut::<SpanTiming>() {
                if let Some(entered) = timing.entered_at.take() {
                    timing.busy_ns += entered.elapsed().as_nanos();
                }
            }
        }
    }

    fn on_close(&self, id: SpanId, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(&id) {
            let ext = span.extensions();
            if let Some(timing) = ext.get::<SpanTiming>() {
                let wall_ns = timing.created_at.elapsed().as_nanos();
                let busy_ns = timing.busy_ns;
                let meta = span.metadata();
                let target = meta.target();
                let short_target = target.split("::").next().unwrap_or(target);
                let key = format!("{}::{}", short_target, meta.name());
                let mut map = self.collector.stats.lock().unwrap();
                let entry = map.entry(key).or_default();
                entry.count += 1;
                entry.total_wall_ns += wall_ns;
                entry.total_busy_ns += busy_ns;
                if wall_ns > entry.max_wall_ns {
                    entry.max_wall_ns = wall_ns;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers: stats, temp dirs, mint/wallet builders, DirectMintConnection
// ---------------------------------------------------------------------------

fn print_latency_tps(label: &str, ops: usize, elapsed: Duration, mut latencies_us: Vec<f64>) {
    let secs = elapsed.as_secs_f64();
    let tps = (ops as f64) / secs;
    latencies_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let len = latencies_us.len();
    let avg = latencies_us.iter().sum::<f64>() / (len.max(1) as f64);
    let p50 = latencies_us[len / 2];
    let p95 = latencies_us[((len as f64) * 0.95) as usize % len];
    let p99 = latencies_us[((len as f64) * 0.99) as usize % len];
    println!(
        "{:<50} | {:>8.1} TPS | avg {:>7.2} ms | p50 {:>7.2} ms | p95 {:>7.2} ms | p99 {:>7.2} ms | ({} ops in {:.2}s)",
        label,
        tps,
        avg / 1000.0,
        p50 / 1000.0,
        p95 / 1000.0,
        p99 / 1000.0,
        ops,
        secs
    );
}

fn create_temp_dir(prefix: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("{}-{}", prefix, Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct DirectMintConnection {
    mint: Arc<Mint>,
    auth_wallet: Arc<RwLock<Option<AuthWallet>>>,
}

impl DirectMintConnection {
    fn new(mint: Arc<Mint>) -> Self {
        Self {
            mint,
            auth_wallet: Arc::new(RwLock::new(None)),
        }
    }
}

impl Debug for DirectMintConnection {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "DirectMintConnection")
    }
}

#[async_trait]
impl MintConnector for DirectMintConnection {
    async fn resolve_dns_txt(&self, _domain: &str) -> Result<Vec<String>, Error> {
        Err(Error::Custom("unsupported".to_string()))
    }

    async fn fetch_lnurl_pay_request(&self, _url: &str) -> Result<LnurlPayResponse, Error> {
        Err(Error::Custom("unsupported".to_string()))
    }

    async fn fetch_lnurl_invoice(&self, _url: &str) -> Result<LnurlPayInvoiceResponse, Error> {
        Err(Error::Custom("unsupported".to_string()))
    }

    async fn get_mint_keys(&self) -> Result<Vec<KeySet>, Error> {
        self.mint.get_mint_keys().await
    }

    async fn get_mint_keyset(&self, keyset_id: Id) -> Result<KeySet, Error> {
        self.mint.get_mint_keyset(keyset_id).await
    }

    async fn get_mint_keysets(&self) -> Result<KeysetResponse, Error> {
        self.mint.get_mint_keysets().await
    }

    async fn post_mint_quote(
        &self,
        request: MintQuoteRequest,
    ) -> Result<MintQuoteResponse<String>, Error> {
        self.mint.post_mint_quote(request).await.map(Into::into)
    }

    async fn get_mint_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MintQuoteResponse<String>, Error> {
        let quote_id = quote_id.parse()?;
        self.mint
            .get_mint_quote_status(&method, &quote_id)
            .await
            .map(Into::into)
    }

    async fn post_mint(
        &self,
        method: &PaymentMethod,
        request: MintRequest<String>,
    ) -> Result<MintResponse, Error> {
        self.mint.post_mint(method, request.try_into()?).await
    }

    async fn post_batch_check_mint_quote_status(
        &self,
        method: &PaymentMethod,
        request: BatchCheckMintQuoteRequest<String>,
    ) -> Result<Vec<MintQuoteResponse<String>>, Error> {
        self.mint
            .post_batch_check_mint_quote_status(method, request.try_into()?)
            .await
            .map(|r| r.into_iter().map(Into::into).collect())
    }

    async fn post_batch_mint(
        &self,
        method: &PaymentMethod,
        request: BatchMintRequest<String>,
    ) -> Result<MintResponse, Error> {
        self.mint.post_batch_mint(method, request.try_into()?).await
    }

    async fn post_melt_quote(
        &self,
        request: MeltQuoteRequest,
    ) -> Result<MeltQuoteCreateResponse<String>, Error> {
        self.mint
            .post_melt_quote(&request.method(), request)
            .await
            .map(Into::into)
    }

    async fn get_melt_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        let quote_id = quote_id.parse()?;
        self.mint
            .get_melt_quote_status(&method, &quote_id)
            .await
            .map(Into::into)
    }

    async fn post_melt(
        &self,
        method: &PaymentMethod,
        request: MeltRequest<String>,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        let prefer_async = request.is_prefer_async();
        let pending = self.mint.post_melt(method, request.try_into()?).await?;
        if prefer_async || pending.requires_async_response() {
            Ok(pending.into_pending_response().into())
        } else {
            pending.await.map(Into::into)
        }
    }

    async fn post_swap(&self, request: SwapRequest) -> Result<SwapResponse, Error> {
        self.mint.post_swap(request).await
    }

    async fn get_mint_info(&self) -> Result<MintInfo, Error> {
        self.mint.get_mint_info().await
    }

    async fn post_check_state(
        &self,
        request: CheckStateRequest,
    ) -> Result<CheckStateResponse, Error> {
        self.mint.post_check_state(request).await
    }

    async fn post_restore(&self, request: RestoreRequest) -> Result<RestoreResponse, Error> {
        self.mint.post_restore(request).await
    }

    async fn get_auth_wallet(&self) -> Option<AuthWallet> {
        self.auth_wallet.read().await.clone()
    }

    async fn set_auth_wallet(&self, wallet: Option<AuthWallet>) {
        *self.auth_wallet.write().await = wallet;
    }
}

async fn build_test_mint(
    file_backed: bool,
) -> (
    Arc<Mint>,
    Arc<cdk_sqlite::MintSqliteDatabase>,
    Option<PathBuf>,
) {
    let (localstore, temp_dir) = if file_backed {
        let dir = create_temp_dir("cdk-tps-mint");
        let path = dir.join("mint.db");
        let db = cdk_sqlite::MintSqliteDatabase::new(path.to_str().unwrap())
            .await
            .unwrap();
        (Arc::new(db), Some(dir))
    } else {
        let db = cdk_sqlite::mint::memory::empty().await.unwrap();
        (Arc::new(db), None)
    };

    let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
    let mint = build_bench_mint(localstore.clone(), &seed).await;
    (mint, localstore, temp_dir)
}

async fn build_bench_mint(
    localstore: Arc<cdk_sqlite::MintSqliteDatabase>,
    seed: &[u8; 64],
) -> Arc<Mint> {
    let mut mint_builder = MintBuilder::new(localstore.clone());

    let fee_reserve = FeeReserve {
        min_fee_reserve: 1.into(),
        percent_fee_reserve: 0.02,
    };

    let ln_fake_backend = FakeWallet::new(
        fee_reserve,
        HashMap::default(),
        HashSet::default(),
        0, // zero artificial delay
        CurrencyUnit::Sat,
    );

    mint_builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Bolt11),
            MintMeltLimits::new(1, 10_000_000),
            Arc::new(ln_fake_backend),
        )
        .await
        .unwrap();

    mint_builder = mint_builder
        .with_name("tps bench mint".to_string())
        .with_description("tps bench mint".to_string())
        .with_urls(vec!["https://bench.mint.local".to_string()])
        .with_limits(2000, 2000)
        .with_batch_minting(Some(100), Some(vec!["bolt11".to_string()]));

    let mint = mint_builder
        .build_with_seed(localstore, seed)
        .await
        .unwrap();

    mint.set_quote_ttl(QuoteTTL::new(10000, 10000))
        .await
        .unwrap();
    mint
}

/// Pre-mint `count` batches of `denoms` proofs directly via mint blind_sign (bypassing quote setup)
/// so we can benchmark Swap / Melt / CheckState cleanly with valid signed proofs.
async fn premint_valid_proofs(
    mint: &Arc<Mint>,
    count: usize,
    denoms: &[u64],
) -> (Id, cdk::nuts::Keys, Vec<Vec<Proof>>) {
    let keysets = mint.pubkeys();
    let ks = &keysets.keysets[0];
    let keyset_id = ks.id;
    let keys = ks.keys.clone();

    let total_proofs = count * denoms.len();
    let mut blinded_messages = Vec::with_capacity(total_proofs);
    let mut rs = Vec::with_capacity(total_proofs);
    let mut secrets = Vec::with_capacity(total_proofs);

    for _ in 0..count {
        for &amt in denoms {
            let secret = Secret::generate();
            let (b_, r) = blind_message(secret.as_bytes(), None).unwrap();
            blinded_messages.push(BlindedMessage::new(Amount::from(amt), keyset_id, b_));
            rs.push(r);
            secrets.push(secret);
        }
    }

    let sigs = mint
        .blind_sign(blinded_messages, Admission::Unbounded)
        .await
        .unwrap();
    let all_proofs = construct_proofs(sigs, rs, secrets, &keys).unwrap();

    let batches: Vec<Vec<Proof>> = all_proofs
        .chunks(denoms.len())
        .map(|c| c.to_vec())
        .collect();

    (keyset_id, keys, batches)
}

fn generate_blinded_outputs(keyset_id: Id, denoms: &[u64]) -> Vec<BlindedMessage> {
    denoms
        .iter()
        .map(|&amt| {
            let secret = Secret::generate();
            let (b_, _) = blind_message(secret.as_bytes(), None).unwrap();
            BlindedMessage::new(Amount::from(amt), keyset_id, b_)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Suite A: Crypto & Primitive Microbenchmarks
// ---------------------------------------------------------------------------

fn bench_micro<F: FnMut()>(name: &str, iters: usize, mut f: F) {
    // warmup
    for _ in 0..(iters / 10).max(10) {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed();
    let ns_per_op = (elapsed.as_nanos() as f64) / (iters as f64);
    let ops_per_sec = 1e9 / ns_per_op;
    println!(
        "{:<48} | {:>10.2} µs/op | {:>11.0} ops/s | ({} iters)",
        name,
        ns_per_op / 1000.0,
        ops_per_sec,
        iters
    );
}

fn run_suite_crypto() {
    println!("\n================================================================================");
    println!("SUITE A: CRYPTO & PRIMITIVE MICROBENCHMARKS (realistic random keys)");
    println!("================================================================================");

    let mint_sk = SecretKey::generate();
    let mint_pk = mint_sk.public_key();
    let secret = Secret::generate();
    let secret_bytes = secret.as_bytes().to_vec();
    let (blinded_pt, r) = blind_message(&secret_bytes, None).unwrap();
    let c_blind = sign_message(&mint_sk, &blinded_pt).unwrap();
    let c_unblind = unblind_message(&c_blind, &r, &mint_pk).unwrap();
    let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
    let sig_with_dleq =
        BlindSignature::new(Amount::from(8), c_blind, keyset_id, &blinded_pt, &mint_sk).unwrap();
    let dleq = sig_with_dleq.dleq.clone().unwrap();
    let proof_with_dleq = Proof {
        amount: Amount::from(8),
        keyset_id,
        secret: secret.clone(),
        c: c_unblind,
        witness: None,
        dleq: Some(cdk::nuts::nut12::ProofDleq::new(dleq.e, dleq.s, r.clone())),
        p2pk_e: None,
    };

    bench_micro("dhke::hash_to_curve", 10_000, || {
        black_box(hash_to_curve(black_box(&secret_bytes)).unwrap());
    });
    bench_micro("dhke::sign_message (random key)", 5_000, || {
        black_box(sign_message(black_box(&mint_sk), black_box(&blinded_pt)).unwrap());
    });
    bench_micro("dhke::verify_message (random key)", 5_000, || {
        verify_message(
            black_box(&mint_sk),
            black_box(c_unblind),
            black_box(&secret_bytes),
        )
        .unwrap();
    });
    bench_micro("BlindSignature::new (sign + DLEQ)", 2_000, || {
        let c = sign_message(black_box(&mint_sk), black_box(&blinded_pt)).unwrap();
        black_box(
            BlindSignature::new(
                Amount::from(8),
                c,
                keyset_id,
                black_box(&blinded_pt),
                black_box(&mint_sk),
            )
            .unwrap(),
        );
    });
    bench_micro("BlindSignature::verify_dleq", 2_000, || {
        sig_with_dleq
            .verify_dleq(black_box(mint_pk), black_box(blinded_pt))
            .unwrap();
    });
    bench_micro("Proof::verify_dleq", 2_000, || {
        proof_with_dleq.verify_dleq(black_box(mint_pk)).unwrap();
    });
    bench_micro("dhke::hash_e (4 pubkeys)", 20_000, || {
        black_box(hash_e([mint_pk, blinded_pt, c_blind, c_unblind]));
    });
    bench_micro("dhke::blind_message (random r)", 5_000, || {
        black_box(blind_message(black_box(&secret_bytes), None).unwrap());
    });
    bench_micro("dhke::unblind_message", 5_000, || {
        black_box(
            unblind_message(black_box(&c_blind), black_box(&r), black_box(&mint_pk)).unwrap(),
        );
    });

    // NUT-13 PreMintSecrets::from_seed (8 outputs, v00 and v01)
    let seed = [42u8; 64];
    let keyset_v00 = Id::from_str("009a1f293253e41e").unwrap();
    let keyset_v01 =
        Id::from_str("019a1f293253e41e009a1f293253e41e009a1f293253e41e009a1f293253e41e00").unwrap();
    let fee_and_amounts =
        cdk::amount::FeeAndAmounts::from((0, (0..32).map(|i| 1u64 << i).collect::<Vec<_>>()));
    bench_micro("PreMintSecrets::from_seed (v00, 8 outputs)", 200, || {
        black_box(
            PreMintSecrets::from_seed(
                keyset_v00,
                0,
                &seed,
                Amount::from(255),
                &SplitTarget::None,
                &fee_and_amounts,
            )
            .unwrap(),
        );
    });
    bench_micro("PreMintSecrets::from_seed (v01, 8 outputs)", 200, || {
        black_box(
            PreMintSecrets::from_seed(
                keyset_v01,
                0,
                &seed,
                Amount::from(255),
                &SplitTarget::None,
                &fee_and_amounts,
            )
            .unwrap(),
        );
    });

    // Spending conditions on plain proofs (4 and 16 proofs)
    let make_plain_swap = |n: usize| {
        let inputs: Vec<Proof> = (0..n)
            .map(|_| Proof {
                amount: Amount::from(1),
                keyset_id,
                secret: Secret::generate(),
                c: c_unblind,
                witness: None,
                dleq: None,
                p2pk_e: None,
            })
            .collect();
        let outputs: Vec<BlindedMessage> = (0..n)
            .map(|_| BlindedMessage::new(Amount::from(1), keyset_id, blinded_pt))
            .collect();
        SwapRequest::new(inputs, outputs)
    };
    let swap4 = make_plain_swap(4);
    let swap16 = make_plain_swap(16);
    bench_micro(
        "SwapRequest::verify_spending_conditions (4 plain)",
        20_000,
        || {
            swap4.verify_spending_conditions().unwrap();
        },
    );
    bench_micro(
        "SwapRequest::verify_spending_conditions (16 plain)",
        10_000,
        || {
            swap16.verify_spending_conditions().unwrap();
        },
    );

    // Small hot primitives
    let id_str = "009a1f293253e41e";
    bench_micro("Id::to_bytes", 100_000, || {
        black_box(keyset_id.to_bytes());
    });
    bench_micro("Id::to_string", 100_000, || {
        black_box(keyset_id.to_string());
    });
    bench_micro("Id::from_str", 100_000, || {
        black_box(Id::from_str(black_box(id_str)).unwrap());
    });
    bench_micro("CurrencyUnit::Sat.to_string()", 100_000, || {
        black_box(CurrencyUnit::Sat.to_string());
    });
    bench_micro("SecretKey::generate()", 10_000, || {
        black_box(SecretKey::generate());
    });
}

// ---------------------------------------------------------------------------
// Suite B: Signatory Concurrency Scaling (DbSignatory vs EmbeddedSignatory)
// ---------------------------------------------------------------------------

async fn run_suite_signatory() {
    println!("\n================================================================================");
    println!("SUITE B: SIGNATORY CONCURRENCY SCALING (DbSignatory vs embedded::Service)");
    println!("================================================================================");

    let localstore = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let mut supported_units = HashMap::new();
    supported_units.insert(
        CurrencyUnit::Sat,
        (0u64, (0..32).map(|i| 1u64 << i).collect::<Vec<u64>>()),
    );
    let seed = [7u8; 64];
    let db_sig = Arc::new(
        DbSignatory::new(localstore, &seed, supported_units, HashMap::new())
            .await
            .unwrap(),
    );
    db_sig
        .rotate_keyset(cdk_signatory::signatory::RotateKeyArguments {
            unit: CurrencyUnit::Sat,
            amounts: (0..32).map(|i| 1u64 << i).collect(),
            input_fee_ppk: 0,
            keyset_id_type: cdk::nuts::nut02::KeySetVersion::Version00,
            final_expiry: None,
        })
        .await
        .unwrap();
    let embedded_sig = Arc::new(EmbeddedSignatory::new(db_sig.clone()));

    let keysets = db_sig.keysets().await.unwrap();
    let ks = &keysets.keysets[0];
    let keyset_id = ks.id;
    let keys = ks.keys.clone();

    for &batch_size in &[4usize, 16usize] {
        let mut sample_msgs = Vec::with_capacity(batch_size);
        let mut rs = Vec::with_capacity(batch_size);
        let mut secrets = Vec::with_capacity(batch_size);
        for _ in 0..batch_size {
            let s = Secret::generate();
            let (b_, r) = blind_message(s.as_bytes(), None).unwrap();
            sample_msgs.push(BlindedMessage::new(Amount::from(8), keyset_id, b_));
            rs.push(r);
            secrets.push(s);
        }
        let sigs = db_sig
            .blind_sign(sample_msgs.clone(), Admission::Unbounded)
            .await
            .unwrap();
        let sample_proofs = construct_proofs(sigs, rs, secrets, &keys).unwrap();

        for (name, sig) in [
            (
                "embedded::Service",
                embedded_sig.clone() as Arc<dyn Signatory + Send + Sync>,
            ),
            (
                "DbSignatory direct",
                db_sig.clone() as Arc<dyn Signatory + Send + Sync>,
            ),
        ] {
            for &conc in &[1usize, 4, 8, 16] {
                let ops_per_worker = if batch_size == 4 { 200 } else { 80 };
                let total_ops = conc * ops_per_worker;

                // verify_proofs
                let start = Instant::now();
                let mut handles = Vec::with_capacity(conc);
                for _ in 0..conc {
                    let sig = sig.clone();
                    let proofs = sample_proofs.clone();
                    handles.push(tokio::spawn(async move {
                        let mut lats = Vec::with_capacity(ops_per_worker);
                        for _ in 0..ops_per_worker {
                            let t0 = Instant::now();
                            sig.verify_proofs(proofs.clone()).await.unwrap();
                            lats.push(t0.elapsed().as_secs_f64() * 1e6);
                        }
                        lats
                    }));
                }
                let mut all_lats = Vec::with_capacity(total_ops);
                for h in handles {
                    all_lats.extend(h.await.unwrap());
                }
                print_latency_tps(
                    &format!("{} verify_proofs ({}p) c={}", name, batch_size, conc),
                    total_ops,
                    start.elapsed(),
                    all_lats,
                );

                // blind_sign
                let start = Instant::now();
                let mut handles = Vec::with_capacity(conc);
                for _ in 0..conc {
                    let sig = sig.clone();
                    let msgs = sample_msgs.clone();
                    handles.push(tokio::spawn(async move {
                        let mut lats = Vec::with_capacity(ops_per_worker);
                        for _ in 0..ops_per_worker {
                            let t0 = Instant::now();
                            black_box(
                                sig.blind_sign(msgs.clone(), Admission::Unbounded)
                                    .await
                                    .unwrap(),
                            );
                            lats.push(t0.elapsed().as_secs_f64() * 1e6);
                        }
                        lats
                    }));
                }
                let mut all_lats = Vec::with_capacity(total_ops);
                for h in handles {
                    all_lats.extend(h.await.unwrap());
                }
                print_latency_tps(
                    &format!("{} blind_sign    ({}m) c={}", name, batch_size, conc),
                    total_ops,
                    start.elapsed(),
                    all_lats,
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Suite C: Mint Swap TPS (SQLite memory & file-backed WAL)
// ---------------------------------------------------------------------------

async fn bench_mint_swap_case(
    label: &str,
    file_backed: bool,
    denoms: &[u64],
    conc: usize,
    ops_per_worker: usize,
) {
    let (mint, _db, temp_dir) = build_test_mint(file_backed).await;
    time_swaps(&mint, label, denoms, conc, ops_per_worker).await;

    drop(mint);
    if let Some(dir) = temp_dir {
        let _ = fs::remove_dir_all(dir);
    }
}

async fn time_swaps(
    mint: &Arc<Mint>,
    label: &str,
    denoms: &[u64],
    conc: usize,
    ops_per_worker: usize,
) {
    let total_ops = conc * ops_per_worker;

    // Pre-generate all SwapRequests upfront so timing measures pure Mint TPS
    let (keyset_id, _keys, proof_batches) = premint_valid_proofs(mint, total_ops, denoms).await;
    let mut worker_requests: Vec<Vec<SwapRequest>> = vec![Vec::with_capacity(ops_per_worker); conc];
    for (idx, proofs) in proof_batches.into_iter().enumerate() {
        let outputs = generate_blinded_outputs(keyset_id, denoms);
        worker_requests[idx % conc].push(SwapRequest::new(proofs, outputs));
    }

    let start = Instant::now();
    let mut handles = Vec::with_capacity(conc);
    for reqs in worker_requests {
        let mint = mint.clone();
        handles.push(tokio::spawn(async move {
            let mut lats = Vec::with_capacity(reqs.len());
            for req in reqs {
                let t0 = Instant::now();
                black_box(mint.process_swap_request(req).await.unwrap());
                lats.push(t0.elapsed().as_secs_f64() * 1e6);
            }
            lats
        }));
    }
    let mut all_lats = Vec::with_capacity(total_ops);
    for h in handles {
        all_lats.extend(h.await.unwrap());
    }
    print_latency_tps(label, total_ops, start.elapsed(), all_lats);
}

async fn run_suite_mint_swap() {
    println!("\n================================================================================");
    println!("SUITE C: MINT SWAP TPS (pre-built requests -> pure Mint::process_swap_request)");
    println!("================================================================================");

    let denoms4 = [1, 2, 4, 8];
    let denoms16 = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];

    // SQLite :memory: (4-in/4-out)
    for &(conc, ops_w) in &[(1, 300), (4, 100), (8, 60), (16, 40), (32, 25)] {
        bench_mint_swap_case(
            &format!("Mint Swap 4x4  [sqlite :memory:] c={}", conc),
            false,
            &denoms4,
            conc,
            ops_w,
        )
        .await;
    }

    // SQLite :memory: (16-in/16-out)
    for &(conc, ops_w) in &[(1, 100), (8, 25), (16, 15)] {
        bench_mint_swap_case(
            &format!("Mint Swap 16x16 [sqlite :memory:] c={}", conc),
            false,
            &denoms16,
            conc,
            ops_w,
        )
        .await;
    }

    // SQLite file-backed WAL (4-in/4-out)
    for &(conc, ops_w) in &[(1, 100), (4, 40), (8, 25), (16, 15)] {
        bench_mint_swap_case(
            &format!("Mint Swap 4x4  [sqlite file WAL] c={}", conc),
            true,
            &denoms4,
            conc,
            ops_w,
        )
        .await;
    }
}

// ---------------------------------------------------------------------------
// Suite C2: Span-level Phase Profiler for Swap (isolated pass with tracing)
// ---------------------------------------------------------------------------

async fn run_suite_swap_profile(collector: &ProfilingCollector) {
    println!("\n================================================================================");
    println!("SUITE C2: PHASE-LEVEL SPAN PROFILE (Swap 4x4, SQLite :memory: & file WAL)");
    println!("================================================================================");

    let denoms4 = [1, 2, 4, 8];

    for &(file_backed, conc, ops_w, title) in &[
        (false, 1usize, 100usize, "Swap 4x4 sqlite:memory c=1"),
        (false, 16usize, 20usize, "Swap 4x4 sqlite:memory c=16"),
        (true, 1usize, 50usize, "Swap 4x4 sqlite:file-WAL c=1"),
        (true, 8usize, 15usize, "Swap 4x4 sqlite:file-WAL c=8"),
    ] {
        let (mint, _db, temp_dir) = build_test_mint(file_backed).await;
        let total_ops = conc * ops_w;
        let (keyset_id, _keys, proof_batches) =
            premint_valid_proofs(&mint, total_ops, &denoms4).await;
        let mut worker_requests: Vec<Vec<SwapRequest>> = vec![Vec::with_capacity(ops_w); conc];
        for (idx, proofs) in proof_batches.into_iter().enumerate() {
            let outputs = generate_blinded_outputs(keyset_id, &denoms4);
            worker_requests[idx % conc].push(SwapRequest::new(proofs, outputs));
        }

        collector.reset();
        let mut handles = Vec::with_capacity(conc);
        for reqs in worker_requests {
            let mint = mint.clone();
            handles.push(tokio::spawn(async move {
                for req in reqs {
                    black_box(mint.process_swap_request(req).await.unwrap());
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        collector.print_report(title, total_ops as u64);

        drop(mint);
        if let Some(dir) = temp_dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

// ---------------------------------------------------------------------------
// Suite D: Mint Issue, Melt (FakeWallet 0-delay), and CheckState TPS
// ---------------------------------------------------------------------------

async fn bench_mint_issue_case(label: &str, file_backed: bool, conc: usize, ops_w: usize) {
    let (mint, db, temp_dir) = build_test_mint(file_backed).await;
    let total_ops = conc * ops_w;
    let denoms = [1u64, 2, 4, 8];
    let amount = Amount::from(15);
    let keyset_id = mint.pubkeys().keysets[0].id;

    // Pre-create & mark paid `total_ops` mint quotes
    let mut worker_requests: Vec<Vec<MintInput>> = vec![Vec::with_capacity(ops_w); conc];
    for idx in 0..total_ops {
        let q_req = MintQuoteBolt11Request {
            amount,
            unit: CurrencyUnit::Sat,
            description: None,
            pubkey: None,
        };
        let q_resp = mint
            .get_mint_quote(MintQuoteRequest::Bolt11(q_req))
            .await
            .unwrap();
        let quote_id = match q_resp {
            MintQuoteResponse::Bolt11(r) => r.quote,
            _ => unreachable!(),
        };
        // Mark quote paid in DB directly so process_mint_request is ready
        {
            let mut tx = MintDatabase::begin_transaction(db.as_ref()).await.unwrap();
            let mut acquired = tx.get_mint_quote(&quote_id).await.unwrap().unwrap();
            let pay_resp = WaitPaymentResponse {
                payment_identifier: acquired.request_lookup_id.clone(),
                payment_amount: Amount::new(15, CurrencyUnit::Sat),
                payment_id: format!("bench-pay-{}", idx),
            };
            mint.pay_mint_quote(&mut tx, &mut acquired, pay_resp)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }

        let outputs = generate_blinded_outputs(keyset_id, &denoms);
        let req = MintRequest {
            quote: quote_id,
            outputs,
            signature: None,
        };
        worker_requests[idx % conc].push(MintInput::Single(req));
    }

    let start = Instant::now();
    let mut handles = Vec::with_capacity(conc);
    for reqs in worker_requests {
        let mint = mint.clone();
        handles.push(tokio::spawn(async move {
            let mut lats = Vec::with_capacity(reqs.len());
            for req in reqs {
                let t0 = Instant::now();
                black_box(mint.process_mint_request(req).await.unwrap());
                lats.push(t0.elapsed().as_secs_f64() * 1e6);
            }
            lats
        }));
    }
    let mut all_lats = Vec::with_capacity(total_ops);
    for h in handles {
        all_lats.extend(h.await.unwrap());
    }
    print_latency_tps(label, total_ops, start.elapsed(), all_lats);

    drop(mint);
    if let Some(dir) = temp_dir {
        let _ = fs::remove_dir_all(dir);
    }
}

async fn bench_mint_melt_case(label: &str, file_backed: bool, conc: usize, ops_w: usize) {
    let (mint, _db, temp_dir) = build_test_mint(file_backed).await;
    let total_ops = conc * ops_w;
    // Invoice = 10 sat, fee_reserve = 1 sat -> inputs = 15 sat (1+2+4+8), change = 2 outputs
    let input_denoms = [1u64, 2, 4, 8];
    let change_denoms = [1u64, 2, 4];
    let (keyset_id, _keys, proof_batches) =
        premint_valid_proofs(&mint, total_ops, &input_denoms).await;

    let mut worker_requests: Vec<Vec<MeltRequest<cdk::mint::QuoteId>>> =
        vec![Vec::with_capacity(ops_w); conc];
    for (idx, proofs) in proof_batches.into_iter().enumerate() {
        let invoice = create_fake_invoice(10_000, format!("bench-melt-{}", idx));
        let mq_req = MeltQuoteBolt11Request {
            request: invoice,
            unit: CurrencyUnit::Sat,
            options: None,
        };
        let mq_resp = mint
            .get_melt_quote(MeltQuoteRequest::Bolt11(mq_req))
            .await
            .unwrap();
        let quote_id = match mq_resp {
            MeltQuoteCreateResponse::Bolt11(r) => r.quote,
            _ => unreachable!(),
        };
        let outputs = generate_blinded_outputs(keyset_id, &change_denoms);
        worker_requests[idx % conc].push(MeltRequest::new(quote_id, proofs, Some(outputs)));
    }

    let start = Instant::now();
    let mut handles = Vec::with_capacity(conc);
    for reqs in worker_requests {
        let mint = mint.clone();
        handles.push(tokio::spawn(async move {
            let mut lats = Vec::with_capacity(reqs.len());
            for req in reqs {
                let t0 = Instant::now();
                let pending = mint.melt(&req).await.unwrap();
                black_box(pending.await.unwrap());
                lats.push(t0.elapsed().as_secs_f64() * 1e6);
            }
            lats
        }));
    }
    let mut all_lats = Vec::with_capacity(total_ops);
    for h in handles {
        all_lats.extend(h.await.unwrap());
    }
    print_latency_tps(label, total_ops, start.elapsed(), all_lats);

    drop(mint);
    if let Some(dir) = temp_dir {
        let _ = fs::remove_dir_all(dir);
    }
}

async fn bench_mint_checkstate_case(label: &str, file_backed: bool, conc: usize, ops_w: usize) {
    let (mint, _db, temp_dir) = build_test_mint(file_backed).await;
    let denoms = [1u64, 2, 4, 8, 16, 32, 64, 128, 256, 512];
    let (keyset_id, _keys, mut batches) = premint_valid_proofs(&mint, 2, &denoms).await;
    let to_spend = batches.pop().unwrap();
    let unspent = batches.pop().unwrap();

    // Spend first 10 proofs via swap so DB has 10 spent proofs
    let spent_ys = to_spend.ys().unwrap();
    let unspent_ys = unspent.ys().unwrap();
    let outputs = generate_blinded_outputs(keyset_id, &denoms);
    mint.process_swap_request(SwapRequest::new(to_spend, outputs))
        .await
        .unwrap();

    let mut query_ys = Vec::with_capacity(20);
    query_ys.extend(spent_ys);
    query_ys.extend(unspent_ys);
    let check_req = CheckStateRequest { ys: query_ys };

    time_checkstate(&mint, label, vec![check_req], conc, ops_w).await;

    drop(mint);
    if let Some(dir) = temp_dir {
        let _ = fs::remove_dir_all(dir);
    }
}

async fn time_checkstate(
    mint: &Arc<Mint>,
    label: &str,
    requests: Vec<CheckStateRequest>,
    conc: usize,
    ops_w: usize,
) {
    let requests = Arc::new(requests);
    let total_ops = conc * ops_w;
    let start = Instant::now();
    let mut handles = Vec::with_capacity(conc);
    for worker in 0..conc {
        let mint = mint.clone();
        let requests = requests.clone();
        let offset = worker * requests.len() / conc;
        handles.push(tokio::spawn(async move {
            let mut lats = Vec::with_capacity(ops_w);
            for req in requests.iter().cycle().skip(offset).take(ops_w) {
                let t0 = Instant::now();
                black_box(mint.check_state(req).await.unwrap());
                lats.push(t0.elapsed().as_secs_f64() * 1e6);
            }
            lats
        }));
    }
    let mut all_lats = Vec::with_capacity(total_ops);
    for h in handles {
        all_lats.extend(h.await.unwrap());
    }
    print_latency_tps(label, total_ops, start.elapsed(), all_lats);
}

async fn run_suite_mint_ops() {
    println!("\n================================================================================");
    println!("SUITE D: MINT ISSUE, MELT (FakeWallet 0-delay), AND CHECKSTATE TPS");
    println!("================================================================================");

    bench_mint_issue_case("Mint Issue 4out [sqlite :memory:] c=1", false, 1, 200).await;
    bench_mint_issue_case("Mint Issue 4out [sqlite :memory:] c=16", false, 16, 30).await;
    bench_mint_issue_case("Mint Issue 4out [sqlite file WAL] c=1", true, 1, 80).await;
    bench_mint_issue_case("Mint Issue 4out [sqlite file WAL] c=8", true, 8, 20).await;

    bench_mint_melt_case("Mint Melt 4in+3chg [sqlite :memory:] c=1", false, 1, 100).await;
    bench_mint_melt_case("Mint Melt 4in+3chg [sqlite :memory:] c=8", false, 8, 25).await;
    bench_mint_melt_case("Mint Melt 4in+3chg [sqlite file WAL] c=1", true, 1, 40).await;
    bench_mint_melt_case("Mint Melt 4in+3chg [sqlite file WAL] c=8", true, 8, 12).await;

    bench_mint_checkstate_case("CheckState 10sp+10un [sqlite :memory:] c=1", false, 1, 500).await;
    bench_mint_checkstate_case(
        "CheckState 10sp+10un [sqlite :memory:] c=16",
        false,
        16,
        100,
    )
    .await;
    bench_mint_checkstate_case("CheckState 10sp+10un [sqlite file WAL] c=1", true, 1, 300).await;
    bench_mint_checkstate_case("CheckState 10sp+10un [sqlite file WAL] c=16", true, 16, 60).await;
}

// ---------------------------------------------------------------------------
// Suite F: Wallet TPS & Aged-Wallet Scalability (SQLite)
// ---------------------------------------------------------------------------

async fn run_suite_wallet() {
    println!("\n================================================================================");
    println!("SUITE F: WALLET TPS & AGED-WALLET SCALABILITY (in-process Mint + SQLite Wallet)");
    println!("================================================================================");

    for &spent_history in &[0usize, 1_000, 5_000] {
        let (mint, mint_db, mint_dir) = build_test_mint(false).await;
        let wallet_dir = create_temp_dir("cdk-tps-wallet");
        let wallet_db_path = wallet_dir.join("wallet.db");
        let wallet_db = Arc::new(
            cdk_sqlite::WalletSqliteDatabase::new(wallet_db_path.to_str().unwrap())
                .await
                .unwrap(),
        );
        let mint_url: cdk::mint_url::MintUrl = "https://bench.mint.local".parse().unwrap();
        let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");
        let connector = DirectMintConnection::new(mint.clone());

        let wallet = WalletBuilder::new()
            .mint_url(mint_url.clone())
            .unit(CurrencyUnit::Sat)
            .localstore(wallet_db.clone())
            .seed(seed)
            .client(connector)
            .build()
            .unwrap();

        // Warm metadata cache & mint initial balance
        let q = wallet
            .mint_quote(
                PaymentMethod::BOLT11,
                Some(Amount::from(100_000)),
                None,
                None,
            )
            .await
            .unwrap();
        {
            let mut tx = MintDatabase::begin_transaction(mint_db.as_ref())
                .await
                .unwrap();
            let qid = q.id.parse().unwrap();
            let mut acquired = tx.get_mint_quote(&qid).await.unwrap().unwrap();
            let pay_resp = WaitPaymentResponse {
                payment_identifier: acquired.request_lookup_id.clone(),
                payment_amount: Amount::new(100_000, CurrencyUnit::Sat),
                payment_id: "wallet-seed-fund".to_string(),
            };
            mint.pay_mint_quote(&mut tx, &mut acquired, pay_resp)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        wallet.mint(&q.id, SplitTarget::None, None).await.unwrap();

        // Seed `spent_history` historical State::Spent proofs into wallet SQLite DB
        if spent_history > 0 {
            let keyset_id = mint.pubkeys().keysets[0].id;
            let dummy_c = SecretKey::generate().public_key();
            let mut batch = Vec::with_capacity(spent_history);
            for _ in 0..spent_history {
                let p = Proof {
                    amount: Amount::from(1),
                    keyset_id,
                    secret: Secret::generate(),
                    c: dummy_c,
                    witness: None,
                    dleq: None,
                    p2pk_e: None,
                };
                batch.push(
                    ProofInfo::new(p, mint_url.clone(), State::Spent, CurrencyUnit::Sat).unwrap(),
                );
            }
            // Insert in chunks of 500
            for chunk in batch.chunks(500) {
                wallet_db
                    .update_proofs(chunk.to_vec(), vec![])
                    .await
                    .unwrap();
            }
        }

        // Benchmark send + receive round-trip on this wallet (send 15 sats -> receive back)
        let iters = if spent_history >= 5_000 { 15 } else { 30 };
        let mut send_lats = Vec::with_capacity(iters);
        let mut recv_lats = Vec::with_capacity(iters);
        let mut swap_lats = Vec::with_capacity(iters);

        let t_total_send = Instant::now();
        let mut tokens = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = Instant::now();
            let prepared = wallet
                .prepare_send(Amount::from(15), cdk::wallet::SendOptions::default())
                .await
                .unwrap();
            let token = prepared.confirm(None).await.unwrap();
            send_lats.push(t0.elapsed().as_secs_f64() * 1e6);
            tokens.push(token.to_string());
        }
        print_latency_tps(
            &format!("Wallet send (prepare+confirm) [{} spent]", spent_history),
            iters,
            t_total_send.elapsed(),
            send_lats,
        );

        let t_total_recv = Instant::now();
        for tok in tokens {
            let t0 = Instant::now();
            wallet
                .receive(&tok, cdk::wallet::ReceiveOptions::default())
                .await
                .unwrap();
            recv_lats.push(t0.elapsed().as_secs_f64() * 1e6);
        }
        print_latency_tps(
            &format!("Wallet receive                [{} spent]", spent_history),
            iters,
            t_total_recv.elapsed(),
            recv_lats,
        );

        // Standalone Wallet::swap on 4 unspent proofs
        let t_total_swap = Instant::now();
        for _ in 0..iters {
            let unspent = wallet.get_unspent_proofs().await.unwrap();
            let input: Vec<Proof> = unspent.into_iter().take(4).collect();
            let t0 = Instant::now();
            black_box(
                wallet
                    .swap(None, SplitTarget::None, input, None, false, false)
                    .await
                    .unwrap(),
            );
            swap_lats.push(t0.elapsed().as_secs_f64() * 1e6);
        }
        print_latency_tps(
            &format!("Wallet swap (4 proofs)        [{} spent]", spent_history),
            iters,
            t_total_swap.elapsed(),
            swap_lats,
        );

        drop(wallet);
        drop(mint);
        let _ = fs::remove_dir_all(wallet_dir);
        if let Some(dir) = mint_dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let filter = args.first().map(|s| s.as_str()).unwrap_or("all");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    if filter == "sqlite-history-seed" {
        rt.block_on(sqlite_history::seed(
            args.get(1)
                .expect("expected a new fixture directory")
                .as_ref(),
        ));
        return;
    }
    if filter == "sqlite-history" {
        let dir = args.get(1).expect("expected a fixture directory").as_ref();
        let workload = args.get(2).expect("expected swap or checkstate");
        let concurrency = args.get(3).expect("expected 1 or 16").parse().unwrap();
        rt.block_on(sqlite_history::measure(dir, workload, concurrency));
        return;
    }
    if filter == "all" || filter == "crypto" {
        run_suite_crypto();
    }
    if filter == "all" || filter == "signatory" {
        rt.block_on(run_suite_signatory());
    }
    if filter == "all" || filter == "swap" {
        rt.block_on(run_suite_mint_swap());
    }
    if filter == "all" || filter == "mint_ops" {
        rt.block_on(run_suite_mint_ops());
    }
    if filter == "all" || filter == "wallet" {
        rt.block_on(run_suite_wallet());
    }
    if filter == "all" || filter == "profile" {
        // Install tracing subscriber ONLY for the profiling pass so TPS runs have zero subscriber overhead
        let collector = ProfilingCollector::default();
        let subscriber = tracing_subscriber::registry().with(TracingProfilerLayer {
            collector: collector.clone(),
        });
        tracing::subscriber::set_global_default(subscriber).unwrap();
        rt.block_on(run_suite_swap_profile(&collector));
    }
}
