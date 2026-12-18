use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use cdk_common::database::mint::{Database, DelegationDatabase, FirehoseDatabase};
use cdk_common::secret::Secret;
use cdk_fake_wallet::FakeWallet;
use cdk_sqlite::mint::{memory, MintSqliteDatabase};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::*;
use crate::mint::{FirehoseDelegate, FirehoseEnrollment, MintBuilder, MintMeltLimits, MintServer};
use crate::nuts::nutxx::Delegate;
use crate::nuts::{PaymentMethod, ProofId};
use crate::types::FeeReserve;

async fn mint(db: Arc<MintSqliteDatabase>, seed: u8) -> Arc<Mint> {
    mint_with_rotation(db, seed, None).await
}

async fn mint_with_rotation(
    db: Arc<MintSqliteDatabase>,
    seed: u8,
    interval: Option<std::time::Duration>,
) -> Arc<Mint> {
    let backend = FakeWallet::new(
        FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 0.0,
        },
        HashMap::new(),
        HashSet::new(),
        1,
        CurrencyUnit::Sat,
    );
    let mut builder = MintBuilder::new(db.clone())
        .with_keyset_version(Some(KeySetVersion::Version02))
        .with_keyset_rotation_interval(interval);
    builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::BOLT11,
            MintMeltLimits::new(1, 10_000),
            Arc::new(backend),
        )
        .await
        .unwrap();
    builder.build_with_seed(db, &[seed; 32]).await.unwrap()
}

struct Peer {
    mint: Arc<Mint>,
    url: MintUrl,
    enrollment: FirehoseEnrollment,
    events: Mutex<Vec<ProofStateEvent>>,
    connects: AtomicUsize,
    resumes: Mutex<Vec<Option<i64>>>,
    /// If set, the first stream reports a gap and later ones a reset.
    exercise_reconnect: bool,
    feed_secret: SecretKey,
    extra_leaves: Mutex<Vec<String>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Peer {
    async fn new(
        mint: Arc<Mint>,
        delegate_url: Option<MintUrl>,
        seed: u8,
        exercise_reconnect: bool,
    ) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url: MintUrl = format!("https://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let reserve_key = SecretKey::from_slice(&[seed; 32])
            .unwrap()
            .public_key()
            .x_only_public_key();
        let feed_secret = SecretKey::generate();
        let reserve = Reserve {
            method: "onchain".to_owned(),
            descriptor: None,
            address: None,
        };
        let enrollment = FirehoseEnrollment {
            mint_url: url.clone(),
            reserve,
            delegates: vec![FirehoseDelegate {
                delegate: Delegate {
                    mint_url: delegate_url.clone().unwrap_or_else(|| url.clone()),
                    pubkey: reserve_key.to_string(),
                    delay: 10,
                },
                feed_key: feed_secret.public_key(),
            }],
        };
        if delegate_url.is_some() {
            mint.enroll_firehose(enrollment.clone()).await.unwrap();
        }
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from_pem_slice(SERVER_CERT.as_bytes()).unwrap()],
            PrivateKeyDer::from_pem_slice(SERVER_KEY.as_bytes()).unwrap(),
        )
        .unwrap();

        Arc::new_cyclic(|peer: &std::sync::Weak<Peer>| {
            let weak = peer.clone();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
            let task = tokio::spawn(async move {
                let mut connections = JoinSet::new();
                loop {
                    tokio::select! {
                        _ = connections.join_next(), if !connections.is_empty() => {}
                        accepted = listener.accept() => {
                            let (socket, _) = accepted.unwrap();
                            let acceptor = acceptor.clone();
                            let Some(peer) = weak.upgrade() else { break };
                            // Serve each finite fixture response with its own authenticated TLS stream.
                            connections.spawn(async move {
                                let Ok(socket) = acceptor.accept(socket).await else { return };
                                let _ = peer.serve(socket).await;
                            });
                        }
                    }
                }
            });
            Self {
                mint,
                url,
                enrollment,
                events: Mutex::default(),
                connects: AtomicUsize::new(0),
                resumes: Mutex::default(),
                exercise_reconnect,
                feed_secret,
                extra_leaves: Mutex::default(),
                task,
            }
        })
    }

    fn enrollment(&self, keysets: Vec<Id>) -> DelegateEnrollment {
        DelegateEnrollment {
            issuer: self.url.clone(),
            delegate_url: self.enrollment.delegates[0].delegate.mint_url.clone(),
            reserve_key: self.enrollment.delegates[0]
                .delegate
                .pubkey
                .parse()
                .unwrap(),
            delay: self.enrollment.delegates[0].delegate.delay,
            reserve: self.enrollment.reserve.clone(),
            feed_secret: self.feed_secret.clone(),
            historical_leaves: LeafType::CORE.iter().map(LeafType::signal).collect(),
            keysets,
        }
    }

    fn add(&self, y: &ProofId, state: State) {
        let mut events = self.events.lock().unwrap();
        let seq = events.len() as i64;
        let proof_hash = crate::mint::firehose::proof_hash(&self.url.to_string(), y);
        events.push(ProofStateEvent {
            seq,
            proof_hash,
            state,
        });
    }

    async fn serve(
        &self,
        socket: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    ) -> std::io::Result<()> {
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let path = line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_owned();
        let mut headers = HashMap::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 || line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let size = headers
            .get("content-length")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0; size];
        reader.read_exact(&mut body).await?;

        let (status, content_type, body) = if path.starts_with("/v1/firehose/")
            && headers.get("authorization")
                != Some(&format!("Bearer {}", self.feed_secret.to_secret_hex()))
        {
            ("401 Unauthorized", "text/plain", String::new())
        } else {
            self.respond(&path, &headers, &body).await
        };
        let mut socket = reader.into_inner();
        socket.write_all(format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        ).as_bytes()).await?;
        socket.write_all(body.as_bytes()).await?;
        socket.shutdown().await
    }

    async fn respond(
        &self,
        path: &str,
        headers: &HashMap<String, String>,
        body: &[u8],
    ) -> (&'static str, &'static str, String) {
        let data = match path {
            "/v1/info" => {
                let mut info = self.mint.get_mint_info().await.unwrap();
                info.nuts
                    .nut10
                    .leaves
                    .extend(self.extra_leaves.lock().unwrap().iter().cloned());
                json!(info)
            }
            "/v1/keysets" => json!(self.mint.keysets()),
            "/v1/firehose/batch" => {
                let request: BatchRequest = serde_json::from_slice(body).unwrap();
                let events = self.events.lock().unwrap();
                let from = request.ranges[0].from;
                json!({"events":events.iter().filter(|event| event.seq >= from).take(1).collect::<Vec<_>>(),
                    "latest":events.len() as i64 - 1})
            }
            "/v1/firehose/sse" => {
                let cursor = headers
                    .get("last-event-id")
                    .and_then(|value| value.parse().ok());
                self.resumes.lock().unwrap().push(cursor);
                let connected = self.connects.fetch_add(1, Ordering::SeqCst);
                let payload = if self.exercise_reconnect && connected == 0 {
                    let events = self.events.lock().unwrap();
                    let mut future = events[0].clone();
                    future.seq += 2;
                    format!(
                        ": keepalive\r\nid: {}\r\nevent: proof_state\r\ndata: {}\r\n\r\n",
                        future.seq,
                        serde_json::to_string(&future).unwrap()
                    )
                } else if self.exercise_reconnect && connected == 1 {
                    "event: reset\ndata: {\"earliest\":0,\"latest\":1}\n\n".to_owned()
                } else if self.exercise_reconnect && connected == 2 {
                    // Loss of the connection midway through an event must not advance Last-Event-ID.
                    format!("id: {}\nevent: proof_state\ndata: {{", cursor.unwrap() + 1)
                } else {
                    let events = self.events.lock().unwrap();
                    events
                        .iter()
                        .filter(|event| event.seq > cursor.unwrap_or(-1))
                        .map(|event| {
                            format!(
                                "id: {}\nevent: proof_state\ndata: {}\n\n",
                                event.seq,
                                serde_json::to_string(event).unwrap()
                            )
                        })
                        .collect()
                };
                return ("200 OK", "text/event-stream", payload);
            }
            route => {
                let id = route
                    .strip_prefix("/v1/keys/")
                    .and_then(|value| value.parse::<Id>().ok());
                id.and_then(|id| self.mint.keyset_pubkeys(&id).ok())
                    .map_or(Value::Null, |value| json!(value))
            }
        };
        ("200 OK", "application/json", data.to_string())
    }
}

async fn until(mut check: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(18), async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn primary_enrollment_requires_staged_keyset_activation() {
    let db = Arc::new(memory::empty().await.unwrap());
    let interval = Some(std::time::Duration::from_secs(60));
    let primary = mint_with_rotation(db.clone(), 25, interval).await;
    let peer = Peer::new(primary.clone(), None, 1, false).await;
    let mut enrollment = peer.enrollment.clone();
    enrollment.delegates[0].delegate.mint_url = "https://delegate.example".parse().unwrap();
    assert!(primary.enroll_firehose(enrollment.clone()).await.is_err());
    assert!(db.firehose_registration().await.unwrap().is_none());

    let primary = mint(db.clone(), 25).await;
    primary.enroll_firehose(enrollment).await.unwrap();

    let restarted = mint_with_rotation(db, 25, interval).await;
    assert!(restarted.keyset_rotation.is_none());
    let keyset = restarted
        .stage_delegated_keyset(CurrencyUnit::Sat, vec![], 1, None)
        .await
        .unwrap();
    assert!(!keyset.active);
}

#[tokio::test]
async fn delegate_mirrors_two_https_sources_and_covers_staged_keys() {
    let path = std::env::temp_dir().join(format!("delegate-http-{}.sqlite", uuid::Uuid::new_v4()));
    let db = Arc::new(
        MintSqliteDatabase::new(path.to_str().unwrap())
            .await
            .unwrap(),
    );
    let dave = mint(db.clone(), 47).await;
    let dave_peer = Peer::new(dave.clone(), None, 10, false).await;
    let bob_db = Arc::new(memory::empty().await.unwrap());
    let bob = Peer::new(
        mint(bob_db.clone(), 25).await,
        Some(dave_peer.url.clone()),
        1,
        true,
    )
    .await;
    let carol = Peer::new(
        mint(Arc::new(memory::empty().await.unwrap()), 36).await,
        Some(dave_peer.url.clone()),
        2,
        false,
    )
    .await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .tls_certs_only([reqwest::Certificate::from_pem(CA_CERT.as_bytes()).unwrap()])
        .build()
        .unwrap();
    let y: ProofId =
        cdk_common::dhke::hash_secret_to_curve(&Secret::generate_v3().0, KeySetVersion::Version02)
            .unwrap()
            .into();

    bob.add(&y, State::Pending);
    carol.add(&y, State::Spent);
    let bob_initial = bob.mint.pubkeys().keysets[0].id;
    let carol_initial = carol.mint.pubkeys().keysets[0].id;
    dave.enroll_delegate_with_client(bob.enrollment(vec![bob_initial]), &client)
        .await
        .unwrap();
    let expired = bob
        .mint
        .stage_delegated_keyset(CurrencyUnit::Sat, vec![], 1, Some(1))
        .await
        .unwrap()
        .id;
    let replacement = bob
        .mint
        .stage_delegated_keyset(CurrencyUnit::Sat, vec![], 2, None)
        .await
        .unwrap()
        .id;

    // The staged ID has public keys, stays inactive across startup and cannot
    // be activated before Dave advertises it.
    let restarted_bob = mint(bob_db.clone(), 25).await;
    assert_eq!(restarted_bob.pubkeys().keysets[0].id, bob_initial);
    assert_eq!(
        restarted_bob.keyset(&replacement).unwrap().active,
        Some(false)
    );
    assert!(bob
        .mint
        .check_nominee_coverage_with_client(replacement, &bob.enrollment, &client)
        .await
        .is_err());

    let dave_initial = dave.pubkeys();
    assert!(dave
        .enroll_delegate_with_client(bob.enrollment(vec![replacement]), &client)
        .await
        .is_err());
    bob.extra_leaves.lock().unwrap().push("ffe1".to_owned());
    assert!(dave
        .enroll_delegate_with_client(bob.enrollment(vec![bob_initial, replacement]), &client)
        .await
        .is_err());
    bob.extra_leaves.lock().unwrap().clear();
    dave.enroll_delegate_with_client(
        bob.enrollment(vec![bob_initial, replacement, expired]),
        &client,
    )
    .await
    .unwrap();
    let mut wrong_delay = bob.enrollment(vec![bob_initial, replacement]);
    wrong_delay.delay += 1;
    assert!(dave
        .enroll_delegate_with_client(wrong_delay, &client)
        .await
        .is_err());
    let mut wrong_credential = carol.enrollment(vec![carol_initial]);
    wrong_credential.feed_secret = SecretKey::generate();
    assert!(dave
        .enroll_delegate_with_client(wrong_credential, &client)
        .await
        .is_err());
    dave.enroll_delegate_with_client(carol.enrollment(vec![carol_initial]), &client)
        .await
        .unwrap();
    assert!(dave.get_mint_info().await.unwrap().nuts.nutxx.is_none());

    let stop = CancellationToken::new();
    let monitor = tokio::spawn(
        dave.clone()
            .run_delegation_with_client(stop.clone(), client.clone()),
    );
    until(async || {
        bob.connects.load(Ordering::SeqCst) >= 1 && carol.connects.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!(
        dave.mirrored_proof_state(&bob.url, &y).await.unwrap(),
        Some(State::Pending)
    );
    assert_eq!(
        dave.mirrored_proof_state(&carol.url, &y).await.unwrap(),
        Some(State::Spent)
    );
    bob.add(&y, State::Spent);
    until(async || bob.connects.load(Ordering::SeqCst) >= 4).await;
    assert_eq!(
        bob.resumes.lock().unwrap()[..4],
        [Some(0), Some(1), Some(1), Some(1)]
    );
    assert_eq!(
        dave.mirrored_proof_state(&bob.url, &y).await.unwrap(),
        Some(State::Spent)
    );
    assert_eq!(
        dave.mirrored_proof_state(&carol.url, &y).await.unwrap(),
        Some(State::Spent)
    );
    assert_eq!(db.mirror_cursor(&bob.url).await.unwrap().seq, 1);
    assert_eq!(db.mirror_cursor(&carol.url).await.unwrap().seq, 0);

    let settings = dave.get_mint_info().await.unwrap().nuts.nutxx.unwrap();
    assert!(settings.reserves.is_none());
    assert_eq!(settings.delegate_for.len(), 2);
    assert!(settings
        .delegate_for
        .iter()
        .any(|source| source.mint_url == bob.url && source.keysets.contains(&replacement)));
    assert_eq!(dave.pubkeys(), dave_initial);
    assert!(dave.keyset_pubkeys(&replacement).is_err());
    assert!(matches!(
        dave.delegated_keyset(expired).await,
        Err(Error::ExpiredKeyset)
    ));
    assert_eq!(dave.delegated_keyset(bob_initial).await.unwrap().0, bob.url);
    assert_eq!(dave.delegated_keyset(replacement).await.unwrap().0, bob.url);
    assert!(matches!(
        dave.delegated_keyset(dave_initial.keysets[0].id).await,
        Err(Error::DelegationKeyset)
    ));
    bob.mint
        .check_nominee_coverage_with_client(replacement, &bob.enrollment, &client)
        .await
        .unwrap();
    assert!(bob.mint.signatory.activate_keyset(expired).await.is_err());
    bob.mint
        .signatory
        .activate_keyset(replacement)
        .await
        .unwrap();
    assert_eq!(
        bob.mint
            .signatory
            .keysets()
            .await
            .unwrap()
            .keysets
            .into_iter()
            .find(|keyset| keyset.active)
            .unwrap()
            .id,
        replacement
    );
    assert_eq!(mint(bob_db, 25).await.pubkeys().keysets[0].id, replacement);
    assert_eq!(dave.delegated_keyset(bob_initial).await.unwrap().0, bob.url);

    stop.cancel();
    monitor.await.unwrap();
    drop(dave_peer);
    drop(dave);
    db.close().await.unwrap();
    let reopened = Arc::new(
        MintSqliteDatabase::new(path.to_str().unwrap())
            .await
            .unwrap(),
    );
    let dave = mint(reopened.clone(), 47).await;
    assert_eq!(
        dave.mirrored_proof_state(&bob.url, &y).await.unwrap(),
        Some(State::Spent)
    );
    assert_eq!(dave.delegated_keyset(bob_initial).await.unwrap().0, bob.url);

    // A conflicting overlap withdraws only that issuer's advertised coverage.
    bob.events.lock().unwrap()[1].state = State::Unspent;
    let stop = CancellationToken::new();
    let monitor = tokio::spawn(
        dave.clone()
            .run_delegation_with_client(stop.clone(), client.clone()),
    );
    until(async || reopened.mirror_cursor(&bob.url).await.unwrap().suspended).await;
    let settings = dave.get_mint_info().await.unwrap().nuts.nutxx.unwrap();
    assert_eq!(settings.delegate_for.len(), 1);
    assert_eq!(settings.delegate_for[0].mint_url, carol.url);
    assert_eq!(
        dave.mirrored_proof_state(&bob.url, &y).await.unwrap(),
        Some(State::Spent)
    );
    stop.cancel();
    monitor.await.unwrap();
    drop(dave);
    reopened.close().await.unwrap();
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn interrupted_mirror_write_rolls_back_states_and_cursor() {
    let path = std::env::temp_dir().join(format!("delegate-write-{}.sqlite", uuid::Uuid::new_v4()));
    let db = MintSqliteDatabase::new(path.to_str().unwrap())
        .await
        .unwrap();
    let issuer = "https://bob.example".parse().unwrap();
    db.enroll_source(&issuer, "source", None, &[])
        .await
        .unwrap();
    let event = ProofStateEvent {
        seq: 0,
        proof_hash: "fe".repeat(32),
        state: State::Pending,
    };
    let conn = sqlite_thin::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER interrupt_cursor BEFORE UPDATE OF bootstrapped ON delegation_source
         BEGIN SELECT RAISE(ABORT, 'interrupted mirror write'); END;",
    )
    .unwrap();
    // The event and its materialized state have both been written when the
    // cursor update fails. Reconnect must still ask for sequence zero.
    assert!(db
        .apply_mirror_events(&issuer, "source", std::slice::from_ref(&event), true)
        .await
        .is_err());
    assert_eq!(db.mirror_cursor(&issuer).await.unwrap().seq, -1);
    assert!(db
        .mirrored_state(&issuer, &event.proof_hash)
        .await
        .unwrap()
        .is_none());
    conn.execute_batch("DROP TRIGGER interrupt_cursor;")
        .unwrap();
    db.apply_mirror_events(&issuer, "source", std::slice::from_ref(&event), true)
        .await
        .unwrap();
    assert_eq!(db.mirror_cursor(&issuer).await.unwrap().seq, 0);
    assert_eq!(
        db.mirrored_state(&issuer, &event.proof_hash).await.unwrap(),
        Some(State::Pending)
    );
    drop(conn);
    db.close().await.unwrap();
    std::fs::remove_file(path).unwrap();
}

const CA_CERT: &str = concat!(
    "-----BEGIN CERTIFICATE-----\n",
    "MIIBZjCCAQygAwIBAgIUF9ih0i8xT88tgqodHkvFZ6Cd62EwCgYIKoZIzj0EAwIw\n", // typos: ignore
    "JjEkMCIGA1UEAwwbQ0RLIGRlbGVnYXRpb24gdW5pdCB0ZXN0IENBMCAXDTIwMDEw\n", // typos: ignore
    "MTAwMDAwMFoYDzIwNzAwMTAxMDAwMDAwWjAmMSQwIgYDVQQDDBtDREsgZGVsZWdh\n", // typos: ignore
    "dGlvbiB1bml0IHRlc3QgQ0EwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAAS4gM1n\n", // typos: ignore
    "FZpVDctEa1OaATDpL27M+cC6+eNaEip4FkMx+CHcj82AFP6AycZEvhu3zR6fUujZ\n", // typos: ignore
    "C4CgsInz6x7HlyC1oxYwFDASBgNVHRMBAf8ECDAGAQH/AgEAMAoGCCqGSM49BAMC\n", // typos: ignore
    "A0gAMEUCIQCSUDK5BicUglO+R+QrgHN7DXF3Yt0bqWnTa+uV6zyizQIgE9qi8rex\n", // typos: ignore
    "WWVP/W0NDxEgxTWVosdax45O2xWjL/BJ9Ys=\n",                             // typos: ignore
    "-----END CERTIFICATE-----\n",
);

const SERVER_CERT: &str = concat!(
    "-----BEGIN CERTIFICATE-----\n",
    "MIIBgjCCASmgAwIBAgIUVNMwAMha9jkA87Wgs/vaepwUitwwCgYIKoZIzj0EAwIw\n", // typos: ignore
    "JjEkMCIGA1UEAwwbQ0RLIGRlbGVnYXRpb24gdW5pdCB0ZXN0IENBMCAXDTIwMDEw\n", // typos: ignore
    "MTAwMDAwMFoYDzIwNzAwMTAxMDAwMDAwWjAjMSEwHwYDVQQDDBhDREsgZGVsZWdh\n", // typos: ignore
    "dGlvbiB1bml0IHRlc3QwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAARs+OApcSkI\n", // typos: ignore
    "X5hO2rnwqwRW7/26iSdZkR5sIJpDJ0LLeUb5XGAgzFVGC1J2riRo18nfLZsby37a\n", // typos: ignore
    "aDDRsTWv8Y73ozYwNDAMBgNVHRMBAf8EAjAAMA8GA1UdEQQIMAaHBH8AAAEwEwYD\n", // typos: ignore
    "VR0lBAwwCgYIKwYBBQUHAwEwCgYIKoZIzj0EAwIDRwAwRAIgDrn3S0+zj3M1Etad\n", // typos: ignore
    "+hKOiS6YoA1PlPUTMkB7PTXGBSICIFhYe8MnLgxgn7Nd4x2xl7o2PnsbLSTg3nyQ\n", // typos: ignore
    "2CmHG9vk\n",                                                         // typos: ignore
    "-----END CERTIFICATE-----\n",
);

const SERVER_KEY: &str = concat!(
    "-----BEGIN PRIVATE KEY-----\n",
    "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgyEdWaXUVFNV8NhNZ\n", // typos: ignore
    "J0ABnUrhTxUsajhu5F3o/1o1N6GhRANCAARs+OApcSkIX5hO2rnwqwRW7/26iSdZ\n", // typos: ignore
    "kR5sIJpDJ0LLeUb5XGAgzFVGC1J2riRo18nfLZsby37aaDDRsTWv8Y73\n",         // typos: ignore
    "-----END PRIVATE KEY-----\n",
);
