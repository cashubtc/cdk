//! Times the mint quote reads against a live PostgreSQL, with one pool connection, because the
//! prepared statements this measures live on the connection.
#![allow(missing_docs)]
#![allow(clippy::unwrap_used)]

use std::env;
use std::time::{Duration, Instant};

use cdk_common::database::mint::Database;
use cdk_common::database::MintQuotesDatabase;
use cdk_common::mint::MintQuote;
use cdk_common::nut00::KnownMethod;
use cdk_common::payment::PaymentIdentifier;
use cdk_common::quote_id::QuoteId;
use cdk_common::{Amount, CurrencyUnit, PaymentMethod};
use cdk_postgres::{MintPgDatabase, PgConfig};

const DEFAULT_QUOTE_COUNT: usize = 10_000;
const BY_ID_COUNT: usize = 100;
const SINGLE_ROUNDS: usize = 500;
const BY_ID_ROUNDS: usize = 50;
const ALL_ROUNDS: usize = 5;
const SEED_CHUNK: usize = 500;

fn url() -> String {
    env::var("CDK_MINTD_DATABASE_URL")
        .or_else(|_| env::var("PG_DB_URL"))
        .unwrap_or_else(|_| {
            "host=localhost user=cdk_user password=cdk_password dbname=cdk_mint port=5432"
                .to_owned()
        })
}

fn quote_count() -> usize {
    env::var("CDK_BENCH_QUOTE_COUNT")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(DEFAULT_QUOTE_COUNT)
}

fn format_duration(value: Duration) -> String {
    let us = value.as_secs_f64() * 1_000_000.0;
    if us < 1_000.0 {
        format!("{us:.1} µs")
    } else {
        format!("{:.2} ms", us / 1_000.0)
    }
}

fn print_header(count: usize, rounds: &str) {
    println!();
    println!("Seeded {count} quotes. {rounds}");
    println!();
    println!("| Read | Median | p95 |");
    println!("|---|---|---|");
}

fn print_row(label: &str, mut times: Vec<Duration>) {
    times.sort();
    let median = format_duration(times[times.len() / 2]);
    let p95 = format_duration(times[times.len() * 95 / 100]);
    println!("| {label} | {median} | {p95} |");
}

fn quote(unit: &CurrencyUnit) -> MintQuote {
    MintQuote::new(
        None,
        uuid::Uuid::now_v7().to_string(),
        unit.clone(),
        Some(Amount::new(64, unit.clone())),
        0,
        PaymentIdentifier::CustomId(uuid::Uuid::now_v7().to_string()),
        None,
        Amount::new(0, unit.clone()),
        Amount::new(0, unit.clone()),
        PaymentMethod::Known(KnownMethod::Bolt11),
        0,
        0,
        vec![],
        vec![],
        None,
    )
}

/// Seeds the quotes and returns the id of one quote with no history, the id of one quote with a
/// payment and an issuance, and every id in insertion order.
async fn seed(db: &MintPgDatabase, count: usize) -> (QuoteId, QuoteId, Vec<QuoteId>) {
    let unit = CurrencyUnit::Sat;
    let mut ids = Vec::with_capacity(count);

    let mut tx = Database::begin_transaction(db).await.unwrap();
    let mut with_history = tx.add_mint_quote(quote(&unit)).await.unwrap();
    with_history
        .add_payment(
            Amount::new(32, unit.clone()),
            uuid::Uuid::now_v7().to_string(),
            Some(0),
        )
        .unwrap();
    with_history
        .add_issuance(Amount::new(32, unit.clone()))
        .unwrap();
    tx.update_mint_quote(&mut with_history).await.unwrap();
    let with_history = with_history.id.clone();

    let empty = tx.add_mint_quote(quote(&unit)).await.unwrap().id.clone();
    tx.commit().await.unwrap();

    ids.push(with_history.clone());
    ids.push(empty.clone());

    while ids.len() < count {
        let chunk = SEED_CHUNK.min(count - ids.len());
        let mut tx = Database::begin_transaction(db).await.unwrap();
        for _ in 0..chunk {
            ids.push(tx.add_mint_quote(quote(&unit)).await.unwrap().id.clone());
        }
        tx.commit().await.unwrap();
    }

    (empty, with_history, ids)
}

async fn time_single(db: &MintPgDatabase, id: &QuoteId, rounds: usize) -> Vec<Duration> {
    db.get_mint_quote(id).await.unwrap().unwrap();

    let mut times = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let start = Instant::now();
        db.get_mint_quote(id).await.unwrap().unwrap();
        times.push(start.elapsed());
    }
    times
}

async fn run(db: &MintPgDatabase, count: usize) {
    println!("seeding {count} quotes");
    let (empty, with_history, ids) = seed(db, count).await;

    print_header(
        count,
        &format!(
            "{SINGLE_ROUNDS} rounds for a single quote, {BY_ID_ROUNDS} by id, {ALL_ROUNDS} for all."
        ),
    );

    print_row(
        "single quote, empty history",
        time_single(db, &empty, SINGLE_ROUNDS).await,
    );
    print_row(
        "single quote, one payment and one issuance",
        time_single(db, &with_history, SINGLE_ROUNDS).await,
    );

    let by_id: Vec<QuoteId> = ids.iter().take(BY_ID_COUNT).cloned().collect();
    db.get_mint_quotes_by_ids(&by_id).await.unwrap();
    let mut times = Vec::with_capacity(BY_ID_ROUNDS);
    for _ in 0..BY_ID_ROUNDS {
        let start = Instant::now();
        db.get_mint_quotes_by_ids(&by_id).await.unwrap();
        times.push(start.elapsed());
    }
    print_row(&format!("{BY_ID_COUNT} quotes by id"), times);

    db.get_mint_quotes().await.unwrap();
    let mut times = Vec::with_capacity(ALL_ROUNDS);
    for _ in 0..ALL_ROUNDS {
        let start = Instant::now();
        db.get_mint_quotes().await.unwrap();
        times.push(start.elapsed());
    }
    print_row(&format!("all {count} quotes"), times);
}

/// Drops the bench schema, so a run leaves no rows behind. A failure here only wastes disk,
/// so the bench reports it and exits with the timings it already printed.
async fn drop_schema(base_url: &str, schema: &str) {
    let (client, connection) = match tokio_postgres::connect(base_url, tokio_postgres::NoTls).await
    {
        Ok(pair) => pair,
        Err(err) => {
            println!("could not connect to drop schema {schema}: {err}");
            return;
        }
    };
    let handle = tokio::spawn(connection);

    if let Err(err) = client
        .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
    {
        println!("could not drop schema {schema}: {err}");
    }

    drop(client);
    if let Err(err) = handle.await {
        println!("schema drop connection ended badly: {err}");
    }
}

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    let base_url = url();
    let schema = format!("quote_reads_bench_{}", uuid::Uuid::now_v7().simple());

    rt.block_on(async {
        let config = PgConfig::new(
            &format!("{base_url} schema={schema}"),
            None,
            Some(1),
            Some(10),
        );

        let db = match MintPgDatabase::new(config).await {
            Ok(db) => db,
            Err(err) => {
                println!(
                    "skipping quote_reads: no PostgreSQL at the bench URL ({err}). \
                     Set CDK_MINTD_DATABASE_URL or PG_DB_URL."
                );
                return;
            }
        };

        run(&db, quote_count()).await;
        drop(db);
        drop_schema(&base_url, &schema).await;
    });
}
