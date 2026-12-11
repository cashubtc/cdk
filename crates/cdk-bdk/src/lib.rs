//! CDK onchain backend using BDK

#![doc = include_str!("../README.md")]

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use std::{fmt, fs};

use async_trait::async_trait;
use bdk_wallet::bitcoin::Network;
use bdk_wallet::keys::bip39::Mnemonic;
use bdk_wallet::keys::{DerivableKey, ExtendedKey};
use bdk_wallet::rusqlite::{Connection, OpenFlags};
use bdk_wallet::template::Bip84;
use bdk_wallet::{ChangeSet, KeychainKind, Wallet};
use cdk_common::amount::MSAT_IN_SAT;
use cdk_common::common::FeeReserve;
use cdk_common::database::KVStore;
use cdk_common::nuts::nut30::MeltQuoteOnchainFeeOption;
use cdk_common::payment::{
    CreateIncomingPaymentResponse, Event, IncomingPaymentOptions, MakePaymentResponse, MintPayment,
    OnchainSettings, OutgoingPaymentOptions, PaymentIdentifier, PaymentQuoteResponse,
    SettingsResponse, WaitPaymentResponse,
};
use cdk_common::{Amount, CurrencyUnit, MeltQuoteState};
use futures::Stream;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::BroadcastStream;
use tokio_util::sync::CancellationToken;

pub use crate::chain::{
    BitcoinRpcConfig, BroadcastErrorKind, BroadcastFailure, BroadcastOutcome, ChainSource,
    ChainSourceKind, ElectrumConfig, EsploraConfig, DEFAULT_CHAIN_REQUEST_TIMEOUT_SECS,
    DEFAULT_ESPLORA_MAX_RETRIES, MAX_CHAIN_REQUEST_TIMEOUT_SECS, MAX_ESPLORA_MAX_RETRIES,
    MAX_ESPLORA_PARALLEL_REQUESTS,
};
pub use crate::error::Error;
pub use crate::federation::{
    FederatedBdkLocalConfig, FederatedBdkWallet, FederatedBlockMembership,
    FederatedChainSourceDescriptor, FederatedChainSourceScope, FederatedTransactionConfirmation,
    FederatedWalletConfig, FederatedWalletKeychain, FederatedWalletOutput,
    FederatedWalletReadiness, FederatedWalletScope, FederatedWalletSyncHealth,
    FederatedWalletSyncStatus,
};
pub use crate::storage::{BdkStorage, FinalizedReceiveIntentRecord, FinalizedSendIntentRecord};
pub use crate::types::{
    BatchConfig, FeeEstimationConfig, PaymentMetadata, PaymentTier, SyncConfig,
    DEFAULT_TARGET_BLOCK_TIME_SECS,
};
pub use crate::wallet_engine::{BdkWalletEngine, DescriptorConfig};

pub use cdk_bitcoin_wallet::{chain, federation, wallet_engine, Error as WalletError};
pub mod error;
pub(crate) mod fee;
pub mod receive;
pub(crate) mod recovery;
pub mod send;
pub mod storage;
pub(crate) mod sync;
pub mod types;
pub(crate) mod util;
pub mod wallet_info;

pub use crate::wallet_info::{
    WalletAddress, WalletBalance, WalletKeychain, WalletPage, WalletTransaction,
    WalletTransactionInput, WalletTransactionOutput,
};

const MAX_RECEIVE_ADDRESS_RESERVATION_ATTEMPTS: usize = 100;

/// Verify that an existing BDK wallet is present and belongs to the configured
/// mnemonic and network without modifying its database.
pub fn validate_existing_wallet(
    mnemonic: Mnemonic,
    network: Network,
    storage_dir_path: &Path,
) -> Result<(), Error> {
    let wallet_path = storage_dir_path.join("bdk_wallet/bdk_wallet.sqlite");
    match fs::metadata(&wallet_path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(Error::ExistingWalletNotInitialized { path: wallet_path }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::ExistingWalletMissing { path: wallet_path });
        }
        Err(error) => return Err(Error::Io(error)),
    }

    let mut db = Connection::open_with_flags(&wallet_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let has_wallet_table = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'bdk_wallet')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !has_wallet_table {
        return Err(Error::ExistingWalletNotInitialized { path: wallet_path });
    }

    let changeset = {
        let transaction = db.transaction()?;
        ChangeSet::from_sqlite(&transaction)?
    };

    let xkey: ExtendedKey = mnemonic.into_extended_key()?;
    let xprv = xkey.into_xprv(network.into()).ok_or(Error::Path)?;
    let descriptor = Bip84(xprv, KeychainKind::External);
    let change_descriptor = Bip84(xprv, KeychainKind::Internal);
    let wallet = Wallet::load()
        .descriptor(KeychainKind::External, Some(descriptor))
        .descriptor(KeychainKind::Internal, Some(change_descriptor))
        .check_network(network)
        .load_wallet_no_persist(changeset)
        .map_err(|e| Error::Wallet(e.to_string()))?;

    match wallet {
        Some(_) => Ok(()),
        None => Err(Error::ExistingWalletNotInitialized { path: wallet_path }),
    }
}

pub(crate) struct BackgroundTasks {
    pub(crate) cancel: CancellationToken,
    pub(crate) sync: JoinHandle<()>,
    pub(crate) batch: JoinHandle<()>,
}

struct PaymentEventStream {
    receiver: BroadcastStream<Event>,
    cancel: Pin<Box<dyn Future<Output = ()> + Send + 'static>>,
    is_active: Arc<AtomicBool>,
}

impl Stream for PaymentEventStream {
    type Item = Event;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        if this.cancel.as_mut().poll(cx).is_ready() {
            this.is_active.store(false, Ordering::SeqCst);
            return Poll::Ready(None);
        }

        loop {
            match Pin::new(&mut this.receiver).poll_next(cx) {
                Poll::Ready(Some(Ok(event))) => return Poll::Ready(Some(event)),
                Poll::Ready(Some(Err(err))) => {
                    tracing::warn!(
                        "cdk-bdk payment event subscriber lagged or errored: {}",
                        err
                    );
                }
                Poll::Ready(None) => {
                    this.is_active.store(false, Ordering::SeqCst);
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl Drop for PaymentEventStream {
    fn drop(&mut self) {
        self.is_active.store(false, Ordering::SeqCst);
    }
}

/// Configuration required to construct a [`CdkBdk`] payment backend.
pub struct CdkBdkConfig {
    /// BIP39 mnemonic controlling the on-chain wallet.
    pub mnemonic: Mnemonic,
    /// Bitcoin network enforced by the wallet.
    pub network: Network,
    /// Local chain source used for sync, fees, and broadcast.
    pub chain_source: ChainSource,
    /// Directory containing the persisted BDK SQLite database.
    pub storage_dir_path: String,
    /// Fee reserve configuration for on-chain melts.
    pub fee_reserve: FeeReserve,
    /// KV store backing send/receive saga state.
    pub kv_store: Arc<dyn KVStore<Err = cdk_common::database::Error> + Send + Sync>,
    /// Optional send-batch configuration.
    pub batch_config: Option<BatchConfig>,
    /// Required on-chain confirmation depth.
    pub num_confs: u32,
    /// Minimum receive amount counted toward mint quotes, in satoshis.
    pub min_receive_amount_sat: u64,
    /// Minimum send amount accepted for melt quotes, in satoshis.
    pub min_send_amount_sat: u64,
    /// Sync loop interval in seconds.
    pub sync_interval_secs: u64,
    /// Optional background-task shutdown timeout in seconds.
    pub shutdown_timeout_secs: Option<u64>,
    /// Optional Bitcoin RPC sync chunking and lock-warning configuration.
    pub sync_config: Option<SyncConfig>,
}

impl fmt::Debug for CdkBdkConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CdkBdkConfig")
            .field("mnemonic", &"<redacted>")
            .field("network", &self.network)
            .field("chain_source", &self.chain_source)
            .field("num_confs", &self.num_confs)
            .field("min_receive_amount_sat", &self.min_receive_amount_sat)
            .field("min_send_amount_sat", &self.min_send_amount_sat)
            .field("sync_interval_secs", &self.sync_interval_secs)
            .finish_non_exhaustive()
    }
}

/// CDK onchain payment backend using BDK (Bitcoin Development Kit)
#[derive(Clone)]
pub struct CdkBdk {
    pub(crate) fee_reserve: FeeReserve,
    pub(crate) wait_invoice_cancel_token: CancellationToken,
    pub(crate) wait_invoice_is_active: Arc<AtomicBool>,
    pub(crate) payment_sender: tokio::sync::broadcast::Sender<Event>,
    pub(crate) tasks: Arc<Mutex<Option<BackgroundTasks>>>,
    pub(crate) shutdown_timeout: Duration,
    pub(crate) wallet_engine: BdkWalletEngine,
    pub(crate) storage: BdkStorage,
    pub(crate) network: Network,
    /// Batch processor configuration
    pub(crate) batch_config: BatchConfig,
    /// Notify handle to wake up the batch processor immediately
    pub(crate) batch_notify: Arc<Notify>,
    /// Number of confirmations required for on-chain payments
    pub(crate) num_confs: u32,
    /// Minimum on-chain receive amount that should count toward minting
    pub(crate) min_receive_amount_sat: u64,
    /// Minimum on-chain send amount accepted for melts
    pub(crate) min_send_amount_sat: u64,
    /// Sync interval in seconds
    pub(crate) sync_interval_secs: u64,
    /// Cache for fee rate estimation: Tier -> (sat_per_vb, timestamp)
    pub(crate) fee_rate_cache: Arc<Mutex<std::collections::HashMap<PaymentTier, (f64, u64)>>>,
}

impl CdkBdk {
    fn outgoing_payment_failure_response(
        unit: &CurrencyUnit,
        quote_id: &cdk_common::QuoteId,
        reason: impl fmt::Display,
    ) -> MakePaymentResponse {
        tracing::warn!(
            quote_id = %quote_id,
            "BDK rejected onchain payment before dispatch: {reason}"
        );
        MakePaymentResponse {
            payment_lookup_id: PaymentIdentifier::QuoteId(quote_id.clone()),
            payment_proof: None,
            status: MeltQuoteState::Failed,
            total_spent: Amount::new(0, unit.clone()),
        }
    }

    fn ensure_supported_payment_unit(
        unit: &CurrencyUnit,
    ) -> Result<(), cdk_common::payment::Error> {
        match unit {
            CurrencyUnit::Sat | CurrencyUnit::Msat => Ok(()),
            _ => Err(cdk_common::payment::Error::UnsupportedUnit),
        }
    }

    fn ensure_amount_unit(unit: &CurrencyUnit, amount: &Amount<CurrencyUnit>) -> Result<(), Error> {
        if amount.unit() != unit {
            return Err(Error::AmountUnitMismatch {
                expected: unit.clone(),
                actual: amount.unit().clone(),
            });
        }

        Ok(())
    }

    fn payment_amount_to_sat(
        unit: &CurrencyUnit,
        amount: &Amount<CurrencyUnit>,
    ) -> Result<u64, Error> {
        Self::ensure_amount_unit(unit, amount)?;

        if unit == &CurrencyUnit::Msat && !amount.value().is_multiple_of(MSAT_IN_SAT) {
            return Err(Error::FractionalSatoshiAmount {
                amount_msat: amount.value(),
            });
        }

        amount.to_sat().map_err(Error::from)
    }

    fn fee_limit_to_sat(unit: &CurrencyUnit, amount: &Amount<CurrencyUnit>) -> Result<u64, Error> {
        Self::ensure_amount_unit(unit, amount)?;
        amount.to_sat().map_err(Error::from)
    }

    pub(crate) fn validate_send_amount_against_dust(
        &self,
        address: &str,
        amount_sat: u64,
    ) -> Result<(), Error> {
        let address = bdk_wallet::bitcoin::Address::from_str(address)
            .map_err(|e| Error::Wallet(e.to_string()))?
            .require_network(self.network)
            .map_err(|e| Error::Wallet(e.to_string()))?;

        let dust_limit = bdk_wallet::bitcoin::TxOut::minimal_non_dust(address.script_pubkey())
            .value
            .to_sat();

        if amount_sat < dust_limit {
            return Err(Error::DustOutput {
                amount: amount_sat,
                dust_limit,
            });
        }

        Ok(())
    }

    pub(crate) fn validate_send_amount(&self, address: &str, amount_sat: u64) -> Result<(), Error> {
        self.validate_send_amount_against_dust(address, amount_sat)?;

        if amount_sat < self.min_send_amount_sat {
            return Err(Error::AmountBelowMinimumSend {
                amount: amount_sat,
                min: self.min_send_amount_sat,
            });
        }

        Ok(())
    }

    pub(crate) fn should_ignore_receive_amount(&self, amount_sat: u64) -> bool {
        amount_sat < self.min_receive_amount_sat
    }

    /// Return `true` when the wallet knows about the transaction and it
    /// satisfies the configured confirmation threshold.
    pub(crate) async fn txid_has_required_confirmations(
        &self,
        txid_str: &str,
        intent_kind: &str,
        intent_id: &str,
    ) -> bool {
        let Ok(parsed_txid) = bdk_wallet::bitcoin::Txid::from_str(txid_str) else {
            tracing::warn!(
                intent_kind,
                intent_id,
                txid = txid_str,
                "Could not parse txid during confirmation check"
            );
            return false;
        };

        self.wallet_engine
            .transaction_has_confirmations(parsed_txid, self.num_confs)
            .await
    }

    /// Create a new [`CdkBdk`] instance from a structured configuration.
    pub fn from_config(config: CdkBdkConfig) -> Result<Self, Error> {
        let CdkBdkConfig {
            mnemonic,
            network,
            chain_source,
            storage_dir_path,
            fee_reserve,
            kv_store,
            batch_config,
            num_confs,
            min_receive_amount_sat,
            min_send_amount_sat,
            sync_interval_secs,
            shutdown_timeout_secs,
            sync_config,
        } = config;
        chain_source.validate()?;
        let xkey: ExtendedKey = mnemonic.into_extended_key()?;
        let xprv = xkey.into_xprv(network.into()).ok_or(Error::Path)?;

        let descriptor = Bip84(xprv, KeychainKind::External);
        let change_descriptor = Bip84(xprv, KeychainKind::Internal);
        let wallet_engine = BdkWalletEngine::open_local_signing(
            descriptor,
            change_descriptor,
            chain_source,
            std::path::Path::new(&storage_dir_path).join("bdk_wallet"),
            network,
        )?
        .with_sync_config(sync_config.unwrap_or_default())?;

        let batch_config = batch_config.unwrap_or_default();
        if batch_config.poll_interval.is_zero() {
            return Err(Error::InvalidConfig(
                "batch_config.poll_interval must be greater than zero".to_string(),
            ));
        }
        batch_config.validate().map_err(Error::InvalidConfig)?;

        if sync_interval_secs == 0 {
            return Err(Error::InvalidConfig(
                "sync_interval_secs must be greater than zero".to_string(),
            ));
        }

        let channel_capacity = batch_config.max_batch_size * 2 + 16;
        let (payment_sender, _) = tokio::sync::broadcast::channel(channel_capacity);

        Ok(Self {
            fee_reserve,
            wait_invoice_cancel_token: CancellationToken::new(),
            wait_invoice_is_active: Arc::new(AtomicBool::new(false)),
            payment_sender,
            tasks: Arc::new(Mutex::new(None)),
            shutdown_timeout: Duration::from_secs(shutdown_timeout_secs.unwrap_or(30)),
            wallet_engine,
            storage: BdkStorage::new(kv_store),
            network,
            batch_config,
            batch_notify: Arc::new(Notify::new()),
            num_confs,
            min_receive_amount_sat,
            min_send_amount_sat,
            sync_interval_secs,
            fee_rate_cache: Arc::new(Mutex::new(std::collections::HashMap::new())),
        })
    }

    /// Create a new CdkBdk instance
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mnemonic: Mnemonic,
        network: Network,
        chain_source: ChainSource,
        storage_dir_path: String,
        fee_reserve: FeeReserve,
        kv_store: Arc<dyn KVStore<Err = cdk_common::database::Error> + Send + Sync>,
        batch_config: Option<BatchConfig>,
        num_confs: u32,
        min_receive_amount_sat: u64,
        min_send_amount_sat: u64,
        sync_interval_secs: u64,
        shutdown_timeout_secs: Option<u64>,
        sync_config: Option<SyncConfig>,
    ) -> Result<Self, Error> {
        Self::from_config(CdkBdkConfig {
            mnemonic,
            network,
            chain_source,
            storage_dir_path,
            fee_reserve,
            kv_store,
            batch_config,
            num_confs,
            min_receive_amount_sat,
            min_send_amount_sat,
            sync_interval_secs,
            shutdown_timeout_secs,
            sync_config,
        })
    }
}

/// Supervise a long-running task, restarting it with exponential backoff
/// (1s -> 60s, capped) whenever it returns `Err`. The backoff resets once
/// the task has run for longer than [`SUPERVISOR_BACKOFF_RESET`]. Exits
/// cleanly when `cancel` is triggered.
///
/// A task returning `Ok(())` is treated as a clean shutdown (e.g. the
/// task observed the cancel token itself) and the supervisor exits.
async fn supervise<F, Fut>(name: &'static str, cancel: CancellationToken, mut f: F)
where
    F: FnMut(CancellationToken) -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
    const MAX_BACKOFF: Duration = Duration::from_secs(60);
    const SUPERVISOR_BACKOFF_RESET: Duration = Duration::from_secs(300);

    let mut backoff = INITIAL_BACKOFF;

    loop {
        if cancel.is_cancelled() {
            break;
        }

        let started = Instant::now();
        let child_cancel = cancel.clone();

        let result = tokio::select! {
            _ = cancel.cancelled() => {
                tracing::info!("{name} supervisor: cancelled");
                return;
            }
            r = f(child_cancel) => r,
        };

        match result {
            Ok(()) => {
                tracing::info!("{name} supervisor: task exited cleanly");
                return;
            }
            Err(e) => {
                let ran_for = started.elapsed();
                let transient = e.is_transient();
                tracing::error!(
                    task = name,
                    ran_for_secs = ran_for.as_secs(),
                    transient,
                    "supervised task returned error: {e}; restarting with backoff"
                );

                if ran_for >= SUPERVISOR_BACKOFF_RESET {
                    backoff = INITIAL_BACKOFF;
                }

                // Sleep with backoff, but wake immediately if cancelled.
                tokio::select! {
                    _ = cancel.cancelled() => {
                        tracing::info!("{name} supervisor: cancelled during backoff");
                        return;
                    }
                    _ = tokio::time::sleep(backoff) => {}
                }

                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

#[async_trait]
impl MintPayment for CdkBdk {
    type Err = cdk_common::payment::Error;

    #[tracing::instrument(skip_all)]
    async fn start(&self) -> Result<(), Self::Err> {
        let mut tasks_lock = self.tasks.lock().await;
        if tasks_lock.is_some() {
            return Err(Error::AlreadyStarted.into());
        }

        self.recover_receive_saga().await?;
        self.recover_send_saga().await?;
        self.storage.ensure_send_outpoint_quote_id_index().await?;

        let cancel = CancellationToken::new();

        let sync_self = self.clone();
        let sync_cancel = cancel.clone();
        let sync_handle = tokio::spawn(async move {
            supervise("wallet sync", sync_cancel, move |cancel| {
                let me = sync_self.clone();
                async move { me.sync_wallet(cancel).await }
            })
            .await;
        });

        let batch_self = self.clone();
        let batch_cancel = cancel.clone();
        let batch_handle = tokio::spawn(async move {
            supervise("batch processor", batch_cancel, move |cancel| {
                let me = batch_self.clone();
                async move { me.run_batch_processor(cancel).await }
            })
            .await;
        });

        *tasks_lock = Some(BackgroundTasks {
            cancel,
            sync: sync_handle,
            batch: batch_handle,
        });

        Ok(())
    }

    async fn stop(&self) -> Result<(), Self::Err> {
        self.wait_invoice_cancel_token.cancel();

        let tasks_opt = {
            let mut tasks_lock = self.tasks.lock().await;
            tasks_lock.take()
        };

        if let Some(bg) = tasks_opt {
            bg.cancel.cancel();

            let sync_aborter = bg.sync.abort_handle();
            let batch_aborter = bg.batch.abort_handle();

            let joined = tokio::time::timeout(self.shutdown_timeout, async move {
                let _ = bg.sync.await;
                let _ = bg.batch.await;
            })
            .await;

            if joined.is_err() {
                sync_aborter.abort();
                batch_aborter.abort();
                tracing::error!(
                    "cdk-bdk background tasks did not exit within {:?}; forced abort",
                    self.shutdown_timeout
                );
            }
        }

        Ok(())
    }

    async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
        Ok(SettingsResponse {
            unit: "sat".to_string(),
            bolt11: None,
            bolt12: None,
            onchain: Some(OnchainSettings {
                confirmations: self.num_confs,
                min_receive_amount_sat: self.min_receive_amount_sat,
                min_send_amount_sat: self.min_send_amount_sat,
            }),
            custom: std::collections::HashMap::new(),
        })
    }

    async fn get_payment_quote(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<PaymentQuoteResponse, Self::Err> {
        Self::ensure_supported_payment_unit(unit)?;

        let onchain_options = match options {
            OutgoingPaymentOptions::Onchain(o) => o,
            _ => return Err(cdk_common::payment::Error::UnsupportedPaymentOption),
        };

        let amount_sat = Self::payment_amount_to_sat(unit, &onchain_options.amount)?;
        self.validate_send_amount(&onchain_options.address, amount_sat)?;

        // Estimate fee_reserve for each configured tier so the mint presents
        // only the operator-enabled options. The configured order owns the
        // `fee_index` values and resolves them back to tiers during payment.
        let mut fee_options = Vec::with_capacity(self.batch_config.fee_options.len());
        for (idx, tier) in self.batch_config.fee_options.iter().enumerate() {
            let fee_estimate = self
                .estimate_onchain_fee_reserve(&onchain_options.address, amount_sat, *tier)
                .await?;
            let fee_reserve = Amount::new(fee_estimate.fee_reserve_sat, CurrencyUnit::Sat)
                .convert_to(unit)
                .map_err(Error::AmountConversion)?;
            fee_options.push(MeltQuoteOnchainFeeOption {
                fee_index: idx as u32,
                fee_reserve: fee_reserve.into(),
                estimated_blocks: tier.estimated_blocks(),
            });
        }

        // The `fee`/`estimated_blocks` mirror fields surface the cheapest
        // available option as a sensible default, matching the mint's
        // initialization in `MeltQuote::new_onchain`.
        let cheapest = fee_options
            .iter()
            .min_by_key(|option| u64::from(option.fee_reserve))
            .copied()
            .expect("fee_options is validated as non-empty");

        // Echo the mint-supplied `quote_id` verbatim per the
        // `OnchainOutgoingPaymentOptions.quote_id` contract. The mint
        // validates this echo; any deviation triggers
        // `Error::OnchainQuoteLookupIdMismatch`.
        Ok(PaymentQuoteResponse {
            request_lookup_id: Some(PaymentIdentifier::QuoteId(onchain_options.quote_id.clone())),
            amount: onchain_options.amount,
            fee: Amount::new(cheapest.fee_reserve.into(), unit.clone()),
            state: MeltQuoteState::Unpaid,
            extra_json: None,
            estimated_blocks: Some(cheapest.estimated_blocks),
            fee_options: Some(fee_options),
        })
    }

    async fn make_payment(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<MakePaymentResponse, Self::Err> {
        let onchain_options = match options {
            OutgoingPaymentOptions::Onchain(o) => o,
            _ => return Err(cdk_common::payment::Error::UnsupportedPaymentOption),
        };

        let address = onchain_options.address;
        let amount = onchain_options.amount;
        let quote_id = onchain_options.quote_id;

        // A replay must preserve an existing payment even when current wallet
        // funds, fees, or validation rules would reject a new attempt. Only a
        // durably failed or unknown payment may proceed through dispatch again.
        let payment_lookup_id = PaymentIdentifier::QuoteId(quote_id.clone());
        let pay_state = self.check_outgoing_payment(&payment_lookup_id).await?;
        match pay_state.status {
            MeltQuoteState::Paid | MeltQuoteState::Pending => {
                let total_spent = pay_state
                    .total_spent
                    .convert_to(unit)
                    .map_err(Error::AmountConversion)?;
                return Ok(MakePaymentResponse {
                    total_spent,
                    ..pay_state
                });
            }
            MeltQuoteState::Unpaid | MeltQuoteState::Unknown | MeltQuoteState::Failed => {}
        }

        if let Err(err) = Self::ensure_supported_payment_unit(unit) {
            return Ok(Self::outgoing_payment_failure_response(
                unit, &quote_id, err,
            ));
        }

        let amount_sat = match Self::payment_amount_to_sat(unit, &amount) {
            Ok(amount_sat) => amount_sat,
            Err(err) => {
                return Ok(Self::outgoing_payment_failure_response(
                    unit, &quote_id, err,
                ));
            }
        };
        if let Err(err) = self.validate_send_amount(&address, amount_sat) {
            return Ok(Self::outgoing_payment_failure_response(
                unit, &quote_id, err,
            ));
        }

        let max_fee_sat = match onchain_options.max_fee_amount {
            Some(max_fee) => match Self::fee_limit_to_sat(unit, &max_fee) {
                Ok(max_fee_sat) => max_fee_sat,
                Err(err) => {
                    return Ok(Self::outgoing_payment_failure_response(
                        unit, &quote_id, err,
                    ));
                }
            },
            None => 1_000,
        };
        // Resolve the wallet-selected `fee_index` back to a configured tier.
        // Older callers that omit `fee_index` continue to default to
        // Immediate.
        let tier = match self
            .batch_config
            .tier_for_fee_index(onchain_options.fee_index)
            .map_err(Error::UnknownFeeIndex)
        {
            Ok(tier) => tier,
            Err(err) => {
                return Ok(Self::outgoing_payment_failure_response(
                    unit, &quote_id, err,
                ));
            }
        };
        let metadata = PaymentMetadata::from_optional_json(onchain_options.metadata.as_deref());
        let fee_estimate = match self
            .estimate_onchain_fee_reserve(&address, amount_sat, tier)
            .await
        {
            Ok(fee_estimate) => fee_estimate,
            Err(err) => {
                return Ok(Self::outgoing_payment_failure_response(
                    unit, &quote_id, err,
                ));
            }
        };
        if fee_estimate.raw_fee_sat > max_fee_sat {
            let err = Error::EstimatedFeeTooHigh {
                estimated_fee: fee_estimate.raw_fee_sat,
                max_fee: max_fee_sat,
            };
            return Ok(Self::outgoing_payment_failure_response(
                unit, &quote_id, err,
            ));
        }

        crate::send::payment_intent::SendIntent::new(
            &self.storage,
            quote_id.to_string(),
            address,
            amount_sat,
            max_fee_sat,
            tier,
            metadata,
        )
        .await?;

        if tier == PaymentTier::Immediate {
            self.batch_notify.notify_one();
        }

        // The intent has been queued but no batch has been built yet, so the
        // per-intent fee contribution is not yet knowable. Following the
        // convention used by other backends (LND/LDK-Node/CLN return `0` for
        // `Unknown`/`NotFound`), we return `0` as a sentinel meaning "actual
        // spent amount is not yet known". Callers should wait for the
        // terminal `Paid` event to read the authoritative `total_spent`.
        Ok(MakePaymentResponse {
            payment_lookup_id: PaymentIdentifier::QuoteId(quote_id),
            payment_proof: None,
            status: MeltQuoteState::Pending,
            total_spent: Amount::new(0, unit.clone()),
        })
    }

    async fn create_incoming_payment_request(
        &self,
        options: IncomingPaymentOptions,
    ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
        let onchain_options = match options {
            IncomingPaymentOptions::Onchain(o) => o,
            _ => return Err(cdk_common::payment::Error::UnsupportedPaymentOption),
        };

        let quote_id = onchain_options.quote_id;
        let quote_id_string = quote_id.to_string();

        let mut wallet_with_db = self.wallet_engine.wallet_with_db.lock().await;

        // An address already tracked for another quote (derived by another
        // instance sharing this seed, or by a re-initialised local wallet)
        // must not be handed out again; advance to a fresh address.
        let address_str = 'reserve_address: {
            for attempt in 1..=MAX_RECEIVE_ADDRESS_RESERVATION_ATTEMPTS {
                let address = wallet_with_db
                    .wallet
                    .reveal_next_address(KeychainKind::External);
                let candidate = address.address.to_string();

                wallet_with_db.persist().map_err(|err| {
                    tracing::warn!("Could not persist to bdk db: {}", err);

                    Error::BdkPersist
                })?;

                if self
                    .storage
                    .track_receive_address(&candidate, &quote_id_string)
                    .await?
                {
                    break 'reserve_address candidate;
                }

                tracing::debug!(
                    quote_id = %quote_id,
                    attempt,
                    max_attempts = MAX_RECEIVE_ADDRESS_RESERVATION_ATTEMPTS,
                    "Receive address is already reserved for another quote"
                );
            }

            return Err(Error::ReceiveAddressReservationExhausted {
                attempts: MAX_RECEIVE_ADDRESS_RESERVATION_ATTEMPTS,
            }
            .into());
        };

        Ok(CreateIncomingPaymentResponse {
            request_lookup_id: PaymentIdentifier::QuoteId(quote_id),
            request: address_str,
            expiry: None,
            extra_json: None,
        })
    }

    async fn wait_payment_event(
        &self,
    ) -> Result<Pin<Box<dyn Stream<Item = Event> + Send>>, Self::Err> {
        self.wait_invoice_is_active.store(true, Ordering::SeqCst);

        let receiver = self.payment_sender.subscribe();
        let stream = PaymentEventStream {
            receiver: BroadcastStream::new(receiver),
            cancel: Box::pin(self.wait_invoice_cancel_token.clone().cancelled_owned()),
            is_active: Arc::clone(&self.wait_invoice_is_active),
        };

        Ok(Box::pin(stream))
    }

    async fn check_incoming_payment_status(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
        let PaymentIdentifier::QuoteId(quote_id) = payment_identifier else {
            return Err(Error::UnsupportedOnchain.into());
        };

        let quote_id_str = quote_id.to_string();
        let mut results = Vec::new();

        // Only return finalized payments. Active intents (Detected state) are
        // not yet confirmed and should not be reported to the mint for processing.
        let finalized = self
            .storage
            .get_finalized_receive_intents_by_quote_id(&quote_id_str)
            .await?;

        for record in finalized {
            results.push(WaitPaymentResponse {
                payment_identifier: payment_identifier.clone(),
                payment_amount: Amount::new(record.amount_sat, CurrencyUnit::Sat),
                payment_id: record.outpoint,
            });
        }

        Ok(results)
    }

    async fn check_outgoing_payment(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<MakePaymentResponse, Self::Err> {
        let quote_id = match payment_identifier {
            PaymentIdentifier::QuoteId(id) => id.to_string(),
            _ => return Err(Error::UnsupportedOnchain.into()),
        };

        // 1. Check active intents
        if let Some(record) = self.storage.get_send_intent_by_quote_id(&quote_id).await? {
            // `total_spent` is the actual amount spent (amount + fee) and is
            // only reported once the payment has been made. Before the batch
            // transaction has been built, the per-intent fee contribution is
            // unknown, so we return `0` as a sentinel. This matches the
            // convention used by other backends for non-terminal states.
            let total_spent = match &record.state {
                crate::send::payment_intent::record::SendIntentState::Pending { .. }
                | crate::send::payment_intent::record::SendIntentState::Batched { .. } => {
                    Amount::new(0, CurrencyUnit::Sat)
                }
                crate::send::payment_intent::record::SendIntentState::AwaitingConfirmation {
                    fee_contribution_sat,
                    ..
                } => Amount::new(record.amount_sat + fee_contribution_sat, CurrencyUnit::Sat),
                crate::send::payment_intent::record::SendIntentState::Failed { .. } => {
                    Amount::new(0, CurrencyUnit::Sat)
                }
            };
            let status = match record.state {
                crate::send::payment_intent::record::SendIntentState::Pending { .. }
                | crate::send::payment_intent::record::SendIntentState::Batched { .. }
                | crate::send::payment_intent::record::SendIntentState::AwaitingConfirmation {
                    ..
                } => MeltQuoteState::Pending,
                crate::send::payment_intent::record::SendIntentState::Failed { .. } => {
                    MeltQuoteState::Failed
                }
            };

            return Ok(MakePaymentResponse {
                payment_lookup_id: payment_identifier.clone(),
                payment_proof: None,
                status,
                total_spent,
            });
        }

        // 2. Check finalized tombstones
        if let Some(record) = self
            .storage
            .get_finalized_intent_by_quote_id(&quote_id)
            .await?
        {
            return Ok(MakePaymentResponse {
                payment_lookup_id: payment_identifier.clone(),
                payment_proof: Some(record.outpoint),
                status: MeltQuoteState::Paid,
                total_spent: Amount::new(record.total_spent_sat, CurrencyUnit::Sat),
            });
        }

        Ok(MakePaymentResponse {
            payment_lookup_id: payment_identifier.clone(),
            payment_proof: None,
            status: MeltQuoteState::Unknown,
            total_spent: Amount::new(0, CurrencyUnit::Sat),
        })
    }

    fn is_payment_event_stream_active(&self) -> bool {
        self.wait_invoice_is_active.load(Ordering::SeqCst)
    }

    fn cancel_payment_event_stream(&self) {
        self.wait_invoice_cancel_token.cancel();
    }
}

#[cfg(test)]
mod tests;
