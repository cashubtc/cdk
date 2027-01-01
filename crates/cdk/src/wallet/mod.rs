#![doc = include_str!("./README.md")]

use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::str::FromStr;
use std::sync::Arc;

use bitcoin::bip32::{ChildNumber, DerivationPath, Xpriv};
use bitcoin::Network;
use cdk_common::amount::FeeAndAmounts;
use cdk_common::database::{self, WalletDatabase};
use cdk_common::subscription::WalletParams;
use cdk_common::wallet::{KeysetLoadPolicy, ProofInfo};
use cdk_common::{PublicKey, SecretKey, SECP256K1};
use getrandom::fill;
pub use mint_connector::http_client::{
    AuthHttpClient as BaseAuthHttpClient, HttpClient as BaseHttpClient,
};
use subscription::{ActiveSubscription, SubscriptionManager};
use tokio::sync::RwLock as TokioRwLock;
use tracing::instrument;
use zeroize::Zeroize;

use crate::amount::SplitTarget;
use crate::dhke::construct_proofs;
use crate::error::Error;
use crate::mint_url::MintUrl;
use crate::nuts::nut00::token::Token;
use crate::nuts::nut17::Kind;
use crate::nuts::{
    nut10, CurrencyUnit, Id, Keys, MintInfo, MintQuoteState, PreMintSecrets, Proofs,
    RestoreRequest, SpendingConditions, State,
};
use crate::wallet::blind_signature::{
    validate_mint_response_signatures, SignatureAmountValidation,
};
use crate::wallet::mint_metadata_cache::MintMetadataCache;
use crate::wallet::p2pk::{P2PK_ACCOUNT, P2PK_PURPOSE};
use crate::wallet::util::escape_log_value;
use crate::{Amount, OidcClient};

mod auth;
pub mod bip321;
mod blind_signature;
#[cfg(feature = "nostr")]
mod nostr_backup;
#[cfg(all(feature = "tor", not(target_arch = "wasm32")))]
pub use mint_connector::{
    RateLimitedTorAuthHttpClient, RateLimitedTorHttpClient, TorAuthHttpClient, TorHttpClient,
};
mod balance;
mod builder;
mod issue;
mod keysets;
mod melt;
mod mint_connector;
mod mint_metadata_cache;
#[cfg(feature = "npubcash")]
mod npubcash;
#[cfg(feature = "nwc")]
pub mod nwc;
mod p2pk;
pub mod payment_request;
mod proofs;
mod receive;
mod reclaim;
mod recovery;
pub(crate) mod saga;
mod send;
#[cfg(not(target_arch = "wasm32"))]
mod streams;
pub mod subscription;
mod swap;
pub mod test_utils;
mod transactions;
pub mod util;
pub mod wallet_repository;

pub use auth::{AuthMintConnector, AuthWallet};
#[cfg(all(feature = "bip353", not(target_arch = "wasm32")))]
pub use bip321::resolve_bip353_payment_instruction;
pub use bip321::{
    parse_payment_instruction, Bip321QueryParam, Bip321UriBuilder, ParsedPaymentInstruction,
    PaymentRequestBip321Ext,
};
pub use builder::WalletBuilder;
pub use cdk_common::wallet as types;
pub use cdk_common::wallet::{
    MeltPrepareOptions, NUT13Options, P2PKLockedProofSendMode, ReceiveOptions, RestoreStart,
    SendMemo, SendOptions,
};
pub use melt::{MeltConfirmOptions, MeltOutcome, PendingMelt, PreparedMelt};
pub use mint_connector::transport::Transport as HttpTransport;
pub use mint_connector::{
    AuthHttpClient, HttpClient, LnurlPayInvoiceResponse, LnurlPayResponse, MintConnector,
    RateLimitConfig, RateLimiterManager, TokenBucket,
};
pub use mint_metadata_cache::MintMetadata;
#[cfg(feature = "nostr")]
pub use nostr_backup::{BackupOptions, BackupResult, RestoreOptions, RestoreResult};
#[cfg(feature = "npubcash")]
pub use npubcash::derive_npubcash_secret_key_from_seed;
#[cfg(feature = "nwc")]
pub use nwc::{derive_nwc_secret_key_from_seed, WalletNwcHandler};
#[cfg(feature = "nostr")]
pub use payment_request::NostrWaitInfo;
pub use payment_request::{CreateRequestParams, PayRequestOptions, PreparedPaymentRequest};
pub use recovery::RecoveryReport;
pub use send::PreparedSend;
#[cfg(all(feature = "npubcash", not(target_arch = "wasm32")))]
pub use streams::npubcash::NpubCashProofStream;
pub use types::{CrossMintTransferQuote, MeltQuote, MintQuote, SendKind};
pub use wallet_repository::{TokenData, WalletConfig, WalletRepository, WalletRepositoryBuilder};

use crate::nuts::nut00::ProofsMethods;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum DerivationCounterNamespace {
    P2pk,
    Nut20Quote,
}

impl DerivationCounterNamespace {
    const fn as_str(self) -> &'static str {
        match self {
            Self::P2pk => "p2pk",
            Self::Nut20Quote => "nut20_quote",
        }
    }
}

/// CDK Wallet
///
/// The CDK [`Wallet`] is a high level cashu wallet.
///
/// A [`Wallet`] is for a single mint and single unit.
///
/// # Initialization
///
/// After creating a wallet, call [`Wallet::recover_incomplete_sagas`] to recover
/// from interrupted operations (swap, send, receive, melt). This is required to
/// prevent proofs from being stuck in reserved states after a crash.
///
/// For pending mint quotes, call [`Wallet::mint_unissued_quotes`] which checks
/// quote states with the mint and mints available tokens. This makes network calls.
#[derive(Debug)]
pub struct Wallet {
    /// Mint Url
    pub mint_url: MintUrl,
    /// Unit
    pub unit: CurrencyUnit,
    /// Storage backend
    pub localstore: Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
    /// Mint metadata cache for this mint (lock-free cached access to keys, keysets, and mint info)
    pub metadata_cache: Arc<MintMetadataCache>,
    /// The targeted amount of proofs to have at each size
    pub target_proof_count: usize,
    // Keep automatic proof selection and reservation together for this wallet.
    // The database still atomically rejects competing reservations from other wallets.
    proof_selection_lock: tokio::sync::Mutex<()>,
    auth_wallet: Arc<TokioRwLock<Option<AuthWallet>>>,
    auth_connector: Option<Arc<dyn AuthMintConnector + Send + Sync>>,
    #[cfg(feature = "npubcash")]
    npubcash_client: Arc<TokioRwLock<Option<Arc<cdk_nostr::npubcash::NpubCashClient>>>>,
    seed: [u8; 64],
    client: Arc<dyn MintConnector + Send + Sync>,
    subscription: SubscriptionManager,
    /// Handle to the client-side rate limiter, when the wallet paces any of the
    /// clients it builds.
    ///
    /// `None` when rate limiting was disabled, or when a custom client replaced
    /// the transport and no rate-limited auth client remains. Cloning the manager
    /// shares its per-host budgets, so this reconfigures the same limiter the
    /// transport paces through.
    rate_limiter: Option<RateLimiterManager>,
}

const ALPHANUMERIC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Wallet Subscription filter
#[derive(Debug, Clone)]
pub enum WalletSubscription {
    /// Proof subscription
    ProofState(Vec<String>),
    /// Mint quote subscription
    Bolt11MintQuoteState(Vec<String>),
    /// Melt quote subscription
    Bolt11MeltQuoteState(Vec<String>),
    /// Melt bolt12 quote subscription
    Bolt12MeltQuoteState(Vec<String>),
    /// Mint bolt12 quote subscription
    Bolt12MintQuoteState(Vec<String>),
    /// Melt quote onchain subscription
    MeltQuoteOnchainState(Vec<String>),
    /// Mint quote onchain subscription
    MintQuoteOnchainState(Vec<String>),
    /// Custom mint quote subscription
    MintQuoteCustom(String, Vec<String>),
    /// Custom melt quote subscription
    MeltQuoteCustom(String, Vec<String>),
}

impl From<WalletSubscription> for WalletParams {
    fn from(val: WalletSubscription) -> Self {
        let mut buffer = vec![0u8; 10];

        fill(&mut buffer).expect("Failed to generate random bytes");

        let id = Arc::new(
            buffer
                .iter()
                .map(|&byte| {
                    let index = byte as usize % ALPHANUMERIC.len(); // 62 alphanumeric characters (A-Z, a-z, 0-9)
                    ALPHANUMERIC[index] as char
                })
                .collect::<String>(),
        );

        match val {
            WalletSubscription::ProofState(filters) => WalletParams {
                filters,
                kind: Kind::ProofState,
                id,
            },
            WalletSubscription::Bolt11MintQuoteState(filters) => WalletParams {
                filters,
                kind: Kind::Bolt11MintQuote,
                id,
            },
            WalletSubscription::Bolt11MeltQuoteState(filters) => WalletParams {
                filters,
                kind: Kind::Bolt11MeltQuote,
                id,
            },
            WalletSubscription::Bolt12MintQuoteState(filters) => WalletParams {
                filters,
                kind: Kind::Bolt12MintQuote,
                id,
            },
            WalletSubscription::Bolt12MeltQuoteState(filters) => WalletParams {
                filters,
                kind: Kind::Bolt12MeltQuote,
                id,
            },
            WalletSubscription::MeltQuoteOnchainState(filters) => WalletParams {
                filters,
                kind: Kind::OnchainMeltQuote,
                id,
            },
            WalletSubscription::MintQuoteOnchainState(filters) => WalletParams {
                filters,
                kind: Kind::OnchainMintQuote,
                id,
            },
            WalletSubscription::MintQuoteCustom(method, filters) => WalletParams {
                filters,
                kind: Kind::Custom(format!("{}_mint_quote", method)),
                id,
            },
            WalletSubscription::MeltQuoteCustom(method, filters) => WalletParams {
                filters,
                kind: Kind::Custom(format!("{}_melt_quote", method)),
                id,
            },
        }
    }
}

pub use cdk_common::wallet::Restored;

impl Wallet {
    /// Create new [`Wallet`] using the builder pattern
    /// # Synopsis
    /// ```rust
    /// use std::sync::Arc;
    ///
    /// use bitcoin::bip32::Xpriv;
    /// use cdk::nuts::CurrencyUnit;
    /// use cdk::wallet::{Wallet, WalletBuilder};
    /// use cdk_sqlite::wallet::memory;
    /// use rand::random;
    ///
    /// async fn test() -> anyhow::Result<()> {
    ///     let seed = random::<[u8; 64]>();
    ///     let mint_url = "https://testnut.cashudevkit.org";
    ///     let unit = CurrencyUnit::Sat;
    ///
    ///     let localstore = memory::empty().await?;
    ///     let wallet = WalletBuilder::new()
    ///         .mint_url(mint_url.parse().unwrap())
    ///         .unit(unit)
    ///         .localstore(Arc::new(localstore))
    ///         .seed(seed)
    ///         .build();
    ///     Ok(())
    /// }
    /// ```
    pub fn new(
        mint_url: &str,
        unit: CurrencyUnit,
        localstore: Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        seed: [u8; 64],
        target_proof_count: Option<usize>,
    ) -> Result<Self, Error> {
        let mint_url = MintUrl::from_str(mint_url)?;

        WalletBuilder::new()
            .mint_url(mint_url)
            .unit(unit)
            .localstore(localstore)
            .seed(seed)
            .target_proof_count(target_proof_count.unwrap_or(3))
            .build()
    }

    /// Replace the client-side rate-limit configuration at runtime.
    ///
    /// Applies to every host the wallet's limiter paces, not only the mint: the
    /// buckets already in use and any created later. That includes third-party
    /// hosts the wallet's transport reaches, such as an LNURL service or an OIDC
    /// provider.
    ///
    /// It is a no-op when the wallet paces nothing, either because rate limiting
    /// was disabled ([`WalletBuilder::without_rate_limiting`]) or because a
    /// custom client ([`WalletBuilder::client`]/[`WalletBuilder::shared_client`])
    /// replaced the main transport and no rate-limited auth client remains. With
    /// a custom main client plus a CAT it reconfigures only the blind-auth
    /// client's pacing.
    ///
    /// When the wallet was built through a [`WalletRepository`], the limiter is
    /// shared with every other wallet in that repository, so this reconfigures
    /// pacing repository-wide.
    ///
    /// [`Wallet::is_rate_limited`] reports whether the call took effect, since
    /// the no-op cases are otherwise silent.
    pub fn set_rate_limiting_config(&self, config: RateLimitConfig) {
        if let Some(limiter) = &self.rate_limiter {
            limiter.set_config(config);
        }
    }

    /// Disable client-side rate limiting at runtime.
    ///
    /// Has the same reach as [`Wallet::set_rate_limiting_config`]: every host the
    /// wallet's limiter paces, repository-wide for a repository-built wallet, and
    /// a no-op when the wallet paces nothing.
    pub fn disable_rate_limiting(&self) {
        if let Some(limiter) = &self.rate_limiter {
            limiter.set_enabled(false);
        }
    }

    /// Whether this wallet's requests are being paced right now.
    ///
    /// False both when pacing was turned off and when the wallet paces nothing
    /// at all, which is the case [`Wallet::set_rate_limiting_config`] silently
    /// ignores.
    pub fn is_rate_limited(&self) -> bool {
        self.rate_limiter
            .as_ref()
            .is_some_and(RateLimiterManager::is_enabled)
    }

    /// Wait until the rate-limit budget this wallet has drawn down has been
    /// handed to storage.
    ///
    /// Persistence is otherwise best effort: the request path never waits for
    /// the store, and dropping a wallet leaves the final write to a detached
    /// background task. A caller that does not await this barrier can rebuild
    /// the wallet, or tear down the runtime, before that write lands, and the
    /// rebuilt wallet then starts with a full burst. Await it before dropping a
    /// wallet whose budget must carry over.
    ///
    /// The wait is bounded, so a slow or hung store cannot hang shutdown; on
    /// timeout the budget is simply not persisted.
    ///
    /// Has the same reach as [`Wallet::set_rate_limiting_config`]: every host
    /// the wallet's limiter paces, repository-wide for a wallet built through a
    /// [`WalletRepository`], and a no-op when the wallet paces nothing.
    pub async fn flush_rate_limits(&self) {
        if let Some(limiter) = &self.rate_limiter {
            limiter.flush().await;
        }
    }

    /// Subscribe to events
    pub async fn subscribe<T: Into<WalletParams>>(
        &self,
        query: T,
    ) -> Result<ActiveSubscription, Error> {
        self.subscription
            .subscribe(self.mint_url.clone(), query.into())
            .map_err(|e| Error::SubscriptionError(e.to_string()))
    }

    /// Create an OIDC client using this wallet's mint connector transport.
    pub fn oidc_client(&self, openid_discovery: String, client_id: Option<String>) -> OidcClient {
        self.client.oidc_client(openid_discovery, client_id)
    }

    /// Subscribe to mint quote state changes for the given quote IDs and payment method
    #[instrument(skip(self, method))]
    pub async fn subscribe_mint_quote_state(
        &self,
        quote_ids: Vec<String>,
        method: cdk_common::PaymentMethod,
    ) -> Result<ActiveSubscription, Error> {
        use cdk_common::nut00::KnownMethod;

        let sub = match method {
            cdk_common::PaymentMethod::Known(KnownMethod::Bolt11) => {
                WalletSubscription::Bolt11MintQuoteState(quote_ids)
            }
            cdk_common::PaymentMethod::Known(KnownMethod::Bolt12) => {
                WalletSubscription::Bolt12MintQuoteState(quote_ids)
            }
            cdk_common::PaymentMethod::Known(KnownMethod::Onchain) => {
                WalletSubscription::MintQuoteOnchainState(quote_ids)
            }
            cdk_common::PaymentMethod::Custom(method) => {
                WalletSubscription::MintQuoteCustom(method, quote_ids)
            }
        };
        self.subscribe(sub).await
    }

    /// Fee required to redeem proof set
    #[instrument(skip_all)]
    pub async fn get_proofs_fee(
        &self,
        proofs: &Proofs,
    ) -> Result<crate::fees::ProofsFeeBreakdown, Error> {
        let proofs_per_keyset = proofs.count_by_keyset();
        self.get_proofs_fee_by_count(proofs_per_keyset).await
    }

    /// Fee required to redeem proof set by count
    pub async fn get_proofs_fee_by_count(
        &self,
        proofs_per_keyset: HashMap<Id, u64>,
    ) -> Result<crate::fees::ProofsFeeBreakdown, Error> {
        let metadata = self
            .metadata_cache
            .load(&self.localstore, &self.client)
            .await?;
        metadata.proofs_fee(&proofs_per_keyset)
    }

    /// Get fee for count of proofs in a keyset
    #[instrument(skip_all)]
    pub async fn get_keyset_count_fee(&self, keyset_id: &Id, count: u64) -> Result<Amount, Error> {
        self.get_keyset_count_fee_with_policy(keyset_id, count, Default::default())
            .await
    }

    /// Calculate fee for a given number of proofs using a specific
    /// [`KeysetLoadPolicy`].
    pub async fn get_keyset_count_fee_with_policy(
        &self,
        keyset_id: &Id,
        count: u64,
        policy: KeysetLoadPolicy,
    ) -> Result<Amount, Error> {
        let input_fee_ppk = self.keyset_fee_rate(*keyset_id, policy).await?;

        let fee = input_fee_ppk
            .checked_mul(count)
            .and_then(|product| product.checked_add(999))
            .map(|sum| sum / 1000)
            .ok_or(Error::AmountOverflow)?;

        Ok(Amount::from(fee))
    }

    /// Calculate fee for a given number of proofs with the specified keyset
    #[instrument(skip(self))]
    pub async fn calculate_fee(&self, proof_count: u64, keyset_id: Id) -> Result<Amount, Error> {
        self.get_keyset_count_fee(&keyset_id, proof_count).await
    }

    /// Update Mint information and related entries in the event a mint changes
    /// its URL
    #[instrument(skip(self))]
    pub async fn update_mint_url(&mut self, new_mint_url: MintUrl) -> Result<(), Error> {
        self.localstore
            .update_mint_url(self.mint_url.clone(), new_mint_url.clone())
            .await?;

        self.mint_url = new_mint_url;

        Ok(())
    }

    /// Query mint for current mint information
    #[instrument(skip(self))]
    pub async fn fetch_mint_info(&self) -> Result<Option<MintInfo>, Error> {
        let Some(mint_info) = self
            .metadata_cache
            .load_from_mint(&self.localstore, &self.client)
            .await?
            .mint_info
            .clone()
        else {
            return Ok(None);
        };

        // If mint provides time make sure it is accurate
        if let Some(mint_unix_time) = mint_info.time {
            let current_unix_time = crate::util::unix_time();
            if current_unix_time.abs_diff(mint_unix_time) > 30 {
                tracing::warn!(
                    "Mint time does match wallet time. Mint: {}, Wallet: {}",
                    mint_unix_time,
                    current_unix_time
                );
                return Err(Error::MintTimeExceedsTolerance);
            }
        }

        // Create or update auth wallet
        {
            let protected_endpoints = mint_info.protected_endpoints();
            let oidc_client = mint_info
                .openid_discovery()
                .map(|url| self.oidc_client(url, None));
            let auth_enabled = !protected_endpoints.is_empty()
                || oidc_client.is_some()
                || mint_info.bat_max_mint().is_some();

            let mut auth_wallet = self.auth_wallet.write().await;
            if auth_enabled {
                match &*auth_wallet {
                    Some(auth_wallet) => {
                        {
                            let mut current_protected_endpoints =
                                auth_wallet.protected_endpoints.write().await;
                            *current_protected_endpoints = protected_endpoints;
                        }
                        auth_wallet.set_oidc_client(oidc_client).await;
                    }
                    None => {
                        tracing::info!("Mint has auth enabled; creating auth wallet");

                        let new_auth_wallet = match self.auth_connector.as_ref() {
                            Some(auth_connector) => AuthWallet::with_auth_client(
                                self.mint_url.clone(),
                                self.localstore.clone(),
                                self.metadata_cache.clone(),
                                protected_endpoints,
                                oidc_client,
                                auth_connector.clone(),
                            ),
                            None => AuthWallet::with_auth_client(
                                self.mint_url.clone(),
                                self.localstore.clone(),
                                self.metadata_cache.clone(),
                                protected_endpoints,
                                oidc_client,
                                self.client.auth_connector(self.mint_url.clone(), None),
                            ),
                        };
                        *auth_wallet = Some(new_auth_wallet.clone());

                        self.client
                            .set_auth_wallet(Some(new_auth_wallet.clone()))
                            .await;

                        if let Err(e) = new_auth_wallet.refresh_keysets().await {
                            tracing::error!("Could not fetch auth keysets: {}", e);
                        }
                    }
                }
            } else if auth_wallet.take().is_some() {
                tracing::info!("Mint does not advertise auth; removing auth wallet");
                self.client.set_auth_wallet(None).await;
            }
        }

        tracing::trace!("Mint info updated for {}", self.mint_url);

        Ok(Some(mint_info))
    }

    /// Load mint info from cache
    ///
    /// This is a helper function that loads the mint info from the metadata cache
    /// using the configured TTL. Unlike `fetch_mint_info()`, this does not make
    /// a network call if the cache is fresh.
    ///
    /// A snapshot counts as loaded on its keysets alone, so one assembled out
    /// of a database holding keysets but no mint info is refreshed here rather
    /// than failing every caller until the TTL expires, which with the TTL off
    /// would be never.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CouldNotGetMintInfo`] when neither the snapshot nor the
    /// refresh carries any, rather than a default one claiming the mint
    /// supports nothing.
    #[instrument(skip(self))]
    pub async fn load_mint_info(&self) -> Result<MintInfo, Error> {
        if let Some(mint_info) = self
            .metadata_cache
            .load(&self.localstore, &self.client)
            .await?
            .mint_info
            .clone()
        {
            return Ok(mint_info);
        }

        self.metadata_cache
            .load_from_mint(&self.localstore, &self.client)
            .await?
            .mint_info
            .clone()
            .ok_or(Error::CouldNotGetMintInfo)
    }

    /// Get amounts needed to refill proof state
    #[instrument(skip(self))]
    pub(crate) async fn amounts_needed_for_state_target(
        &self,
        fee_and_amounts: &FeeAndAmounts,
    ) -> Result<Vec<Amount>, Error> {
        let unspent_proofs = self
            .get_proofs_with(Some(vec![State::Unspent]), None)
            .await?;

        let amounts_count: HashMap<u64, u64> =
            unspent_proofs
                .iter()
                .fold(HashMap::new(), |mut acc, proof| {
                    let amount = proof.amount;
                    let counter = acc.entry(u64::from(amount)).or_insert(0);
                    *counter += 1;
                    acc
                });

        let needed_amounts =
            fee_and_amounts
                .amounts()
                .iter()
                .fold(Vec::new(), |mut acc, amount| {
                    let count_needed = (self.target_proof_count as u64)
                        .saturating_sub(*amounts_count.get(amount).unwrap_or(&0));

                    for _i in 0..count_needed {
                        acc.push(Amount::from(*amount));
                    }

                    acc
                });
        Ok(needed_amounts)
    }

    /// Determine [`SplitTarget`] for amount based on state
    #[instrument(skip(self))]
    async fn determine_split_target_values(
        &self,
        change_amount: Amount,
        fee_and_amounts: &FeeAndAmounts,
    ) -> Result<SplitTarget, Error> {
        let mut amounts_needed_refill = self
            .amounts_needed_for_state_target(fee_and_amounts)
            .await?;

        amounts_needed_refill.sort();

        let mut values = Vec::new();
        let mut values_sum = Amount::ZERO;

        for amount in amounts_needed_refill {
            let next_sum = values_sum
                .checked_add(amount)
                .ok_or(Error::AmountOverflow)?;
            if next_sum <= change_amount {
                values.push(amount);
                values_sum = next_sum;
            }
        }

        Ok(SplitTarget::Values(values))
    }

    /// Restore proofs from the mint using the NUT-13 spec defaults (batch
    /// size 100, gap 3).
    ///
    /// This is a thin wrapper over
    /// [`Wallet::restore_with_opts`](Self::restore_with_opts). Call that
    /// directly if you need to override the starting position, batch size or gap limit.
    pub async fn restore(&self) -> Result<Restored, Error> {
        self.restore_with_opts(NUT13Options::default()).await
    }

    /// Restore proofs from the mint using the given [`NUT13Options`].
    ///
    /// Scans each keyset in batches of `opts.batch_size` blinded messages
    /// and stops after `opts.max_gap` consecutive empty batches. Lowering
    /// `batch_size` trades scan latency for a gentler request pattern.
    /// If cached keysets lack public keys and refreshing them fails, returns
    /// the refresh error before scanning any keyset.
    ///
    /// [`RestoreStart`] selects a full scan from zero (the default), explicit
    /// inclusive indices per keyset, or a lookback from stored counters.
    /// `RestoreStart::KeysetIndices` rejects keyset IDs that do not belong to
    /// this wallet; missing wallet keysets start at zero, and an index of
    /// `u32::MAX` skips scanning an exhausted keyset. In both resume modes,
    /// batches starting before the stored counter do not count toward the gap
    /// limit, preserving the forward scan coverage.
    ///
    /// After each recovered batch, the stored next derivation index atomically
    /// advances to at least one past the recovered signatures without
    /// decreasing or over-incrementing an existing counter. Empty batches do
    /// not advance it. These counters track secret allocation, not completed
    /// recovery work: lookback can skip earlier proofs and does not reliably
    /// resume an interrupted scan.
    ///
    /// On success, [`Restored::next_keyset_indices`] reports the next index to
    /// scan for each keyset in this wallet (one past the highest recovered
    /// signature in this call, or this call's starting index if it found none). If
    /// an error stops the scan after at least one batch has completed,
    /// [`Error::RestoreInterrupted`] returns the partial totals and
    /// `next_keyset_indices` (with the interrupted keyset positioned at the
    /// failed batch's start) so callers can resume via
    /// [`RestoreStart::KeysetIndices`] (completed keysets still re-probe their
    /// `max_gap` empty tail from their next index). If the first batch fails,
    /// retry with the original options.
    ///
    /// Proofs the wallet already stores are left as they are, so restoring
    /// into a wallet in use does not release proofs held by a pending send or
    /// another operation. The exception is a pending proof no operation owns,
    /// which becomes unspent again once the mint reports it unspent. The
    /// returned `spent`, `unspent` and `pending` amounts are scan totals: they
    /// count every proof found with the state the mint reports, including
    /// proofs the wallet already stores. See [`Restored`] for the newly added
    /// amounts, which count only proofs this call stored.
    #[instrument(skip(self))]
    pub async fn restore_with_opts(&self, opts: NUT13Options) -> Result<Restored, Error> {
        opts.validate()?;
        let batch_size = opts.batch_size;
        let max_gap = opts.max_gap;

        // Check that mint is in store of mints
        if self
            .localstore
            .get_mint(self.mint_url.clone())
            .await?
            .is_none()
        {
            self.fetch_mint_info().await?;
        }

        let keysets = self
            .load_keysets(KeysetLoadPolicy::CacheThenNetwork, true)
            .await?;

        if let RestoreStart::KeysetIndices(indices) = &opts.start {
            let known_keysets: HashSet<Id> = keysets.iter().map(|keyset| keyset.id).collect();
            if let Some(unknown) = indices
                .keys()
                .copied()
                .filter(|id| !known_keysets.contains(id))
                .min()
            {
                tracing::warn!(
                    mint_url = %escape_log_value(&self.mint_url),
                    unit = %self.unit,
                    keyset_id = %unknown,
                    "Restore KeysetIndices contains keyset ID not belonging to this wallet"
                );
                return Err(Error::KeysetUnknown(unknown));
            }
        }

        let mut restored_result = Restored::default();
        let mut keyset_plans = Vec::with_capacity(keysets.len());
        for keyset in keysets {
            let (initial_start, gap_start_counter) = match &opts.start {
                RestoreStart::FromZero => (0, 0),
                RestoreStart::KeysetIndices(indices) => {
                    let start = indices.get(&keyset.id).copied().unwrap_or_default();
                    let stored = self
                        .localstore
                        .increment_keyset_counter(&keyset.id, 0)
                        .await?;
                    (start, start.max(stored))
                }
                RestoreStart::Lookback(lookback) => {
                    let keyset_counter = self
                        .localstore
                        .increment_keyset_counter(&keyset.id, 0)
                        .await?;
                    (keyset_counter.saturating_sub(*lookback), keyset_counter)
                }
            };
            restored_result
                .next_keyset_indices
                .insert(keyset.id, initial_start);
            keyset_plans.push((keyset, initial_start, gap_start_counter));
        }

        let mut made_progress = false;

        for (keyset, initial_start, gap_start_counter) in keyset_plans {
            let keyset_scan: Result<(), Error> = async {
                let keys = keyset.keys;
                let mut empty_batch: u32 = 0;
                let mut start_counter = initial_start;
                let mut last_recovered_next: Option<u32> = None;

                while empty_batch < max_gap {
                    let batch_end = start_counter.saturating_add(batch_size);
                    if batch_end == start_counter {
                        break;
                    }
                    let premint_secrets = PreMintSecrets::restore_batch(
                        keyset.id,
                        &self.seed,
                        start_counter,
                        batch_end,
                    )?;

                    tracing::debug!(
                        "Attempting to restore counter {}-{} for mint {} keyset {}",
                        start_counter,
                        batch_end,
                        self.mint_url,
                        keyset.id
                    );

                    let restore_request = RestoreRequest {
                        outputs: premint_secrets.blinded_messages(),
                    };

                    let response = self.client.post_restore(restore_request).await?;

                    if response.outputs.len() != response.signatures.len() {
                        tracing::warn!(
                            mint_url = %escape_log_value(&self.mint_url),
                            operation = "restore",
                            outputs = response.outputs.len(),
                            signatures = response.signatures.len(),
                            "Restore response outputs and signatures have different lengths"
                        );
                        return Err(Error::InvalidMintResponse(
                            "restore outputs and signatures must have equal lengths".to_string(),
                        ));
                    }

                    if response.signatures.is_empty() {
                        // Preserve the forward gap budget while scanning lookback,
                        // including a batch that straddles the saved counter.
                        if start_counter >= gap_start_counter {
                            empty_batch += 1;
                        }
                        start_counter = batch_end;
                        restored_result
                            .next_keyset_indices
                            .insert(keyset.id, start_counter);
                        made_progress = true;
                        continue;
                    }

                    // Build a map from blinded_secret to signature for O(1) lookup
                    // This ensures we match signatures to secrets correctly regardless of response order
                    let signature_map: HashMap<_, _> = response
                        .outputs
                        .iter()
                        .zip(response.signatures.iter())
                        .map(|(output, sig)| (output.blinded_secret, sig.clone()))
                        .collect();

                    // Enumerate secrets to track their original index (which corresponds to counter value)
                    // and match signatures by blinded_secret to ensure correct pairing
                    let matched_secrets: Vec<_> = premint_secrets
                        .secrets
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, p)| {
                            signature_map
                                .get(&p.blinded_message.blinded_secret)
                                .map(|sig| (idx, p, sig.clone()))
                        })
                        .collect();

                    // the response outputs and premint secrets should be the same after filtering
                    // blinded messages the mint did not have signatures for
                    if response.outputs.len() != matched_secrets.len() {
                        tracing::warn!(
                            mint_url = %escape_log_value(&self.mint_url),
                            operation = "restore",
                            outputs = response.outputs.len(),
                            matched_secrets = matched_secrets.len(),
                            "Restore response outputs do not match requested secrets"
                        );
                        return Err(Error::InvalidMintResponse(format!(
                            "restore response outputs ({}) does not match premint secrets ({})",
                            response.outputs.len(),
                            matched_secrets.len()
                        )));
                    }

                    let signatures = matched_secrets
                        .iter()
                        .map(|(_, _, sig)| sig.clone())
                        .collect::<Vec<_>>();
                    validate_mint_response_signatures(
                        self,
                        &signatures,
                        matched_secrets.iter().map(|(_, p, _)| &p.blinded_message),
                        SignatureAmountValidation::AllowZeroAmountPlaceholder,
                    )
                    .await
                    .inspect_err(|err| {
                        tracing::warn!(
                            mint_url = %escape_log_value(&self.mint_url),
                            operation = "restore",
                            error = %escape_log_value(err),
                            "Mint response signature validation failed"
                        );
                    })?;

                    // Extract signatures, rs, and secrets in matching order
                    // Each tuple (idx, premint, signature) ensures correct pairing
                    let proofs = construct_proofs(
                        signatures,
                        matched_secrets
                            .iter()
                            .map(|(_, p, _)| p.r.clone())
                            .collect(),
                        matched_secrets
                            .iter()
                            .map(|(_, p, _)| p.secret.clone())
                            .collect(),
                        &keys,
                    )?;

                    tracing::debug!("Restored {} proofs", proofs.len());

                    let states = self.check_proofs_spent(proofs.clone()).await?;

                    // The state of a proof the wallet already stores belongs to the
                    // operation using it. The mint reporting it unspent does not
                    // mean that operation is over, so only add proofs we don't have.
                    // A pending proof no operation owns has nothing to wait for (an
                    // earlier restore stores proofs the mint reports pending that
                    // way), so it becomes unspent again once the mint says so.
                    // Spent ones were already removed by `check_proofs_spent`.
                    // The returned totals still count every scanned proof.
                    let stored_proofs = self
                        .localstore
                        .get_proofs_by_ys(states.iter().map(|state| state.y).collect())
                        .await?;
                    let known_ys: HashSet<_> = stored_proofs
                        .iter()
                        .map(|proof_info| proof_info.y)
                        .collect();
                    let unowned_pending_ys: HashSet<_> = stored_proofs
                        .iter()
                        .filter(|proof_info| {
                            proof_info.state == State::Pending
                                && proof_info.used_by_operation.is_none()
                        })
                        .map(|proof_info| proof_info.y)
                        .collect();
                    let released_ys: Vec<_> = states
                        .iter()
                        .filter(|state| {
                            state.state == State::Unspent && unowned_pending_ys.contains(&state.y)
                        })
                        .map(|state| state.y)
                        .collect();

                    let (unspent_proofs, (batch_spent, batch_unspent, batch_pending)) = proofs
                        .into_iter()
                        .zip(states)
                        .enumerate()
                        .filter_map(|(index, (p, state))| {
                            ProofInfo::new(
                                p,
                                self.mint_url.clone(),
                                state.state,
                                keyset.unit.clone(),
                            )
                            .ok()
                            .map(|proof_info| {
                                proof_info.with_derivation_index(
                                    start_counter + matched_secrets[index].0 as u32,
                                )
                            })
                        })
                        .try_fold(
                            (
                                Vec::new(),
                                (
                                    restored_result.spent,
                                    restored_result.unspent,
                                    restored_result.pending,
                                ),
                            ),
                            |(mut proofs, (mut spent, mut unspent, mut pending)), proof_info| {
                                match proof_info.state {
                                    State::Spent => {
                                        spent = spent
                                            .checked_add(proof_info.proof.amount)
                                            .ok_or(Error::AmountOverflow)?;
                                    }
                                    State::Unspent => {
                                        unspent = unspent
                                            .checked_add(proof_info.proof.amount)
                                            .ok_or(Error::AmountOverflow)?;
                                        if !known_ys.contains(&proof_info.y) {
                                            proofs.push(proof_info);
                                        }
                                    }
                                    State::Pending => {
                                        pending = pending
                                            .checked_add(proof_info.proof.amount)
                                            .ok_or(Error::AmountOverflow)?;
                                        if !known_ys.contains(&proof_info.y) {
                                            proofs.push(proof_info);
                                        }
                                    }
                                    _ => {
                                        unreachable!("These states are unknown to the mint and cannot be returned")
                                    }
                                }
                                Ok::<(Vec<ProofInfo>, (Amount, Amount, Amount)), Error>((
                                    proofs,
                                    (spent, unspent, pending),
                                ))
                            },
                        )?;

                // `unspent_proofs` only holds proofs that were not already stored
                // (filtered against `known_ys` above), so all of them are newly added.
                for proof_info in &unspent_proofs {
                    match proof_info.state {
                        State::Unspent => {
                            restored_result.newly_added_unspent = restored_result
                                .newly_added_unspent
                                .checked_add(proof_info.proof.amount)
                                .ok_or(Error::AmountOverflow)?;
                        }
                        State::Pending => {
                            restored_result.newly_added_pending = restored_result
                                .newly_added_pending
                                .checked_add(proof_info.proof.amount)
                                .ok_or(Error::AmountOverflow)?;
                        }
                        _ => {}
                    }
                }

                self.localstore
                    .update_proofs(unspent_proofs, vec![])
                    .await?;

                if !released_ys.is_empty() {
                    self.localstore
                        .update_proofs(unspent_proofs, vec![])
                        .await?;

                    if !released_ys.is_empty() {
                        self.localstore
                            .update_proofs_state(released_ys, State::Unspent)
                            .await?;
                    }

                    // Save progress only after the proofs are persisted. Atomically
                    // advance the counter to at least one past the last recovered
                    // signature without decreasing or over-incrementing it.
                    if let Some(&(max_idx, _, _)) = matched_secrets.last() {
                        let next_counter = start_counter
                            .saturating_add(max_idx as u32)
                            .saturating_add(1);
                        let stored_counter = self
                            .localstore
                            .advance_keyset_counter(&keyset.id, next_counter)
                            .await?;
                        last_recovered_next = Some(next_counter);
                        tracing::debug!(
                            "Advanced keyset {} counter to {} after restore batch",
                            keyset.id,
                            stored_counter
                        );
                    }

                    restored_result.spent = batch_spent;
                    restored_result.unspent = batch_unspent;
                    restored_result.pending = batch_pending;
                    empty_batch = 0;
                    start_counter = batch_end;
                    restored_result
                        .next_keyset_indices
                        .insert(keyset.id, start_counter);
                    made_progress = true;
                }

                restored_result
                    .next_keyset_indices
                    .insert(keyset.id, last_recovered_next.unwrap_or(initial_start));
                Ok(())
            }
            .await;

            if let Err(err) = keyset_scan {
                return match made_progress {
                    true => Err(Error::RestoreInterrupted {
                        partial: Box::new(restored_result),
                        source: Box::new(err),
                    }),
                    false => Err(err),
                };
            }
        }
        Ok(restored_result)
    }

    /// Verify all proofs in token have meet the required spend
    /// Can be used to allow a wallet to accept payments offline while reducing
    /// the risk of claiming back to the limits let by the spending_conditions
    #[instrument(skip(self, token))]
    pub async fn verify_token_p2pk(
        &self,
        token: &Token,
        spending_conditions: SpendingConditions,
    ) -> Result<(), Error> {
        let (refund_keys, pubkeys, locktime, num_sigs) = match spending_conditions {
            SpendingConditions::P2PKConditions { data, conditions } => {
                let mut pubkeys = vec![data];

                match conditions {
                    Some(conditions) => {
                        pubkeys.extend(conditions.pubkeys.unwrap_or_default());

                        (
                            conditions.refund_keys,
                            Some(pubkeys),
                            conditions.locktime,
                            conditions.num_sigs,
                        )
                    }
                    None => (None, Some(pubkeys), None, None),
                }
            }
            SpendingConditions::HTLCConditions {
                conditions,
                data: _,
            } => match conditions {
                Some(conditions) => (
                    conditions.refund_keys,
                    conditions.pubkeys,
                    conditions.locktime,
                    conditions.num_sigs,
                ),
                None => (None, None, None, None),
            },
        };

        if refund_keys.is_some() && locktime.is_none() {
            tracing::warn!(
                "Invalid spending conditions set: Locktime must be set if refund keys are allowed"
            );
            return Err(Error::InvalidSpendConditions(
                "Must set locktime".to_string(),
            ));
        }
        if token.mint_url()? != self.mint_url {
            return Err(Error::IncorrectWallet(format!(
                "Should be {} not {}",
                self.mint_url,
                token.mint_url()?
            )));
        }
        // We need the keysets information to properly convert from token proof to proof
        let proofs = self.token_proofs(token).await?;

        for proof in proofs {
            let secret: nut10::Secret = (&proof.secret).try_into()?;

            let proof_conditions: SpendingConditions = secret.try_into()?;

            if num_sigs.ne(&proof_conditions.num_sigs()) {
                tracing::debug!(
                    "Spending condition requires: {:?} sigs proof secret specifies: {:?}",
                    num_sigs,
                    proof_conditions.num_sigs()
                );

                return Err(Error::P2PKConditionsNotMet(
                    "Num sigs did not match spending condition".to_string(),
                ));
            }

            let spending_condition_pubkeys = pubkeys.clone().unwrap_or_default();
            let proof_pubkeys = proof_conditions.pubkeys().unwrap_or_default();

            // Check the Proof has the required pubkeys
            if proof_pubkeys.len().ne(&spending_condition_pubkeys.len())
                || !proof_pubkeys
                    .iter()
                    .all(|pubkey| spending_condition_pubkeys.contains(pubkey))
            {
                tracing::debug!("Proof did not included Publickeys meeting condition");
                tracing::debug!("{:?}", proof_pubkeys);
                tracing::debug!("{:?}", spending_condition_pubkeys);
                return Err(Error::P2PKConditionsNotMet(
                    "Pubkeys in proof not allowed by spending condition".to_string(),
                ));
            }

            // If spending condition refund keys is allowed (Some(Empty Vec))
            // If spending conition refund keys is allowed to restricted set of keys check
            // it is one of them Check that proof locktime is > condition
            // locktime

            if let Some(proof_refund_keys) = proof_conditions.refund_keys() {
                let proof_locktime = proof_conditions
                    .locktime()
                    .ok_or(Error::LocktimeNotProvided)?;

                if let (Some(condition_refund_keys), Some(condition_locktime)) =
                    (&refund_keys, locktime)
                {
                    // Proof locktime must be greater then condition locktime to ensure it
                    // cannot be claimed back
                    if proof_locktime.lt(&condition_locktime) {
                        return Err(Error::P2PKConditionsNotMet(
                            "Proof locktime less then required".to_string(),
                        ));
                    }

                    // A non empty condition refund key list is used as a restricted set of keys
                    // returns are allowed to An empty list means the
                    // proof can be refunded to anykey set in the secret
                    if !condition_refund_keys.is_empty()
                        && !proof_refund_keys
                            .iter()
                            .all(|refund_key| condition_refund_keys.contains(refund_key))
                    {
                        return Err(Error::P2PKConditionsNotMet(
                            "Refund Key not allowed".to_string(),
                        ));
                    }
                } else {
                    // Spending conditions does not allow refund keys
                    return Err(Error::P2PKConditionsNotMet(
                        "Spending condition does not allow refund keys".to_string(),
                    ));
                }
            }
        }

        Ok(())
    }

    /// Verify all proofs in token have a valid DLEQ proof
    #[instrument(skip(self, token))]
    pub async fn verify_token_dleq(&self, token: &Token) -> Result<(), Error> {
        let token_mint_url = token.mint_url()?;
        if token_mint_url != self.mint_url {
            return Err(Error::IncorrectWallet(format!(
                "Should be {} not {}",
                self.mint_url, token_mint_url
            )));
        }

        // We need the keysets information to properly convert from token proof to proof
        let proofs = self.token_proofs(token).await?;
        let mut keys_cache: HashMap<Id, Keys> = HashMap::new();
        for proof in proofs {
            let mint_pubkey = match keys_cache.get(&proof.keyset_id) {
                Some(keys) => keys.amount_key(proof.amount),
                None => {
                    let keys = self.keyset(proof.keyset_id).await?.keys;

                    let key = keys.amount_key(proof.amount);
                    keys_cache.insert(proof.keyset_id, keys);

                    key
                }
            }
            .ok_or(Error::AmountKey)?;

            proof
                .verify_dleq(mint_pubkey)
                .map_err(|_| Error::CouldNotVerifyDleq)?;
        }

        Ok(())
    }

    /// Set the client (MintConnector) for this wallet
    ///
    /// This allows updating the connector without recreating the wallet.
    pub fn set_client(&mut self, client: Arc<dyn MintConnector + Send + Sync>) {
        self.client = client;
    }

    /// Get the connector used by this wallet.
    pub fn mint_connector(&self) -> Arc<dyn MintConnector + Send + Sync> {
        self.client.clone()
    }

    /// Set the target proof count for this wallet
    ///
    /// This controls how many proofs of each denomination the wallet tries to maintain.
    pub fn set_target_proof_count(&mut self, count: usize) {
        self.target_proof_count = count;
    }

    /// generates and stores public key in database
    pub async fn generate_public_key(&self) -> Result<PublicKey, Error> {
        let minimum_index = match self.localstore.latest_p2pk().await? {
            Some(key) => key.derivation_index.checked_add(1).ok_or_else(|| {
                Error::Custom("P2PK derivation index has been exhausted".to_owned())
            })?,
            None => 0,
        };
        let derivation_index = self
            .reserve_derivation_index(DerivationCounterNamespace::P2pk, minimum_index)
            .await?;

        let derivation_path = DerivationPath::from(vec![
            ChildNumber::from_hardened_idx(P2PK_PURPOSE)?,
            ChildNumber::from_hardened_idx(P2PK_ACCOUNT)?,
            ChildNumber::from_hardened_idx(0)?,
            ChildNumber::from_hardened_idx(0)?,
            ChildNumber::from_normal_idx(derivation_index)?,
        ]);

        let pubkey = p2pk::generate_public_key(&derivation_path, &self.seed).await?;

        self.localstore
            .add_p2pk_key(&pubkey, derivation_path, derivation_index)
            .await?;

        Ok(pubkey)
    }

    pub(crate) async fn reserve_derivation_index(
        &self,
        namespace: DerivationCounterNamespace,
        minimum_index: u32,
    ) -> Result<u32, Error> {
        Ok(self
            .localstore
            .reserve_derivation_index(namespace.as_str(), minimum_index)
            .await?)
    }

    /// gets public key by it's hex value
    pub async fn get_public_key(
        &self,
        pubkey: &PublicKey,
    ) -> Result<Option<cdk_common::wallet::P2PKSigningKey>, database::Error> {
        self.localstore.get_p2pk_key(pubkey).await
    }

    /// gets list of stored public keys in database
    pub async fn get_public_keys(
        &self,
    ) -> Result<Vec<cdk_common::wallet::P2PKSigningKey>, database::Error> {
        self.localstore.list_p2pk_keys().await
    }

    /// Gets the latest generated P2PK signing key (most recently created)
    pub async fn get_latest_public_key(
        &self,
    ) -> Result<Option<cdk_common::wallet::P2PKSigningKey>, database::Error> {
        self.localstore.latest_p2pk().await
    }

    /// try to get secret key from p2pk signing key in localstore
    async fn get_signing_key(&self, pubkey: &PublicKey) -> Result<Option<SecretKey>, Error> {
        let signing = self.localstore.get_p2pk_key(pubkey).await?;
        if let Some(signing) = signing {
            let xpriv = Xpriv::new_master(Network::Bitcoin, &self.seed)?;
            return Ok(Some(SecretKey::from(
                xpriv
                    .derive_priv(&SECP256K1, &signing.derivation_path)?
                    .private_key,
            )));
        }

        Ok(None)
    }
}

impl Drop for Wallet {
    fn drop(&mut self) {
        self.seed.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use bitcoin::bip32::DerivationPath;
    use bitcoin::secp256k1::Secp256k1;
    use cdk_common::nut00::KnownMethod;
    use cdk_common::nut02::KeySetVersion;
    use cdk_common::nuts::{KeySet, KeySetInfo, KeysetResponse, MintKeySet, PaymentMethod};

    use super::*;
    use crate::nuts::{AuthToken, BlindSignature, BlindedMessage, PreMint, PreMintSecrets};
    use crate::secret::Secret;
    use crate::wallet::test_utils::{
        create_test_wallet_with_mock, test_keyset, test_mint_url, MockMintConnector, TraceWriter,
    };

    async fn test_wallet() -> Wallet {
        let store = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
        WalletBuilder::default()
            .mint_url(MintUrl::from_str("https://mint.example.com").unwrap())
            .unit(CurrencyUnit::Sat)
            .localstore(store)
            .seed([0u8; 64])
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn rate_limiting_round_trips() {
        let wallet = test_wallet().await;
        assert!(Wallet::is_rate_limited(&wallet));

        wallet.disable_rate_limiting();
        assert!(!Wallet::is_rate_limited(&wallet));

        wallet.set_rate_limiting_config(RateLimitConfig::default());
        assert!(Wallet::is_rate_limited(&wallet));
    }

    #[tokio::test]
    async fn flushing_an_untouched_wallet_returns() {
        let wallet = test_wallet().await;
        Wallet::flush_rate_limits(&wallet).await;
    }

    #[tokio::test]
    async fn custom_payment_extra_is_omitted_from_mint_quote_spans() {
        let extra = "private-custom-payment-extra";
        let description = "public-description-marker";
        let store = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
        let connector = Arc::new(MockMintConnector::new());
        connector.push_post_mint_quote_response(Err(Error::UnsupportedPaymentMethod));
        let wallet = WalletBuilder::default()
            .mint_url(MintUrl::from_str("https://mint.example.com").unwrap())
            .unit(CurrencyUnit::Sat)
            .localstore(store)
            .seed([0u8; 64])
            .shared_client(connector)
            .build()
            .unwrap();
        let capture = TraceWriter::default();
        let subscriber = capture.subscriber();
        let guard = tracing::subscriber::set_default(subscriber);

        let _ = Wallet::mint_quote(
            &wallet,
            PaymentMethod::Known(KnownMethod::Bolt11),
            Some(Amount::from(7)),
            Some(description.to_string()),
            Some(extra.to_string()),
        )
        .await;

        drop(guard);
        let trace = capture.output();
        assert!(trace.contains("mint_quote"));
        assert!(trace.contains(description));
        assert!(!trace.contains(extra));
    }

    fn named_mint_info(name: &str) -> MintInfo {
        MintInfo {
            name: Some(name.to_string()),
            ..Default::default()
        }
    }

    fn test_keyset_info() -> KeySetInfo {
        let keyset = test_keyset();
        KeySetInfo {
            id: keyset.id,
            unit: keyset.unit.clone(),
            active: true,
            input_fee_ppk: keyset.input_fee_ppk,
            final_expiry: keyset.final_expiry,
        }
    }

    /// Wallet over a database holding the mint row, with `stored` as its mint
    /// info, against a mint answering `served` and a cache that never expires.
    async fn wallet_over(stored: Option<MintInfo>, served: MintInfo) -> Wallet {
        let store: Arc<dyn WalletDatabase<database::Error> + Send + Sync> =
            Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
        store.add_mint(test_mint_url(), stored).await.unwrap();
        store
            .add_mint_keysets(test_mint_url(), vec![test_keyset_info()])
            .await
            .unwrap();

        let connector = Arc::new(MockMintConnector::new());
        connector.set_mint_info_response(Ok(served));
        let wallet = create_test_wallet_with_mock(store, connector).await;
        wallet.metadata_cache.set_ttl(None);

        wallet
    }

    #[tokio::test]
    async fn mint_info_missing_from_the_snapshot_is_fetched() {
        let wallet = wallet_over(None, named_mint_info("from-the-mint")).await;
        wallet
            .metadata_cache
            .seed_keysets_without_mint_info(vec![test_keyset_info()]);

        let mint_info = wallet.load_mint_info().await.unwrap();

        assert_eq!(
            mint_info.name.as_deref(),
            Some("from-the-mint"),
            "keysets alone make the snapshot look loaded, so the mint info has to be fetched rather than failing for as long as the snapshot stands"
        );
    }

    #[tokio::test]
    async fn mint_info_in_the_snapshot_is_not_fetched() {
        let wallet = wallet_over(
            Some(named_mint_info("from-the-database")),
            named_mint_info("from-the-mint"),
        )
        .await;

        let mint_info = wallet.load_mint_info().await.unwrap();

        assert_eq!(
            mint_info.name.as_deref(),
            Some("from-the-database"),
            "a snapshot carrying mint info is served without a fetch"
        );
    }

    fn build_test_auth_keyset(seed_byte: u8) -> KeySet {
        let secp = Secp256k1::new();
        let seed = [seed_byte; 32];
        let path = DerivationPath::from_str("m/0'").expect("valid derivation path");
        let mint_keyset = MintKeySet::generate_from_seed(
            &secp,
            &seed,
            &[1, 2],
            CurrencyUnit::Auth,
            path,
            0,
            None,
            KeySetVersion::Version00,
        );

        KeySet {
            id: mint_keyset.id,
            unit: mint_keyset.unit.clone(),
            active: None,
            keys: mint_keyset.keys.into(),
            input_fee_ppk: mint_keyset.input_fee_ppk,
            final_expiry: mint_keyset.final_expiry,
        }
    }

    #[derive(Debug)]
    struct CountingAuthConnector {
        keyset: KeySet,
        keysets_calls: Arc<Mutex<usize>>,
        keyset_calls: Arc<Mutex<usize>>,
    }

    impl CountingAuthConnector {
        fn new(keyset: KeySet) -> Self {
            Self {
                keyset,
                keysets_calls: Arc::new(Mutex::new(0)),
                keyset_calls: Arc::new(Mutex::new(0)),
            }
        }
    }

    #[async_trait]
    impl AuthMintConnector for CountingAuthConnector {
        async fn get_auth_token(&self) -> Result<AuthToken, Error> {
            Ok(AuthToken::ClearAuth("dummy".to_string()))
        }

        async fn set_auth_token(&self, _: AuthToken) -> Result<(), Error> {
            Ok(())
        }

        async fn get_mint_info(&self) -> Result<MintInfo, Error> {
            Ok(MintInfo::default())
        }

        async fn get_mint_blind_auth_keyset(&self, keyset_id: Id) -> Result<KeySet, Error> {
            *self.keyset_calls.lock().expect("lock") += 1;
            if keyset_id == self.keyset.id {
                Ok(self.keyset.clone())
            } else {
                Err(Error::UnknownKeySet)
            }
        }

        async fn get_mint_blind_auth_keysets(&self) -> Result<KeysetResponse, Error> {
            *self.keysets_calls.lock().expect("lock") += 1;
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

        async fn post_mint_blind_auth(
            &self,
            _: crate::nuts::nut22::MintAuthRequest,
        ) -> Result<crate::nuts::MintResponse, Error> {
            Err(Error::Custom(
                "post_mint_blind_auth is not used in this test".to_string(),
            ))
        }
    }

    /// Test that restore signature matching works correctly when response is in order
    #[test]
    fn test_restore_signature_matching_in_order() {
        // Create test data with 3 premint secrets
        let keyset_id = Id::from_bytes(&[0u8; 8]).unwrap();

        // Generate deterministic keys for testing
        let secret1 = Secret::generate();
        let secret2 = Secret::generate();
        let secret3 = Secret::generate();

        let (blinded1, r1) = crate::dhke::blind_message(&secret1.to_bytes(), None).unwrap();
        let (blinded2, r2) = crate::dhke::blind_message(&secret2.to_bytes(), None).unwrap();
        let (blinded3, r3) = crate::dhke::blind_message(&secret3.to_bytes(), None).unwrap();

        let premint1 = PreMint {
            blinded_message: BlindedMessage::new(Amount::from(1), keyset_id, blinded1),
            secret: secret1.clone(),
            r: r1.clone(),
            amount: Amount::from(1),
            derivation_index: None,
        };
        let premint2 = PreMint {
            blinded_message: BlindedMessage::new(Amount::from(2), keyset_id, blinded2),
            secret: secret2.clone(),
            r: r2.clone(),
            amount: Amount::from(2),
            derivation_index: None,
        };
        let premint3 = PreMint {
            blinded_message: BlindedMessage::new(Amount::from(4), keyset_id, blinded3),
            secret: secret3.clone(),
            r: r3.clone(),
            amount: Amount::from(4),
            derivation_index: None,
        };

        let premint_secrets = PreMintSecrets {
            secrets: vec![premint1.clone(), premint2.clone(), premint3.clone()],
            keyset_id,
        };

        // Create mock signatures (just need the structure, not real signatures)
        let sig1 = BlindSignature {
            amount: Amount::from(1),
            keyset_id,
            c: blinded1, // Using blinded as placeholder for signature
            dleq: None,
        };
        let sig2 = BlindSignature {
            amount: Amount::from(2),
            keyset_id,
            c: blinded2,
            dleq: None,
        };
        let sig3 = BlindSignature {
            amount: Amount::from(4),
            keyset_id,
            c: blinded3,
            dleq: None,
        };

        // Response in same order as request
        let response_outputs = [
            premint1.blinded_message.clone(),
            premint2.blinded_message.clone(),
            premint3.blinded_message.clone(),
        ];
        let response_signatures = [sig1.clone(), sig2.clone(), sig3.clone()];

        // Apply the matching logic (same as in restore)
        let signature_map: HashMap<_, _> = response_outputs
            .iter()
            .zip(response_signatures.iter())
            .map(|(output, sig)| (output.blinded_secret, sig.clone()))
            .collect();

        let matched_secrets: Vec<_> = premint_secrets
            .secrets
            .iter()
            .enumerate()
            .filter_map(|(idx, p)| {
                signature_map
                    .get(&p.blinded_message.blinded_secret)
                    .map(|sig| (idx, p, sig.clone()))
            })
            .collect();

        // Verify all 3 matched
        assert_eq!(matched_secrets.len(), 3);

        // Verify correct pairing by checking amounts match
        assert_eq!(matched_secrets[0].2.amount, Amount::from(1));
        assert_eq!(matched_secrets[1].2.amount, Amount::from(2));
        assert_eq!(matched_secrets[2].2.amount, Amount::from(4));

        // Verify indices are preserved
        assert_eq!(matched_secrets[0].0, 0);
        assert_eq!(matched_secrets[1].0, 1);
        assert_eq!(matched_secrets[2].0, 2);
    }

    /// Test that restore signature matching works correctly when response is OUT of order
    /// This is the critical test that verifies the fix for TokenNotVerified
    #[test]
    fn test_restore_signature_matching_out_of_order() {
        let keyset_id = Id::from_bytes(&[0u8; 8]).unwrap();

        let secret1 = Secret::generate();
        let secret2 = Secret::generate();
        let secret3 = Secret::generate();

        let (blinded1, r1) = crate::dhke::blind_message(&secret1.to_bytes(), None).unwrap();
        let (blinded2, r2) = crate::dhke::blind_message(&secret2.to_bytes(), None).unwrap();
        let (blinded3, r3) = crate::dhke::blind_message(&secret3.to_bytes(), None).unwrap();

        let premint1 = PreMint {
            blinded_message: BlindedMessage::new(Amount::from(1), keyset_id, blinded1),
            secret: secret1.clone(),
            r: r1.clone(),
            amount: Amount::from(1),
            derivation_index: None,
        };
        let premint2 = PreMint {
            blinded_message: BlindedMessage::new(Amount::from(2), keyset_id, blinded2),
            secret: secret2.clone(),
            r: r2.clone(),
            amount: Amount::from(2),
            derivation_index: None,
        };
        let premint3 = PreMint {
            blinded_message: BlindedMessage::new(Amount::from(4), keyset_id, blinded3),
            secret: secret3.clone(),
            r: r3.clone(),
            amount: Amount::from(4),
            derivation_index: None,
        };

        let premint_secrets = PreMintSecrets {
            secrets: vec![premint1.clone(), premint2.clone(), premint3.clone()],
            keyset_id,
        };

        let sig1 = BlindSignature {
            amount: Amount::from(1),
            keyset_id,
            c: blinded1,
            dleq: None,
        };
        let sig2 = BlindSignature {
            amount: Amount::from(2),
            keyset_id,
            c: blinded2,
            dleq: None,
        };
        let sig3 = BlindSignature {
            amount: Amount::from(4),
            keyset_id,
            c: blinded3,
            dleq: None,
        };

        // Response in REVERSED order (simulating out-of-order response from mint)
        let response_outputs = [
            premint3.blinded_message.clone(), // index 2 first
            premint1.blinded_message.clone(), // index 0 second
            premint2.blinded_message.clone(), // index 1 third
        ];
        let response_signatures = [sig3.clone(), sig1.clone(), sig2.clone()];

        // Apply the matching logic (same as in restore)
        let signature_map: HashMap<_, _> = response_outputs
            .iter()
            .zip(response_signatures.iter())
            .map(|(output, sig)| (output.blinded_secret, sig.clone()))
            .collect();

        let matched_secrets: Vec<_> = premint_secrets
            .secrets
            .iter()
            .enumerate()
            .filter_map(|(idx, p)| {
                signature_map
                    .get(&p.blinded_message.blinded_secret)
                    .map(|sig| (idx, p, sig.clone()))
            })
            .collect();

        // Verify all 3 matched
        assert_eq!(matched_secrets.len(), 3);

        // Critical: Even though response was out of order, signatures should be
        // correctly paired with their corresponding premint secrets
        // matched_secrets should be in premint order (0, 1, 2) with correct signatures
        assert_eq!(matched_secrets[0].0, 0); // First premint (amount 1)
        assert_eq!(matched_secrets[0].2.amount, Amount::from(1)); // Correct signature

        assert_eq!(matched_secrets[1].0, 1); // Second premint (amount 2)
        assert_eq!(matched_secrets[1].2.amount, Amount::from(2)); // Correct signature

        assert_eq!(matched_secrets[2].0, 2); // Third premint (amount 4)
        assert_eq!(matched_secrets[2].2.amount, Amount::from(4)); // Correct signature
    }

    /// Test that restore handles partial responses correctly
    #[test]
    fn test_restore_signature_matching_partial_response() {
        let keyset_id = Id::from_bytes(&[0u8; 8]).unwrap();

        let secret1 = Secret::generate();
        let secret2 = Secret::generate();
        let secret3 = Secret::generate();

        let (blinded1, r1) = crate::dhke::blind_message(&secret1.to_bytes(), None).unwrap();
        let (blinded2, r2) = crate::dhke::blind_message(&secret2.to_bytes(), None).unwrap();
        let (blinded3, r3) = crate::dhke::blind_message(&secret3.to_bytes(), None).unwrap();

        let premint1 = PreMint {
            blinded_message: BlindedMessage::new(Amount::from(1), keyset_id, blinded1),
            secret: secret1.clone(),
            r: r1.clone(),
            amount: Amount::from(1),
            derivation_index: None,
        };
        let premint2 = PreMint {
            blinded_message: BlindedMessage::new(Amount::from(2), keyset_id, blinded2),
            secret: secret2.clone(),
            r: r2.clone(),
            amount: Amount::from(2),
            derivation_index: None,
        };
        let premint3 = PreMint {
            blinded_message: BlindedMessage::new(Amount::from(4), keyset_id, blinded3),
            secret: secret3.clone(),
            r: r3.clone(),
            amount: Amount::from(4),
            derivation_index: None,
        };

        let premint_secrets = PreMintSecrets {
            secrets: vec![premint1.clone(), premint2.clone(), premint3.clone()],
            keyset_id,
        };

        let sig1 = BlindSignature {
            amount: Amount::from(1),
            keyset_id,
            c: blinded1,
            dleq: None,
        };
        let sig3 = BlindSignature {
            amount: Amount::from(4),
            keyset_id,
            c: blinded3,
            dleq: None,
        };

        // Response only has signatures for premint1 and premint3 (gap at premint2)
        // Also out of order
        let response_outputs = [
            premint3.blinded_message.clone(),
            premint1.blinded_message.clone(),
        ];
        let response_signatures = [sig3.clone(), sig1.clone()];

        let signature_map: HashMap<_, _> = response_outputs
            .iter()
            .zip(response_signatures.iter())
            .map(|(output, sig)| (output.blinded_secret, sig.clone()))
            .collect();

        let matched_secrets: Vec<_> = premint_secrets
            .secrets
            .iter()
            .enumerate()
            .filter_map(|(idx, p)| {
                signature_map
                    .get(&p.blinded_message.blinded_secret)
                    .map(|sig| (idx, p, sig.clone()))
            })
            .collect();

        // Only 2 should match
        assert_eq!(matched_secrets.len(), 2);

        // Verify correct pairing despite gap and out-of-order response
        assert_eq!(matched_secrets[0].0, 0); // First premint (amount 1)
        assert_eq!(matched_secrets[0].2.amount, Amount::from(1));

        assert_eq!(matched_secrets[1].0, 2); // Third premint (amount 4), index 1 skipped
        assert_eq!(matched_secrets[1].2.amount, Amount::from(4));
    }

    #[tokio::test]
    async fn test_verify_token_dleq_rejects_wrong_mint_url() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_keyset_id, test_proof,
            MockMintConnector,
        };

        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        let other_mint_url = MintUrl::from_str("https://other-mint.example.com").unwrap();
        let proof = test_proof(test_keyset_id(), 1);
        let token = Token::new(other_mint_url, vec![proof], None, CurrencyUnit::Sat);

        let result = wallet.verify_token_dleq(&token).await;

        assert!(
            matches!(result, Err(Error::IncorrectWallet(_))),
            "expected Error::IncorrectWallet for token with a different mint URL; got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn fetch_mint_info_does_not_create_auth_wallet_without_auth_settings() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_mint_info, MockMintConnector,
        };

        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        let mut mint_info = test_mint_info();
        mint_info.time = None;
        mock_client.set_mint_info_response(Ok(mint_info));
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        wallet
            .fetch_mint_info()
            .await
            .expect("mint info should load from mock connector");

        assert!(wallet.auth_wallet.read().await.is_none());

        let result = wallet.get_unspent_auth_proofs().await;
        assert!(
            matches!(result, Err(Error::AuthSettingsUndefined)),
            "expected auth settings to remain undefined; got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn fetch_mint_info_uses_configured_auth_connector_for_auth_settings() {
        use crate::wallet::test_utils::{
            create_test_db, test_mint_info, test_mint_url, MockMintConnector,
        };

        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        let mut mint_info = test_mint_info();
        mint_info.time = None;
        mint_info.nuts.nut22 = Some(crate::nuts::BlindAuthSettings::new(10, Vec::new()));
        mock_client.set_mint_info_response(Ok(mint_info));

        let auth_connector = Arc::new(CountingAuthConnector::new(build_test_auth_keyset(1)));
        let keysets_calls = auth_connector.keysets_calls.clone();
        let keyset_calls = auth_connector.keyset_calls.clone();

        let wallet = WalletBuilder::new()
            .mint_url(test_mint_url())
            .unit(CurrencyUnit::Sat)
            .localstore(db)
            .seed([0u8; 64])
            .shared_client(mock_client)
            .auth_connector(auth_connector)
            .build()
            .expect("wallet should build");

        wallet
            .fetch_mint_info()
            .await
            .expect("mint info should load and auth keysets should refresh from mock connector");

        assert!(wallet.auth_wallet.read().await.is_some());
        assert_eq!(*keysets_calls.lock().expect("lock"), 1);
        assert_eq!(*keyset_calls.lock().expect("lock"), 1);
    }

    #[tokio::test]
    async fn determine_split_target_values_rejects_amount_overflow() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, MockMintConnector,
        };

        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        let mut wallet = create_test_wallet_with_mock(db, mock_client).await;
        wallet.set_target_proof_count(1);
        let fee_and_amounts = FeeAndAmounts::from((0, vec![u64::MAX - 1, u64::MAX]));

        let result = wallet
            .determine_split_target_values(Amount::from(u64::MAX), &fee_and_amounts)
            .await;

        assert!(
            matches!(result, Err(Error::AmountOverflow)),
            "expected amount overflow, got {result:?}"
        );
    }

    #[tokio::test]
    async fn restore_starts_at_stored_counter_with_lookback() {
        use crate::nuts::RestoreResponse;
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, test_keyset_id, MockMintConnector,
        };

        for (counter, lookback, start) in [
            (50, 0, 50),
            (50, 8, 42),
            (50, 7, 43),
            (50, 100, 0),
            (0, 0, 0),
            (0, 100, 0),
        ] {
            let db = create_test_db().await;
            let keyset_id = test_keyset_id();
            if counter > 0 {
                db.increment_keyset_counter(&keyset_id, counter)
                    .await
                    .unwrap();
            }
            let client = Arc::new(MockMintConnector::new());
            client.mint_info.lock().unwrap().time = None;
            let opts = NUT13Options::new(2, 2).unwrap();
            let expected_batches = (counter - start).div_ceil(opts.batch_size) + opts.max_gap;
            for _ in 0..expected_batches {
                client
                    .restore_responses
                    .lock()
                    .unwrap()
                    .push_back(Ok(RestoreResponse {
                        outputs: vec![],
                        signatures: vec![],
                    }));
            }
            let seed = [7; 64];
            let wallet = create_test_wallet_with_mock_seed(db.clone(), client.clone(), seed).await;
            let restored = wallet
                .restore_with_opts(opts.clone().with_start(RestoreStart::Lookback(lookback)))
                .await
                .unwrap();
            assert_eq!(restored.unspent, Amount::ZERO);
            {
                let requests = client.restore_requests.lock().unwrap();
                assert_eq!(requests.len(), expected_batches as usize);
                for (batch, request) in requests.iter().enumerate() {
                    let batch_start = start + batch as u32 * opts.batch_size;
                    let expected = PreMintSecrets::restore_batch(
                        keyset_id,
                        &seed,
                        batch_start,
                        batch_start + opts.batch_size,
                    )
                    .unwrap();
                    assert_eq!(request.outputs, expected.blinded_messages());
                }
            }
            assert_eq!(
                db.increment_keyset_counter(&keyset_id, 0).await.unwrap(),
                counter,
                "empty batches must not advance the derivation counter"
            );
        }
    }

    #[tokio::test]
    async fn restore_start_modes_apply_independently_to_keysets() {
        use crate::nuts::{Keys, RestoreResponse};
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, test_keyset, MockMintConnector,
        };

        let db = create_test_db().await;
        let client = Arc::new(MockMintConnector::new());
        client.mint_info.lock().unwrap().time = None;
        let first = test_keyset();
        let mut second = first.clone();
        second.keys = Keys::new(BTreeMap::from([(
            Amount::from(1),
            SecretKey::from_slice(&[2; 32]).unwrap().public_key(),
        )]));
        second.id = Id::v1_from_keys(&second.keys);
        second.active = Some(false);
        let mut other_unit = second.clone();
        other_unit.keys = Keys::new(BTreeMap::from([(
            Amount::from(1),
            SecretKey::from_slice(&[3; 32]).unwrap().public_key(),
        )]));
        other_unit.id = Id::v1_from_keys(&other_unit.keys);
        other_unit.unit = CurrencyUnit::Usd;
        *client.keysets.lock().unwrap() = vec![first.clone(), second.clone(), other_unit];
        db.increment_keyset_counter(&first.id, 1_000).await.unwrap();
        db.increment_keyset_counter(&second.id, 250).await.unwrap();
        let opts = NUT13Options::default();
        let seed = [7; 64];
        let wallet = create_test_wallet_with_mock_seed(db.clone(), client.clone(), seed).await;
        for (mode, starts, gap_floors) in [
            (RestoreStart::FromZero, [0, 0], [0, 0]),
            (RestoreStart::Lookback(0), [1_000, 250], [1_000, 250]),
            (RestoreStart::Lookback(100), [900, 150], [1_000, 250]),
            (
                RestoreStart::KeysetIndices(HashMap::from([(first.id, 25), (second.id, 1_250)])),
                [25, 1_250],
                [1_000, 250],
            ),
            (
                RestoreStart::KeysetIndices(HashMap::from([(first.id, 1_000)])),
                [1_000, 0],
                [1_000, 250],
            ),
            (
                RestoreStart::KeysetIndices(HashMap::new()),
                [0, 0],
                [1_000, 250],
            ),
        ] {
            let batches_for = |i: usize| {
                let floor: u32 = gap_floors[i];
                floor.saturating_sub(starts[i]).div_ceil(opts.batch_size) + opts.max_gap
            };
            let total = batches_for(0) + batches_for(1);
            for _ in 0..total {
                client
                    .restore_responses
                    .lock()
                    .unwrap()
                    .push_back(Ok(RestoreResponse {
                        outputs: vec![],
                        signatures: vec![],
                    }));
            }
            wallet
                .restore_with_opts(opts.clone().with_start(mode))
                .await
                .unwrap();
            {
                let requests = client.restore_requests.lock().unwrap();
                assert_eq!(requests.len(), total as usize);
                for (i, keyset_id) in [first.id, second.id].into_iter().enumerate() {
                    let start = starts[i];
                    let expected_batches = batches_for(i);
                    let batches: Vec<_> = requests
                        .iter()
                        .filter(|request| request.outputs[0].keyset_id == keyset_id)
                        .collect();
                    assert_eq!(batches.len(), expected_batches as usize);
                    for (batch, request) in batches.iter().enumerate() {
                        let batch_start = start + batch as u32 * opts.batch_size;
                        assert_eq!(
                            request.outputs,
                            PreMintSecrets::restore_batch(
                                keyset_id,
                                &seed,
                                batch_start,
                                batch_start + opts.batch_size,
                            )
                            .unwrap()
                            .blinded_messages()
                        );
                    }
                }
            }
            client.restore_requests.lock().unwrap().clear();
            assert_eq!(
                db.increment_keyset_counter(&first.id, 0).await.unwrap(),
                1_000
            );
            assert_eq!(
                db.increment_keyset_counter(&second.id, 0).await.unwrap(),
                250
            );
        }
    }

    fn stage_restore_proof(
        client: &crate::wallet::test_utils::MockMintConnector,
        seed: &[u8; 64],
        keyset_id: Id,
        index: u32,
    ) {
        use crate::nuts::{CheckStateResponse, ProofState, RestoreResponse};

        let premint = PreMintSecrets::restore_batch(keyset_id, seed, index, index + 1).unwrap();
        let outputs = premint.blinded_messages();
        let signing_key = SecretKey::from_slice(&[1; 32]).unwrap();
        let signature = BlindSignature {
            amount: Amount::from(1),
            keyset_id,
            c: crate::dhke::sign_message(&signing_key, &outputs[0].blinded_secret).unwrap(),
            dleq: None,
        };
        client
            .restore_responses
            .lock()
            .unwrap()
            .push_back(Ok(RestoreResponse {
                outputs,
                signatures: vec![signature],
            }));
        client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState::from((
                crate::dhke::hash_to_curve(premint.secrets[0].secret.as_bytes()).unwrap(),
                State::Unspent,
            ))],
        }));
    }

    #[tokio::test]
    async fn restore_recovers_from_inclusive_keyset_index() {
        use crate::nuts::RestoreResponse;
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, MockMintConnector,
        };

        for (counter, start, index) in [(50, 7, 7), (2, 7, 10)] {
            let db = create_test_db().await;
            let client = Arc::new(MockMintConnector::new());
            client.mint_info.lock().unwrap().time = None;
            client.enable_mint_signing();
            let keyset_id = client.keysets.lock().unwrap()[0].id;
            db.increment_keyset_counter(&keyset_id, counter)
                .await
                .unwrap();
            let seed = [7; 64];
            stage_restore_proof(&client, &seed, keyset_id, index);
            let empty_batches = counter.saturating_sub(start + 4).div_ceil(4) + 1;
            for _ in 0..empty_batches {
                client
                    .restore_responses
                    .lock()
                    .unwrap()
                    .push_back(Ok(RestoreResponse {
                        outputs: vec![],
                        signatures: vec![],
                    }));
            }
            let wallet = create_test_wallet_with_mock_seed(db.clone(), client.clone(), seed).await;
            let opts = NUT13Options::new(4, 1)
                .unwrap()
                .with_start(RestoreStart::KeysetIndices(HashMap::from([(
                    keyset_id, start,
                )])));
            let restored = wallet.restore_with_opts(opts).await.unwrap();
            assert_eq!(restored.unspent, Amount::from(1));
            assert_eq!(
                restored.next_keyset_indices,
                HashMap::from([(keyset_id, index + 1)])
            );
            assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(1));
            assert_eq!(
                db.increment_keyset_counter(&keyset_id, 0).await.unwrap(),
                counter.max(index + 1)
            );
            assert_eq!(
                client.restore_requests.lock().unwrap().len(),
                1 + empty_batches as usize
            );
        }
    }

    #[tokio::test]
    async fn restore_resumes_interrupted_lookback_through_the_saved_counter() {
        use crate::nuts::RestoreResponse;
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, MockMintConnector,
        };

        let db = create_test_db().await;
        let client = Arc::new(MockMintConnector::new());
        client.mint_info.lock().unwrap().time = None;
        client.enable_mint_signing();
        let keyset_id = client.keysets.lock().unwrap()[0].id;
        db.increment_keyset_counter(&keyset_id, 24).await.unwrap();
        let seed = [7; 64];
        let wallet = create_test_wallet_with_mock_seed(db, client.clone(), seed).await;
        let opts = NUT13Options::new(4, 2).unwrap();
        let empty = || {
            Ok(RestoreResponse {
                outputs: vec![],
                signatures: vec![],
            })
        };
        client
            .restore_responses
            .lock()
            .unwrap()
            .extend([empty(), empty(), Err(Error::Timeout)]);
        let err = wallet
            .restore_with_opts(opts.clone().with_start(RestoreStart::Lookback(24)))
            .await
            .unwrap_err();
        let partial = match err {
            Error::RestoreInterrupted { partial, source } => {
                assert!(matches!(*source, Error::Timeout));
                partial
            }
            other => panic!("expected RestoreInterrupted, got {other:?}"),
        };
        assert_eq!(partial.next_keyset_indices[&keyset_id], 8);
        // From index 8, three empty batches precede the proof at index 20.
        client
            .restore_responses
            .lock()
            .unwrap()
            .extend([empty(), empty(), empty()]);
        stage_restore_proof(&client, &seed, keyset_id, 20);
        client
            .restore_responses
            .lock()
            .unwrap()
            .extend([empty(), empty()]);
        let resumed = wallet
            .restore_with_opts(
                opts.with_start(RestoreStart::KeysetIndices(partial.next_keyset_indices)),
            )
            .await
            .unwrap();
        assert_eq!(resumed.unspent, Amount::from(1));
        assert_eq!(resumed.next_keyset_indices[&keyset_id], 21);
    }

    #[tokio::test]
    async fn restore_lookback_preserves_forward_recovery_coverage() {
        use crate::nuts::RestoreResponse;
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, MockMintConnector,
        };

        for lookback in [0, 50, 49] {
            // Recover both at the saved counter and at the end of the range
            // covered by the forward gap budget, including unaligned lookback.
            for index in [50, 53] {
                let db = create_test_db().await;
                let client = Arc::new(MockMintConnector::new());
                client.mint_info.lock().unwrap().time = None;
                client.enable_mint_signing();
                let keyset_id = client.keysets.lock().unwrap()[0].id;
                let counter: u32 = 50;
                db.increment_keyset_counter(&keyset_id, counter)
                    .await
                    .unwrap();
                let seed = [7; 64];
                let opts = NUT13Options::new(2, 2).unwrap();
                let start = counter.saturating_sub(lookback);
                let empty_batches = (index - start) / opts.batch_size;
                for _ in 0..empty_batches {
                    client
                        .restore_responses
                        .lock()
                        .unwrap()
                        .push_back(Ok(RestoreResponse {
                            outputs: vec![],
                            signatures: vec![],
                        }));
                }
                stage_restore_proof(&client, &seed, keyset_id, index);
                for _ in 0..opts.max_gap {
                    client
                        .restore_responses
                        .lock()
                        .unwrap()
                        .push_back(Ok(RestoreResponse {
                            outputs: vec![],
                            signatures: vec![],
                        }));
                }
                let wallet =
                    create_test_wallet_with_mock_seed(db.clone(), client.clone(), seed).await;
                let restored = wallet
                    .restore_with_opts(opts.clone().with_start(RestoreStart::Lookback(lookback)))
                    .await
                    .unwrap();
                assert_eq!(
                    restored.unspent,
                    Amount::from(1),
                    "lookback {lookback:?} must preserve recovery at index {index}"
                );
                assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(1));
                assert_eq!(
                    db.increment_keyset_counter(&keyset_id, 0).await.unwrap(),
                    index + 1
                );
                assert_eq!(
                    client.restore_requests.lock().unwrap().len(),
                    (empty_batches + 1 + opts.max_gap) as usize
                );
            }
        }
    }

    #[tokio::test]
    async fn restore_updates_counters_and_looks_back_after_reopening() {
        use crate::nuts::RestoreResponse;
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, MockMintConnector,
        };

        // Exercise both a full restore and a lookback scan failing
        // after recovering a partial batch, then reopening the wallet.
        for lookback in [false, true] {
            let db = create_test_db().await;
            let client = Arc::new(MockMintConnector::new());
            client.mint_info.lock().unwrap().time = None;
            client.enable_mint_signing();
            let keyset_id = client.keysets.lock().unwrap()[0].id;
            let start = if lookback { 10 } else { 0 };
            db.increment_keyset_counter(&keyset_id, start)
                .await
                .unwrap();
            let seed = [7; 64];
            stage_restore_proof(&client, &seed, keyset_id, start + 2);
            client
                .restore_responses
                .lock()
                .unwrap()
                .push_back(Err(Error::Timeout));
            let wallet = create_test_wallet_with_mock_seed(db.clone(), client.clone(), seed).await;
            let opts = NUT13Options::new(4, 1).unwrap();
            let start_mode = match lookback {
                true => RestoreStart::Lookback(0),
                false => RestoreStart::FromZero,
            };
            let result = wallet
                .restore_with_opts(opts.clone().with_start(start_mode))
                .await;
            match result {
                Err(Error::RestoreInterrupted { partial, source }) => {
                    assert!(matches!(*source, Error::Timeout));
                    assert_eq!(partial.unspent, Amount::from(1));
                    assert_eq!(
                        partial.next_keyset_indices,
                        HashMap::from([(keyset_id, start + 4)])
                    );
                }
                other => panic!("expected RestoreInterrupted(Timeout), got {other:?}"),
            }
            assert_eq!(
                db.increment_keyset_counter(&keyset_id, 0).await.unwrap(),
                start + 3,
                "save the index after the last signature, excluding the unsigned batch tail"
            );
            assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(1));
            assert_eq!(
                wallet
                    .localstore
                    .get_proofs(
                        Some(wallet.mint_url.clone()),
                        Some(wallet.unit.clone()),
                        Some(vec![State::Unspent]),
                        None,
                    )
                    .await
                    .unwrap()[0]
                    .derivation_index,
                Some(start + 2)
            );
            drop(wallet);

            client.restore_requests.lock().unwrap().clear();
            client._set_restore_response(Ok(RestoreResponse {
                outputs: vec![],
                signatures: vec![],
            }));
            let reopened =
                create_test_wallet_with_mock_seed(db.clone(), client.clone(), seed).await;
            reopened
                .restore_with_opts(opts.clone().with_start(RestoreStart::Lookback(0)))
                .await
                .unwrap();
            assert_eq!(
                client.restore_requests.lock().unwrap()[0].outputs,
                PreMintSecrets::restore_batch(keyset_id, &seed, start + 3, start + 7)
                    .unwrap()
                    .blinded_messages()
            );

            // A lookback may find the same proof again, but must neither
            // duplicate its balance nor add the absolute index to the counter.
            stage_restore_proof(&client, &seed, keyset_id, start + 2);
            client._set_restore_response(Ok(RestoreResponse {
                outputs: vec![],
                signatures: vec![],
            }));
            let rescanned = reopened
                .restore_with_opts(opts.clone().with_start(RestoreStart::Lookback(3)))
                .await
                .unwrap();
            assert_eq!(rescanned.unspent, Amount::from(1));
            assert_eq!(reopened.total_balance().await.unwrap(), Amount::from(1));
            assert_eq!(
                db.increment_keyset_counter(&keyset_id, 0).await.unwrap(),
                start + 3
            );

            stage_restore_proof(&client, &seed, keyset_id, start + 2);
            client._set_restore_response(Ok(RestoreResponse {
                outputs: vec![],
                signatures: vec![],
            }));
            // Full restore still starts from zero, even with a stored counter.
            // For the lookback case, use a batch large enough to reach the proof.
            client.restore_requests.lock().unwrap().clear();
            reopened
                .restore_with_opts(NUT13Options::new(start + 4, 1).unwrap())
                .await
                .unwrap();
            assert_eq!(
                client.restore_requests.lock().unwrap()[0].outputs,
                PreMintSecrets::restore_batch(keyset_id, &seed, 0, start + 4)
                    .unwrap()
                    .blinded_messages()
            );
            assert_eq!(
                db.increment_keyset_counter(&keyset_id, 0).await.unwrap(),
                start + 3
            );
        }
    }

    #[tokio::test]
    async fn restore_retries_batch_after_mismatched_proof_states() {
        use crate::nuts::{CheckStateResponse, ProofState, RestoreResponse};
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, MockMintConnector,
        };

        let db = create_test_db().await;
        let client = Arc::new(MockMintConnector::new());
        client.mint_info.lock().unwrap().time = None;
        client.enable_mint_signing();
        let keyset_id = client.keysets.lock().unwrap()[0].id;
        let seed = [7; 64];
        let wallet = create_test_wallet_with_mock_seed(db.clone(), client.clone(), seed).await;
        let opts = NUT13Options::new(1, 2).unwrap();
        let empty = || {
            Ok(RestoreResponse {
                outputs: vec![],
                signatures: vec![],
            })
        };
        let other_y = crate::dhke::hash_to_curve(b"other proof").unwrap();
        for states in [vec![], vec![ProofState::from((other_y, State::Unspent))]] {
            client.restore_responses.lock().unwrap().push_back(empty());
            stage_restore_proof(&client, &seed, keyset_id, 1);
            client.set_check_state_response(Ok(CheckStateResponse { states }));

            let err = wallet.restore_with_opts(opts.clone()).await.unwrap_err();
            let Error::RestoreInterrupted { partial, source } = err else {
                panic!("expected interrupted restore, got {err}");
            };
            assert!(matches!(*source, Error::InvalidMintResponse(_)));
            assert_eq!(partial.next_keyset_indices[&keyset_id], 1);
            assert_eq!(partial.unspent, Amount::ZERO);
            assert_eq!(db.increment_keyset_counter(&keyset_id, 0).await.unwrap(), 0);
            assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);
        }

        stage_restore_proof(&client, &seed, keyset_id, 1);
        client
            .restore_responses
            .lock()
            .unwrap()
            .extend([empty(), empty()]);
        let resumed = wallet
            .restore_with_opts(
                opts.with_start(RestoreStart::KeysetIndices(HashMap::from([(keyset_id, 1)]))),
            )
            .await
            .unwrap();
        assert_eq!(resumed.unspent, Amount::from(1));
        assert_eq!(resumed.next_keyset_indices[&keyset_id], 2);
    }

    #[tokio::test]
    async fn restore_does_not_advance_counter_for_a_failed_batch() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, MockMintConnector,
        };

        let db = create_test_db().await;
        let client = Arc::new(MockMintConnector::new());
        client.mint_info.lock().unwrap().time = None;
        client.enable_mint_signing();
        let keyset_id = client.keysets.lock().unwrap()[0].id;
        db.increment_keyset_counter(&keyset_id, 10).await.unwrap();
        let seed = [7; 64];
        stage_restore_proof(&client, &seed, keyset_id, 12);
        client.set_check_state_response(Err(Error::Timeout));
        let wallet = create_test_wallet_with_mock_seed(db.clone(), client, seed).await;
        assert!(matches!(
            wallet
                .restore_with_opts(
                    NUT13Options::new(4, 1)
                        .unwrap()
                        .with_start(RestoreStart::Lookback(0)),
                )
                .await,
            Err(Error::Timeout)
        ));
        assert_eq!(
            db.increment_keyset_counter(&keyset_id, 0).await.unwrap(),
            10
        );
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);
    }

    #[tokio::test]
    async fn restore_rejects_invalid_options_before_scanning() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, MockMintConnector,
        };

        let client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(create_test_db().await, client.clone()).await;
        for (batch_size, max_gap) in [(0, 1), (1, 0)] {
            assert!(matches!(
                wallet
                    .restore_with_opts(NUT13Options {
                        batch_size,
                        max_gap,
                        start: RestoreStart::Lookback(0),
                    })
                    .await,
                Err(Error::InvalidNut13Options { .. })
            ));
        }
        assert!(client.restore_requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn restore_accepts_exhausted_u32_max_keyset_index() {
        use crate::nuts::{Keys, RestoreResponse};
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, test_keyset, MockMintConnector,
        };

        let db = create_test_db().await;
        let client = Arc::new(MockMintConnector::new());
        client.mint_info.lock().unwrap().time = None;
        client.enable_mint_signing();

        let signing_key = SecretKey::from_slice(&[1; 32]).unwrap();
        let v2_keys = Keys::new(BTreeMap::from([(
            Amount::from(1),
            signing_key.public_key(),
        )]));
        let mut exhausted = test_keyset();
        exhausted.keys = v2_keys.clone();
        exhausted.id = Id::v2_from_data(
            &v2_keys,
            &exhausted.unit,
            exhausted.input_fee_ppk,
            exhausted.final_expiry,
        );
        let mut active = test_keyset();
        active.active = Some(true);
        *client.keysets.lock().unwrap() = vec![exhausted.clone(), active.clone()];

        let seed = [7; 64];
        let wallet = create_test_wallet_with_mock_seed(db.clone(), client.clone(), seed).await;
        let ordered = wallet.keysets(Default::default()).await.unwrap();
        let empty = || {
            Ok(RestoreResponse {
                outputs: vec![],
                signatures: vec![],
            })
        };

        // Recovering a signature at u32::MAX - 1 reports next_keyset_indices[exhausted] == u32::MAX.
        {
            let premint =
                PreMintSecrets::restore_batch(exhausted.id, &seed, u32::MAX - 1, u32::MAX).unwrap();
            let outputs = premint.blinded_messages();
            let sig = BlindSignature {
                amount: Amount::from(1),
                keyset_id: exhausted.id,
                c: crate::dhke::sign_message(&signing_key, &outputs[0].blinded_secret).unwrap(),
                dleq: None,
            };
            let y = crate::dhke::hash_to_curve(premint.secrets[0].secret.as_bytes()).unwrap();
            client
                .proof_states
                .lock()
                .unwrap()
                .insert(y, State::Unspent);

            let mut responses = client.restore_responses.lock().unwrap();
            for ks in &ordered {
                if ks.id == exhausted.id {
                    responses.push_back(Ok(RestoreResponse {
                        outputs: outputs.clone(),
                        signatures: vec![sig.clone()],
                    }));
                } else {
                    responses.push_back(empty());
                }
            }
        }

        let opts = NUT13Options::new(4, 1).unwrap();
        let first_pass =
            wallet
                .restore_with_opts(opts.clone().with_start(RestoreStart::KeysetIndices(
                    HashMap::from([(exhausted.id, u32::MAX - 1), (active.id, 0)]),
                )))
                .await
                .unwrap();
        assert_eq!(first_pass.unspent, Amount::from(1));
        assert_eq!(
            first_pass.next_keyset_indices,
            HashMap::from([(exhausted.id, u32::MAX), (active.id, 0)])
        );
        assert_eq!(
            db.increment_keyset_counter(&exhausted.id, 0).await.unwrap(),
            u32::MAX
        );

        // Passing the reported map (containing u32::MAX) back into KeysetIndices
        // must succeed, skip the exhausted keyset, and still scan the other keyset.
        client.restore_requests.lock().unwrap().clear();
        client.restore_responses.lock().unwrap().push_back(empty());
        let resumed = wallet
            .restore_with_opts(
                opts.with_start(RestoreStart::KeysetIndices(first_pass.next_keyset_indices)),
            )
            .await
            .unwrap();
        assert_eq!(
            resumed.next_keyset_indices,
            HashMap::from([(exhausted.id, u32::MAX), (active.id, 0)])
        );
        let requests = client.restore_requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].outputs[0].keyset_id, active.id);
    }

    #[tokio::test]
    async fn restore_rejects_unknown_keyset_indices_before_scanning() {
        use crate::nuts::Keys;
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_keyset, MockMintConnector,
        };

        let client = Arc::new(MockMintConnector::new());
        client.mint_info.lock().unwrap().time = None;
        let first = test_keyset();
        let mut other_unit = first.clone();
        other_unit.keys = Keys::new(BTreeMap::from([(
            Amount::from(1),
            SecretKey::from_slice(&[3; 32]).unwrap().public_key(),
        )]));
        other_unit.id = Id::v1_from_keys(&other_unit.keys);
        other_unit.unit = CurrencyUnit::Usd;
        *client.keysets.lock().unwrap() = vec![first.clone(), other_unit.clone()];
        let wallet = create_test_wallet_with_mock(create_test_db().await, client.clone()).await;

        let unknown_id = Id::from_str("00ffffffffffffff").unwrap();
        for bad_id in [unknown_id, other_unit.id] {
            let err = wallet
                .restore_with_opts(
                    NUT13Options::new(4, 1)
                        .unwrap()
                        .with_start(RestoreStart::KeysetIndices(HashMap::from([(bad_id, 5)]))),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, Error::KeysetUnknown(id) if id == bad_id),
                "expected KeysetUnknown({bad_id}), got {err:?}"
            );
        }
        assert!(client.restore_requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn restore_reports_next_keyset_indices_and_resumes_after_interruption() {
        use crate::nuts::{Keys, RestoreResponse};
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, test_keyset, MockMintConnector,
        };

        let db = create_test_db().await;
        let client = Arc::new(MockMintConnector::new());
        client.mint_info.lock().unwrap().time = None;
        client.enable_mint_signing();

        let first = test_keyset();
        let second_key = SecretKey::from_slice(&[2; 32]).unwrap();
        let mut second = first.clone();
        second.keys = Keys::new(BTreeMap::from([(Amount::from(1), second_key.public_key())]));
        second.id = Id::v1_from_keys(&second.keys);
        second.active = Some(false);
        *client.keysets.lock().unwrap() = vec![first.clone(), second.clone()];

        let seed = [7; 64];
        let opts = NUT13Options::new(4, 2).unwrap();

        let make_response = |keyset_id: Id, signing_key: &SecretKey, index: u32| {
            let premint =
                PreMintSecrets::restore_batch(keyset_id, &seed, index, index + 1).unwrap();
            let outputs = premint.blinded_messages();
            let signature = BlindSignature {
                amount: Amount::from(1),
                keyset_id,
                c: crate::dhke::sign_message(signing_key, &outputs[0].blinded_secret).unwrap(),
                dleq: None,
            };
            let y = crate::dhke::hash_to_curve(premint.secrets[0].secret.as_bytes()).unwrap();
            (
                RestoreResponse {
                    outputs,
                    signatures: vec![signature],
                },
                y,
            )
        };

        let first_key = SecretKey::from_slice(&[1; 32]).unwrap();
        let (first_resp, first_y) = make_response(first.id, &first_key, 2);
        let (second_resp_0, second_y_0) = make_response(second.id, &second_key, 1);
        let (second_resp_2, second_y_2) = make_response(second.id, &second_key, 10);

        {
            let mut states = client.proof_states.lock().unwrap();
            states.insert(first_y, State::Unspent);
            states.insert(second_y_0, State::Unspent);
            states.insert(second_y_2, State::Unspent);
        }

        // First run:
        // - keyset `first`: batch [0..4) finds proof at 2, then 2 empty batches -> completed (next = 3)
        // - keyset `second`: batch [0..4) finds proof at 1, batch [4..8) empty, batch [8..12) times out!
        // Note: keysets() iterates HashMap values in arbitrary order, so run with `first` and `second`
        // tracked via captured requests; to keep test deterministic across map order, stage responses
        // according to the order `wallet.keysets()` returns.
        let wallet = create_test_wallet_with_mock_seed(db.clone(), client.clone(), seed).await;
        let ordered_keysets = wallet.keysets(Default::default()).await.unwrap();
        let (k0, k1) = (ordered_keysets[0].id, ordered_keysets[1].id);
        let (k0_resp, k1_resp_0, k1_resp_2) = if k0 == first.id {
            (first_resp, second_resp_0, second_resp_2)
        } else {
            let (a, ya) = make_response(second.id, &second_key, 2);
            let (b0, yb0) = make_response(first.id, &first_key, 1);
            let (b2, yb2) = make_response(first.id, &first_key, 10);
            let mut states = client.proof_states.lock().unwrap();
            states.insert(ya, State::Unspent);
            states.insert(yb0, State::Unspent);
            states.insert(yb2, State::Unspent);
            (a, b0, b2)
        };
        let empty = || {
            Ok(RestoreResponse {
                outputs: vec![],
                signatures: vec![],
            })
        };
        {
            let mut responses = client.restore_responses.lock().unwrap();
            // k0: [0..4) proof@2, [4..8) empty, [8..12) empty -> done (next = 3)
            responses.push_back(Ok(k0_resp));
            responses.push_back(empty());
            responses.push_back(empty());
            // k1: [0..4) proof@1, [4..8) empty (gap=1), [8..12) timeout!
            responses.push_back(Ok(k1_resp_0));
            responses.push_back(empty());
            responses.push_back(Err(Error::Timeout));
        }

        let err = wallet.restore_with_opts(opts.clone()).await.unwrap_err();
        let partial = match err {
            Error::RestoreInterrupted { partial, source } => {
                assert!(matches!(*source, Error::Timeout));
                partial
            }
            other => panic!("expected RestoreInterrupted, got {other:?}"),
        };
        assert_eq!(partial.unspent, Amount::from(2));
        assert_eq!(
            partial.next_keyset_indices,
            HashMap::from([(k0, 3), (k1, 8)])
        );

        // Resume using partial.next_keyset_indices:
        // - k0 starts at 3: 2 empty batches -> done (next = 3)
        // - k1 starts at 8: batch [8..12) finds proof@10, then 2 empty batches -> done (next = 11)
        client.restore_requests.lock().unwrap().clear();
        {
            let mut responses = client.restore_responses.lock().unwrap();
            responses.push_back(empty());
            responses.push_back(empty());
            responses.push_back(Ok(k1_resp_2));
            responses.push_back(empty());
            responses.push_back(empty());
        }
        // Clear any check_state override so `proof_states` map is used.
        *client.check_state_response.lock().unwrap() = None;

        let resumed = wallet
            .restore_with_opts(
                opts.with_start(RestoreStart::KeysetIndices(partial.next_keyset_indices)),
            )
            .await
            .unwrap();
        assert_eq!(resumed.unspent, Amount::from(1));
        assert_eq!(
            resumed.next_keyset_indices,
            HashMap::from([(k0, 3), (k1, 11)])
        );
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(3));

        // Verify resumed scan started k0 at 3 (re-probing its gap tail) and k1 at 8 (failed batch).
        let requests = client.restore_requests.lock().unwrap();
        assert_eq!(requests.len(), 5);
        assert_eq!(
            requests[0].outputs,
            PreMintSecrets::restore_batch(k0, &seed, 3, 7)
                .unwrap()
                .blinded_messages()
        );
        assert_eq!(
            requests[2].outputs,
            PreMintSecrets::restore_batch(k1, &seed, 8, 12)
                .unwrap()
                .blinded_messages()
        );
    }

    #[tokio::test]
    async fn restore_atomic_counter_advance_does_not_over_increment_under_concurrency() {
        use crate::nuts::RestoreResponse;
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, MockMintConnector,
        };

        let db = create_test_db().await;
        let client = Arc::new(MockMintConnector::new());
        client.mint_info.lock().unwrap().time = None;
        client.enable_mint_signing();
        let keyset_id = client.keysets.lock().unwrap()[0].id;
        // 1) Initial DB counter is 50.
        db.increment_keyset_counter(&keyset_id, 50).await.unwrap();

        let seed = [7; 64];
        // Batch [50..70) recovers proof at index 69 (next_counter = 70).
        stage_restore_proof(&client, &seed, keyset_id, 69);
        client
            .restore_responses
            .lock()
            .unwrap()
            .push_back(Ok(RestoreResponse {
                outputs: vec![],
                signatures: vec![],
            }));

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *client.post_restore_pause.lock().unwrap() = Some((entered.clone(), release.clone()));

        let wallet = create_test_wallet_with_mock_seed(db.clone(), client.clone(), seed).await;
        let restore_task = tokio::spawn(async move {
            wallet
                .restore_with_opts(
                    NUT13Options::new(20, 1)
                        .unwrap()
                        .with_start(RestoreStart::Lookback(0)),
                )
                .await
        });

        // 2) While restore is paused mid-batch after reading counter=50,
        //    a concurrent operation advances the DB counter to 70.
        entered.notified().await;
        assert_eq!(
            db.increment_keyset_counter(&keyset_id, 20).await.unwrap(),
            70
        );
        release.notify_one();

        // 3) Restore finishes batch up to 69 (next_counter=70) and must leave
        //    the counter at 70 rather than adding 20 again to reach 90.
        let restored = restore_task.await.unwrap().unwrap();
        assert_eq!(restored.unspent, Amount::from(1));
        assert_eq!(
            restored.next_keyset_indices,
            HashMap::from([(keyset_id, 70)])
        );
        assert_eq!(
            db.increment_keyset_counter(&keyset_id, 0).await.unwrap(),
            70
        );
    }

    #[tokio::test]
    async fn restore_rejects_invalid_returned_signatures() {
        use crate::nuts::nut12::BlindSignatureDleq;
        use crate::nuts::RestoreResponse;
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, test_keyset_id, test_mint_info,
            MockMintConnector,
        };

        for case in ["keyset", "dleq", "length"] {
            let seed = [7; 64];
            let keyset_id = test_keyset_id();
            let premint = PreMintSecrets::restore_batch(keyset_id, &seed, 0, 1).unwrap();
            let mut signature = BlindSignature {
                amount: Amount::from(1),
                keyset_id,
                c: SecretKey::generate().public_key(),
                dleq: None,
            };
            match case {
                "keyset" => signature.keyset_id = Id::from_str("0011223344556677").unwrap(),
                "dleq" => {
                    signature.dleq = Some(BlindSignatureDleq {
                        e: SecretKey::generate(),
                        s: SecretKey::generate(),
                    });
                }
                _ => (),
            }
            let db = create_test_db().await;
            let client = Arc::new(MockMintConnector::new());
            client.reset_default_mint_state();
            let mut mint_info = test_mint_info();
            mint_info.time = None;
            client.set_mint_info_response(Ok(mint_info));
            client._set_restore_response(Ok(RestoreResponse {
                outputs: premint.blinded_messages(),
                signatures: if case == "length" {
                    vec![]
                } else {
                    vec![signature]
                },
            }));
            let wallet = create_test_wallet_with_mock_seed(db, client, seed).await;
            let result = wallet
                .restore_with_opts(NUT13Options::new(1, 1).unwrap())
                .await;
            match case {
                "dleq" => assert!(
                    matches!(result, Err(Error::CouldNotVerifyDleq)),
                    "{result:?}"
                ),
                _ => assert!(
                    matches!(&result, Err(Error::InvalidMintResponse(message)) if message.contains(case)),
                    "{case}: {result:?}"
                ),
            }
            assert!(wallet.get_unspent_proofs().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn restore_rejects_unspent_amount_overflow() {
        use crate::nuts::{CheckStateResponse, Keys, ProofState, RestoreResponse};
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, test_mint_info, MockMintConnector,
        };

        let seed = [7; 64];
        let max_key = SecretKey::from_slice(&[1; 32]).expect("valid secret key");
        let one_key = SecretKey::from_slice(&[2; 32]).expect("valid secret key");
        let keys = Keys::new(BTreeMap::from([
            (Amount::from(1), one_key.public_key()),
            (Amount::from(u64::MAX), max_key.public_key()),
        ]));
        let keyset_id = Id::v1_from_keys(&keys);
        let keyset = KeySet {
            id: keyset_id,
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        let premint_secrets = PreMintSecrets::restore_batch(keyset_id, &seed, 0, 2)
            .expect("restore secrets should derive");
        let outputs = premint_secrets.blinded_messages();
        let signatures = vec![
            BlindSignature {
                amount: Amount::from(u64::MAX),
                keyset_id,
                c: crate::dhke::sign_message(&max_key, &outputs[0].blinded_secret)
                    .expect("blind signature should be valid"),
                dleq: None,
            },
            BlindSignature {
                amount: Amount::from(1),
                keyset_id,
                c: crate::dhke::sign_message(&one_key, &outputs[1].blinded_secret)
                    .expect("blind signature should be valid"),
                dleq: None,
            },
        ];
        let states = premint_secrets
            .secrets
            .iter()
            .map(|premint| {
                ProofState::from((
                    crate::dhke::hash_to_curve(premint.secret.as_bytes())
                        .expect("proof Y should derive"),
                    State::Unspent,
                ))
            })
            .collect();

        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_active_keyset(keyset);
        let mut mint_info = test_mint_info();
        mint_info.time = None;
        mock_client.set_mint_info_response(Ok(mint_info));
        mock_client._set_restore_response(Ok(RestoreResponse {
            outputs,
            signatures,
        }));
        mock_client.set_check_state_response(Ok(CheckStateResponse { states }));
        let wallet = create_test_wallet_with_mock_seed(db, mock_client, seed).await;

        let result = wallet
            .restore_with_opts(NUT13Options::new(2, 1).expect("valid restore options"))
            .await;

        assert!(
            matches!(result, Err(Error::AmountOverflow)),
            "expected amount overflow, got {result:?}"
        );
    }
    /// Mint-side data for restore tests: a keyset with keys for 1 and 2, and
    /// valid signatures for the first two deterministic outputs of `seed`,
    /// worth 1 and 2.
    fn restore_fixture(
        seed: &[u8; 64],
    ) -> (
        KeySet,
        Vec<BlindedMessage>,
        Vec<BlindSignature>,
        Vec<PublicKey>,
    ) {
        let one_key = SecretKey::from_slice(&[1; 32]).expect("valid secret key");
        let two_key = SecretKey::from_slice(&[2; 32]).expect("valid secret key");
        let keys = crate::nuts::Keys::new(BTreeMap::from([
            (Amount::from(1), one_key.public_key()),
            (Amount::from(2), two_key.public_key()),
        ]));
        let keyset_id = Id::v1_from_keys(&keys);
        let keyset = KeySet {
            id: keyset_id,
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        let premint_secrets = PreMintSecrets::restore_batch(keyset_id, seed, 0, 2)
            .expect("restore secrets should derive");
        let outputs = premint_secrets.blinded_messages();
        let signatures = [(1, &one_key), (2, &two_key)]
            .into_iter()
            .zip(&outputs)
            .map(|((amount, key), output)| BlindSignature {
                amount: Amount::from(amount),
                keyset_id,
                c: crate::dhke::sign_message(key, &output.blinded_secret)
                    .expect("blind signature should be valid"),
                dleq: None,
            })
            .collect();
        let ys = premint_secrets
            .secrets
            .iter()
            .map(|premint| {
                crate::dhke::hash_to_curve(premint.secret.as_bytes())
                    .expect("proof Y should derive")
            })
            .collect();
        (keyset, outputs, signatures, ys)
    }

    /// Stage one restore scan: a single batch returning the given proofs,
    /// followed by an empty batch that ends the scan.
    fn stage_restore_scan(
        client: &MockMintConnector,
        outputs: &[BlindedMessage],
        signatures: &[BlindSignature],
        states: Vec<crate::nuts::ProofState>,
    ) {
        client.push_restore_response(Ok(crate::nuts::RestoreResponse {
            outputs: outputs.to_vec(),
            signatures: signatures.to_vec(),
        }));
        client.push_restore_response(Ok(crate::nuts::RestoreResponse {
            outputs: vec![],
            signatures: vec![],
        }));
        client.set_check_state_response(Ok(crate::nuts::CheckStateResponse { states }));
    }

    async fn restore_test_wallet(
        seed: [u8; 64],
        keyset: KeySet,
    ) -> (Wallet, Arc<MockMintConnector>) {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, test_mint_info,
        };

        let client = Arc::new(MockMintConnector::new());
        client.set_active_keyset(keyset);
        let mut mint_info = test_mint_info();
        mint_info.time = None;
        client.set_mint_info_response(Ok(mint_info));
        let wallet =
            create_test_wallet_with_mock_seed(create_test_db().await, client.clone(), seed).await;
        (wallet, client)
    }

    #[tokio::test]
    async fn restore_reports_newly_added_amounts_and_zero_on_repeat() {
        use crate::nuts::ProofState;

        let seed = [7; 64];
        let (keyset, outputs, signatures, ys) = restore_fixture(&seed);
        let states = || {
            vec![
                ProofState::from((ys[0], State::Unspent)),
                ProofState::from((ys[1], State::Pending)),
            ]
        };
        let (wallet, client) = restore_test_wallet(seed, keyset).await;
        let opts = || NUT13Options::new(2, 1).expect("valid restore options");

        // Empty wallet: everything found is newly added.
        stage_restore_scan(&client, &outputs, &signatures, states());
        let first = wallet.restore_with_opts(opts()).await.unwrap();
        assert_eq!(first.unspent, Amount::from(1));
        assert_eq!(first.pending, Amount::from(2));
        assert_eq!(first.newly_added_unspent, Amount::from(1));
        assert_eq!(first.newly_added_pending, Amount::from(2));

        // Populated wallet: the scan totals stay the same, nothing is new.
        stage_restore_scan(&client, &outputs, &signatures, states());
        let repeat = wallet.restore_with_opts(opts()).await.unwrap();
        assert_eq!(repeat.unspent, Amount::from(1));
        assert_eq!(repeat.pending, Amount::from(2));
        assert_eq!(repeat.newly_added_unspent, Amount::ZERO);
        assert_eq!(repeat.newly_added_pending, Amount::ZERO);
    }

    #[tokio::test]
    async fn restore_retry_after_partial_restore_reports_only_new_proofs() {
        use crate::nuts::{CheckStateResponse, ProofState, RestoreResponse};

        let seed = [7; 64];
        let (keyset, outputs, signatures, ys) = restore_fixture(&seed);
        let (wallet, client) = restore_test_wallet(seed, keyset).await;

        // Partial restore: the first batch stores the proof worth 1, then the
        // mint fails on the next batch.
        client.push_restore_response(Ok(RestoreResponse {
            outputs: outputs[..1].to_vec(),
            signatures: signatures[..1].to_vec(),
        }));
        client.push_restore_response(Err(Error::InvalidMintResponse(
            "mint unavailable".to_string(),
        )));
        client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState::from((ys[0], State::Unspent))],
        }));
        let partial = wallet
            .restore_with_opts(NUT13Options::new(1, 1).expect("valid restore options"))
            .await;
        assert!(partial.is_err(), "expected partial restore to fail");
        assert_eq!(
            wallet.get_unspent_proofs().await.unwrap().len(),
            1,
            "first batch should have been stored before the failure"
        );

        // Retry: both proofs are found, only the proof worth 2 is new.
        stage_restore_scan(
            &client,
            &outputs,
            &signatures,
            vec![
                ProofState::from((ys[0], State::Unspent)),
                ProofState::from((ys[1], State::Unspent)),
            ],
        );
        let retry = wallet
            .restore_with_opts(NUT13Options::new(2, 1).expect("valid restore options"))
            .await
            .unwrap();
        assert_eq!(retry.unspent, Amount::from(3));
        assert_eq!(retry.newly_added_unspent, Amount::from(2));
        assert_eq!(retry.newly_added_pending, Amount::ZERO);
    }

    #[tokio::test]
    async fn prefetched_proofs_fee_supports_keyset_info_without_keys() {
        use crate::nuts::KeySetInfo;
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_keyset, test_mint_url,
            MockMintConnector,
        };

        let db = create_test_db().await;
        db.add_mint(test_mint_url(), None).await.unwrap();
        let active = test_keyset();
        let inactive_id: Id = "001711afb1de20cb".parse().unwrap();
        db.add_mint_keysets(
            test_mint_url(),
            vec![
                KeySetInfo {
                    id: active.id,
                    unit: active.unit.clone(),
                    active: true,
                    input_fee_ppk: 100,
                    final_expiry: None,
                },
                KeySetInfo {
                    id: inactive_id,
                    unit: active.unit.clone(),
                    active: false,
                    input_fee_ppk: 1500,
                    final_expiry: None,
                },
            ],
        )
        .await
        .unwrap();
        db.add_keys(active.clone()).await.unwrap();
        let wallet = create_test_wallet_with_mock(db, Arc::new(MockMintConnector::new())).await;
        let keysets = wallet.keysets(KeysetLoadPolicy::CacheOnly).await.unwrap();
        assert_eq!(keysets.len(), 1);
        assert_eq!(keysets[0].id, active.id);

        let metadata = wallet
            .metadata_cache
            .load_cached(&wallet.localstore)
            .await
            .unwrap();
        assert!(!metadata.keys.contains_key(&inactive_id));
        let counts = HashMap::from([(active.id, 2), (inactive_id, 3)]);
        let prefetched = metadata.proofs_fee(&counts).unwrap();
        assert_eq!(prefetched.total, Amount::from(5));
        assert_eq!(
            prefetched,
            wallet.get_proofs_fee_by_count(counts).await.unwrap()
        );

        let unknown_id: Id = "00ffffffffffffff".parse().unwrap();
        let unknown = HashMap::from([(unknown_id, 1)]);
        assert!(matches!(
            metadata.proofs_fee(&unknown),
            Err(Error::UnknownKeySet)
        ));
        assert!(matches!(
            wallet.get_proofs_fee_by_count(unknown).await,
            Err(Error::UnknownKeySet)
        ));
        assert!(matches!(
            metadata.proofs_fee(&HashMap::from([(inactive_id, u64::MAX)])),
            Err(Error::AmountOverflow)
        ));
    }

    #[tokio::test]
    async fn get_keyset_count_fee_rejects_amount_overflow() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_keyset, MockMintConnector,
        };

        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        let mut keyset = test_keyset();
        keyset.input_fee_ppk = u64::MAX / 2;
        let keyset_id = keyset.id;
        mock_client.set_active_keyset(keyset);
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        let result = wallet.get_keyset_count_fee(&keyset_id, 3).await;

        assert!(matches!(result, Err(Error::AmountOverflow)));
    }
}
