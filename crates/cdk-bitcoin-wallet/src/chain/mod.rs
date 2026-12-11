use core::fmt;

use bdk_wallet::bitcoin::hashes::{sha256, Hash};
use bdk_wallet::bitcoin::Transaction;
use bdk_wallet::chain::BlockId;
use serde::{Deserialize, Serialize};

use crate::error::Error;

/// Default per-request timeout for chain backends.
pub const DEFAULT_CHAIN_REQUEST_TIMEOUT_SECS: u64 = 15;
/// Largest accepted per-request timeout for chain backends.
pub const MAX_CHAIN_REQUEST_TIMEOUT_SECS: u64 = 120;
/// Default Esplora retry count for retryable HTTP responses.
pub const DEFAULT_ESPLORA_MAX_RETRIES: usize = 3;
/// Largest accepted Esplora retry count.
pub const MAX_ESPLORA_MAX_RETRIES: usize = 6;
/// Largest accepted Esplora request concurrency per wallet.
pub const MAX_ESPLORA_PARALLEL_REQUESTS: usize = 16;

#[cfg(feature = "bitcoin-rpc")]
/// Bitcoin Core RPC chain-source implementation.
pub mod bitcoin_rpc;
#[cfg(feature = "electrum")]
/// Electrum chain access.
pub mod electrum;
#[cfg(feature = "esplora")]
/// Esplora chain-source implementation.
pub mod esplora;

/// Configuration for connecting to Bitcoin RPC
#[derive(Clone)]
pub struct BitcoinRpcConfig {
    /// Bitcoin RPC server hostname or IP address
    pub host: String,
    /// Bitcoin RPC server port number
    pub port: u16,
    /// Username for Bitcoin RPC authentication
    pub user: String,
    /// Password for Bitcoin RPC authentication
    pub password: String,
    /// Optional wallet birthday height used when creating a fresh wallet.
    ///
    /// If unset, a fresh wallet starts at the current Bitcoin Core tip. Set
    /// this when restoring a wallet from seed to scan from a known birthday
    /// height. Existing wallets are never rewound.
    pub wallet_rescan_from_height: Option<u32>,
    /// Per-request timeout in seconds.
    pub request_timeout_secs: u64,
}

impl fmt::Debug for BitcoinRpcConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BitcoinRpcConfig")
            .field("endpoint", &"<redacted>")
            .field("credentials", &"<redacted>")
            .field("request_timeout_secs", &self.request_timeout_secs)
            .finish()
    }
}

/// Configuration for connecting to Esplora
#[derive(Clone)]
pub struct EsploraConfig {
    /// URL of the Esplora server endpoint
    pub url: String,
    /// Number of parallel requests to use during sync
    pub parallel_requests: usize,
    /// Per-request timeout in seconds.
    pub request_timeout_secs: u64,
    /// Maximum retries for retryable HTTP responses.
    pub max_retries: usize,
}

impl fmt::Debug for EsploraConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EsploraConfig")
            .field("endpoint", &"<redacted>")
            .field("parallel_requests", &self.parallel_requests)
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field("max_retries", &self.max_retries)
            .finish()
    }
}

/// Configuration for connecting to Electrum
#[derive(Clone)]
pub struct ElectrumConfig {
    /// URL of the Electrum server endpoint
    pub url: String,
    /// Number of scripts to request in each Electrum batch
    pub batch_size: usize,
}

impl fmt::Debug for ElectrumConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ElectrumConfig")
            .field("endpoint", &"<redacted>")
            .field("batch_size", &self.batch_size)
            .finish()
    }
}

impl BitcoinRpcConfig {
    /// Validate bounded local RPC transport settings.
    pub fn validate(&self) -> Result<(), Error> {
        if self.host.trim().is_empty() {
            return Err(Error::InvalidConfig(
                "Bitcoin RPC host must not be empty".to_string(),
            ));
        }
        validate_request_timeout(self.request_timeout_secs)
    }
}

impl EsploraConfig {
    /// Validate bounded local Esplora transport settings.
    pub fn validate(&self) -> Result<(), Error> {
        if self.url.trim().is_empty() {
            return Err(Error::InvalidConfig(
                "Esplora URL must not be empty".to_string(),
            ));
        }
        if !(1..=MAX_ESPLORA_PARALLEL_REQUESTS).contains(&self.parallel_requests) {
            return Err(Error::InvalidConfig(format!(
                "Esplora parallel requests must be between 1 and {MAX_ESPLORA_PARALLEL_REQUESTS}"
            )));
        }
        validate_request_timeout(self.request_timeout_secs)?;
        if self.max_retries > MAX_ESPLORA_MAX_RETRIES {
            return Err(Error::InvalidConfig(format!(
                "Esplora max retries must not exceed {MAX_ESPLORA_MAX_RETRIES}"
            )));
        }
        Ok(())
    }
}

fn validate_request_timeout(timeout_secs: u64) -> Result<(), Error> {
    if !(1..=MAX_CHAIN_REQUEST_TIMEOUT_SECS).contains(&timeout_secs) {
        return Err(Error::InvalidConfig(format!(
            "chain request timeout must be between 1 and {MAX_CHAIN_REQUEST_TIMEOUT_SECS} seconds"
        )));
    }
    Ok(())
}

/// Non-sensitive chain-source implementation identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChainSourceKind {
    /// Esplora HTTP API.
    Esplora,
    /// Bitcoin Core JSON-RPC.
    BitcoinRpc,
    /// Electrum protocol.
    Electrum,
}

/// Source of blockchain data for the BDK wallet
#[derive(Clone)]
pub enum ChainSource {
    /// Use an Esplora server for blockchain data
    #[cfg(feature = "esplora")]
    Esplora(EsploraConfig),
    /// Use an Electrum server for blockchain data
    #[cfg(feature = "electrum")]
    Electrum(ElectrumConfig),
    /// Use Bitcoin Core RPC for blockchain data
    #[cfg(feature = "bitcoin-rpc")]
    BitcoinRpc(BitcoinRpcConfig),
}

impl fmt::Debug for ChainSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(feature = "esplora")]
            Self::Esplora(config) => f.debug_tuple("Esplora").field(config).finish(),
            #[cfg(feature = "electrum")]
            Self::Electrum(config) => f.debug_tuple("Electrum").field(config).finish(),
            #[cfg(feature = "bitcoin-rpc")]
            Self::BitcoinRpc(config) => f.debug_tuple("BitcoinRpc").field(config).finish(),
            #[allow(unreachable_patterns)]
            _ => f.write_str("ChainSource"),
        }
    }
}

/// Classified result of submitting a transaction to a chain backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroadcastOutcome {
    /// Backend accepted the transaction.
    Accepted,
    /// Backend already knows the transaction; this is success-equivalent.
    AlreadyKnown,
}

/// Classification for broadcast errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroadcastErrorKind {
    /// Deterministic backend rejection.
    Rejected,
    /// Network or upstream failure expected to resolve on retry.
    Transient,
    /// Ambiguous or unrecognized error; retry conservatively.
    Unknown,
}

/// A classified broadcast failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BroadcastFailure {
    /// Failure class.
    pub kind: BroadcastErrorKind,
    /// Human-readable backend error.
    pub message: String,
}

impl BroadcastFailure {
    #[allow(dead_code)]
    pub(crate) fn new(kind: BroadcastErrorKind, message: String) -> Self {
        Self { kind, message }
    }
}

#[allow(dead_code)]
pub(crate) fn is_already_known_broadcast_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("already in block chain")
        || lower.contains("already in blockchain")
        || lower.contains("already have transaction")
        || lower.contains("txn-already-in-mempool")
        || lower.contains("transaction already in mempool")
        || (lower.contains("already")
            && (lower.contains("known") || lower.contains("mempool") || lower.contains("chain")))
}

#[allow(dead_code)]
pub(crate) fn classify_broadcast_error_message(message: &str) -> BroadcastErrorKind {
    if is_already_known_broadcast_error(message) {
        return BroadcastErrorKind::Unknown;
    }

    let lower = message.to_ascii_lowercase();

    if lower.contains("dust")
        || lower.contains("min relay")
        || lower.contains("minrelay")
        || lower.contains("mandatory-script-verify-flag-failed")
        || lower.contains("non-mandatory-script-verify-flag")
        || lower.contains("non-bip68-final")
        || lower.contains("bad-txns")
        || lower.contains("nonstandard")
        || lower.contains("non-standard")
        || lower.contains("insufficient fee")
        || lower.contains("fee too low")
        || lower.contains("mempool min fee")
        || lower.contains("missing inputs")
        || lower.contains("txn-mempool-conflict")
        || lower.contains("replacement-adds-unconfirmed")
    {
        return BroadcastErrorKind::Rejected;
    }

    if lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("connection")
        || lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("broken pipe")
        || lower.contains("refused")
        || lower.contains("reset")
        || lower.contains("http")
        || lower.contains("status 5")
        || lower.contains("temporarily unavailable")
        || lower.contains("too many requests")
    {
        return BroadcastErrorKind::Transient;
    }

    BroadcastErrorKind::Unknown
}

impl ChainSource {
    pub(crate) fn initial_checkpoint(&self) -> Result<Option<BlockId>, Error> {
        match self {
            #[cfg(feature = "bitcoin-rpc")]
            Self::BitcoinRpc(config) => bitcoin_rpc::initial_checkpoint(config).map(Some),
            #[allow(unreachable_patterns)]
            _ => Ok(None),
        }
    }

    /// Validate member-local backend resource bounds.
    pub fn validate(&self) -> Result<(), Error> {
        match self {
            #[cfg(feature = "esplora")]
            Self::Esplora(config) => config.validate(),
            #[cfg(feature = "bitcoin-rpc")]
            Self::BitcoinRpc(config) => config.validate(),
            #[cfg(feature = "electrum")]
            Self::Electrum(config) => {
                if config.batch_size == 0 {
                    Err(Error::InvalidConfig(
                        "Electrum batch_size must be greater than zero".to_string(),
                    ))
                } else {
                    Ok(())
                }
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("ChainSource must have at least one feature enabled"),
        }
    }

    /// Return the source implementation without its endpoint or credentials.
    #[must_use]
    pub fn kind(&self) -> ChainSourceKind {
        match self {
            #[cfg(feature = "esplora")]
            Self::Esplora(_) => ChainSourceKind::Esplora,
            #[cfg(feature = "electrum")]
            Self::Electrum(_) => ChainSourceKind::Electrum,
            #[cfg(feature = "bitcoin-rpc")]
            Self::BitcoinRpc(_) => ChainSourceKind::BitcoinRpc,
            #[allow(unreachable_patterns)]
            _ => unreachable!("ChainSource must have at least one feature enabled"),
        }
    }

    /// Return a stable opaque identity for diagnostics without exposing an endpoint.
    #[must_use]
    #[allow(unreachable_code, unused_variables)]
    pub fn opaque_source_id(&self) -> String {
        let identity: String = match self {
            #[cfg(feature = "esplora")]
            Self::Esplora(config) => format!("esplora:{}", config.url),
            #[cfg(feature = "electrum")]
            Self::Electrum(config) => format!("electrum:{}", config.url),
            #[cfg(feature = "bitcoin-rpc")]
            Self::BitcoinRpc(config) => {
                format!("bitcoin-rpc:{}:{}", config.host, config.port)
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("ChainSource must have at least one feature enabled"),
        };
        format!("source-{}", sha256::Hash::hash(identity.as_bytes()))
    }

    pub(crate) async fn sync_engine_once(
        &self,
        #[allow(unused_variables)] engine: &crate::BdkWalletEngine,
    ) -> Result<(), Error> {
        match self {
            #[cfg(feature = "esplora")]
            ChainSource::Esplora(config) => esplora::sync_esplora_once(engine, config).await,
            #[cfg(feature = "electrum")]
            ChainSource::Electrum(config) => electrum::sync_electrum_once(engine, config).await,
            #[cfg(feature = "bitcoin-rpc")]
            ChainSource::BitcoinRpc(config) => {
                bitcoin_rpc::sync_bitcoin_rpc_once(engine, config).await
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("ChainSource must have at least one feature enabled"),
        }
    }

    pub(crate) async fn broadcast(
        &self,
        #[allow(unused_variables)] tx: Transaction,
    ) -> Result<BroadcastOutcome, BroadcastFailure> {
        match self {
            #[cfg(feature = "esplora")]
            ChainSource::Esplora(config) => esplora::broadcast_esplora(config, tx).await,
            #[cfg(feature = "electrum")]
            ChainSource::Electrum(config) => electrum::broadcast_electrum(config, tx).await,
            #[cfg(feature = "bitcoin-rpc")]
            ChainSource::BitcoinRpc(config) => bitcoin_rpc::broadcast_bitcoin_rpc(config, tx).await,
            #[allow(unreachable_patterns)]
            _ => unreachable!("ChainSource must have at least one feature enabled"),
        }
    }

    /// Fetch a local fee-rate estimate for the requested confirmation target.
    pub async fn fetch_fee_rate(
        &self,
        #[allow(unused_variables)] target_blocks: u16,
    ) -> Result<f64, Error> {
        match self {
            #[cfg(feature = "esplora")]
            ChainSource::Esplora(config) => {
                esplora::fetch_fee_rate_esplora(config, target_blocks).await
            }
            #[cfg(feature = "electrum")]
            ChainSource::Electrum(config) => {
                electrum::fetch_fee_rate_electrum(config, target_blocks).await
            }
            #[cfg(feature = "bitcoin-rpc")]
            ChainSource::BitcoinRpc(config) => {
                bitcoin_rpc::fetch_fee_rate_bitcoin_rpc(config, target_blocks).await
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("ChainSource must have at least one feature enabled"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "bitcoin-rpc")]
    #[test]
    fn bitcoin_rpc_debug_redacts_password() {
        let config = BitcoinRpcConfig {
            host: "127.0.0.1".to_string(),
            port: 8332,
            user: "rpc-user".to_string(),
            password: "rpc-password-secret".to_string(),
            wallet_rescan_from_height: Some(800_000),
            request_timeout_secs: 15,
        };

        let debug = format!("{config:?}");

        assert!(!debug.contains("127.0.0.1"));
        assert!(!debug.contains("rpc-user"));
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("rpc-password-secret"));
    }

    #[cfg(feature = "esplora")]
    #[test]
    fn esplora_debug_redacts_url_credentials() {
        let source = ChainSource::Esplora(EsploraConfig {
            url: "https://esplora-user:esplora-secret@example.com/api".to_string(),
            parallel_requests: 4,
            request_timeout_secs: 15,
            max_retries: 0,
        });

        let debug = format!("{source:?}");

        assert!(!debug.contains("https://example.com/api"));
        assert!(!debug.contains("esplora-user"));
        assert!(!debug.contains("esplora-secret"));
    }

    #[cfg(feature = "electrum")]
    #[test]
    fn electrum_debug_redacts_url_credentials() {
        let source = ChainSource::Electrum(ElectrumConfig {
            url: "ssl://electrum-user:electrum-secret@example.com:50002".to_string(),
            batch_size: 5,
        });

        let debug = format!("{source:?}");

        assert!(!debug.contains("ssl://example.com:50002"));
        assert!(!debug.contains("electrum-user"));
        assert!(!debug.contains("electrum-secret"));
    }

    #[cfg(feature = "electrum")]
    #[test]
    fn rejects_zero_electrum_batch_size() {
        let chain_source = ChainSource::Electrum(ElectrumConfig {
            url: "tcp://127.0.0.1:50001".to_string(),
            batch_size: 0,
        });

        let error = chain_source
            .validate()
            .expect_err("zero Electrum batch size should fail");

        assert!(matches!(error, Error::InvalidConfig(_)));
    }

    #[cfg(feature = "esplora")]
    #[test]
    fn esplora_resource_policy_is_bounded() {
        let mut config = EsploraConfig {
            url: "https://mempool.space/api".to_string(),
            parallel_requests: MAX_ESPLORA_PARALLEL_REQUESTS,
            request_timeout_secs: MAX_CHAIN_REQUEST_TIMEOUT_SECS,
            max_retries: MAX_ESPLORA_MAX_RETRIES,
        };
        assert!(config.validate().is_ok());

        config.parallel_requests = MAX_ESPLORA_PARALLEL_REQUESTS + 1;
        assert!(config.validate().is_err());
        config.parallel_requests = 1;
        config.request_timeout_secs = 0;
        assert!(config.validate().is_err());
        config.request_timeout_secs = DEFAULT_CHAIN_REQUEST_TIMEOUT_SECS;
        config.max_retries = MAX_ESPLORA_MAX_RETRIES + 1;
        assert!(config.validate().is_err());
    }

    #[cfg(feature = "bitcoin-rpc")]
    #[test]
    fn bitcoin_rpc_timeout_is_bounded() {
        let mut config = BitcoinRpcConfig {
            host: "127.0.0.1".to_string(),
            port: 18443,
            user: "user".to_string(),
            password: "password".to_string(),
            request_timeout_secs: DEFAULT_CHAIN_REQUEST_TIMEOUT_SECS,
            wallet_rescan_from_height: Some(0),
        };
        assert!(config.validate().is_ok());
        config.request_timeout_secs = MAX_CHAIN_REQUEST_TIMEOUT_SECS + 1;
        assert!(config.validate().is_err());
    }
}
