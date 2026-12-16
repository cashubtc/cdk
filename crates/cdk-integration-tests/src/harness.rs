//! Unified in-process test harness for CDK integration tests.
//!
//! [`TestHarness`] builds an isolated in-process [`Mint`] backed by either a
//! direct in-process connector ([`Transport::Direct`]) or a live ephemeral
//! `cdk-axum` HTTP/WebSocket server bound to `127.0.0.1:0`
//! ([`Transport::Http`]).
//!
//! Database backends are selected from environment variables by default:
//! - Mint DB: `CDK_TEST_MINT_DB` (`memory` | `sqlite`), falling back to
//!   `CDK_TEST_DB_TYPE` (`memory` -> memory, `sqlite` | `redb` -> sqlite),
//!   defaulting to `memory`.
//! - Wallet DB: `CDK_TEST_WALLET_DB` (`memory` | `sqlite` | `redb`), falling
//!   back to `CDK_TEST_DB_TYPE`, defaulting to `memory`.
//!
//! Any temporary directories created for SQLite or ReDB databases are owned by
//! the harness and removed automatically when it is dropped.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::{env, fs};

use anyhow::{bail, Result};
use bip39::Mnemonic;
use cashu::nut00::KnownMethod;
use cdk::amount::{FeeAndAmounts, SplitTarget};
use cdk::cdk_database::{self, WalletDatabase};
use cdk::mint::{MintBuilder, MintMeltLimits};
use cdk::mint_url::MintUrl;
use cdk::nuts::nut00::ProofsMethods;
use cdk::nuts::nut17::SupportedMethods;
use cdk::nuts::{CurrencyUnit, PaymentMethod};
use cdk::types::{FeeReserve, QuoteTTL};
use cdk::wallet::{HttpClient, Wallet, WalletBuilder, WalletRepository, WalletRepositoryBuilder};
use cdk::{Amount, Mint, StreamExt};
use cdk_common::payment::{self, MintPayment};
use cdk_fake_wallet::FakeWallet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::direct_connection::DirectMintConnection;

/// Dynamic payment processor trait object accepted by [`TestHarnessBuilder`].
pub type DynPaymentProcessor = Arc<dyn MintPayment<Err = payment::Error> + Send + Sync>;

/// Transport used by wallets created from a [`TestHarness`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Transport {
    /// Talk to the in-process [`Mint`] via [`DirectMintConnection`] without HTTP.
    #[default]
    Direct,
    /// Serve the in-process [`Mint`] through `cdk-axum` on an ephemeral `127.0.0.1:0` port.
    Http,
}

/// Mint database backend kind for [`TestHarness`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MintDbKind {
    /// In-memory SQLite database.
    #[default]
    Memory,
    /// File-backed SQLite database inside an RAII temp directory.
    Sqlite,
}

impl MintDbKind {
    /// Resolve the mint database backend from `CDK_TEST_MINT_DB`, falling back
    /// to `CDK_TEST_DB_TYPE`, defaulting to [`MintDbKind::Memory`].
    pub fn from_env() -> Result<Self> {
        if let Ok(val) = env::var("CDK_TEST_MINT_DB") {
            return match val.to_lowercase().as_str() {
                "memory" => Ok(Self::Memory),
                "sqlite" => Ok(Self::Sqlite),
                other => bail!("Unsupported CDK_TEST_MINT_DB value: {other}"),
            };
        }

        match env::var("CDK_TEST_DB_TYPE") {
            Ok(val) => match val.to_lowercase().as_str() {
                "memory" => Ok(Self::Memory),
                // ReDB is wallet-only; mirror legacy pure-test behavior by
                // pairing it with a file-backed SQLite mint store.
                "sqlite" | "redb" => Ok(Self::Sqlite),
                other => bail!("Unsupported CDK_TEST_DB_TYPE value: {other}"),
            },
            Err(_) => Ok(Self::Memory),
        }
    }
}

/// Wallet database backend kind for [`TestHarness`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WalletDbKind {
    /// In-memory SQLite database.
    #[default]
    Memory,
    /// File-backed SQLite database inside an RAII temp directory.
    Sqlite,
    /// File-backed ReDB database inside an RAII temp directory.
    Redb,
}

impl WalletDbKind {
    /// Resolve the wallet database backend from `CDK_TEST_WALLET_DB`, falling
    /// back to `CDK_TEST_DB_TYPE`, defaulting to [`WalletDbKind::Memory`].
    pub fn from_env() -> Result<Self> {
        if let Ok(val) = env::var("CDK_TEST_WALLET_DB") {
            return match val.to_lowercase().as_str() {
                "memory" => Ok(Self::Memory),
                "sqlite" => Ok(Self::Sqlite),
                "redb" => Ok(Self::Redb),
                other => bail!("Unsupported CDK_TEST_WALLET_DB value: {other}"),
            };
        }

        match env::var("CDK_TEST_DB_TYPE") {
            Ok(val) => match val.to_lowercase().as_str() {
                "memory" => Ok(Self::Memory),
                "sqlite" => Ok(Self::Sqlite),
                "redb" => Ok(Self::Redb),
                other => bail!("Unsupported CDK_TEST_DB_TYPE value: {other}"),
            },
            Err(_) => Ok(Self::Memory),
        }
    }
}

/// RAII temporary directory removed automatically on [`Drop`] unless persisted.
#[derive(Debug)]
struct TempDir {
    path: PathBuf,
    persist: bool,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self> {
        let path = env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self {
            path,
            persist: false,
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn persist(mut self) {
        self.persist = true;
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if !self.persist {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Create an isolated wallet database for the given [`WalletDbKind`].
///
/// Returns the database together with an optional RAII [`TempDir`] handle that
/// must be kept alive for the database's lifetime.
async fn create_wallet_store_inner(
    kind: WalletDbKind,
) -> Result<(
    Arc<dyn WalletDatabase<cdk_database::Error> + Send + Sync>,
    Option<TempDir>,
)> {
    match kind {
        WalletDbKind::Memory => Ok((Arc::new(cdk_sqlite::wallet::memory::empty().await?), None)),
        WalletDbKind::Sqlite => {
            let temp_dir = TempDir::new("cdk-test-sqlite-wallet")?;
            let path = temp_dir
                .path()
                .join("wallet.db")
                .to_str()
                .expect("valid utf-8 temp path")
                .to_owned();
            let database = cdk_sqlite::WalletSqliteDatabase::new(path.as_str()).await?;
            Ok((Arc::new(database), Some(temp_dir)))
        }
        WalletDbKind::Redb => {
            let temp_dir = TempDir::new("cdk-test-redb-wallet")?;
            let path = temp_dir.path().join("wallet.redb");
            let database = cdk_redb::WalletRedbDatabase::new(&path)?;
            Ok((Arc::new(database), Some(temp_dir)))
        }
    }
}

/// Create a wallet database from the environment for legacy callers that do not
/// hold a [`TestHarness`] guard.
pub(crate) async fn create_env_wallet_store_detached(
) -> Result<Arc<dyn WalletDatabase<cdk_database::Error> + Send + Sync>> {
    let (store, temp_dir) = create_wallet_store_inner(WalletDbKind::from_env()?).await?;
    if let Some(dir) = temp_dir {
        dir.persist();
    }
    Ok(store)
}

/// Standard power-of-two [`FeeAndAmounts`] covering denominations `2^0..2^31`.
pub fn standard_fee_and_amounts(fee_ppk: u64) -> FeeAndAmounts {
    (fee_ppk, crate::standard_keyset_amounts(32)).into()
}

/// Builder for configuring an in-process [`TestHarness`].
pub struct TestHarnessBuilder {
    transport: Transport,
    units: Vec<CurrencyUnit>,
    bolt12: bool,
    custom_methods: Vec<String>,
    input_fee_ppk: Option<u64>,
    limits: (usize, usize),
    mint_melt_limits: MintMeltLimits,
    fee_reserve: FeeReserve,
    payment_delay: u64,
    fixed_exchange_rates: bool,
    batch_minting: Option<(u64, Option<Vec<String>>)>,
    mint_db: Option<MintDbKind>,
    wallet_db: Option<WalletDbKind>,
    existing_localstore: Option<Arc<cdk_sqlite::MintSqliteDatabase>>,
    custom_payment_processors: Vec<(
        CurrencyUnit,
        PaymentMethod,
        MintMeltLimits,
        DynPaymentProcessor,
    )>,
    register_default_fake_backends: bool,
    start_mint: bool,
    name: String,
    description: String,
    urls: Option<Vec<String>>,
    seed: Option<[u8; 64]>,
    quote_ttl: QuoteTTL,
}

impl std::fmt::Debug for TestHarnessBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestHarnessBuilder")
            .field("transport", &self.transport)
            .field("units", &self.units)
            .field("bolt12", &self.bolt12)
            .field("custom_methods", &self.custom_methods)
            .field("input_fee_ppk", &self.input_fee_ppk)
            .field("limits", &self.limits)
            .field("payment_delay", &self.payment_delay)
            .field("fixed_exchange_rates", &self.fixed_exchange_rates)
            .field("mint_db", &self.mint_db)
            .field("wallet_db", &self.wallet_db)
            .field("start_mint", &self.start_mint)
            .finish_non_exhaustive()
    }
}

impl Default for TestHarnessBuilder {
    fn default() -> Self {
        Self {
            transport: Transport::Direct,
            units: vec![CurrencyUnit::Sat],
            bolt12: false,
            custom_methods: vec!["paypal".to_string()],
            input_fee_ppk: None,
            limits: (2000, 2000),
            mint_melt_limits: MintMeltLimits::new(1, 500_000),
            fee_reserve: FeeReserve {
                min_fee_reserve: 1.into(),
                percent_fee_reserve: 0.02,
            },
            payment_delay: 0,
            fixed_exchange_rates: false,
            batch_minting: Some((100, Some(vec!["bolt11".to_string()]))),
            mint_db: None,
            wallet_db: None,
            existing_localstore: None,
            custom_payment_processors: Vec::new(),
            register_default_fake_backends: true,
            start_mint: true,
            name: "pure test mint".to_string(),
            description: "pure test mint".to_string(),
            urls: None,
            seed: None,
            quote_ttl: QuoteTTL::new(10_000, 10_000),
        }
    }
}

impl TestHarnessBuilder {
    /// Create a builder with default settings (direct transport, `Sat` unit,
    /// `bolt11` + `paypal` fake backends, `payment_delay = 0`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Select the transport ([`Transport::Direct`] or [`Transport::Http`]).
    pub fn transport(mut self, transport: Transport) -> Self {
        self.transport = transport;
        self
    }

    /// Configure the currency units supported by the mint (default: `[Sat]`).
    ///
    /// When a non-sat unit (e.g. `Usd`) is included, `fixed_exchange_rates` is
    /// automatically enabled so conversions stay offline and deterministic.
    pub fn units(mut self, units: Vec<CurrencyUnit>) -> Self {
        if units.iter().any(|u| *u != CurrencyUnit::Sat) {
            self.fixed_exchange_rates = true;
        }
        self.units = units;
        self
    }

    /// Enable or disable `BOLT12` payment support on the fake backends.
    pub fn bolt12(mut self, enabled: bool) -> Self {
        self.bolt12 = enabled;
        self
    }

    /// Configure custom payment methods supported by the fake backends
    /// (default: `["paypal"]`). Pass an empty `Vec` to register none.
    pub fn custom_methods<I, S>(mut self, methods: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.custom_methods = methods.into_iter().map(Into::into).collect();
        self
    }

    /// Set the input fee in parts-per-thousand (`input_fee_ppk`) for all configured units.
    pub fn input_fee_ppk(mut self, fee_ppk: u64) -> Self {
        self.input_fee_ppk = Some(fee_ppk);
        self
    }

    /// Configure maximum inputs and outputs accepted per mint/swap/melt request.
    pub fn limits(mut self, max_inputs: usize, max_outputs: usize) -> Self {
        self.limits = (max_inputs, max_outputs);
        self
    }

    /// Configure per-payment-processor min/max mint and melt amount limits.
    pub fn mint_melt_limits(mut self, limits: MintMeltLimits) -> Self {
        self.mint_melt_limits = limits;
        self
    }

    /// Configure the fake wallet fee reserve.
    pub fn fee_reserve(mut self, fee_reserve: FeeReserve) -> Self {
        self.fee_reserve = fee_reserve;
        self
    }

    /// Configure artificial settlement delay (in seconds) on the fake wallet backend.
    ///
    /// Defaults to `0` for fast tests; set to e.g. `2` for async melt tests.
    pub fn payment_delay(mut self, delay_secs: u64) -> Self {
        self.payment_delay = delay_secs;
        self
    }

    /// Enable or disable offline fixed exchange rates on the fake wallet backend.
    pub fn fixed_exchange_rates(mut self, enabled: bool) -> Self {
        self.fixed_exchange_rates = enabled;
        self
    }

    /// Configure NUT-29 batch minting (`None` disables batch minting).
    pub fn batch_minting(
        mut self,
        max_batch_size: Option<u64>,
        methods: Option<Vec<String>>,
    ) -> Self {
        self.batch_minting = max_batch_size.map(|size| (size, methods));
        self
    }

    /// Override the mint database backend instead of reading environment variables.
    pub fn mint_db(mut self, db: MintDbKind) -> Self {
        self.mint_db = Some(db);
        self
    }

    /// Override the wallet database backend instead of reading environment variables.
    pub fn wallet_db(mut self, db: WalletDbKind) -> Self {
        self.wallet_db = Some(db);
        self
    }

    /// Reuse an existing SQLite mint database (e.g. for mint restart/rebuild tests).
    pub fn existing_localstore(mut self, localstore: Arc<cdk_sqlite::MintSqliteDatabase>) -> Self {
        self.existing_localstore = Some(localstore);
        self
    }

    /// Register a custom [`MintPayment`] processor on the mint.
    pub fn add_payment_processor(
        mut self,
        unit: CurrencyUnit,
        method: PaymentMethod,
        limits: MintMeltLimits,
        processor: DynPaymentProcessor,
    ) -> Self {
        self.custom_payment_processors
            .push((unit, method, limits, processor));
        self
    }

    /// Disable automatic registration of default [`FakeWallet`] backends when
    /// supplying exclusively custom payment processors.
    pub fn without_default_fake_backends(mut self) -> Self {
        self.register_default_fake_backends = false;
        self
    }

    /// Control whether `mint.start()` is called automatically (default: `true`).
    pub fn start_mint(mut self, start: bool) -> Self {
        self.start_mint = start;
        self
    }

    /// Override the mint name in `MintInfo`.
    pub fn name<S>(mut self, name: S) -> Self
    where
        S: Into<String>,
    {
        self.name = name.into();
        self
    }

    /// Override the mint description in `MintInfo`.
    pub fn description<S>(mut self, description: S) -> Self
    where
        S: Into<String>,
    {
        self.description = description.into();
        self
    }

    /// Override the mint URLs advertised in `MintInfo` (only used for [`Transport::Direct`]).
    pub fn urls(mut self, urls: Vec<String>) -> Self {
        self.urls = Some(urls);
        self
    }

    /// Provide an explicit 64-byte mint seed instead of generating a random mnemonic.
    pub fn seed(mut self, seed: [u8; 64]) -> Self {
        self.seed = Some(seed);
        self
    }

    /// Build the [`Mint`] (and start the ephemeral HTTP server if [`Transport::Http`]).
    pub async fn build(self) -> Result<TestHarness> {
        let mut temp_dirs = Vec::new();

        let localstore = match self.existing_localstore {
            Some(store) => store,
            None => {
                let mint_db = match self.mint_db {
                    Some(kind) => kind,
                    None => MintDbKind::from_env()?,
                };
                match mint_db {
                    MintDbKind::Memory => Arc::new(cdk_sqlite::mint::memory::empty().await?),
                    MintDbKind::Sqlite => {
                        let temp_dir = TempDir::new("cdk-test-sqlite-mint")?;
                        let path = temp_dir
                            .path()
                            .join("mint.db")
                            .to_str()
                            .expect("valid utf-8 temp path")
                            .to_owned();
                        let db =
                            Arc::new(cdk_sqlite::MintSqliteDatabase::new(path.as_str()).await?);
                        temp_dirs.push(temp_dir);
                        db
                    }
                }
            }
        };

        // Bind ephemeral port before building the Mint so MintInfo advertises
        // the exact live HTTP URL when using Transport::Http.
        let (listener, mint_url_str) = match self.transport {
            Transport::Direct => {
                let url = self
                    .urls
                    .as_ref()
                    .and_then(|u| u.first())
                    .cloned()
                    .unwrap_or_else(|| "https://aaa".to_string());
                (None, url)
            }
            Transport::Http => {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                let addr = listener.local_addr()?;
                (Some(listener), format!("http://{addr}"))
            }
        };

        let mut mint_builder = MintBuilder::new(localstore.clone());
        let mut router_methods: BTreeSet<String> = BTreeSet::new();

        if self.register_default_fake_backends {
            let custom_map: HashMap<String, String> = self
                .custom_methods
                .iter()
                .map(|m| (m.to_lowercase(), "{}".to_string()))
                .collect();

            for unit in &self.units {
                let mut ln_backend = FakeWallet::new(
                    self.fee_reserve.clone(),
                    HashMap::default(),
                    HashSet::default(),
                    self.payment_delay,
                    unit.clone(),
                );
                if self.fixed_exchange_rates {
                    ln_backend = ln_backend.with_fixed_exchange_rates();
                }
                let ln_backend = Arc::new(ln_backend);

                mint_builder
                    .add_payment_processor(
                        unit.clone(),
                        PaymentMethod::Known(KnownMethod::Bolt11),
                        self.mint_melt_limits,
                        Arc::clone(&ln_backend) as DynPaymentProcessor,
                    )
                    .await?;
                mint_builder = mint_builder
                    .with_supported_websockets(SupportedMethods::default_bolt11(unit.clone()));
                router_methods.insert("bolt11".to_string());

                if self.bolt12 {
                    mint_builder
                        .add_payment_processor(
                            unit.clone(),
                            PaymentMethod::Known(KnownMethod::Bolt12),
                            self.mint_melt_limits,
                            Arc::clone(&ln_backend) as DynPaymentProcessor,
                        )
                        .await?;
                    mint_builder = mint_builder
                        .with_supported_websockets(SupportedMethods::default_bolt12(unit.clone()));
                    router_methods.insert("bolt12".to_string());
                }

                if !custom_map.is_empty() {
                    let mut custom_backend = FakeWallet::new(
                        self.fee_reserve.clone(),
                        HashMap::default(),
                        HashSet::default(),
                        self.payment_delay,
                        unit.clone(),
                    )
                    .with_custom_payment_methods(custom_map.clone());
                    if self.fixed_exchange_rates {
                        custom_backend = custom_backend.with_fixed_exchange_rates();
                    }
                    let custom_backend = Arc::new(custom_backend);

                    for method_name in &self.custom_methods {
                        let method = PaymentMethod::Custom(method_name.clone());
                        mint_builder
                            .add_payment_processor(
                                unit.clone(),
                                method.clone(),
                                self.mint_melt_limits,
                                Arc::clone(&custom_backend) as DynPaymentProcessor,
                            )
                            .await?;
                        mint_builder = mint_builder.with_supported_websockets(
                            SupportedMethods::default_custom(method, unit.clone()),
                        );
                        router_methods.insert(method_name.to_lowercase());
                    }
                }
            }
        }

        for (unit, method, limits, processor) in self.custom_payment_processors {
            let method_str = method.to_string();
            mint_builder
                .add_payment_processor(unit.clone(), method.clone(), limits, processor)
                .await?;
            let nut17 = match method_str.as_str() {
                "bolt11" => SupportedMethods::default_bolt11(unit),
                "bolt12" => SupportedMethods::default_bolt12(unit),
                _ => SupportedMethods::default_custom(method, unit),
            };
            mint_builder = mint_builder.with_supported_websockets(nut17);
            router_methods.insert(method_str);
        }

        if let Some(fee_ppk) = self.input_fee_ppk {
            for unit in &self.units {
                mint_builder.set_unit_fee(unit, fee_ppk)?;
            }
        }

        let (max_inputs, max_outputs) = self.limits;
        let urls = self.urls.unwrap_or_else(|| vec![mint_url_str.clone()]);

        mint_builder = mint_builder
            .with_name(self.name)
            .with_description(self.description)
            .with_urls(urls)
            .with_limits(max_inputs, max_outputs);

        if let Some((max_batch_size, methods)) = self.batch_minting {
            mint_builder = mint_builder.with_batch_minting(Some(max_batch_size), methods);
        }

        let seed = match self.seed {
            Some(seed) => seed,
            None => Mnemonic::generate(12)?.to_seed_normalized(""),
        };

        let mint = mint_builder
            .build_with_seed(localstore.clone(), &seed)
            .await?;

        mint.set_quote_ttl(self.quote_ttl).await?;

        if self.start_mint {
            mint.start().await?;
        }

        let (server_shutdown, server_handle) = match listener {
            Some(listener) => {
                let methods: Vec<String> = router_methods.into_iter().collect();
                let router = cdk_axum::create_mint_router(Arc::clone(&mint), methods).await?;
                let shutdown = CancellationToken::new();
                let shutdown_child = shutdown.clone();
                let handle = tokio::spawn(async move {
                    let serve = axum::serve(listener, router).with_graceful_shutdown(async move {
                        shutdown_child.cancelled().await;
                    });
                    if let Err(err) = serve.await {
                        tracing::error!("TestHarness HTTP server exited with error: {err}");
                    }
                });
                (Some(shutdown), Some(handle))
            }
            None => (None, None),
        };

        let mint_url: MintUrl = mint_url_str.parse()?;

        Ok(TestHarness {
            mint,
            localstore,
            transport: self.transport,
            mint_url,
            server_shutdown,
            server_handle,
            temp_dirs: Mutex::new(temp_dirs),
            wallet_db_override: self.wallet_db,
        })
    }
}

/// Live in-process test environment owning a [`Mint`], optional ephemeral HTTP
/// server, and RAII temp directories.
pub struct TestHarness {
    mint: Arc<Mint>,
    localstore: Arc<cdk_sqlite::MintSqliteDatabase>,
    transport: Transport,
    mint_url: MintUrl,
    server_shutdown: Option<CancellationToken>,
    server_handle: Option<tokio::task::JoinHandle<()>>,
    temp_dirs: Mutex<Vec<TempDir>>,
    wallet_db_override: Option<WalletDbKind>,
}

impl std::fmt::Debug for TestHarness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestHarness")
            .field("transport", &self.transport)
            .field("mint_url", &self.mint_url)
            .finish_non_exhaustive()
    }
}

impl TestHarness {
    /// Start configuring a [`TestHarness`] via [`TestHarnessBuilder`].
    pub fn builder() -> TestHarnessBuilder {
        TestHarnessBuilder::new()
    }

    /// Build and start a default [`Transport::Direct`] harness.
    pub async fn start_direct() -> Result<Self> {
        Self::builder().transport(Transport::Direct).build().await
    }

    /// Build and start a default [`Transport::Http`] harness on `127.0.0.1:0`.
    pub async fn start_http() -> Result<Self> {
        Self::builder().transport(Transport::Http).build().await
    }

    /// Borrow the underlying [`Mint`].
    pub fn mint(&self) -> &Arc<Mint> {
        &self.mint
    }

    /// Borrow the underlying SQLite mint database handle.
    pub fn localstore(&self) -> &Arc<cdk_sqlite::MintSqliteDatabase> {
        &self.localstore
    }

    /// Return the mint's [`MintUrl`].
    pub fn mint_url(&self) -> &MintUrl {
        &self.mint_url
    }

    /// Return the WebSocket endpoint URL (`ws://.../v1/ws`) for an HTTP harness.
    pub fn ws_url(&self) -> String {
        let base = self.mint_url.to_string();
        let ws_base = base
            .replacen("http://", "ws://", 1)
            .replacen("https://", "wss://", 1);
        format!("{}/v1/ws", ws_base.trim_end_matches('/'))
    }

    /// Construct a [`DirectMintConnection`] targeting this harness's [`Mint`].
    pub fn direct_connector(&self) -> DirectMintConnection {
        DirectMintConnection::new(Arc::clone(&self.mint))
    }

    /// Construct an [`HttpClient`] pointed at this harness's live HTTP URL.
    pub fn http_client(&self) -> HttpClient {
        HttpClient::new(self.mint_url.clone(), None)
    }

    /// Detach the ephemeral HTTP server task so it lives until the current
    /// Tokio runtime shuts down, returning an [`HttpClient`] pointed at it.
    ///
    /// Intended for macro-driven suites (such as `mint_connector_test!`) whose
    /// factory signature returns only the connector type.
    pub fn into_detached_http_client(mut self) -> HttpClient {
        self.server_shutdown = None;
        self.server_handle = None;
        self.http_client()
    }

    /// Extract the [`Mint`] for legacy callers that do not retain a
    /// [`TestHarness`] handle, persisting any file-backed SQLite temp dirs so
    /// the database stays valid for the rest of the test.
    pub(crate) fn into_mint_detached(self) -> Arc<Mint> {
        for dir in self.temp_dirs.lock().expect("temp_dirs mutex").drain(..) {
            dir.persist();
        }
        Arc::clone(&self.mint)
    }

    /// Create an isolated wallet database matching the configured [`WalletDbKind`].
    pub async fn create_wallet_store(
        &self,
    ) -> Result<Arc<dyn WalletDatabase<cdk_database::Error> + Send + Sync>> {
        let kind = match self.wallet_db_override {
            Some(kind) => kind,
            None => WalletDbKind::from_env()?,
        };

        let (store, temp_dir) = create_wallet_store_inner(kind).await?;
        if let Some(dir) = temp_dir {
            self.temp_dirs.lock().expect("temp_dirs mutex").push(dir);
        }

        Ok(store)
    }

    /// Create a [`Wallet`] for [`CurrencyUnit::Sat`] with a fresh random seed.
    pub async fn create_wallet(&self) -> Result<Wallet> {
        let seed = Mnemonic::generate(12)?.to_seed_normalized("");
        self.create_wallet_for_unit_with_seed(CurrencyUnit::Sat, seed)
            .await
    }

    /// Create a [`Wallet`] for [`CurrencyUnit::Sat`] with the given seed.
    pub async fn create_wallet_with_seed(&self, seed: [u8; 64]) -> Result<Wallet> {
        self.create_wallet_for_unit_with_seed(CurrencyUnit::Sat, seed)
            .await
    }

    /// Create a [`Wallet`] for the given [`CurrencyUnit`] with a fresh random seed.
    pub async fn create_wallet_for_unit(&self, unit: CurrencyUnit) -> Result<Wallet> {
        let seed = Mnemonic::generate(12)?.to_seed_normalized("");
        self.create_wallet_for_unit_with_seed(unit, seed).await
    }

    /// Create a [`Wallet`] for the given [`CurrencyUnit`] and seed.
    pub async fn create_wallet_for_unit_with_seed(
        &self,
        unit: CurrencyUnit,
        seed: [u8; 64],
    ) -> Result<Wallet> {
        let localstore = self.create_wallet_store().await?;
        let builder = WalletBuilder::new()
            .mint_url(self.mint_url.clone())
            .unit(unit)
            .localstore(localstore)
            .seed(seed);

        let wallet = match self.transport {
            Transport::Direct => builder
                .client(DirectMintConnection::new(Arc::clone(&self.mint)))
                .use_http_subscription()
                .build()?,
            Transport::Http => builder.build()?,
        };

        Ok(wallet)
    }

    /// Create a [`WalletRepository`] with a fresh random seed and isolated store.
    pub async fn create_wallet_repository(&self) -> Result<WalletRepository> {
        let seed = Mnemonic::generate(12)?.to_seed_normalized("");
        self.create_wallet_repository_with_seed(seed).await
    }

    /// Create a [`WalletRepository`] with the given seed and an isolated store.
    pub async fn create_wallet_repository_with_seed(
        &self,
        seed: [u8; 64],
    ) -> Result<WalletRepository> {
        let localstore = self.create_wallet_store().await?;
        let repo = WalletRepositoryBuilder::new()
            .localstore(localstore)
            .seed(seed)
            .build()
            .await?;
        Ok(repo)
    }

    /// Mint `amount` into `wallet` via `BOLT11` and return the minted total.
    pub async fn fund_wallet<A>(
        &self,
        wallet: &Wallet,
        amount: A,
        split_target: Option<SplitTarget>,
    ) -> Result<Amount>
    where
        A: Into<Amount>,
    {
        let desired_amount = amount.into();
        let quote = wallet
            .mint_quote(PaymentMethod::BOLT11, Some(desired_amount), None, None)
            .await?;

        Ok(wallet
            .proof_stream(quote, split_target.unwrap_or_default(), None)
            .next()
            .await
            .expect("proofs")?
            .total_amount()?)
    }

    /// Gracefully shut down the HTTP server (if any) and stop the [`Mint`].
    pub async fn stop(mut self) -> Result<()> {
        if let Some(shutdown) = self.server_shutdown.take() {
            shutdown.cancel();
        }
        if let Some(handle) = self.server_handle.take() {
            let _ = handle.await;
        }
        self.mint.stop().await?;
        Ok(())
    }
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        if let Some(shutdown) = self.server_shutdown.take() {
            shutdown.cancel();
        }
        if let Some(handle) = self.server_handle.take() {
            handle.abort();
        }
    }
}
