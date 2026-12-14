//! File-backed mint benchmarks against a reusable snapshot of completed swaps.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use cdk::cdk_database::MintDatabase;
use cdk::mint::Mint;
use cdk::nuts::nut00::ProofsMethods;
use cdk::nuts::{CheckStateRequest, SecretKey, State, SwapRequest};
use cdk_sqlite::MintSqliteDatabase;

use super::{
    build_bench_mint, create_temp_dir, generate_blinded_outputs, premint_valid_proofs,
    time_checkstate, time_swaps,
};

const DENOMS: &[u64] = &[1, 2, 4, 8];
const HISTORY_BATCHES: usize = 256;
const SWAPS_PER_BATCH: usize = 128;

async fn open_mint(path: &Path) -> (Arc<Mint>, Arc<MintSqliteDatabase>) {
    let db = Arc::new(MintSqliteDatabase::new(path.to_path_buf()).await.unwrap());
    // All copies of this synthetic fixture use the same mint keyset.
    (build_bench_mint(db.clone(), &[42; 64]).await, db)
}

pub(super) async fn seed(dir: &Path) {
    fs::create_dir(dir).expect("use a new directory for the synthetic fixture");
    let path = dir.join("mint.db");
    let (mint, db) = open_mint(&path).await;
    let mut read_requests = Vec::new();
    let mut spent = Vec::new();

    for _ in 0..HISTORY_BATCHES {
        let (id, _, batches) = premint_valid_proofs(&mint, SWAPS_PER_BATCH, DENOMS).await;
        for (i, proofs) in batches.into_iter().enumerate() {
            if i % 16 == 0 {
                spent.extend(proofs.ys().unwrap());
            }
            let outputs = generate_blinded_outputs(id, DENOMS);
            mint.process_swap_request(SwapRequest::new(proofs, outputs))
                .await
                .unwrap();
        }
    }
    // Spread reads across the history, mixing ten spent keys with ten misses.
    for hits in spent.chunks_exact(10) {
        let mut ys = hits.to_vec();
        ys.extend((0..10).map(|_| SecretKey::generate().public_key()));
        read_requests.push(CheckStateRequest { ys });
    }

    drop(mint);
    db.close().await.unwrap();
    fs::write(
        dir.join("checks.json"),
        serde_json::to_vec(&read_requests).unwrap(),
    )
    .unwrap();
    println!(
        "Seeded {} swaps, {} CheckState requests, {} database bytes",
        HISTORY_BATCHES * SWAPS_PER_BATCH,
        read_requests.len(),
        fs::metadata(path).unwrap().len()
    );
}

pub(super) async fn measure(fixture: &Path, workload: &str, concurrency: usize) {
    assert!(
        matches!(concurrency, 1 | 16),
        "expected concurrency 1 or 16"
    );
    let dir = create_temp_dir("cdk-sqlite-history");
    let path = dir.join("mint.db");
    fs::copy(fixture.join("mint.db"), &path).unwrap();
    let (mint, db) = open_mint(&path).await;
    let label = format!("{workload} on mint history c={concurrency}");
    match workload {
        "swap" => time_swaps(&mint, &label, DENOMS, concurrency, 1024 / concurrency).await,
        "checkstate" => {
            let requests: Vec<CheckStateRequest> =
                serde_json::from_slice(&fs::read(fixture.join("checks.json")).unwrap()).unwrap();
            let sample = mint.check_state(&requests[0]).await.unwrap();
            assert_eq!(
                sample
                    .states
                    .iter()
                    .filter(|entry| entry.state == State::Spent)
                    .count(),
                10
            );
            assert_eq!(
                sample
                    .states
                    .iter()
                    .filter(|entry| entry.state == State::Unspent)
                    .count(),
                10
            );
            time_checkstate(&mint, &label, requests, concurrency, 16384 / concurrency).await;
        }
        _ => panic!("expected swap or checkstate"),
    }
    // Take the sample with the connection pool still open, outside the timed loop.
    #[cfg(target_os = "linux")]
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines().filter(|line| {
            line.starts_with("VmHWM:") || line.starts_with("VmRSS:") || line.starts_with("RssAnon:")
        }) {
            println!("{line}");
        }
    }
    drop(mint);
    db.close().await.unwrap();
    fs::remove_dir_all(dir).unwrap();
}
