#![cfg(test)]
#![allow(missing_docs)]
#![allow(clippy::missing_panics_doc)]

use std::collections::{BTreeMap, HashMap};
use std::future::pending;
use std::io::{self, Write};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bip39::Mnemonic;
use bitcoin::bip32::DerivationPath;
use cdk_common::database::{self, BalanceKeysetFilter, WalletDatabase};
use cdk_common::mint_url::MintUrl;
use cdk_common::nut00::KnownMethod;
use cdk_common::nuts::{
    CurrencyUnit, Id, KeySet, KeySetInfo, Keys, KeysetResponse, MeltMethodSettings, MintInfo,
    MintMethodSettings, MintVersion, MppMethodSettings, Proof, PublicKey, SpendingConditions,
};
use cdk_common::wallet::{
    MeltQuote, MintQuote, P2PKSigningKey, ProofInfo, Transaction, TransactionDirection,
    TransactionId, WalletSaga,
};
use cdk_common::ws_client::{WsError, WsReceiver, WsSender};
use cdk_common::{
    Amount, AuthToken, CheckStateRequest, CheckStateResponse, MeltQuoteCreateResponse,
    MeltQuoteRequest, MeltQuoteResponse, MeltRequest, MintQuoteRequest, MintQuoteResponse,
    MintRequest, MintResponse, RestoreRequest, RestoreResponse, SwapRequest, SwapResponse,
};
use tokio::sync::Notify;
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::fmt::MakeWriter;
use uuid::Uuid;

use crate::nuts::{
    nut17, nut19, BatchCheckMintQuoteRequest, BatchMintRequest, BlindSignature, BlindedMessage,
    MeltQuoteBolt11Response, MeltQuoteState, MintAuthRequest, NUT04Settings, NUT05Settings,
    PaymentMethod, ProofState, SecretKey, State,
};
use crate::secret::Secret;
use crate::wallet::{AuthMintConnector, MintConnector, Wallet};
use crate::Error;

/// In-memory writer for asserting on tracing output.
#[derive(Debug, Clone, Default)]
pub struct TraceWriter {
    buffer: Arc<Mutex<Vec<u8>>>,
}

impl TraceWriter {
    /// Build a subscriber that records span creation and events.
    pub fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync {
        tracing_subscriber::fmt()
            .with_writer(self.clone())
            .with_span_events(FmtSpan::NEW)
            .without_time()
            .finish()
    }

    /// Return all tracing output captured so far.
    pub fn output(&self) -> String {
        String::from_utf8(self.buffer.lock().unwrap().clone()).unwrap()
    }
}

impl Write for TraceWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffer.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for TraceWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Create test database
pub async fn create_test_db() -> Arc<dyn WalletDatabase<cdk_common::database::Error> + Send + Sync>
{
    let db = cdk_sqlite::wallet::memory::empty().await.unwrap();
    Arc::new(db)
}

/// Create a test mint URL
pub fn test_mint_url() -> MintUrl {
    MintUrl::from_str("https://test-mint.example.com").unwrap()
}

/// Create a test keyset ID
pub fn test_keyset_id() -> Id {
    Id::from_str("0094d5a774c40a32").unwrap()
}

/// Create a deterministic test keyset
pub fn test_keyset() -> KeySet {
    let keys = [
        (
            1_u64,
            "0331ad6dbac09400338c17d43fc23d70330547ff7416801c7900735b23fdab189b",
        ),
        (
            2_u64,
            "022d000b4bab1f64ba07c940fdc43ecfe45a94cc574023c3578f17ea635addb437",
        ),
        (
            4_u64,
            "028c127bc4981a995e4159e3df696dcde7c2a0c57f78d3b794080b018af43e2da8",
        ),
        (
            8_u64,
            "023b5e4a60d893d78c8bc7c6d415a13f7538be4898c0567823ed725d5893ae7469",
        ),
        (
            16_u64,
            "02c9b87544bac8bb8169f76671b8d8e107feeece3f6fda71a327311fabbd0a6b08",
        ),
        (
            32_u64,
            "02355039afac742268c9af57b0187957dbf6041f05008a9b2b2f4b3eb863ba81ce",
        ),
        (
            64_u64,
            "0280242434791a53cada80e46009df29c0c7b205d7f460a7917fa7a006e472288b",
        ),
        (
            128_u64,
            "03e231001406fbdbc548ca7edb3d4e5bc7c4dea72280c9caec3a75149f3fea5e49",
        ),
        (
            256_u64,
            "0326ebacc443234661fdc93a1854ab9cb52444a176894f8a54fd6051fa9ff0fbc4",
        ),
        (
            512_u64,
            "02a0eaacbe7b5d08ac5d65bc0f88c4622cfebb9295567e41ccef219454f7b3b880",
        ),
        (
            1024_u64,
            "03a2d67143804905764d8779629ab9d89acb7f1b9b03a14b3721d48892df621edd",
        ),
        (
            2048_u64,
            "031bbc93e01d2c3344ac8d424e5145d5c3b8ec1b309c17faf73beeabeca3c40117",
        ),
        (
            4096_u64,
            "0360e34d975f7fd8b1b89473902cc08752fa611d0f995ad18e7328c0b5e8cdd8f0",
        ),
        (
            8192_u64,
            "02d4b46f83d12b4223754498dc5016bdf761292683229c258f8ce687994879d1b6",
        ),
        (
            16384_u64,
            "03afd259181c3fc0ec5f115decb1cb6e2c5322625fd0c1b24c46bab5cf2f93c3d6",
        ),
        (
            32768_u64,
            "0342baac1eb121da5259a9b8c36a7e68b8454008f9b2f674a666af6f27a9686c98",
        ),
        (
            65536_u64,
            "022a3f9627590870309183cd2399fb6fac32a73302d02c39137c5393e4a5b35b84",
        ),
        (
            131072_u64,
            "033e972225097257f30e1251c84997fabaf0e8e91460e43ad821fe9d4b3d995993",
        ),
        (
            262144_u64,
            "02bcb4a4d34251455d2a76dc2489d34b214cc77c6c1c3c18058b9f1f6ab36016f0",
        ),
        (
            524288_u64,
            "03b301ab3e3104023cde110aa255d9588ad90c0f1e74f952bd0f7639344b99aa4a",
        ),
        (
            1048576_u64,
            "03ad341aebe044eae65ef40aaff4e72c2df21995b00ca494542e437be2acf94e73",
        ),
        (
            2097152_u64,
            "027bd960bc40c3e7767ce76ca3e8391bf982d77c1f1a2cadb7a4c2cc2c03d9dba1",
        ),
        (
            4194304_u64,
            "02bb13a47fc78a80654f19b346bbb21bbe145f127b8db7112b8e5192f6b1cdde21",
        ),
        (
            8388608_u64,
            "037461e11411d64aa7801c4b85d6fb6d2f9ca551f87541ba8723352e01c085d79e",
        ),
        (
            16777216_u64,
            "025a953e3a2314277ff4d19f08d0c21f4db9e03c8c8a6ee0ff65d067205861b909",
        ),
        (
            33554432_u64,
            "02bb9f5004ff60b811d3e4b924b299170a51fa3a02531ea2542c6da3911f35b240",
        ),
        (
            67108864_u64,
            "039de60467c8afda2f24589dd2da3b5e5f979b37e2633e38563161556e9526e583",
        ),
        (
            134217728_u64,
            "03eae2673c65f7f64fb4a2257df98d1ec34677a6f8d12cca46baf5d4dfb900c76d",
        ),
        (
            268435456_u64,
            "03bae4a407997ab35177bd824103941c8b008fae6674493f7ec8072f2e1ab86b33",
        ),
        (
            536870912_u64,
            "032264c60dec079b2e7b2354879973f6b299fc013d4731600581a149108a15ad60",
        ),
        (
            1073741824_u64,
            "02c4b9799e907c1c4e096140587a66ace67d50981a71762a60dc9ef82ac55c74cc",
        ),
        (
            2147483648_u64,
            "03b630c364d6e1f40fa9b3bdb455a4863d50a65cb38b7c0c69735fb683eb77d091",
        ),
    ]
    .into_iter()
    .map(|(amount, public_key)| {
        (
            Amount::from(amount),
            crate::nuts::PublicKey::from_hex(public_key).unwrap(),
        )
    })
    .collect::<BTreeMap<_, _>>();

    KeySet {
        id: test_keyset_id(),
        unit: CurrencyUnit::Sat,
        active: Some(true),
        keys: crate::nuts::Keys::new(keys),
        input_fee_ppk: 101,
        final_expiry: None,
    }
}

/// Create test mint info
pub fn test_mint_info() -> MintInfo {
    MintInfo::new()
        .name("cdk-mintd fake mint")
        .pubkey(
            crate::nuts::PublicKey::from_hex(
                "02836c831cfff541ba17fbca32dd0f6a54d06305893cbcb2af0d7143e66a609147",
            )
            .unwrap(),
        )
        .version(MintVersion::new(
            "cdk-mintd".to_string(),
            "0.15.0-rc.2".to_string(),
        ))
        .description("These are not real sats for testing only")
        .long_description("A longer mint for testing")
        .nuts(
            crate::nuts::Nuts::new()
                .nut04(NUT04Settings::new(
                    vec![
                        MintMethodSettings {
                            method: PaymentMethod::Known(KnownMethod::Bolt11),
                            unit: CurrencyUnit::Sat,
                            method_name: None,
                            min_amount: Some(Amount::from(1_u64)),
                            max_amount: Some(Amount::from(500_000_u64)),
                            options: Some(crate::nuts::nut04::MintMethodOptions::Bolt11 {
                                description: true,
                            }),
                        },
                        MintMethodSettings {
                            method: PaymentMethod::Known(KnownMethod::Bolt12),
                            unit: CurrencyUnit::Sat,
                            method_name: None,
                            min_amount: Some(Amount::from(1_u64)),
                            max_amount: Some(Amount::from(500_000_u64)),
                            options: None,
                        },
                    ],
                    false,
                ))
                .nut05(NUT05Settings {
                    methods: vec![
                        MeltMethodSettings {
                            method: PaymentMethod::Known(KnownMethod::Bolt11),
                            unit: CurrencyUnit::Sat,
                            method_name: None,
                            min_amount: Some(Amount::from(1_u64)),
                            max_amount: Some(Amount::from(500_000_u64)),
                            options: None,
                        },
                        MeltMethodSettings {
                            method: PaymentMethod::Known(KnownMethod::Bolt12),
                            unit: CurrencyUnit::Sat,
                            method_name: None,
                            min_amount: Some(Amount::from(1_u64)),
                            max_amount: Some(Amount::from(500_000_u64)),
                            options: None,
                        },
                    ],
                    disabled: false,
                })
                .nut07(true)
                .nut08(true)
                .nut09(true)
                .nut10(true)
                .nut11(true)
                .nut12(true)
                .nut14(true)
                .nut15(vec![MppMethodSettings {
                    method: PaymentMethod::Known(KnownMethod::Bolt11),
                    unit: CurrencyUnit::Sat,
                }])
                .nut17(vec![
                    nut17::SupportedMethods::new(
                        PaymentMethod::Known(KnownMethod::Bolt11),
                        CurrencyUnit::Sat,
                        vec![
                            nut17::WsCommand::Bolt11MintQuote,
                            nut17::WsCommand::Bolt11MeltQuote,
                            nut17::WsCommand::ProofState,
                        ],
                    ),
                    nut17::SupportedMethods::new(
                        PaymentMethod::Known(KnownMethod::Bolt12),
                        CurrencyUnit::Sat,
                        vec![
                            nut17::WsCommand::Bolt12MintQuote,
                            nut17::WsCommand::Bolt12MeltQuote,
                            nut17::WsCommand::ProofState,
                        ],
                    ),
                ])
                .nut19(
                    Some(60),
                    vec![
                        nut19::CachedEndpoint::new(nut19::Method::Post, nut19::Path::Swap),
                        nut19::CachedEndpoint::new(
                            nut19::Method::Post,
                            nut19::Path::Custom("/v1/mint/bolt11".to_string()),
                        ),
                        nut19::CachedEndpoint::new(
                            nut19::Method::Post,
                            nut19::Path::Custom("/v1/melt/bolt11".to_string()),
                        ),
                        nut19::CachedEndpoint::new(
                            nut19::Method::Post,
                            nut19::Path::Custom("/v1/mint/bolt12".to_string()),
                        ),
                        nut19::CachedEndpoint::new(
                            nut19::Method::Post,
                            nut19::Path::Custom("/v1/melt/bolt12".to_string()),
                        ),
                    ],
                )
                .nut20(true),
        )
        .time(1_773_219_614_u64)
}

/// Create a test proof
pub fn test_proof(keyset_id: Id, amount: u64) -> Proof {
    Proof {
        amount: Amount::from(amount),
        keyset_id,
        secret: Secret::generate(),
        c: SecretKey::generate().public_key(),
        witness: None,
        dleq: None,
        p2pk_e: None,
    }
}

/// Create a test proof info in Unspent state
pub fn test_proof_info(
    keyset_id: Id,
    amount: u64,
    mint_url: MintUrl,
) -> cdk_common::wallet::ProofInfo {
    let proof = test_proof(keyset_id, amount);
    cdk_common::wallet::ProofInfo::new(proof, mint_url, State::Unspent, CurrencyUnit::Sat).unwrap()
}

/// Create an inactive keyset with different keys and a properly computed ID.
pub fn make_inactive_keyset() -> KeySet {
    let mut ks = test_keyset();
    ks.active = Some(false);
    // Shift each key amount to produce different keys → different ID
    let shifted_keys: std::collections::BTreeMap<_, _> = ks
        .keys
        .iter()
        .map(|(amount, pk)| (Amount::from(amount.to_u64() * 2), *pk))
        .collect();
    ks.keys = Keys::new(shifted_keys);
    ks.id = Id::v2_from_data(&ks.keys, &ks.unit, ks.input_fee_ppk, ks.final_expiry);
    ks
}

/// Create an active keyset with a custom `input_fee_ppk` and a properly computed v2 ID.
pub fn test_keyset_with_fee(input_fee_ppk: u64) -> KeySet {
    let mut ks = test_keyset();
    ks.input_fee_ppk = input_fee_ppk;
    ks.id = Id::v2_from_data(&ks.keys, &ks.unit, ks.input_fee_ppk, ks.final_expiry);
    ks
}

/// Create an expired keyset with a properly computed ID.
///
/// The v2 keyset id commits to `final_expiry`, so setting it is enough to make
/// this keyset distinct from [`test_keyset`] and [`make_inactive_keyset`].
pub fn make_expired_keyset() -> KeySet {
    let mut ks = test_keyset();
    ks.final_expiry = Some(cdk_common::util::unix_time() - 1);
    ks.id = Id::v2_from_data(&ks.keys, &ks.unit, ks.input_fee_ppk, ks.final_expiry);
    ks
}

/// Create a test melt quote
pub fn test_melt_quote() -> MeltQuote {
    MeltQuote {
        id: format!("test_melt_quote_{}", uuid::Uuid::new_v4()),
        mint_url: Some(test_mint_url()),
        unit: CurrencyUnit::Sat,
        amount: Amount::from(1000),
        request: "lnbc1000...".to_string(),
        fee_reserve: Amount::from(10),
        state: MeltQuoteState::Unpaid,
        expiry: 9999999999,
        payment_proof: None,
        estimated_blocks: None,
        fee_index: None,
        payment_method: PaymentMethod::Known(KnownMethod::Bolt11),
        used_by_operation: None,
        version: 0,
    }
}

/// Create a test mint quote
pub fn test_mint_quote(mint_url: MintUrl) -> MintQuote {
    MintQuote::new(
        format!("test_mint_quote_{}", uuid::Uuid::new_v4()),
        mint_url,
        PaymentMethod::Known(KnownMethod::Bolt11),
        Some(Amount::from(1000)),
        CurrencyUnit::Sat,
        "lnbc1000...".to_string(),
        9999999999,
        None,
    )
}

/// Create a test wallet
pub async fn create_test_wallet(
    db: Arc<dyn WalletDatabase<cdk_common::database::Error> + Send + Sync>,
) -> Wallet {
    let mint_url = "https://test-mint.example.com";
    let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");

    Wallet::new(mint_url, CurrencyUnit::Sat, db, seed, None).unwrap()
}

/// Create a test wallet with a mock client
pub async fn create_test_wallet_with_mock(
    db: Arc<dyn WalletDatabase<cdk_common::database::Error> + Send + Sync>,
    mock_client: Arc<MockMintConnector>,
) -> Wallet {
    let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");

    create_test_wallet_with_mock_seed(db, mock_client, seed).await
}

/// Create a test wallet with a mock client and a fixed seed, so tests can
/// simulate reopening a wallet on the same database and seed.
pub async fn create_test_wallet_with_mock_seed(
    db: Arc<dyn WalletDatabase<cdk_common::database::Error> + Send + Sync>,
    mock_client: Arc<MockMintConnector>,
    seed: [u8; 64],
) -> Wallet {
    crate::wallet::WalletBuilder::new()
        .mint_url(test_mint_url())
        .unit(CurrencyUnit::Sat)
        .localstore(db)
        .seed(seed)
        .shared_client(mock_client)
        .build()
        .unwrap()
}

/// Create a test wallet with a mock client that uses HTTP polling for
/// subscriptions instead of WebSocket.
///
/// Useful for exercising subscription-driven flows (e.g. `PendingMelt::wait`)
/// deterministically against the mock connector, which has no WebSocket
/// endpoint.
pub async fn create_test_wallet_with_mock_http_subscription(
    db: Arc<dyn WalletDatabase<cdk_common::database::Error> + Send + Sync>,
    mock_client: Arc<MockMintConnector>,
) -> Wallet {
    let seed = Mnemonic::generate(12).unwrap().to_seed_normalized("");

    crate::wallet::WalletBuilder::new()
        .mint_url(test_mint_url())
        .unit(CurrencyUnit::Sat)
        .localstore(db)
        .seed(seed)
        .shared_client(mock_client)
        .use_http_subscription()
        .build()
        .unwrap()
}

/// Mock MintConnector for testing recovery scenarios
#[derive(Debug)]
pub struct MockMintConnector {
    /// Mock mint keyset state
    pub keysets: Mutex<Vec<KeySet>>,
    pub mint_info_requests: AtomicUsize,
    pub keyset_list_requests: AtomicUsize,
    /// Captured get_mint_keyset requests, so a test can count the round trips
    /// a single metadata fetch makes.
    pub get_mint_keyset_requests: Mutex<Vec<Id>>,
    /// Mock mint info state
    pub mint_info: Mutex<MintInfo>,
    /// Response for post_check_state calls
    pub check_state_response: Mutex<Option<Result<CheckStateResponse, Error>>>,
    /// Per-proof states answered by post_check_state when no response is configured.
    ///
    /// Unlike `check_state_response`, this answers for the ys the wallet
    /// actually asked about (unknown ys are Unspent).
    pub proof_states: Mutex<HashMap<crate::nuts::PublicKey, State>>,
    /// Answer for every post_check_state call neither of the above covers.
    ///
    /// For a caller that polls on a timer and cannot stage one response per
    /// call. The one-shot still wins while it holds a response, and so does
    /// `proof_states` while it holds any.
    pub standing_check_state_response: Mutex<Option<CheckStateResponse>>,
    /// Captured post_check_state requests.
    pub check_state_requests: Mutex<Vec<CheckStateRequest>>,
    /// One socket pair for connect_websocket to hand over, for driving the
    /// NUT-17 loop against a scripted peer.
    pub websocket_pair: Mutex<Option<(WsSender, WsReceiver)>>,
    /// What connect_websocket fails with once no pair is left to hand over.
    ///
    /// A function pointer because [`WsError`] is not `Clone`, so every call
    /// rebuilds the same error; a caller that retries sees it again.
    pub websocket_error: Mutex<Option<fn() -> WsError>>,
    /// How many times connect_websocket was called.
    pub websocket_attempts: Mutex<usize>,
    /// Holds connect_websocket until notified, so a test can park the wallet
    /// in its connect phase and act while it waits there.
    pub websocket_connect_gate: Mutex<Option<Arc<Notify>>>,
    /// Response for post_restore calls
    pub restore_response: Mutex<Option<Result<RestoreResponse, Error>>>,
    /// Queue of responses for successive post_restore calls.
    pub restore_responses: Mutex<std::collections::VecDeque<Result<RestoreResponse, Error>>>,
    /// Captured post_restore requests.
    pub restore_requests: Mutex<Vec<RestoreRequest>>,
    /// Optional barrier to pause inside `post_restore` so tests can interleave concurrent writes.
    pub post_restore_pause: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// Response for get_melt_quote_status calls
    pub melt_quote_status_response: Mutex<Option<Result<MeltQuoteBolt11Response<String>, Error>>>,
    /// Queue of responses for successive get_melt_quote_status calls.
    ///
    /// When non-empty, each `get_melt_quote_status` call pops the front entry.
    /// Takes precedence over `melt_quote_status_response`, letting a single
    /// test stage a sequence of status responses (e.g. a subscription event
    /// followed by an authoritative HTTP recheck).
    pub melt_quote_status_responses:
        Mutex<std::collections::VecDeque<Result<MeltQuoteResponse<String>, Error>>>,
    /// Response for post_mint calls
    pub post_mint_response: Mutex<Option<Result<MintResponse, Error>>>,
    /// Queue of responses for successive post_mint_quote calls.
    pub post_mint_quote_responses:
        Mutex<std::collections::VecDeque<Result<MintQuoteResponse<String>, Error>>>,
    /// Captured post_mint_quote requests.
    pub post_mint_quote_requests: Mutex<Vec<MintQuoteRequest>>,
    /// Queue of responses for successive post_mint calls.
    pub post_mint_responses: Mutex<std::collections::VecDeque<Result<MintResponse, Error>>>,
    /// Captured post_mint requests.
    pub post_mint_requests: Mutex<Vec<(PaymentMethod, MintRequest<String>)>>,
    /// Queue of responses for successive post_batch_mint calls.
    pub post_batch_mint_responses: Mutex<std::collections::VecDeque<Result<MintResponse, Error>>>,
    /// Captured post_batch_mint requests.
    pub post_batch_mint_requests: Mutex<Vec<(PaymentMethod, BatchMintRequest<String>)>>,
    /// Queue of responses for successive post_batch_check_mint_quote_status calls.
    pub post_batch_check_mint_quote_status_responses:
        Mutex<std::collections::VecDeque<Result<Vec<MintQuoteResponse<String>>, Error>>>,
    /// Staged `get_mint_quote_status` responses by quote ID.
    pub mint_quote_status_responses: Mutex<HashMap<String, MintQuoteResponse<String>>>,
    /// Secret keys backing the active keyset when mint signing is enabled.
    /// When set, unstaged `post_mint`/`post_batch_mint` calls are answered
    /// with valid blind signatures for the requested outputs.
    pub mint_signing_keys: Mutex<Option<BTreeMap<Amount, SecretKey>>>,
    /// Response for post_swap calls
    pub post_swap_response: Mutex<Option<Result<SwapResponse, Error>>>,
    /// Queue of responses for successive post_swap calls.
    ///
    /// When non-empty, each `post_swap` call pops the front entry.
    /// Takes precedence over `post_swap_response`.
    pub post_swap_responses: Mutex<std::collections::VecDeque<Result<SwapResponse, Error>>>,
    /// Optional barrier to pause `post_swap` once the mint has answered.
    pub post_swap_pause: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// Captured post_swap requests for test verification.
    pub captured_swap_requests: Mutex<Vec<SwapRequest>>,
    /// Response for post_melt calls
    pub post_melt_response: Mutex<Option<Result<MeltQuoteResponse<String>, Error>>>,
    /// Queue of responses for successive post_melt_quote calls.
    pub post_melt_quote_responses:
        Mutex<std::collections::VecDeque<Result<MeltQuoteCreateResponse<String>, Error>>>,
    /// Captured post_melt_quote requests.
    pub post_melt_quote_requests: Mutex<Vec<MeltQuoteRequest>>,
    /// Last post_melt method/request captured by the mock
    pub last_post_melt_request: Mutex<Option<(PaymentMethod, MeltRequest<String>)>>,
    /// Response for LNURL pay request calls
    pub lnurl_pay_request_response:
        Mutex<Option<Result<crate::lightning_address::LnurlPayResponse, Error>>>,
    /// Response for LNURL invoice calls
    pub lnurl_invoice_response:
        Mutex<Option<Result<crate::lightning_address::LnurlPayInvoiceResponse, Error>>>,
    /// Response for DNS TXT resolution calls
    #[cfg(all(feature = "bip353", not(target_arch = "wasm32")))]
    pub dns_txt_response: Mutex<Option<Result<Vec<String>, Error>>>,
    /// What the mock answers when asked whether a receiver URL can be paid.
    ///
    /// Defaults to [`PaymentRequestDeliverability::Unsupported`] to mirror the
    /// `MintConnector` default, so a test paying an HTTP-only payment request
    /// has to opt in.
    pub payment_request_deliverability: Mutex<PaymentRequestDeliverability>,
    /// Fail keyset and key requests as if the mint were unreachable
    pub keysets_unavailable: Mutex<bool>,
    /// Keyset returned by get_mint_keyset regardless of the requested ID
    pub mint_keyset_override: Mutex<Option<KeySet>>,
}

/// What a [`MockMintConnector`] reports for a NUT-18 receiver URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaymentRequestDeliverability {
    /// The connector cannot deliver payment requests at all.
    Unsupported,
    /// Proofs can be handed to the receiver.
    Deliverable,
    /// The transport would reach the receiver without verifying its
    /// certificate.
    UnverifiedTls,
}

impl Default for MockMintConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl MockMintConnector {
    pub fn new() -> Self {
        let keyset = test_keyset();
        let mint_info = test_mint_info();

        Self {
            keysets: Mutex::new(vec![keyset]),
            mint_info_requests: AtomicUsize::new(0),
            keyset_list_requests: AtomicUsize::new(0),
            get_mint_keyset_requests: Mutex::new(Vec::new()),
            mint_info: Mutex::new(mint_info),
            check_state_response: Mutex::new(None),
            proof_states: Mutex::new(HashMap::new()),
            standing_check_state_response: Mutex::new(None),
            check_state_requests: Mutex::new(Vec::new()),
            websocket_pair: Mutex::new(None),
            websocket_error: Mutex::new(None),
            websocket_attempts: Mutex::new(0),
            websocket_connect_gate: Mutex::new(None),
            restore_response: Mutex::new(None),
            restore_responses: Mutex::new(std::collections::VecDeque::new()),
            restore_requests: Mutex::new(Vec::new()),
            post_restore_pause: Mutex::new(None),
            melt_quote_status_response: Mutex::new(None),
            melt_quote_status_responses: Mutex::new(std::collections::VecDeque::new()),
            post_mint_response: Mutex::new(None),
            post_mint_quote_responses: Mutex::new(std::collections::VecDeque::new()),
            post_mint_quote_requests: Mutex::new(Vec::new()),
            post_mint_responses: Mutex::new(std::collections::VecDeque::new()),
            post_mint_requests: Mutex::new(Vec::new()),
            post_batch_mint_responses: Mutex::new(std::collections::VecDeque::new()),
            post_batch_mint_requests: Mutex::new(Vec::new()),
            post_batch_check_mint_quote_status_responses: Mutex::new(
                std::collections::VecDeque::new(),
            ),
            mint_signing_keys: Mutex::new(None),
            mint_quote_status_responses: Mutex::new(HashMap::new()),
            post_swap_response: Mutex::new(None),
            post_swap_responses: Mutex::new(std::collections::VecDeque::new()),
            post_swap_pause: Mutex::new(None),
            captured_swap_requests: Mutex::new(Vec::new()),
            post_melt_response: Mutex::new(None),
            post_melt_quote_responses: Mutex::new(std::collections::VecDeque::new()),
            post_melt_quote_requests: Mutex::new(Vec::new()),
            last_post_melt_request: Mutex::new(None),
            lnurl_pay_request_response: Mutex::new(None),
            lnurl_invoice_response: Mutex::new(None),
            #[cfg(all(feature = "bip353", not(target_arch = "wasm32")))]
            dns_txt_response: Mutex::new(None),
            payment_request_deliverability: Mutex::new(PaymentRequestDeliverability::Unsupported),
            keysets_unavailable: Mutex::new(false),
            mint_keyset_override: Mutex::new(None),
        }
    }

    pub fn set_check_state_response(&self, response: Result<CheckStateResponse, Error>) {
        *self.check_state_response.lock().unwrap() = Some(response);
    }

    /// Set the state the mock mint reports for a proof `y`.
    pub fn set_proof_state(&self, y: crate::nuts::PublicKey, state: State) {
        self.proof_states.lock().unwrap().insert(y, state);
    }

    pub fn set_standing_check_state_response(&self, response: CheckStateResponse) {
        *self.standing_check_state_response.lock().unwrap() = Some(response);
    }

    pub fn check_state_requests(&self) -> Vec<CheckStateRequest> {
        self.check_state_requests.lock().unwrap().clone()
    }

    pub fn set_websocket_error(&self, error: fn() -> WsError) {
        *self.websocket_error.lock().unwrap() = Some(error);
    }

    pub fn set_websocket_pair(&self, pair: (WsSender, WsReceiver)) {
        *self.websocket_pair.lock().unwrap() = Some(pair);
    }

    pub fn websocket_attempts(&self) -> usize {
        *self.websocket_attempts.lock().unwrap()
    }

    /// Park every later connect_websocket call until `gate` is notified.
    pub fn set_websocket_connect_gate(&self, gate: Arc<Notify>) {
        *self.websocket_connect_gate.lock().unwrap() = Some(gate);
    }

    pub fn set_mint_keys_response(&self, response: Result<Vec<KeySet>, Error>) {
        match response {
            Ok(keysets) => {
                *self.keysets.lock().unwrap() = keysets;
            }
            Err(_) => unimplemented!("error responses for key state are not supported"),
        }
    }

    pub fn set_mint_keyset_response(&self, response: Result<KeySet, Error>) {
        match response {
            Ok(keyset) => {
                let mut keysets = self.keysets.lock().unwrap();
                if let Some(existing) = keysets.iter_mut().find(|k| k.id == keyset.id) {
                    *existing = keyset;
                } else {
                    keysets.push(keyset);
                }
            }
            Err(_) => unimplemented!("error responses for key state are not supported"),
        }
    }

    pub fn set_mint_keysets_response(&self, response: Result<KeysetResponse, Error>) {
        match response {
            Ok(resp) => {
                let mut keysets = self.keysets.lock().unwrap();
                for info in resp.keysets {
                    if let Some(ks) = keysets.iter_mut().find(|k| k.id == info.id) {
                        ks.unit = info.unit;
                        ks.active = Some(info.active);
                        ks.input_fee_ppk = info.input_fee_ppk;
                        ks.final_expiry = info.final_expiry;
                    }
                }
            }
            Err(_) => unimplemented!("error responses for key state are not supported"),
        }
    }

    pub fn set_mint_info_response(&self, response: Result<MintInfo, Error>) {
        match response {
            Ok(mint_info) => *self.mint_info.lock().unwrap() = mint_info,
            Err(_) => unimplemented!("error responses for mint info state are not supported"),
        }
    }

    /// Answer every get_mint_keyset call with `keyset`, whatever ID is asked for.
    pub fn set_mint_keyset_override(&self, keyset: Option<KeySet>) {
        *self.mint_keyset_override.lock().unwrap() = keyset;
    }

    /// Make keyset and key requests fail with a network error.
    pub fn set_keysets_unavailable(&self, unavailable: bool) {
        *self.keysets_unavailable.lock().unwrap() = unavailable;
    }

    fn check_keysets_available(&self) -> Result<(), Error> {
        if *self.keysets_unavailable.lock().unwrap() {
            return Err(Error::HttpError(Some(503), "unavailable".to_string()));
        }
        Ok(())
    }

    pub fn set_active_keyset(&self, keyset: KeySet) {
        *self.keysets.lock().unwrap() = vec![keyset];
    }

    /// Return the keyset IDs the mock was asked for, in call order.
    pub fn get_mint_keyset_requests(&self) -> Vec<Id> {
        self.get_mint_keyset_requests.lock().unwrap().clone()
    }

    pub fn reset_default_mint_state(&self) {
        self.set_active_keyset(test_keyset());
        self.set_mint_info_response(Ok(test_mint_info()));
    }

    pub fn _set_restore_response(&self, response: Result<RestoreResponse, Error>) {
        *self.restore_response.lock().unwrap() = Some(response);
    }

    pub fn set_melt_quote_status_response(
        &self,
        response: Result<MeltQuoteBolt11Response<String>, Error>,
    ) {
        *self.melt_quote_status_response.lock().unwrap() = Some(response);
    }

    /// Enqueue a response for the next `get_melt_quote_status` call.
    ///
    /// Queued responses are consumed in FIFO order and take precedence over
    /// any value set via [`set_melt_quote_status_response`](Self::set_melt_quote_status_response).
    pub fn push_melt_quote_status_response(
        &self,
        response: Result<MeltQuoteBolt11Response<String>, Error>,
    ) {
        self.melt_quote_status_responses
            .lock()
            .unwrap()
            .push_back(response.map(MeltQuoteResponse::Bolt11));
    }

    pub fn set_post_mint_response(&self, response: Result<MintResponse, Error>) {
        *self.post_mint_response.lock().unwrap() = Some(response);
    }

    /// Enqueue a response for the next `post_mint_quote` call.
    pub fn push_post_mint_quote_response(
        &self,
        response: Result<MintQuoteResponse<String>, Error>,
    ) {
        self.post_mint_quote_responses
            .lock()
            .unwrap()
            .push_back(response);
    }

    /// Return all captured `post_mint_quote` requests.
    pub fn post_mint_quote_requests(&self) -> Vec<MintQuoteRequest> {
        self.post_mint_quote_requests.lock().unwrap().clone()
    }

    /// Enqueue a response for the next `post_mint` call.
    pub fn push_post_mint_response(&self, response: Result<MintResponse, Error>) {
        self.post_mint_responses.lock().unwrap().push_back(response);
    }

    /// Return all captured `post_mint` requests.
    pub fn post_mint_requests(&self) -> Vec<(PaymentMethod, MintRequest<String>)> {
        self.post_mint_requests.lock().unwrap().clone()
    }

    /// Enqueue a response for the next `post_batch_mint` call.
    pub fn push_post_batch_mint_response(&self, response: Result<MintResponse, Error>) {
        self.post_batch_mint_responses
            .lock()
            .unwrap()
            .push_back(response);
    }

    /// Return all captured `post_batch_mint` requests.
    pub fn post_batch_mint_requests(&self) -> Vec<(PaymentMethod, BatchMintRequest<String>)> {
        self.post_batch_mint_requests.lock().unwrap().clone()
    }

    /// Enqueue a response for the next `post_batch_check_mint_quote_status` call.
    pub fn push_post_batch_check_mint_quote_status_response(
        &self,
        response: Result<Vec<MintQuoteResponse<String>>, Error>,
    ) {
        self.post_batch_check_mint_quote_status_responses
            .lock()
            .unwrap()
            .push_back(response);
    }

    /// Stage the `get_mint_quote_status` response for a quote.
    pub fn set_mint_quote_status_response(
        &self,
        quote_id: &str,
        response: MintQuoteResponse<String>,
    ) {
        self.mint_quote_status_responses
            .lock()
            .unwrap()
            .insert(quote_id.to_string(), response);
    }

    /// Replace the active keyset with one backed by freshly generated secret
    /// keys, so that unstaged `post_mint`/`post_batch_mint` calls are
    /// answered with valid blind signatures for the requested outputs.
    pub fn enable_mint_signing(&self) {
        let mut signing_keys = BTreeMap::new();
        let mut public_keys = BTreeMap::new();
        for power in 0..32u8 {
            let amount = Amount::from(1u64 << power);
            let secret_key =
                SecretKey::from_slice(&[power + 1; 32]).expect("test key is a valid secret");
            public_keys.insert(amount, secret_key.public_key());
            signing_keys.insert(amount, secret_key);
        }
        let keys = Keys::new(public_keys);

        self.set_active_keyset(KeySet {
            id: Id::v1_from_keys(&keys),
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys,
            input_fee_ppk: 0,
            final_expiry: None,
        });
        *self.mint_signing_keys.lock().unwrap() = Some(signing_keys);
    }

    /// Sign the requested outputs when mint signing is enabled.
    fn sign_outputs(
        &self,
        outputs: &[BlindedMessage],
    ) -> Option<Result<Vec<BlindSignature>, Error>> {
        let signing_keys = self.mint_signing_keys.lock().unwrap();
        let signing_keys = signing_keys.as_ref()?;

        Some(
            outputs
                .iter()
                .map(|output| {
                    let secret_key = signing_keys.get(&output.amount).ok_or(Error::AmountKey)?;
                    Ok(BlindSignature {
                        amount: output.amount,
                        keyset_id: output.keyset_id,
                        c: crate::dhke::sign_message(secret_key, &output.blinded_secret)?,
                        dleq: None,
                    })
                })
                .collect(),
        )
    }

    /// Answer the next `post_restore` with signatures for all of `outputs`.
    pub fn restore_with(&self, outputs: &[BlindedMessage]) {
        let signatures = self
            .sign_outputs(outputs)
            .expect("mint signing is enabled")
            .expect("outputs can be signed");
        *self.restore_response.lock().unwrap() = Some(Ok(RestoreResponse {
            outputs: outputs.to_vec(),
            signatures,
        }));
    }

    fn swap_response(&self, request: SwapRequest) -> Result<SwapResponse, Error> {
        let queued = self.post_swap_responses.lock().unwrap().pop_front();
        let response = queued.or_else(|| self.post_swap_response.lock().unwrap().take());
        let response = response.unwrap_or_else(|| {
            self.sign_outputs(request.outputs())
                .expect("MockMintConnector: post_swap called without configured response")
                .map(|signatures| SwapResponse { signatures })
        });
        self.captured_swap_requests.lock().unwrap().push(request);
        response
    }

    pub fn set_post_swap_response(&self, response: Result<SwapResponse, Error>) {
        *self.post_swap_response.lock().unwrap() = Some(response);
    }

    /// Enqueue a response for the next `post_swap` call.
    pub fn push_post_swap_response(&self, response: Result<SwapResponse, Error>) {
        self.post_swap_responses.lock().unwrap().push_back(response);
    }

    /// Get all captured swap requests.
    pub fn captured_swap_requests(&self) -> Vec<SwapRequest> {
        self.captured_swap_requests.lock().unwrap().clone()
    }

    pub fn set_post_melt_response(&self, response: Result<MeltQuoteResponse<String>, Error>) {
        *self.post_melt_response.lock().unwrap() = Some(response);
    }

    /// Enqueue a response for the next `post_melt_quote` call.
    pub fn push_post_melt_quote_response(
        &self,
        response: Result<MeltQuoteCreateResponse<String>, Error>,
    ) {
        self.post_melt_quote_responses
            .lock()
            .unwrap()
            .push_back(response);
    }

    /// Return all captured `post_melt_quote` requests.
    pub fn post_melt_quote_requests(&self) -> Vec<MeltQuoteRequest> {
        self.post_melt_quote_requests.lock().unwrap().clone()
    }

    pub fn last_post_melt_request(&self) -> Option<(PaymentMethod, MeltRequest<String>)> {
        self.last_post_melt_request.lock().unwrap().clone()
    }

    pub fn set_lnurl_pay_request_response(
        &self,
        response: Result<crate::lightning_address::LnurlPayResponse, Error>,
    ) {
        *self.lnurl_pay_request_response.lock().unwrap() = Some(response);
    }

    pub fn set_lnurl_invoice_response(
        &self,
        response: Result<crate::lightning_address::LnurlPayInvoiceResponse, Error>,
    ) {
        *self.lnurl_invoice_response.lock().unwrap() = Some(response);
    }

    #[cfg(all(feature = "bip353", not(target_arch = "wasm32")))]
    pub fn set_dns_txt_response(&self, response: Result<Vec<String>, Error>) {
        *self.dns_txt_response.lock().unwrap() = Some(response);
    }

    pub fn set_payment_request_deliverability(&self, deliverability: PaymentRequestDeliverability) {
        *self.payment_request_deliverability.lock().unwrap() = deliverability;
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl MintConnector for MockMintConnector {
    /// Never dials a socket, so a subscribing wallet under test reaches no
    /// network through the trait's default implementation.
    async fn connect_websocket(
        &self,
        _url: &str,
        _headers: &[(&str, &str)],
    ) -> Result<(WsSender, WsReceiver), WsError> {
        *self.websocket_attempts.lock().unwrap() += 1;

        let gate = self.websocket_connect_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }

        if let Some(pair) = self.websocket_pair.lock().unwrap().take() {
            return Ok(pair);
        }

        Err(match *self.websocket_error.lock().unwrap() {
            Some(error) => error(),
            None => WsError::NotSupported("MockMintConnector serves no websocket".to_string()),
        })
    }

    fn ensure_payment_request_deliverable(&self, url: &str) -> Result<(), Error> {
        match *self.payment_request_deliverability.lock().unwrap() {
            PaymentRequestDeliverability::Unsupported => {
                Err(Error::PaymentRequestDeliveryUnsupported)
            }
            PaymentRequestDeliverability::Deliverable => Ok(()),
            PaymentRequestDeliverability::UnverifiedTls => {
                let host = url::Url::parse(url)
                    .ok()
                    .and_then(|url| url.host_str().map(ToString::to_string))
                    .unwrap_or_else(|| url.to_string());

                Err(Error::UnverifiedTlsEndpoint { host })
            }
        }
    }

    #[cfg(all(feature = "bip353", not(target_arch = "wasm32")))]
    async fn resolve_dns_txt(&self, _domain: &str) -> Result<Vec<String>, Error> {
        self.dns_txt_response
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| Ok(Vec::new()))
    }

    async fn fetch_lnurl_pay_request(
        &self,
        _url: &str,
    ) -> Result<crate::lightning_address::LnurlPayResponse, Error> {
        self.lnurl_pay_request_response
            .lock()
            .unwrap()
            .take()
            .expect("MockMintConnector: fetch_lnurl_pay_request called without configured response")
    }

    async fn fetch_lnurl_invoice(
        &self,
        _url: &str,
    ) -> Result<crate::lightning_address::LnurlPayInvoiceResponse, Error> {
        self.lnurl_invoice_response
            .lock()
            .unwrap()
            .take()
            .expect("MockMintConnector: fetch_lnurl_invoice called without configured response")
    }

    async fn get_mint_keys(&self) -> Result<Vec<crate::nuts::KeySet>, Error> {
        self.check_keysets_available()?;
        Ok(self.keysets.lock().unwrap().clone())
    }

    async fn get_mint_keyset(&self, keyset_id: Id) -> Result<crate::nuts::KeySet, Error> {
        self.get_mint_keyset_requests
            .lock()
            .unwrap()
            .push(keyset_id);
        self.check_keysets_available()?;
        if let Some(keyset) = self.mint_keyset_override.lock().unwrap().clone() {
            return Ok(keyset);
        }
        self.keysets
            .lock()
            .unwrap()
            .iter()
            .find(|ks| ks.id == keyset_id)
            .cloned()
            .ok_or(Error::UnknownKeySet)
    }

    async fn get_mint_keysets(&self) -> Result<KeysetResponse, Error> {
        self.keyset_list_requests.fetch_add(1, Ordering::Relaxed);
        self.check_keysets_available()?;
        let keysets = self.keysets.lock().unwrap();

        Ok(KeysetResponse {
            keysets: keysets
                .iter()
                .map(|ks| KeySetInfo {
                    id: ks.id,
                    unit: ks.unit.clone(),
                    active: ks.active.unwrap_or(true),
                    input_fee_ppk: ks.input_fee_ppk,
                    final_expiry: ks.final_expiry,
                })
                .collect(),
        })
    }

    async fn post_mint_quote(
        &self,
        request: MintQuoteRequest,
    ) -> Result<MintQuoteResponse<String>, Error> {
        self.post_mint_quote_requests.lock().unwrap().push(request);
        self.post_mint_quote_responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("MockMintConnector: post_mint_quote called without configured response")
    }

    async fn get_mint_quote_status(
        &self,
        _method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MintQuoteResponse<String>, Error> {
        self.mint_quote_status_responses
            .lock()
            .unwrap()
            .get(quote_id)
            .cloned()
            .ok_or(Error::UnknownQuote)
    }

    async fn post_mint(
        &self,
        method: &PaymentMethod,
        request: MintRequest<String>,
    ) -> Result<MintResponse, Error> {
        self.post_mint_requests
            .lock()
            .unwrap()
            .push((method.clone(), request.clone()));

        let queued = self.post_mint_responses.lock().unwrap().pop_front();
        match queued {
            Some(response) => response,
            None => {
                if let Some(signatures) = self.sign_outputs(&request.outputs) {
                    return Ok(MintResponse {
                        signatures: signatures?,
                    });
                }
                self.post_mint_response
                    .lock()
                    .unwrap()
                    .take()
                    .expect("MockMintConnector: post_mint called without configured response")
            }
        }
    }

    async fn post_melt_quote(
        &self,
        request: MeltQuoteRequest,
    ) -> Result<MeltQuoteCreateResponse<String>, Error> {
        self.post_melt_quote_requests.lock().unwrap().push(request);
        self.post_melt_quote_responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("MockMintConnector: post_melt_quote called without configured response")
    }

    async fn get_melt_quote_status(
        &self,
        _method: PaymentMethod,
        _quote_id: &str,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        let queued = self.melt_quote_status_responses.lock().unwrap().pop_front();
        let response = match queued {
            Some(response) => return response,
            None => self
                .melt_quote_status_response
                .lock()
                .unwrap()
                .take()
                .expect(
                    "MockMintConnector: get_melt_quote_status called without configured response",
                ),
        }?;
        Ok(MeltQuoteResponse::Bolt11(response))
    }

    async fn post_swap(&self, request: SwapRequest) -> Result<SwapResponse, Error> {
        let response = self.swap_response(request);
        let pause = self.post_swap_pause.lock().unwrap().take();
        if let Some((entered, release)) = pause {
            entered.notify_one();
            release.notified().await;
        }
        response
    }

    async fn get_mint_info(&self) -> Result<crate::nuts::MintInfo, Error> {
        self.mint_info_requests.fetch_add(1, Ordering::Relaxed);
        Ok(self.mint_info.lock().unwrap().clone())
    }

    async fn post_check_state(
        &self,
        request: CheckStateRequest,
    ) -> Result<CheckStateResponse, Error> {
        self.check_state_requests
            .lock()
            .unwrap()
            .push(request.clone());

        if let Some(response) = self.check_state_response.lock().unwrap().take() {
            return response;
        }

        let proof_states = self.proof_states.lock().unwrap().clone();
        if !proof_states.is_empty() {
            return Ok(CheckStateResponse {
                states: request
                    .ys
                    .into_iter()
                    .map(|y| ProofState {
                        y,
                        state: proof_states.get(&y).copied().unwrap_or(State::Unspent),
                        witness: None,
                    })
                    .collect(),
            });
        }

        Ok(self
            .standing_check_state_response
            .lock()
            .unwrap()
            .clone()
            .expect("MockMintConnector: post_check_state called without configured response"))
    }

    async fn post_restore(&self, request: RestoreRequest) -> Result<RestoreResponse, Error> {
        self.restore_requests.lock().unwrap().push(request);
        let pause = self.post_restore_pause.lock().unwrap().take();
        if let Some((entered, release)) = pause {
            entered.notify_one();
            release.notified().await;
        }
        match self.restore_responses.lock().unwrap().pop_front() {
            Some(response) => response,
            None => self
                .restore_response
                .lock()
                .unwrap()
                .take()
                .expect("MockMintConnector: post_restore called without configured response"),
        }
    }

    async fn get_auth_wallet(&self) -> Option<crate::wallet::AuthWallet> {
        None
    }

    async fn set_auth_wallet(&self, _wallet: Option<crate::wallet::AuthWallet>) {}

    async fn post_melt(
        &self,
        method: &PaymentMethod,
        request: MeltRequest<String>,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        *self.last_post_melt_request.lock().unwrap() = Some((method.clone(), request));
        self.post_melt_response
            .lock()
            .unwrap()
            .take()
            .expect("MockMintConnector: post_melt called without configured response")
    }

    async fn post_batch_check_mint_quote_status(
        &self,
        _method: &PaymentMethod,
        _request: BatchCheckMintQuoteRequest<String>,
    ) -> Result<Vec<MintQuoteResponse<String>>, Error> {
        self.post_batch_check_mint_quote_status_responses
            .lock()
            .unwrap()
            .pop_front()
            .expect(
                "MockMintConnector: post_batch_check_mint_quote_status called without configured response",
            )
    }

    async fn post_batch_mint(
        &self,
        method: &PaymentMethod,
        request: BatchMintRequest<String>,
    ) -> Result<MintResponse, Error> {
        self.post_batch_mint_requests
            .lock()
            .unwrap()
            .push((method.clone(), request.clone()));

        let queued = self.post_batch_mint_responses.lock().unwrap().pop_front();
        match queued {
            Some(response) => response,
            None => {
                if let Some(signatures) = self.sign_outputs(&request.outputs) {
                    return Ok(MintResponse {
                        signatures: signatures?,
                    });
                }
                panic!("MockMintConnector: post_batch_mint called without configured response")
            }
        }
    }
}

/// A blind auth keyset whose ID is derived from its own keys.
///
/// A v1 id hashes the pubkeys alone, so the pairing has to change for this
/// keyset to get an id of its own: re-pointing the amounts would collide with
/// [`test_keyset`] and hide an overwrite behind a single map entry.
pub fn test_auth_keyset() -> KeySet {
    let mut ks = test_keyset();
    ks.unit = CurrencyUnit::Auth;
    ks.active = Some(true);
    let mut pubkeys: Vec<_> = ks.keys.iter().map(|(_, pk)| *pk).collect();
    pubkeys.reverse();
    let repaired: BTreeMap<_, _> = ks
        .keys
        .iter()
        .map(|(amount, _)| *amount)
        .zip(pubkeys)
        .collect();
    ks.keys = Keys::new(repaired);
    ks.id = Id::v1_from_keys(&ks.keys);
    ks
}

/// Parks a mock auth keyset fetch so a test can run another fetch to
/// completion while it waits.
#[derive(Debug, Clone, Default)]
pub struct AuthKeysetGate {
    /// Notified once the auth fetch has reached the gate.
    pub entered: Arc<Notify>,
    /// Awaited by the auth fetch until the test lets it finish.
    pub release: Arc<Notify>,
}

/// Mock AuthMintConnector serving a single blind auth keyset.
#[derive(Debug)]
pub struct MockAuthMintConnector {
    pub keyset: KeySet,
    pub gate: Option<AuthKeysetGate>,
}

impl MockAuthMintConnector {
    pub fn new() -> Self {
        Self {
            keyset: test_auth_keyset(),
            gate: None,
        }
    }
}

impl Default for MockAuthMintConnector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl AuthMintConnector for MockAuthMintConnector {
    async fn get_auth_token(&self) -> Result<AuthToken, Error> {
        Ok(AuthToken::ClearAuth("dummy".to_string()))
    }

    async fn set_auth_token(&self, _token: AuthToken) -> Result<(), Error> {
        Ok(())
    }

    async fn get_mint_info(&self) -> Result<MintInfo, Error> {
        Ok(MintInfo::default())
    }

    async fn get_mint_blind_auth_keyset(&self, keyset_id: Id) -> Result<KeySet, Error> {
        if keyset_id == self.keyset.id {
            Ok(self.keyset.clone())
        } else {
            Err(Error::UnknownKeySet)
        }
    }

    async fn get_mint_blind_auth_keysets(&self) -> Result<KeysetResponse, Error> {
        if let Some(gate) = &self.gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }

        Ok(KeysetResponse {
            keysets: vec![KeySetInfo {
                id: self.keyset.id,
                unit: CurrencyUnit::Auth,
                active: true,
                input_fee_ppk: self.keyset.input_fee_ppk,
                final_expiry: self.keyset.final_expiry,
            }],
        })
    }

    async fn post_mint_blind_auth(&self, request: MintAuthRequest) -> Result<MintResponse, Error> {
        Ok(MintResponse {
            signatures: request
                .outputs
                .into_iter()
                .map(|output| BlindSignature {
                    amount: output.amount,
                    keyset_id: output.keyset_id,
                    c: output.blinded_secret,
                    dleq: None,
                })
                .collect(),
        })
    }
}

/// Which call a [`GatedWalletDatabase`] parks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatedCall {
    /// The first `add_mint_keysets`.
    KeysetWrite,
    /// The first `get_mint_keysets`.
    KeysetRead,
    /// The first `get_incomplete_sagas`, after it has read the sagas.
    SagaSnapshot,
    /// The first `get_saga`.
    SagaRead,
    /// The first `update_saga`.
    SagaUpdate,
    /// The first `reserve_proofs`.
    ProofReservation,
    /// The first `add_proofs_if_absent`.
    ProofInsert,
    /// The first `get_proofs_by_ys`.
    ProofLookup,
    /// No call is parked, but every `get_proofs_by_ys` fails.
    FailingProofLookup,
    /// The first `transition_proofs_state`.
    ProofTransition,
    /// The second `transition_proofs_state`.
    SecondProofTransition,
    /// No call is parked, but every `transition_proofs_state` fails.
    FailingProofTransition,
    /// The first `delete_saga`.
    SagaDelete,
    /// No call is parked, but every `add_saga` after the first fails.
    FailingLaterSagaInsert,
    /// The first `get_transaction`, or `list_transactions` for both directions.
    TransactionRead,
    /// The first `add_transaction` or `add_transaction_if_absent`.
    TransactionWrite,
    /// The second `update_saga`.
    SecondSagaUpdate,
}

/// Wallet database that parks one call, so a test can act inside its window: a
/// write that never returns cancels its caller between two writes of the same
/// persist, and a call that waits for the test puts another caller inside it.
#[derive(Debug)]
pub struct GatedWalletDatabase {
    inner: Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
    gated: Option<GatedCall>,
    suspended: Arc<Notify>,
    /// `None` parks the gated call for good, which only a test that drops its
    /// caller can use.
    release: Option<Arc<Notify>>,
    gate_used: AtomicBool,
    saga_updates: AtomicUsize,
    proof_transitions: AtomicUsize,
    rejecting: AtomicBool,
    ops: Mutex<Vec<String>>,
    fail_add_keys_once: Mutex<Option<Id>>,
}

impl GatedWalletDatabase {
    fn base(inner: Arc<dyn WalletDatabase<database::Error> + Send + Sync>) -> Self {
        Self {
            inner,
            gated: None,
            suspended: Arc::new(Notify::new()),
            release: None,
            gate_used: AtomicBool::new(false),
            saga_updates: AtomicUsize::new(0),
            proof_transitions: AtomicUsize::new(0),
            rejecting: AtomicBool::new(false),
            ops: Mutex::new(Vec::new()),
            fail_add_keys_once: Mutex::new(None),
        }
    }

    /// Pairs the database with the notify that fires once its first keyset
    /// write has been reached and parked for good.
    pub fn new(
        inner: Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
    ) -> (Arc<Self>, Arc<Notify>) {
        let mut gated = Self::base(inner);
        let suspended = gated.suspended.clone();
        gated.gated = Some(GatedCall::KeysetWrite);

        (Arc::new(gated), suspended)
    }

    /// Gates `call` and returns the notify that fires once it has been reached
    /// together with the one that lets it finish.
    pub fn releasable(
        inner: Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        call: GatedCall,
    ) -> (Arc<Self>, Arc<Notify>, Arc<Notify>) {
        let mut gated = Self::base(inner);
        let suspended = gated.suspended.clone();
        let release = Arc::new(Notify::new());
        gated.gated = Some(call);
        gated.release = Some(release.clone());

        (Arc::new(gated), suspended, release)
    }

    /// Fails every keyset write until [`Self::set_rejecting`] turns it off,
    /// which fails a persist without needing a foreign key to do it.
    pub fn rejecting(inner: Arc<dyn WalletDatabase<database::Error> + Send + Sync>) -> Arc<Self> {
        let mut gated = Self::base(inner);
        gated.rejecting = AtomicBool::new(true);
        Arc::new(gated)
    }

    /// Fails the first `add_keys` write for `keyset_id` and records metadata write order.
    pub fn failing_key_write_once(
        inner: Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        keyset_id: Id,
    ) -> Arc<Self> {
        let mut gated = Self::base(inner);
        gated.fail_add_keys_once = Mutex::new(Some(keyset_id));
        Arc::new(gated)
    }

    pub fn ops(&self) -> Vec<String> {
        self.ops.lock().unwrap().clone()
    }

    pub fn set_rejecting(&self, rejecting: bool) {
        self.rejecting.store(rejecting, Ordering::SeqCst);
    }

    async fn pass_gate(&self, call: GatedCall) {
        if self.gated != Some(call) || self.gate_used.swap(true, Ordering::SeqCst) {
            return;
        }

        self.suspended.notify_one();

        match &self.release {
            Some(release) => release.notified().await,
            None => pending::<()>().await,
        }
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl WalletDatabase<database::Error> for GatedWalletDatabase {
    async fn add_mint_keysets(
        &self,
        mint_url: MintUrl,
        keysets: Vec<KeySetInfo>,
    ) -> Result<(), database::Error> {
        self.ops
            .lock()
            .unwrap()
            .push("add_mint_keysets".to_string());
        self.pass_gate(GatedCall::KeysetWrite).await;

        if self.rejecting.load(Ordering::SeqCst) {
            return Err(database::Error::Duplicate);
        }

        self.inner.add_mint_keysets(mint_url, keysets).await
    }

    async fn close(&self) -> Result<(), database::Error> {
        self.inner.close().await
    }

    async fn get_mint(&self, mint_url: MintUrl) -> Result<Option<MintInfo>, database::Error> {
        self.inner.get_mint(mint_url).await
    }

    async fn get_mints(&self) -> Result<HashMap<MintUrl, Option<MintInfo>>, database::Error> {
        self.inner.get_mints().await
    }

    async fn get_mint_keysets(
        &self,
        mint_url: MintUrl,
    ) -> Result<Option<Vec<KeySetInfo>>, database::Error> {
        self.pass_gate(GatedCall::KeysetRead).await;

        self.inner.get_mint_keysets(mint_url).await
    }

    async fn get_keyset_by_id(
        &self,
        keyset_id: &Id,
    ) -> Result<Option<KeySetInfo>, database::Error> {
        self.inner.get_keyset_by_id(keyset_id).await
    }

    async fn get_mint_quote(&self, quote_id: &str) -> Result<Option<MintQuote>, database::Error> {
        self.inner.get_mint_quote(quote_id).await
    }

    async fn get_mint_quotes(&self) -> Result<Vec<MintQuote>, database::Error> {
        self.inner.get_mint_quotes().await
    }

    async fn get_unissued_mint_quotes(&self) -> Result<Vec<MintQuote>, database::Error> {
        self.inner.get_unissued_mint_quotes().await
    }

    async fn get_melt_quote(&self, quote_id: &str) -> Result<Option<MeltQuote>, database::Error> {
        self.inner.get_melt_quote(quote_id).await
    }

    async fn get_melt_quotes(&self) -> Result<Vec<MeltQuote>, database::Error> {
        self.inner.get_melt_quotes().await
    }

    async fn get_keys(&self, id: &Id) -> Result<Option<Keys>, database::Error> {
        self.inner.get_keys(id).await
    }

    async fn get_proofs(
        &self,
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        state: Option<Vec<State>>,
        spending_conditions: Option<Vec<SpendingConditions>>,
    ) -> Result<Vec<ProofInfo>, database::Error> {
        self.inner
            .get_proofs(mint_url, unit, state, spending_conditions)
            .await
    }

    async fn get_proofs_by_ys(
        &self,
        ys: Vec<PublicKey>,
    ) -> Result<Vec<ProofInfo>, database::Error> {
        if self.gated == Some(GatedCall::FailingProofLookup) {
            return Err(database::Error::Internal("injected failure".to_string()));
        }
        self.pass_gate(GatedCall::ProofLookup).await;
        self.inner.get_proofs_by_ys(ys).await
    }

    async fn get_balance(
        &self,
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        state: Option<Vec<State>>,
        keyset_filter: Option<BalanceKeysetFilter>,
    ) -> Result<u64, database::Error> {
        self.inner
            .get_balance(mint_url, unit, state, keyset_filter)
            .await
    }

    async fn get_transaction(
        &self,
        transaction_id: TransactionId,
    ) -> Result<Option<Transaction>, database::Error> {
        self.pass_gate(GatedCall::TransactionRead).await;
        self.inner.get_transaction(transaction_id).await
    }

    async fn list_transactions(
        &self,
        mint_url: Option<MintUrl>,
        direction: Option<TransactionDirection>,
        unit: Option<CurrencyUnit>,
    ) -> Result<Vec<Transaction>, database::Error> {
        if direction.is_none() {
            self.pass_gate(GatedCall::TransactionRead).await;
        }
        self.inner
            .list_transactions(mint_url, direction, unit)
            .await
    }

    async fn update_proofs(
        &self,
        added: Vec<ProofInfo>,
        removed_ys: Vec<PublicKey>,
    ) -> Result<(), database::Error> {
        self.inner.update_proofs(added, removed_ys).await
    }

    async fn add_proofs_if_absent(&self, proofs: Vec<ProofInfo>) -> Result<bool, database::Error> {
        self.pass_gate(GatedCall::ProofInsert).await;
        self.inner.add_proofs_if_absent(proofs).await
    }

    async fn update_proofs_state(
        &self,
        ys: Vec<PublicKey>,
        state: State,
    ) -> Result<(), database::Error> {
        self.inner.update_proofs_state(ys, state).await
    }

    async fn transition_proofs_state(
        &self,
        ys: Vec<PublicKey>,
        operation_id: Option<&Uuid>,
        from: State,
        to: State,
    ) -> Result<usize, database::Error> {
        if self.gated == Some(GatedCall::FailingProofTransition) {
            return Err(database::Error::Internal("injected failure".to_string()));
        }
        self.pass_gate(GatedCall::ProofTransition).await;
        if self.proof_transitions.fetch_add(1, Ordering::SeqCst) == 1 {
            self.pass_gate(GatedCall::SecondProofTransition).await;
        }
        self.inner
            .transition_proofs_state(ys, operation_id, from, to)
            .await
    }

    async fn add_transaction(&self, transaction: Transaction) -> Result<(), database::Error> {
        self.pass_gate(GatedCall::TransactionWrite).await;
        self.inner.add_transaction(transaction).await
    }

    async fn add_transaction_if_absent(
        &self,
        transaction: Transaction,
    ) -> Result<bool, database::Error> {
        self.pass_gate(GatedCall::TransactionWrite).await;
        self.inner.add_transaction_if_absent(transaction).await
    }

    async fn update_mint_url(
        &self,
        old_mint_url: MintUrl,
        new_mint_url: MintUrl,
    ) -> Result<(), database::Error> {
        self.inner.update_mint_url(old_mint_url, new_mint_url).await
    }

    async fn increment_keyset_counter(
        &self,
        keyset_id: &Id,
        count: u32,
    ) -> Result<u32, database::Error> {
        self.inner.increment_keyset_counter(keyset_id, count).await
    }

    async fn advance_keyset_counter(
        &self,
        keyset_id: &Id,
        minimum_counter: u32,
    ) -> Result<u32, database::Error> {
        self.inner
            .advance_keyset_counter(keyset_id, minimum_counter)
            .await
    }

    async fn increment_derivation_counter(
        &self,
        namespace: &str,
        count: u32,
    ) -> Result<u32, database::Error> {
        self.inner
            .increment_derivation_counter(namespace, count)
            .await
    }

    async fn reserve_derivation_index(
        &self,
        namespace: &str,
        minimum_index: u32,
    ) -> Result<u32, database::Error> {
        self.inner
            .reserve_derivation_index(namespace, minimum_index)
            .await
    }

    async fn add_mint(
        &self,
        mint_url: MintUrl,
        mint_info: Option<MintInfo>,
    ) -> Result<(), database::Error> {
        self.ops.lock().unwrap().push("add_mint".to_string());
        self.inner.add_mint(mint_url, mint_info).await
    }

    async fn remove_mint(&self, mint_url: MintUrl) -> Result<(), database::Error> {
        self.inner.remove_mint(mint_url).await
    }

    async fn add_mint_quote(&self, quote: MintQuote) -> Result<(), database::Error> {
        self.inner.add_mint_quote(quote).await
    }

    async fn remove_mint_quote(&self, quote_id: &str) -> Result<(), database::Error> {
        self.inner.remove_mint_quote(quote_id).await
    }

    async fn add_melt_quote(&self, quote: MeltQuote) -> Result<(), database::Error> {
        self.inner.add_melt_quote(quote).await
    }

    async fn remove_melt_quote(&self, quote_id: &str) -> Result<(), database::Error> {
        self.inner.remove_melt_quote(quote_id).await
    }

    async fn add_keys(&self, keyset: KeySet) -> Result<(), database::Error> {
        self.ops
            .lock()
            .unwrap()
            .push(format!("add_keys:{}", keyset.id));
        let should_fail = {
            let mut fail = self.fail_add_keys_once.lock().unwrap();
            if *fail == Some(keyset.id) {
                *fail = None;
                true
            } else {
                false
            }
        };
        if should_fail {
            return Err(database::Error::Database(
                "injected add_keys failure".into(),
            ));
        }
        self.inner.add_keys(keyset).await
    }

    async fn remove_keys(&self, id: &Id) -> Result<(), database::Error> {
        self.inner.remove_keys(id).await
    }

    async fn remove_transaction(
        &self,
        transaction_id: TransactionId,
    ) -> Result<(), database::Error> {
        self.inner.remove_transaction(transaction_id).await
    }

    async fn add_saga(&self, saga: WalletSaga) -> Result<(), database::Error> {
        if self.gated == Some(GatedCall::FailingLaterSagaInsert)
            && self.gate_used.swap(true, Ordering::SeqCst)
        {
            return Err(database::Error::Internal("injected failure".to_string()));
        }
        self.inner.add_saga(saga).await
    }

    async fn get_saga(&self, id: &Uuid) -> Result<Option<WalletSaga>, database::Error> {
        self.pass_gate(GatedCall::SagaRead).await;
        self.inner.get_saga(id).await
    }

    async fn update_saga(&self, saga: WalletSaga) -> Result<bool, database::Error> {
        self.pass_gate(GatedCall::SagaUpdate).await;
        if self.saga_updates.fetch_add(1, Ordering::SeqCst) == 1 {
            self.pass_gate(GatedCall::SecondSagaUpdate).await;
        }
        self.inner.update_saga(saga).await
    }

    async fn delete_saga(&self, id: &Uuid) -> Result<(), database::Error> {
        self.pass_gate(GatedCall::SagaDelete).await;
        self.inner.delete_saga(id).await
    }

    async fn get_incomplete_sagas(&self) -> Result<Vec<WalletSaga>, database::Error> {
        let sagas = self.inner.get_incomplete_sagas().await;
        self.pass_gate(GatedCall::SagaSnapshot).await;
        sagas
    }

    async fn reserve_proofs(
        &self,
        ys: Vec<PublicKey>,
        operation_id: &Uuid,
    ) -> Result<(), database::Error> {
        self.pass_gate(GatedCall::ProofReservation).await;
        self.inner.reserve_proofs(ys, operation_id).await
    }

    async fn release_proofs(&self, operation_id: &Uuid) -> Result<(), database::Error> {
        self.inner.release_proofs(operation_id).await
    }

    async fn get_reserved_proofs(
        &self,
        operation_id: &Uuid,
    ) -> Result<Vec<ProofInfo>, database::Error> {
        self.inner.get_reserved_proofs(operation_id).await
    }

    async fn reserve_melt_quote(
        &self,
        quote_id: &str,
        operation_id: &Uuid,
    ) -> Result<(), database::Error> {
        self.inner.reserve_melt_quote(quote_id, operation_id).await
    }

    async fn release_melt_quote(&self, operation_id: &Uuid) -> Result<(), database::Error> {
        self.inner.release_melt_quote(operation_id).await
    }

    async fn reserve_mint_quote(
        &self,
        quote_id: &str,
        operation_id: &Uuid,
    ) -> Result<(), database::Error> {
        self.inner.reserve_mint_quote(quote_id, operation_id).await
    }

    async fn release_mint_quote(&self, operation_id: &Uuid) -> Result<(), database::Error> {
        self.inner.release_mint_quote(operation_id).await
    }

    async fn kv_read(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> Result<Option<Vec<u8>>, database::Error> {
        self.inner
            .kv_read(primary_namespace, secondary_namespace, key)
            .await
    }

    async fn kv_list(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
    ) -> Result<Vec<String>, database::Error> {
        self.inner
            .kv_list(primary_namespace, secondary_namespace)
            .await
    }

    async fn kv_write(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        value: &[u8],
    ) -> Result<(), database::Error> {
        self.inner
            .kv_write(primary_namespace, secondary_namespace, key, value)
            .await
    }

    async fn kv_remove(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> Result<(), database::Error> {
        self.inner
            .kv_remove(primary_namespace, secondary_namespace, key)
            .await
    }

    async fn add_p2pk_key(
        &self,
        pubkey: &PublicKey,
        derivation_path: DerivationPath,
        derivation_index: u32,
    ) -> Result<(), database::Error> {
        self.inner
            .add_p2pk_key(pubkey, derivation_path, derivation_index)
            .await
    }

    async fn get_p2pk_key(
        &self,
        pubkey: &PublicKey,
    ) -> Result<Option<P2PKSigningKey>, database::Error> {
        self.inner.get_p2pk_key(pubkey).await
    }

    async fn list_p2pk_keys(&self) -> Result<Vec<P2PKSigningKey>, database::Error> {
        self.inner.list_p2pk_keys().await
    }

    async fn latest_p2pk(&self) -> Result<Option<P2PKSigningKey>, database::Error> {
        self.inner.latest_p2pk().await
    }
}
