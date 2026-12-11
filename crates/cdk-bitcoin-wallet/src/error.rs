//! Shared descriptor-wallet and chain-source errors.

use thiserror::Error;

/// Descriptor-wallet and chain-access error.
#[derive(Debug, Error)]
pub enum Error {
    /// Fee estimation failed.
    #[error("Fee estimation failed: {0}")]
    FeeEstimationFailed(String),

    /// Fee estimation unavailable.
    #[error("Fee estimation unavailable")]
    FeeEstimationUnavailable,

    /// Invalid backend configuration.
    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),

    /// Invalid public descriptor configuration.
    #[error("Invalid descriptor: {0}")]
    InvalidDescriptor(String),

    /// A persisted wallet database belongs to a different runtime namespace.
    #[error("Wallet database namespace mismatch")]
    WalletNamespaceMismatch,

    /// The local federated wallet has not reached the required chain height.
    #[error("Federated wallet chain view is not ready")]
    FederatedWalletNotReady,

    /// Local signing was attempted through a watch-only engine.
    #[error("Local signing is disabled for this watch-only wallet")]
    LocalSigningDisabled,

    /// An externally signed PSBT failed validation or finalization.
    #[error("Invalid external signature: {0}")]
    ExternalSignature(String),

    /// SQLite persistence error.
    #[error("Database error: {0}")]
    Database(#[from] bdk_wallet::rusqlite::Error),

    /// Wallet error.
    #[error("Wallet error: {0}")]
    Wallet(String),

    /// Bitcoin RPC error.
    #[cfg(feature = "bitcoin-rpc")]
    #[error("Bitcoin RPC error: {0}")]
    BitcoinRpc(#[from] bdk_bitcoind_rpc::bitcoincore_rpc::Error),

    /// The Bitcoin Core chain tip could not be determined for a fresh wallet.
    #[cfg(feature = "bitcoin-rpc")]
    #[error("Failed to determine the Bitcoin Core chain tip for a fresh wallet: {source}")]
    ChainTipFetchFailed {
        /// Underlying Bitcoin Core RPC error.
        #[source]
        source: bdk_bitcoind_rpc::bitcoincore_rpc::Error,
    },

    /// The configured fresh-wallet rescan height is above the current chain tip.
    #[error("Wallet rescan height {requested} is above the current chain tip {tip}")]
    WalletRescanHeightTooHigh {
        /// Configured rescan height.
        requested: u32,
        /// Current Bitcoin Core chain tip.
        tip: u32,
    },

    /// Esplora error.
    #[error("Esplora error: {0}")]
    Esplora(String),

    /// Electrum error.
    #[cfg(feature = "electrum")]
    #[error("Electrum error: {0}")]
    Electrum(String),

    /// Could not sign transaction.
    #[error("Could not sign transaction")]
    CouldNotSign,

    /// IO error.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

impl Error {
    /// Returns `true` when the error is a transient network / upstream
    /// condition that is expected to resolve on retry.
    pub fn is_transient(&self) -> bool {
        match self {
            #[cfg(feature = "bitcoin-rpc")]
            Self::BitcoinRpc(_) => true,
            #[cfg(feature = "electrum")]
            Self::Electrum(_) => true,
            Self::Esplora(_) => true,
            Self::Io(e) => matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::NotConnected
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::WouldBlock
            ),
            _ => false,
        }
    }
}
