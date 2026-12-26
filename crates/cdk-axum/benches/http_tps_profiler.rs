#![allow(missing_docs)]
#![allow(clippy::unwrap_used)]
#![allow(clippy::use_debug)]

use std::collections::{HashMap, HashSet};
use std::hint::black_box;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{env, fs};

use bip39::Mnemonic;
use cdk::dhke::{blind_message, construct_proofs};
use cdk::mint::{Admission, Mint, MintBuilder, MintMeltLimits};
use cdk::nuts::nut00::{KnownMethod, ProofsMethods};
use cdk::nuts::{
    BlindedMessage, CheckStateRequest, CurrencyUnit, Id, PaymentMethod, Proof, SwapRequest,
};
use cdk::secret::Secret;
use cdk::types::{FeeReserve, QuoteTTL};
use cdk::Amount;
use cdk_fake_wallet::FakeWallet;
use tokio::net::TcpListener;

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
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = env::temp_dir().join(format!("{}-{}-{}", prefix, std::process::id(), id));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Minimal persistent HTTP/1.1 keep-alive client over loopback TCP to measure
/// true Axum + JSON + NUT-19 cache + Mint TPS without client-side pooling bottlenecks.
struct KeepAliveClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl KeepAliveClient {
    fn connect(addr: std::net::SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        Self {
            stream,
            buf: vec![0u8; 64 * 1024],
        }
    }

    fn post_json(&mut self, path: &str, body: &[u8]) -> u16 {
        let req = format!(
            "POST {} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
            path,
            body.len()
        );
        self.stream.write_all(req.as_bytes()).unwrap();
        self.stream.write_all(body).unwrap();

        self.read_response_status()
    }

    fn get(&mut self, path: &str) -> u16 {
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n",
            path
        );
        self.stream.write_all(req.as_bytes()).unwrap();
        self.read_response_status()
    }

    fn read_response_status(&mut self) -> u16 {
        let mut total = 0usize;
        let header_end = loop {
            if total == self.buf.len() {
                self.buf.resize(self.buf.len() * 2, 0);
            }
            let n = self.stream.read(&mut self.buf[total..]).unwrap();
            assert!(n > 0, "unexpected EOF reading HTTP response");
            total += n;
            if let Some(pos) = find_header_end(&self.buf[..total]) {
                break pos;
            }
        };

        let header_str = std::str::from_utf8(&self.buf[..header_end]).unwrap();
        let status: u16 = header_str
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();

        let mut content_length: Option<usize> = None;
        let mut chunked = false;
        for line in header_str.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_length = Some(v.trim().parse().unwrap());
                } else if k.eq_ignore_ascii_case("transfer-encoding")
                    && v.to_ascii_lowercase().contains("chunked")
                {
                    chunked = true;
                }
            }
        }

        let body_start = header_end + 4;
        if let Some(len) = content_length {
            let expected = body_start + len;
            while total < expected {
                if total == self.buf.len() {
                    self.buf.resize(self.buf.len() * 2, 0);
                }
                let n = self.stream.read(&mut self.buf[total..]).unwrap();
                assert!(n > 0, "unexpected EOF reading body");
                total += n;
            }
        } else if chunked {
            // Read until trailing 0\r\n\r\n
            while !self.buf[body_start..total].ends_with(b"0\r\n\r\n") {
                if total == self.buf.len() {
                    self.buf.resize(self.buf.len() * 2, 0);
                }
                let n = self.stream.read(&mut self.buf[total..]).unwrap();
                assert!(n > 0, "unexpected EOF reading chunked body");
                total += n;
            }
        }

        black_box(&self.buf[body_start..total]);
        status
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn build_test_mint(file_backed: bool) -> (Arc<Mint>, Option<PathBuf>) {
    let (localstore, temp_dir) = if file_backed {
        let dir = create_temp_dir("cdk-http-tps-mint");
        let path = dir.join("mint.db");
        let db =
            cdk_sqlite::MintSqliteDatabase::new(cdk_sqlite::SqliteConfig::file(&path).unwrap())
                .await
                .unwrap();
        (Arc::new(db), Some(dir))
    } else {
        let db = cdk_sqlite::mint::memory::empty().await.unwrap();
        (Arc::new(db), None)
    };

    let mut mint_builder = MintBuilder::new(localstore.clone());
    let fee_reserve = FeeReserve {
        min_fee_reserve: 1.into(),
        percent_fee_reserve: 0.02,
    };
    let ln_fake_backend = FakeWallet::new(
        fee_reserve,
        HashMap::default(),
        HashSet::default(),
        0,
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

    let mnemonic = Mnemonic::generate(12).unwrap();
    mint_builder = mint_builder
        .with_name("http tps mint".to_string())
        .with_description("http tps mint".to_string())
        .with_urls(vec!["https://bench.mint.local".to_string()])
        .with_limits(2000, 2000);

    let mint = mint_builder
        .build_with_seed(localstore.clone(), &mnemonic.to_seed_normalized(""))
        .await
        .unwrap();

    mint.set_quote_ttl(QuoteTTL::new(10000, 10000))
        .await
        .unwrap();
    (mint, temp_dir)
}

async fn premint_valid_proofs(
    mint: &Arc<Mint>,
    count: usize,
    denoms: &[u64],
) -> (Id, Vec<Vec<Proof>>) {
    let keysets = mint.pubkeys();
    let ks = &keysets.keysets[0];
    let keyset_id = ks.id;
    let keys = ks.keys.clone();

    let total = count * denoms.len();
    let mut blinded_messages = Vec::with_capacity(total);
    let mut rs = Vec::with_capacity(total);
    let mut secrets = Vec::with_capacity(total);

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
    let batches = all_proofs
        .chunks(denoms.len())
        .map(|c| c.to_vec())
        .collect();
    (keyset_id, batches)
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

async fn bench_http_swap(label: &str, file_backed: bool, conc: usize, ops_w: usize) {
    let (mint, temp_dir) = build_test_mint(file_backed).await;
    let total_ops = conc * ops_w;
    let denoms = [1u64, 2, 4, 8];
    let (keyset_id, proof_batches) = premint_valid_proofs(&mint, total_ops, &denoms).await;

    let mut worker_bodies: Vec<Vec<Vec<u8>>> = vec![Vec::with_capacity(ops_w); conc];
    for (idx, proofs) in proof_batches.into_iter().enumerate() {
        let outputs = generate_blinded_outputs(keyset_id, &denoms);
        let body = serde_json::to_vec(&SwapRequest::new(proofs, outputs)).unwrap();
        worker_bodies[idx % conc].push(body);
    }

    let router = cdk_axum::create_mint_router(mint.clone(), vec!["bolt11".to_string()])
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let start = Instant::now();
    let mut threads = Vec::with_capacity(conc);
    for bodies in worker_bodies {
        threads.push(std::thread::spawn(move || {
            let mut client = KeepAliveClient::connect(addr);
            let mut lats = Vec::with_capacity(bodies.len());
            for body in bodies {
                let t0 = Instant::now();
                let status = client.post_json("/v1/swap", &body);
                assert_eq!(status, 200, "swap HTTP status {}", status);
                lats.push(t0.elapsed().as_secs_f64() * 1e6);
            }
            lats
        }));
    }
    let mut all_lats = Vec::with_capacity(total_ops);
    for t in threads {
        all_lats.extend(t.join().unwrap());
    }
    print_latency_tps(label, total_ops, start.elapsed(), all_lats);

    server.abort();
    drop(mint);
    if let Some(dir) = temp_dir {
        let _ = fs::remove_dir_all(dir);
    }
}

async fn bench_http_swap_cache_hit(label: &str, conc: usize, ops_w: usize) {
    let (mint, _temp_dir) = build_test_mint(false).await;
    let denoms = [1u64, 2, 4, 8];
    let (keyset_id, mut batches) = premint_valid_proofs(&mint, 1, &denoms).await;
    let body = Arc::new(
        serde_json::to_vec(&SwapRequest::new(
            batches.pop().unwrap(),
            generate_blinded_outputs(keyset_id, &denoms),
        ))
        .unwrap(),
    );

    let router = cdk_axum::create_mint_router(mint.clone(), vec!["bolt11".to_string()])
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // Prime cache with 1 request
    {
        let mut client = KeepAliveClient::connect(addr);
        assert_eq!(client.post_json("/v1/swap", &body), 200);
    }

    let total_ops = conc * ops_w;
    let start = Instant::now();
    let mut threads = Vec::with_capacity(conc);
    for _ in 0..conc {
        let body = body.clone();
        threads.push(std::thread::spawn(move || {
            let mut client = KeepAliveClient::connect(addr);
            let mut lats = Vec::with_capacity(ops_w);
            for _ in 0..ops_w {
                let t0 = Instant::now();
                let status = client.post_json("/v1/swap", &body);
                assert_eq!(status, 200);
                lats.push(t0.elapsed().as_secs_f64() * 1e6);
            }
            lats
        }));
    }
    let mut all_lats = Vec::with_capacity(total_ops);
    for t in threads {
        all_lats.extend(t.join().unwrap());
    }
    print_latency_tps(label, total_ops, start.elapsed(), all_lats);

    server.abort();
}

async fn bench_http_checkstate_and_keys() {
    let (mint, _temp_dir) = build_test_mint(false).await;
    let denoms = [1u64, 2, 4, 8, 16, 32, 64, 128, 256, 512];
    let (keyset_id, mut batches) = premint_valid_proofs(&mint, 2, &denoms).await;
    let to_spend = batches.pop().unwrap();
    let unspent = batches.pop().unwrap();
    let spent_ys = to_spend.ys().unwrap();
    let unspent_ys = unspent.ys().unwrap();
    mint.process_swap_request(SwapRequest::new(
        to_spend,
        generate_blinded_outputs(keyset_id, &denoms),
    ))
    .await
    .unwrap();

    let mut ys = Vec::with_capacity(20);
    ys.extend(spent_ys);
    ys.extend(unspent_ys);
    let check_body = Arc::new(serde_json::to_vec(&CheckStateRequest { ys }).unwrap());

    let router = cdk_axum::create_mint_router(mint.clone(), vec!["bolt11".to_string()])
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    for &(conc, ops_w) in &[(1usize, 400usize), (16, 150)] {
        let total_ops = conc * ops_w;
        let start = Instant::now();
        let mut threads = Vec::with_capacity(conc);
        for _ in 0..conc {
            let body = check_body.clone();
            threads.push(std::thread::spawn(move || {
                let mut client = KeepAliveClient::connect(addr);
                let mut lats = Vec::with_capacity(ops_w);
                for _ in 0..ops_w {
                    let t0 = Instant::now();
                    let status = client.post_json("/v1/checkstate", &body);
                    assert_eq!(status, 200);
                    lats.push(t0.elapsed().as_secs_f64() * 1e6);
                }
                lats
            }));
        }
        let mut all_lats = Vec::with_capacity(total_ops);
        for t in threads {
            all_lats.extend(t.join().unwrap());
        }
        print_latency_tps(
            &format!("HTTP POST /v1/checkstate (10sp+10un) c={}", conc),
            total_ops,
            start.elapsed(),
            all_lats,
        );
    }

    // GET /v1/keys (pure HTTP + middleware + keyset serialization baseline)
    for &(conc, ops_w) in &[(1usize, 1000usize), (16, 300)] {
        let total_ops = conc * ops_w;
        let start = Instant::now();
        let mut threads = Vec::with_capacity(conc);
        for _ in 0..conc {
            threads.push(std::thread::spawn(move || {
                let mut client = KeepAliveClient::connect(addr);
                let mut lats = Vec::with_capacity(ops_w);
                for _ in 0..ops_w {
                    let t0 = Instant::now();
                    let status = client.get("/v1/keys");
                    assert_eq!(status, 200);
                    lats.push(t0.elapsed().as_secs_f64() * 1e6);
                }
                lats
            }));
        }
        let mut all_lats = Vec::with_capacity(total_ops);
        for t in threads {
            all_lats.extend(t.join().unwrap());
        }
        print_latency_tps(
            &format!("HTTP GET  /v1/keys c={}", conc),
            total_ops,
            start.elapsed(),
            all_lats,
        );
    }

    server.abort();
}

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        println!(
            "\n================================================================================"
        );
        println!("SUITE E: FULL END-TO-END HTTP MINT TPS (cdk-axum + NUT-19 cache + JSON + TCP)");
        println!(
            "================================================================================"
        );

        bench_http_swap("HTTP POST /v1/swap 4x4 [sqlite:mem] c=1", false, 1, 200).await;
        bench_http_swap("HTTP POST /v1/swap 4x4 [sqlite:mem] c=8", false, 8, 50).await;
        bench_http_swap("HTTP POST /v1/swap 4x4 [sqlite:mem] c=16", false, 16, 35).await;
        bench_http_swap("HTTP POST /v1/swap 4x4 [sqlite:file] c=1", true, 1, 80).await;
        bench_http_swap("HTTP POST /v1/swap 4x4 [sqlite:file] c=8", true, 8, 25).await;

        bench_http_swap_cache_hit("HTTP POST /v1/swap NUT-19 cache hit c=1", 1, 1000).await;
        bench_http_swap_cache_hit("HTTP POST /v1/swap NUT-19 cache hit c=16", 16, 400).await;

        bench_http_checkstate_and_keys().await;
    });
}
