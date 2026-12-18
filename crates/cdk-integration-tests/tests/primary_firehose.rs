//! Primary mint proof-state feed over its SQL store and the live Axum router.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use cdk::mint::{FirehoseDelegate, FirehoseEnrollment, Mint, MintBuilder, MintMeltLimits};
use cdk::nuts::nutxx::{
    BatchRequest, Delegate, FirehoseResponse, ProofStateEvent, Reserve, SequenceRange,
};
use cdk::nuts::{
    CurrencyUnit, KeySetVersion, MeltQuoteState, PaymentMethod, Proof, SecretKey, State,
};
use cdk::types::FeeReserve;
use cdk::Amount;
use cdk_common::database::mint::{Database, FirehoseDatabase};
use cdk_common::database::Error;
use cdk_common::mint::Operation;
use cdk_common::secret::Secret;
use cdk_common::util::tagged_hash::tagged_hash_parts;
use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription, FakeWallet};
use cdk_http_client::HttpClient;
use cdk_integration_tests::init_pure_tests::{create_test_wallet_for_mint, fund_wallet};
use cdk_sqlite::mint::{memory, MintSqliteDatabase};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

fn proof(version: KeySetVersion) -> Proof {
    let secret = match version {
        KeySetVersion::Version02 => Secret::generate_v3().0,
        _ => Secret::generate(),
    };
    let id = match version {
        KeySetVersion::Version02 => {
            "022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701"
        }
        _ => "009a1f293253e41e",
    };
    let y = cdk::dhke::hash_secret_to_curve(&secret, version).unwrap();
    Proof::new(Amount::from(1), id.parse().unwrap(), secret, y)
}

fn all_events() -> [SequenceRange; 1] {
    [SequenceRange { from: 0, to: None }]
}

async fn add(
    tx: &mut (dyn cdk_common::database::MintTransaction<Error> + Send + Sync),
    proof: Proof,
    state: State,
) {
    let y = proof.y().unwrap();
    let mut stored = tx
        .add_proofs(
            vec![proof],
            &[y],
            None,
            &Operation::new_swap(1.into(), 1.into(), 0.into()),
        )
        .await
        .unwrap();
    tx.update_proofs_state(&mut stored, state).await.unwrap();
}

async fn assert_history(db: Arc<dyn Database<Error> + Send + Sync>) {
    let current = proof(KeySetVersion::Version02);
    let reserved = proof(KeySetVersion::Version02);
    let legacy = proof(KeySetVersion::Version01);
    let staging = proof(KeySetVersion::Version02);
    let mut tx = db.begin_transaction().await.unwrap();
    add(tx.as_mut(), current.clone(), State::Spent).await;
    add(tx.as_mut(), legacy, State::Spent).await;
    add(tx.as_mut(), staging, State::Unspent).await;
    tx.commit().await.unwrap();
    assert_eq!(
        db.read_firehose(&all_events(), 10).await.unwrap().latest,
        -1
    );

    let mut writer = db.begin_transaction().await.unwrap();
    add(writer.as_mut(), reserved.clone(), State::Pending).await;
    let (enrolled, committed) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(db.enroll_firehose("enrollment"), writer.commit())
    })
    .await
    .unwrap();
    committed.unwrap();
    assert!(enrolled.unwrap());
    let snapshot = db.read_firehose(&all_events(), 10).await.unwrap();
    assert_eq!(snapshot.latest, 1);
    let states: HashMap<_, _> = snapshot
        .events
        .iter()
        .map(|event| (event.y, event.state))
        .collect();
    let reserved_y = reserved.y().unwrap();
    assert_eq!(states[&current.y().unwrap()], State::Spent);
    assert_eq!(states[&reserved_y], State::Pending);

    let mut tx = db.begin_transaction().await.unwrap();
    tx.remove_proofs(&[reserved_y], None).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(
        db.get_proofs_states(&[reserved_y]).await.unwrap(),
        [Some(State::Pending)]
    );
    assert_eq!(db.read_firehose(&all_events(), 10).await.unwrap().latest, 1);

    let mut tx = db.begin_transaction().await.unwrap();
    tx.remove_proofs(&[reserved_y], None).await.unwrap();
    tx.commit().await.unwrap();
    let released = db.read_firehose(&all_events(), 10).await.unwrap();
    assert_eq!(released.latest, 2);
    assert_eq!(released.events[2].y, reserved_y);
    assert_eq!(released.events[2].state, State::Unspent);

    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let db = db.clone();
        tasks.spawn(async move {
            let mut tx = db.begin_transaction().await.unwrap();
            add(tx.as_mut(), proof(KeySetVersion::Version02), State::Spent).await;
            tx.commit().await.unwrap();
        });
    }
    while let Some(task) = tasks.join_next().await {
        task.unwrap();
    }
    assert!(!db.enroll_firehose("enrollment").await.unwrap());
    let all = db.read_firehose(&all_events(), 20).await.unwrap();
    assert_eq!(all.latest, 10);
    assert_eq!(
        all.events.iter().map(|event| event.seq).collect::<Vec<_>>(),
        (0..=10).collect::<Vec<_>>()
    );
    assert!(all.events[3..]
        .iter()
        .all(|event| event.state == State::Spent));
    let selected = db
        .read_firehose(
            &[
                SequenceRange { from: 5, to: None },
                SequenceRange {
                    from: 1,
                    to: Some(6),
                },
                SequenceRange {
                    from: 0,
                    to: Some(0),
                },
            ],
            3,
        )
        .await
        .unwrap();
    assert_eq!(selected.latest, all.latest);
    assert_eq!(selected.events, all.events[..3]);
}

#[tokio::test]
async fn sqlite_firehose_history_survives_reopen() {
    let dir = std::env::temp_dir().join(format!("firehose-db-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("mint.sqlite");
    let db = Arc::new(
        MintSqliteDatabase::new(path.to_str().unwrap())
            .await
            .unwrap(),
    );
    assert_history(db.clone()).await;
    let expected = db.read_firehose(&all_events(), 20).await.unwrap();
    db.close().await.unwrap();
    let reopened = MintSqliteDatabase::new(path.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        reopened.firehose_registration().await.unwrap().as_deref(),
        Some("enrollment")
    );
    let actual = reopened.read_firehose(&all_events(), 20).await.unwrap();
    assert_eq!(actual.latest, expected.latest);
    assert_eq!(actual.events, expected.events);
    reopened.close().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
#[ignore = "requires CDK_MINTD_DATABASE_URL pointing at a PostgreSQL test server"]
async fn postgres_firehose_history() {
    use cdk_postgres::{MintPgDatabase, PgConfig};
    let url = std::env::var("CDK_MINTD_DATABASE_URL").unwrap();
    let schema = format!("firehose_{}", uuid::Uuid::new_v4().simple());
    let cfg = PgConfig::from(format!("{url} schema={schema}").as_str());
    let db = Arc::new(MintPgDatabase::new(cfg).await.unwrap());
    assert_history(db.clone()).await;
    db.close().await.unwrap();
}

async fn build_mint(enrollment: FirehoseEnrollment) -> Arc<Mint> {
    let db = Arc::new(memory::empty().await.unwrap());
    let backend = FakeWallet::new(
        FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 0.02,
        },
        HashMap::new(),
        HashSet::new(),
        1,
        CurrencyUnit::Sat,
    );
    let mut builder = MintBuilder::new(db.clone())
        .with_urls(vec![enrollment.mint_url.to_string()])
        .with_keyset_version(Some(KeySetVersion::Version02))
        .with_firehose(enrollment);
    builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::BOLT11,
            MintMeltLimits::new(1, 10000),
            Arc::new(backend),
        )
        .await
        .unwrap();
    let mint = builder.build_with_seed(db, &[19u8; 32]).await.unwrap();
    mint.start().await.unwrap();
    mint
}

async fn open_stream(
    addr: std::net::SocketAddr,
    token: &str,
    last_id: Option<i64>,
) -> BufReader<TcpStream> {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let cursor = last_id
        .map(|n| format!("Last-Event-ID: {n}\r\n"))
        .unwrap_or_default();
    stream.write_all(format!(
        "GET /v1/firehose/sse HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n{cursor}\r\n"
    ).as_bytes()).await.unwrap();
    BufReader::new(stream)
}

async fn next_data(stream: &mut BufReader<TcpStream>) -> (Option<i64>, Value) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut id = None;
        loop {
            let mut line = String::new();
            assert!(stream.read_line(&mut line).await.unwrap() > 0);
            if let Some(raw) = line.strip_prefix("id: ") {
                id = Some(raw.trim().parse::<i64>().unwrap());
            }
            if let Some(raw) = line.strip_prefix("data: ") {
                return (id, serde_json::from_str(raw).unwrap());
            }
        }
    })
    .await
    .unwrap()
}

async fn next_event(stream: &mut BufReader<TcpStream>) -> ProofStateEvent {
    let (id, data) = next_data(stream).await;
    let event: ProofStateEvent = serde_json::from_value(data).unwrap();
    assert_eq!(Some(event.seq), id);
    event
}

#[tokio::test]
async fn primary_firehose_serves_enrolled_delegate() {
    let secret = SecretKey::generate();
    let token = secret.to_secret_hex();
    let nominated = FirehoseDelegate {
        delegate: Delegate {
            mint_url: "https://dave.example".parse().unwrap(),
            pubkey: SecretKey::generate().x_only_public_key().0.to_string(),
            delay: 1008,
        },
        feed_key: secret.public_key(),
    };
    let enrollment = FirehoseEnrollment {
        mint_url: "https://bob.example".parse().unwrap(),
        reserve: Reserve {
            method: "onchain".to_owned(),
            descriptor: None,
            address: None,
        },
        delegates: vec![nominated],
    };
    let mint = build_mint(enrollment.clone()).await;
    let router = cdk_axum::create_mint_router(mint.clone(), vec!["bolt11".to_owned()])
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}/v1");
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = HttpClient::new();
    let info: Value = client
        .get(&format!("{base}/info"))
        .send_json()
        .await
        .unwrap();
    assert_eq!(
        info["nuts"]["xx"]["delegates"][0]["mint_url"],
        "https://dave.example"
    );
    assert_eq!(
        info["nuts"]["xx"]["firehose"]["sse"],
        "https://bob.example/v1/firehose/sse"
    );
    assert!(info["nuts"]["xx"]["delegates"][0].get("feed_key").is_none());

    let post = || {
        client
            .post(&format!("{base}/firehose/batch"))
            .json(&json!({"ranges":[{"from":0}]}))
    };
    assert_eq!(post().send().await.unwrap().status(), 401);
    assert_eq!(
        post()
            .header(
                "Authorization",
                format!("Bearer {}", SecretKey::generate().to_secret_hex())
            )
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    let header = format!("Bearer {token}");
    let initial: FirehoseResponse = post()
        .header("Authorization", &header)
        .send_json()
        .await
        .unwrap();
    assert_eq!(initial.latest, -1);
    assert!(initial.events.is_empty());
    let invalid = client
        .post(&format!("{base}/firehose/batch"))
        .header("Authorization", &header)
        .json(&json!({"indexes":[-1]}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    assert_eq!(
        serde_json::from_str::<Value>(&invalid.body_lossy()).unwrap()["code"],
        33005
    );

    let mut stream = open_stream(addr, &token, None).await;
    let alice = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    fund_wallet(&alice, 64, None).await.unwrap();
    let mut inputs = alice.get_unspent_proofs().await.unwrap();
    inputs.truncate(1);
    let y = inputs[0].y().unwrap();
    alice
        .swap(None, Default::default(), inputs, None, false, false)
        .await
        .unwrap();
    let first = next_event(&mut stream).await;
    let expected_hash = cdk::util::hex::encode(tagged_hash_parts(
        "Cashu_DelegationProof",
        &[b"https://bob.example", y.as_bytes()],
    ));
    assert_eq!(first.seq, 0);
    assert_eq!(first.proof_hash, expected_hash);
    assert_eq!(first.state, State::Pending);
    drop(stream);

    let mut resumed = open_stream(addr, &token, Some(first.seq)).await;
    let next = next_event(&mut resumed).await;
    assert_eq!(next.seq, 1);
    assert_eq!(next.proof_hash, first.proof_hash);
    assert_eq!(next.state, State::Spent);
    let batch: FirehoseResponse = post()
        .header("Authorization", header)
        .send_json()
        .await
        .unwrap();
    assert_eq!(batch.latest, 1);
    assert_eq!(batch.events, [first, next]);
    assert_eq!(
        serde_json::to_value(&batch.events[0])
            .unwrap()
            .as_object()
            .unwrap()
            .len(),
        3
    );
    let mut ahead = open_stream(addr, &token, Some(900)).await;
    assert_eq!(
        next_data(&mut ahead).await,
        (None, json!({"earliest": 0, "latest": 1}))
    );
    assert!(mint.enroll_firehose(enrollment).await.is_ok());
    assert_eq!(
        mint.firehose_batch(
            &"https://bob.example".parse().unwrap(),
            BatchRequest {
                ranges: all_events().to_vec(),
                indexes: vec![0, 1],
            }
        )
        .await
        .unwrap()
        .unwrap()
        .events,
        batch.events
    );

    let old_id = mint.pubkeys().keysets[0].id;
    let staged = mint
        .stage_delegated_keyset(
            CurrencyUnit::Sat,
            (0..32).map(|n| 1_u64 << n).collect(),
            0,
            None,
        )
        .await
        .unwrap();
    assert_ne!(old_id, staged.id);
    assert_eq!(old_id, mint.pubkeys().keysets[0].id);
    fund_wallet(&alice, 16, None).await.unwrap();

    let description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Failed,
        check_payment_state: MeltQuoteState::Failed,
        ..Default::default()
    };
    let invoice = create_fake_invoice(1000, serde_json::to_string(&description).unwrap());
    let quote = alice
        .melt_quote(PaymentMethod::BOLT11, invoice.to_string(), None, None)
        .await
        .unwrap();
    let melt = alice.prepare_melt(&quote.id, HashMap::new()).await.unwrap();
    assert!(melt.confirm().await.is_err());

    let batch_after_rotation: FirehoseResponse = post()
        .header("Authorization", format!("Bearer {token}"))
        .send_json()
        .await
        .unwrap();
    assert_eq!(batch_after_rotation.events[..2], batch.events);
    let pending_melt = &batch_after_rotation.events[2..];
    let released: HashSet<_> = pending_melt
        .iter()
        .filter(|e| e.state == State::Unspent)
        .map(|e| &e.proof_hash)
        .collect();
    assert!(!released.is_empty());
    for hash in released {
        assert!(pending_melt
            .iter()
            .any(|e| &e.proof_hash == hash && e.state == State::Pending));
    }
    // The HTTP response must finish during the server drain, before stop().
    mint.begin_stop().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(resumed.read_line(&mut line).await.unwrap(), 0);
            if line == "0\r\n" {
                break;
            }
        }
    })
    .await
    .expect("SSE response ended with the final HTTP chunk");
    server.abort();
    mint.stop().await.unwrap();
}
