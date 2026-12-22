//! Mint quote lookup over the real Axum router and SQL stores.

use std::num::NonZeroU64;
use std::sync::Arc;

use cashu::nuts::nut04::MintMethodSettings;
use cashu::nuts::nut21::{Method, ProtectedEndpoint};
use cashu::nuts::nutxx::PostMintQuotesByPubkeyRequest;
use cashu::nuts::{AuthToken, BlindAuthToken, BlindedMessage, SecretKey};
use cashu::{CurrencyUnit, PaymentMethod};
use cdk::mint::{MintBuilder, MintMeltLimits};
use cdk::types::{FeeReserve, QuoteTTL};
use cdk::{Amount, Mint};
use cdk_common::database::mint::{Database, KeysDatabase};
use cdk_common::database::Error;
use cdk_common::mint::MintQuote;
use cdk_common::payment::PaymentIdentifier;
use cdk_common::util::unix_time;
use cdk_fake_wallet::FakeWallet;
use cdk_http_client::{Async, Transport};
use serde_json::{json, Value};

const ISSUED: &str = "00000000-0000-0000-0000-000000000001";
const PARTIAL: &str = "00000000-0000-0000-0000-000000000002";
const PAID: &str = "00000000-0000-0000-0000-000000000003";
const UNPAID: &str = "00000000-0000-0000-0000-000000000004";
const BOLT11: &str = "/v1/mint/quote/bolt11/pubkey";
const PAYPAL: &str = "/v1/mint/quote/paypal/pubkey";

async fn build_mint<DB>(db: Arc<DB>, auth: bool) -> Arc<Mint>
where
    DB: Database<Error> + KeysDatabase<Err = Error> + Send + Sync + 'static,
{
    let mut builder = MintBuilder::new(db.clone())
        .with_limits(2, 2)
        .with_batch_minting(Some(10), Some(vec!["bolt11".to_owned()]));
    let fake = Arc::new(FakeWallet::new(
        FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 0.0,
        },
        Default::default(),
        Default::default(),
        0,
        CurrencyUnit::Sat,
    ));
    for method in [PaymentMethod::BOLT11, PaymentMethod::BOLT12] {
        builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                method,
                MintMeltLimits::new(1, 10_000),
                fake.clone(),
            )
            .await
            .unwrap();
    }

    let mut info = builder.current_mint_info();
    for method in ["onchain", "paypal"] {
        info.nuts.nut04.methods.push(MintMethodSettings {
            method: PaymentMethod::from(method),
            unit: CurrencyUnit::Sat,
            min_amount: None,
            max_amount: None,
            options: None,
            method_name: None,
        });
    }
    builder = builder.with_mint_info(info);
    if auth {
        let endpoint = |path: &str| ProtectedEndpoint::new(Method::Post, path.parse().unwrap());
        builder = builder
            .with_auth(
                Arc::new(
                    cdk_sqlite::mint::MintSqliteAuthDatabase::new(":memory:")
                        .await
                        .unwrap(),
                ),
                "https://example.com/.well-known/openid-configuration".to_owned(),
                "test-client".to_owned(),
                vec![endpoint("/v1/mint/quote/BOLT11/pubkey")],
            )
            .with_blind_auth(50, vec![endpoint("/v1/mint/quote/paypal/*")]);
    }
    let mint = builder.build_with_seed(db, &[7; 64]).await.unwrap();
    mint.set_quote_ttl(QuoteTTL::new(300, 300)).await.unwrap();
    mint
}

async fn seed_quotes(mint: &Mint, keys: &[SecretKey]) {
    let fixtures = [
        (ISSUED, "bolt11", 0, 10, 10),
        (PARTIAL, "bolt11", 1, 10, 4),
        (PAID, "bolt11", 0, 10, 0),
        (UNPAID, "bolt11", 1, 0, 0),
        ("AA==", "bolt12", 0, 10, 0),
        ("AQ==", "onchain", 0, 10, 0),
        ("Ag==", "paypal", 0, 10, 0),
        ("Aw==", "paypal", 0, 10, 0),
    ];
    let store = mint.localstore();
    let mut tx = store.begin_transaction().await.unwrap();
    for (id, method, key_idx, paid, issued) in fixtures {
        let sat = |value| Amount::new(value, CurrencyUnit::Sat);
        let mut quote = tx
            .add_mint_quote(MintQuote::new(
                Some(id.parse().unwrap()),
                format!("fixture-{id}"),
                CurrencyUnit::Sat,
                Some(sat(10)),
                1,
                PaymentIdentifier::CustomId(id.to_owned()),
                Some(keys[key_idx].public_key()),
                sat(0),
                sat(0),
                PaymentMethod::from(method),
                0,
                0,
                vec![],
                vec![],
                Some(json!({"reference": "fixture"})),
            ))
            .await
            .unwrap();
        if paid > 0 {
            quote.add_payment(sat(paid), id.to_owned(), None).unwrap();
            if issued > 0 {
                quote.add_issuance(sat(issued)).unwrap();
            }
            tx.update_mint_quote(&mut quote).await.unwrap();
        }
    }
    tx.commit().await.unwrap();
}

struct Server {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn start(mint: Arc<Mint>, methods: &[&str]) -> Self {
        let router = cdk_axum::create_mint_router(
            mint,
            methods.iter().map(|method| (*method).to_owned()).collect(),
        )
        .await
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { url, task }
    }

    async fn get(&self, path: &str) -> Value {
        let url = format!("{}{path}", self.url).parse().unwrap();
        let response = Async::default().http_get(url, None).await.unwrap();
        assert_eq!(response.status(), 200);
        response.json().await.unwrap()
    }

    async fn post(&self, path: &str, body: &Value, auth: Option<AuthToken>) -> Value {
        let url = format!("{}{path}", self.url).parse().unwrap();
        let response = Async::default().http_post(url, auth, body).await.unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        if body.get("code").is_none() {
            assert_eq!(status, 200, "{body}");
        } else {
            assert!(status >= 400, "{body}");
            assert!(body.get("quotes").is_none(), "{body}");
        }
        body
    }
}

async fn signer(
    mint: &Mint,
    method: &str,
    filter: bool,
    keys: &[SecretKey],
    timestamp: u64,
) -> PostMintQuotesByPubkeyRequest {
    PostMintQuotesByPubkeyRequest::sign(
        &PaymentMethod::from(method),
        &mint.mint_info().await.unwrap().pubkey.unwrap(),
        timestamp,
        filter,
        keys,
    )
    .unwrap()
}

fn assert_page(body: &Value, expected: &[&str], more: bool) {
    let quotes = body["quotes"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"));
    let ids: Vec<_> = quotes
        .iter()
        .map(|quote| quote["quote"].as_str().unwrap())
        .collect();
    assert_eq!(ids, expected, "{body}");
    let cursor = body.get("next_cursor").unwrap();
    if more {
        assert!(cursor.as_str().is_some_and(|value| !value.is_empty()));
    } else {
        assert!(cursor.is_null());
    }
}

async fn first_page(mint: &Mint, server: &Server, keys: &[SecretKey]) -> String {
    let mut request = signer(mint, "bolt11", true, keys, unix_time() - 1).await;
    request.limit = Some(NonZeroU64::MIN);
    let page = server.post(BOLT11, &json!(request), None).await;
    assert_page(&page, &[PARTIAL], true);
    assert_eq!(page["quotes"][0]["amount_paid"], 10);
    assert_eq!(page["quotes"][0]["amount_issued"], 4);
    assert_eq!(
        page["quotes"][0]["pubkey"],
        keys[1].public_key().to_string()
    );
    page["next_cursor"].as_str().unwrap().to_owned()
}

async fn next_page(mint: &Mint, server: &Server, keys: &[SecretKey], cursor: &str) {
    let mut request = signer(mint, "bolt11", true, keys, unix_time()).await;
    request.limit = NonZeroU64::new(2);
    request.cursor = Some(cursor.to_owned());
    let page = server.post(BOLT11, &json!(request), None).await;
    assert_page(&page, &[PAID], false);
    assert_eq!(page["quotes"][0]["amount_paid"], 10);
    assert_eq!(page["quotes"][0]["amount_issued"], 0);
}

#[tokio::test]
async fn quote_lookup_http_sqlite() {
    let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let mint = build_mint(db.clone(), false).await;
    let keys = [
        SecretKey::generate(),
        SecretKey::generate(),
        SecretKey::generate(),
    ];
    let requested = &keys[..2];
    seed_quotes(&mint, requested).await;
    let server = Server::start(mint.clone(), &[]).await;
    let info = server.get("/v1/info").await;
    assert_eq!(
        info["nuts"]["xx"],
        json!({"supported": true, "max_pubkeys": 2, "max_page_size": 100})
    );

    let cursor = first_page(&mint, &server, requested).await;
    next_page(&mint, &server, requested, &cursor).await;
    for (method, filter, signed_keys) in [
        ("bolt11", false, requested.to_vec()),
        ("bolt11", true, requested.iter().rev().cloned().collect()),
        ("bolt12", true, requested.to_vec()),
    ] {
        let mut request = signer(&mint, method, filter, &signed_keys, unix_time()).await;
        request.cursor = Some(cursor.clone());
        let path = format!("/v1/mint/quote/{method}/pubkey");
        let error = server.post(&path, &json!(request), None).await;
        assert_eq!(
            error["detail"],
            "Invalid or expired mint quote lookup cursor"
        );
    }

    let mut request = signer(&mint, "bolt11", false, requested, unix_time()).await;
    request.limit = NonZeroU64::new(u64::MAX);
    assert_page(
        &server.post(BOLT11, &json!(request), None).await,
        &[ISSUED, PARTIAL, PAID, UNPAID],
        false,
    );
    request.cursor = Some("invalid-cursor".to_owned());
    let error = server.post(BOLT11, &json!(request), None).await;
    assert_eq!(
        error["detail"],
        "Invalid or expired mint quote lookup cursor"
    );
    request.timestamp += 1;
    let error = server.post(BOLT11, &json!(request), None).await;
    assert_eq!(error["detail"], "Invalid mint quote lookup signature");
    assert!(error["code"].is_number());

    let empty = signer(&mint, "bolt11", false, &keys[2..], unix_time()).await;
    assert_page(&server.post(BOLT11, &json!(empty), None).await, &[], false);
    let oversized = signer(&mint, "bolt11", false, &keys, unix_time()).await;
    assert_eq!(
        server.post(BOLT11, &json!(oversized), None).await["code"],
        11017
    );
    let mut too_large = json!(empty);
    too_large["extra"] = json!("a".repeat(16 * 1024));
    assert!(server.post(BOLT11, &too_large, None).await["code"].is_number());
    let bad_method = server
        .post("/v1/mint/quote/BOLT11/pubkey", &json!(empty), None)
        .await;
    assert!(bad_method["code"].is_number());

    for (method, expected) in [
        ("bolt12", &["AA=="][..]),
        ("onchain", &["AQ=="][..]),
        ("paypal", &["Ag==", "Aw=="][..]),
    ] {
        let request = signer(&mint, method, true, requested, unix_time()).await;
        let page = server
            .post(
                &format!("/v1/mint/quote/{method}/pubkey"),
                &json!(request),
                None,
            )
            .await;
        assert_page(&page, expected, false);
        assert_eq!(page["quotes"][0]["amount_paid"], 10);
        assert_eq!(
            page["quotes"][0]["pubkey"],
            keys[0].public_key().to_string()
        );
    }

    let mut paused_info = mint.mint_info().await.unwrap();
    paused_info.nuts.nut04.disabled = true;
    mint.set_mint_info(paused_info).await.unwrap();
    next_page(&mint, &server, requested, &cursor).await;
    let mut no_identity = mint.mint_info().await.unwrap();
    no_identity.pubkey = None;
    mint.set_mint_info(no_identity).await.unwrap();
    assert!(server.get("/v1/info").await["nuts"].get("xx").is_none());
    assert!(server.post(BOLT11, &json!(empty), None).await["code"].is_number());
    drop(server);
    drop(mint);

    let mint = build_mint(db, false).await;
    let server = Server::start(mint.clone(), &["paypal"]).await;
    next_page(&mint, &server, requested, &cursor).await;

    let mut fresh = signer(&mint, "bolt11", true, requested, unix_time()).await;
    let store = mint.localstore();
    let mut tx = store.begin_transaction().await.unwrap();
    let mut quote = tx
        .get_mint_quote(&PAID.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    quote
        .add_issuance(Amount::new(10, CurrencyUnit::Sat))
        .unwrap();
    tx.update_mint_quote(&mut quote).await.unwrap();
    tx.commit().await.unwrap();
    fresh.limit = Some(NonZeroU64::MIN);
    assert_page(
        &server.post(BOLT11, &json!(fresh), None).await,
        &[PARTIAL],
        false,
    );

    let mut info = mint.mint_info().await.unwrap();
    info.nuts.nut04.disabled = false;
    mint.set_mint_info(info).await.unwrap();

    let create = "/v1/mint/quote/bolt11";
    let quote = server
        .post(create, &json!({"amount": 10, "unit": "sat"}), None)
        .await;
    let id = quote["quote"].as_str().unwrap_or_else(|| panic!("{quote}"));
    assert_eq!(server.get(&format!("{create}/{id}")).await["quote"], id);
    let result = server
        .post(&format!("{create}/check"), &json!({"quotes": [id]}), None)
        .await;
    assert_eq!(result[0]["quote"], id, "{result}");
}

async fn blind_token(mint: &Mint) -> AuthToken {
    let id = mint.get_active_keysets()[&CurrencyUnit::Auth];
    let secret = cdk_common::secret::Secret::generate();
    let (blinded, r) = cdk::dhke::blind_message(secret.as_bytes(), None).unwrap();
    let signature = mint
        .auth_blind_sign(&BlindedMessage::new(Amount::ONE, id, blinded))
        .await
        .unwrap();
    let keyset = mint
        .auth_pubkeys()
        .unwrap()
        .keysets
        .into_iter()
        .find(|keyset| keyset.id == id)
        .unwrap();
    let mut proofs =
        cdk::dhke::construct_proofs(vec![signature], vec![r], vec![secret], &keyset.keys).unwrap();
    AuthToken::BlindAuth(Box::new(BlindAuthToken::new(
        proofs.pop().unwrap().try_into().unwrap(),
    )))
}

#[tokio::test]
async fn quote_lookup_http_auth() {
    let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let mint = build_mint(db, true).await;
    let keys = [SecretKey::generate(), SecretKey::generate()];
    seed_quotes(&mint, &keys).await;
    let server = Server::start(mint.clone(), &["paypal"]).await;
    assert_eq!(
        server.get("/v1/info").await["nuts"]["21"]["protected_endpoints"][0]["path"],
        BOLT11
    );
    let clear = signer(&mint, "bolt11", true, &keys, unix_time()).await;
    assert_eq!(
        server.post(BOLT11, &json!(clear), None).await["code"],
        30001
    );
    assert!(server
        .post(
            "/v1/mint/quote/bolt11",
            &json!({"amount": 10, "unit": "sat"}),
            None
        )
        .await["quote"]
        .is_string());

    let mut blind = signer(&mint, "paypal", true, &keys, unix_time()).await;
    blind.limit = Some(NonZeroU64::MIN);
    assert_eq!(
        server.post(PAYPAL, &json!(blind), None).await["code"],
        31001
    );
    let token = blind_token(&mint).await;
    let page = server
        .post(PAYPAL, &json!(blind), Some(token.clone()))
        .await;
    assert_page(&page, &["Ag=="], true);
    blind.cursor = Some(page["next_cursor"].as_str().unwrap().to_owned());
    assert_eq!(
        server.post(PAYPAL, &json!(blind), None).await["code"],
        31001
    );
    assert!(server.post(PAYPAL, &json!(blind), Some(token)).await["code"].is_number());
    assert_page(
        &server
            .post(PAYPAL, &json!(blind), Some(blind_token(&mint).await))
            .await,
        &["Aw=="],
        false,
    );
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL server"]
async fn quote_lookup_http_postgres_replicas() {
    let dsn = std::env::var("CDK_MINTD_DATABASE_URL").unwrap();
    let schema = format!("quote_lookup_{}", uuid::Uuid::new_v4().simple());
    let dsn = format!("{dsn} schema={schema}");
    let db_a = Arc::new(
        cdk_postgres::MintPgDatabase::new(dsn.as_str())
            .await
            .unwrap(),
    );
    let db_b = Arc::new(
        cdk_postgres::MintPgDatabase::new(dsn.as_str())
            .await
            .unwrap(),
    );
    let mint_a = build_mint(db_a.clone(), false).await;
    let keys = [SecretKey::generate(), SecretKey::generate()];
    seed_quotes(&mint_a, &keys).await;
    let primary = Server::start(mint_a.clone(), &[]).await;
    let cursor = first_page(&mint_a, &primary, &keys).await;
    let mint_b = build_mint(db_b, false).await;
    let replica = Server::start(mint_b.clone(), &["paypal"]).await;
    next_page(&mint_b, &replica, &keys, &cursor).await;
}

#[tokio::test]
async fn quote_lookup_http_mintd_policy() {
    use cdk_integration_tests::shared;
    use cdk_mintd::config::{Auth, AuthType, FakeWallet};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let dir = std::env::temp_dir().join(format!("cdk-quote-lookup-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let mut settings = shared::create_fake_wallet_settings(
        port,
        "sqlite",
        Some(bip39::Mnemonic::generate(12).unwrap().to_string()),
        None,
        Some(FakeWallet {
            supported_units: vec![CurrencyUnit::Sat, CurrencyUnit::Usd],
            fixed_exchange_rates: true,
            ..Default::default()
        }),
        None,
    );
    settings.auth = Some(Auth {
        auth_enabled: true,
        openid_discovery: "https://example.com/.well-known/openid-configuration".to_owned(),
        openid_client_id: "test-client".to_owned(),
        mint_max_bat: 10,
        check_mint_quote: AuthType::Clear,
        ..Default::default()
    });
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let work_dir = dir.clone();
    let task = tokio::spawn(async move {
        cdk_mintd::run_mintd_with_shutdown(
            &work_dir,
            &settings,
            async move {
                let _ = shutdown.await;
            },
            None,
            None,
            vec![],
        )
        .await
        .unwrap();
    });
    let mut server = Server {
        url: format!("http://127.0.0.1:{port}"),
        task,
    };
    shared::wait_for_mint_ready_with_shutdown(port, 10, Default::default())
        .await
        .unwrap();
    let info = server.get("/v1/info").await;
    assert_eq!(info["nuts"]["xx"]["supported"], true);
    assert!(info["nuts"]["21"]["protected_endpoints"]
        .as_array()
        .unwrap()
        .contains(&json!({"method": "POST", "path": BOLT11})));
    assert_eq!(server.post(BOLT11, &json!({}), None).await["code"], 30001);
    stop.send(()).unwrap();
    (&mut server.task).await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn quote_lookup_wallet_recovers_and_imports() {
    use cdk::wallet::quote_recovery::{QuoteKeyDerivation, QuoteRecoveryRequest};
    use cdk::wallet::WalletBuilder;
    use cdk_common::database::WalletDatabase;

    let mint_db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let mint = build_mint(mint_db, false).await;
    let seed = [13; 64];
    let keys =
        [0, 2].map(|counter| cashu::nuts::nut20::derive_quote_locking_key(&seed, counter).unwrap());
    seed_quotes(&mint, &keys).await;
    let server = Server::start(mint, &["bolt11", "paypal"]).await;
    let store = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
    let wallet = WalletBuilder::new()
        .mint_url(server.url.parse().unwrap())
        .unit(CurrencyUnit::Sat)
        .localstore(store.clone())
        .seed(seed)
        .build()
        .unwrap();
    let mut request = QuoteRecoveryRequest {
        method: PaymentMethod::BOLT11,
        counters: 0..4,
        derivation: QuoteKeyDerivation::Nut20,
        batch_size: None,
        page_size: Some(NonZeroU64::MIN),
        only_mintable: true,
        import: false,
        cancellation: None,
    };
    let report = wallet.recover_mint_quotes(request.clone()).await.unwrap();
    assert_eq!(report.next_counter, 4, "{report:?}");
    assert_eq!(
        report
            .quotes
            .iter()
            .map(|q| (q.id.as_str(), q.counter))
            .collect::<Vec<_>>(),
        [(PARTIAL, 2), (PAID, 0)]
    );
    assert!(store.get_mint_quotes().await.unwrap().is_empty());

    request.import = true;
    let imported = wallet.recover_mint_quotes(request.clone()).await.unwrap();
    assert!(imported.stopped.is_none(), "{imported:?}");
    assert!(imported.quotes.iter().all(|q| q.imported));
    let mut local = store.get_mint_quote(PARTIAL).await.unwrap().unwrap();
    assert_eq!(local.secret_key.as_ref(), Some(&keys[1]));
    local.amount_paid = 11.into();
    local.updated_at += 1;
    store.add_mint_quote(local).await.unwrap();

    let operation = uuid::Uuid::new_v4();
    store.reserve_mint_quote(PARTIAL, &operation).await.unwrap();
    let report = wallet.recover_mint_quotes(request.clone()).await.unwrap();
    assert!(report.stopped.is_none(), "{report:?}");
    let stored = store.get_mint_quote(PARTIAL).await.unwrap().unwrap();
    assert_eq!(stored.amount_paid, 11.into());
    assert_eq!(
        stored.used_by_operation.as_deref(),
        Some(operation.to_string().as_str())
    );
    assert_eq!(store.get_mint_quotes().await.unwrap().len(), 2);

    request.method = PaymentMethod::from("paypal");
    let custom = wallet.recover_mint_quotes(request).await.unwrap();
    assert!(custom.stopped.is_none(), "{custom:?}");
    assert_eq!(custom.quotes.len(), 2);
}

#[tokio::test]
async fn quote_lookup_wallet_uses_historical_identity_and_wide_counters() {
    use cdk::wallet::quote_recovery::{QuoteKeyDerivation, QuoteRecoveryRequest};
    use cdk::wallet::WalletBuilder;

    let mint = build_mint(
        Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()),
        false,
    )
    .await;
    let seed = [17; 64];
    let scope = SecretKey::generate().public_key();
    let start = u64::from(u32::MAX) + 1;
    let keys = [start, start + 2].map(|counter| {
        cashu::nuts::nut13::derive_v3_quote_lock_key(&seed, &scope, counter).unwrap()
    });
    seed_quotes(&mint, &keys).await;
    let server = Server::start(mint, &[]).await;
    let wallet = WalletBuilder::new()
        .mint_url(server.url.parse().unwrap())
        .unit(CurrencyUnit::Sat)
        .localstore(Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap()))
        .seed(seed)
        .build()
        .unwrap();
    let report = wallet
        .recover_mint_quotes(QuoteRecoveryRequest {
            method: PaymentMethod::BOLT11,
            counters: start..start + 3,
            derivation: QuoteKeyDerivation::Nut13(scope),
            batch_size: Some(NonZeroU64::MIN),
            page_size: None,
            only_mintable: true,
            import: false,
            cancellation: None,
        })
        .await
        .unwrap();
    assert_eq!(report.next_counter, start + 3, "{report:?}");
    assert_eq!(report.derivation_identity, Some(scope));
    assert_eq!(
        report
            .quotes
            .iter()
            .map(|quote| quote.counter)
            .collect::<Vec<_>>(),
        [start + 2, start]
    );
}

#[tokio::test]
async fn quote_lookup_wallet_accepts_a_tweaked_lock() {
    use cashu::nuts::nut10::nutroot::{tweak, tweaked_secret_key};

    let mint = build_mint(
        Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()),
        false,
    )
    .await;
    let internal = SecretKey::generate();
    let signing_key = tweaked_secret_key(&internal, &tweak(&internal.public_key(), None)).unwrap();
    let keys = [signing_key, SecretKey::generate()];
    seed_quotes(&mint, &keys).await;
    let server = Server::start(mint.clone(), &[]).await;
    let client = cdk::wallet::HttpClient::new(server.url.parse().unwrap(), None);
    let request = signer(&mint, "bolt11", true, &keys[..1], unix_time()).await;
    let page = cdk::wallet::MintConnector::post_mint_quotes_by_pubkey(
        &client,
        &PaymentMethod::BOLT11,
        &request,
    )
    .await
    .unwrap();
    assert_eq!(page.quotes.len(), 1);
    assert_eq!(page.quotes[0].quote(), PAID);
    assert!(page.next_cursor.is_none());
}

#[tokio::test]
async fn quote_lookup_recovered_lock_issues_once_and_restores_outputs() {
    use cdk::nuts::nut00::transaction::MintQuoteState as QuoteInputState;
    use cdk::nuts::nut10::nutroot::sign_input_key_path;
    use cdk::nuts::{KeySetVersion, MintRequest, PreMintSecrets, RestoreRequest};
    use cdk::wallet::quote_recovery::{QuoteKeyDerivation, QuoteRecoveryRequest};
    use cdk::wallet::{HttpClient, MintConnector, WalletBuilder};
    use cdk_common::database::WalletDatabase;
    use cdk_common::secret::Secret;

    for version in [KeySetVersion::Version01, KeySetVersion::Version02] {
        let mint = build_mint(
            Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()),
            false,
        )
        .await;
        mint.start().await.unwrap();
        if version == KeySetVersion::Version02 {
            mint.rotate_keyset_by_version(
                CurrencyUnit::Sat,
                cdk_integration_tests::standard_keyset_amounts(32),
                0,
                version,
                None,
            )
            .await
            .unwrap();
        }
        let server = Server::start(mint.clone(), &["bolt12"]).await;
        let client = HttpClient::new(server.url.parse().unwrap(), None);
        let seed = [31; 64];
        let key = cashu::nuts::nut20::derive_quote_locking_key(&seed, 0).unwrap();
        let created = server
            .post(
                "/v1/mint/quote/bolt12",
                &json!({"amount": 10, "unit": "sat", "pubkey": key.public_key()}),
                None,
            )
            .await;
        let id = created["quote"].as_str().unwrap();
        let status_path = format!("/v1/mint/quote/bolt12/{id}");
        let status = async {
            loop {
                let status = server.get(&status_path).await;
                if status["amount_paid"] == 10 {
                    break status;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        let paid = tokio::time::timeout(std::time::Duration::from_secs(5), status)
            .await
            .unwrap();
        assert_eq!(paid["amount_issued"], 0);

        let keyset_id = mint.get_active_keysets()[&CurrencyUnit::Sat];
        assert_eq!(keyset_id.get_version(), version);
        let mint_request = |amounts: &[u64], issued, lock: &SecretKey| {
            let secret = || match version {
                KeySetVersion::Version02 => Secret::generate_v3().0,
                _ => Secret::generate(),
            };
            let outputs = PreMintSecrets::from_secrets(
                keyset_id,
                amounts.iter().copied().map(Amount::from).collect(),
                amounts.iter().map(|_| secret()).collect(),
            )
            .unwrap()
            .blinded_messages();
            let mut request = MintRequest {
                quote: id.to_owned(),
                outputs,
                signature: None,
            };
            if version == KeySetVersion::Version02 {
                let transaction = request
                    .transaction(&QuoteInputState {
                        lock_key: lock.public_key(),
                        issued,
                    })
                    .unwrap();
                request.signature = Some(
                    sign_input_key_path(&transaction, 0, lock)
                        .unwrap()
                        .to_string(),
                );
            } else {
                request.sign(lock).unwrap();
            }
            request
        };
        let method = PaymentMethod::BOLT12;
        client
            .post_mint(&method, mint_request(&[4], Amount::ZERO, &key))
            .await
            .unwrap();
        let partial = server.get(&status_path).await;
        assert_eq!(partial["amount_paid"], 10);
        assert_eq!(partial["amount_issued"], 4);

        let store = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
        let wallet = WalletBuilder::new()
            .mint_url(server.url.parse().unwrap())
            .unit(CurrencyUnit::Sat)
            .seed(seed)
            .localstore(store.clone())
            .build()
            .unwrap();
        let mut scan = QuoteRecoveryRequest {
            method: PaymentMethod::BOLT12,
            counters: 0..1,
            derivation: QuoteKeyDerivation::Nut20,
            batch_size: None,
            page_size: Some(NonZeroU64::MIN),
            only_mintable: true,
            import: true,
            cancellation: None,
        };
        let report = wallet.recover_mint_quotes(scan.clone()).await.unwrap();
        assert_eq!(report.quotes.len(), 1, "{report:?}");
        assert_eq!(report.quotes[0].id, id);
        assert_eq!(report.quotes[0].amount_paid, Amount::from(10));
        assert_eq!(report.quotes[0].amount_issued, Amount::from(4));
        assert_eq!(server.get(&status_path).await, partial);

        let lock = store
            .get_mint_quote(id)
            .await
            .unwrap()
            .unwrap()
            .secret_key
            .unwrap();
        let one = mint_request(&[4, 2], Amount::from(4), &lock);
        let two = mint_request(&[4, 2], Amount::from(4), &lock);
        let (first, second) = tokio::join!(
            client.post_mint(&method, one.clone()),
            client.post_mint(&method, two.clone()),
        );
        assert_ne!(first.is_ok(), second.is_ok(), "{first:?} {second:?}");
        let (issued, rejected) = if first.is_ok() {
            (one, two)
        } else {
            (two, one)
        };
        // The client can recover the recorded outputs after losing the response.
        let restored = client
            .post_restore(RestoreRequest {
                outputs: issued.outputs.clone(),
            })
            .await
            .unwrap();
        assert_eq!(restored.outputs, issued.outputs);
        assert_eq!(restored.signatures.len(), 2);
        let empty = client
            .post_restore(RestoreRequest {
                outputs: rejected.outputs,
            })
            .await
            .unwrap();
        assert!(empty.signatures.is_empty());

        assert!(wallet
            .recover_mint_quotes(scan.clone())
            .await
            .unwrap()
            .quotes
            .is_empty());
        scan.only_mintable = false;
        let report = wallet.recover_mint_quotes(scan).await.unwrap();
        assert_eq!(report.quotes[0].amount_issued, Amount::from(10));
        let issued_status = server.get(&status_path).await;
        assert_eq!(issued_status["amount_paid"], 10);
        assert_eq!(issued_status["amount_issued"], 10);
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);
        mint.stop().await.unwrap();
    }
}
