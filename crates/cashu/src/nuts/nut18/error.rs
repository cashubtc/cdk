//! Error types for NUT-18: Payment Requests

use thiserror::Error;

/// NUT18 Error
#[derive(Debug, Error)]
pub enum Error {
    /// Invalid Prefix
    #[error("Invalid Prefix")]
    InvalidPrefix,
    /// Ciborium error
    #[error(transparent)]
    CiboriumError(#[from] ciborium::de::Error<std::io::Error>),
    /// Base64 error
    #[error(transparent)]
    Base64Error(#[from] bitcoin::base64::DecodeError),
    /// NUT-26 bech32m encoding error
    #[error(transparent)]
    Nut26Error(#[from] crate::nuts::nut26::Error),
    /// A requested nutroot leaf cannot be reproduced byte for byte
    #[error("A requested nutroot leaf cannot be reproduced")]
    NutrootLeaf,
    /// The request lists more leaves than a tree can hold
    #[error("Too many nutroot leaves requested: {actual} provided, max {max}")]
    NutrootTooManyLeaves {
        /// Leaves the request lists
        actual: usize,
        /// Most leaves a tree may hold
        max: usize,
    },
    /// A NUMS request without a spendable leaf locks funds nobody can spend
    #[error("A script-only (NUMS) request must list a spendable leaf")]
    NutrootNoSpendableLeaf,
    /// A key tagged blind-me does not occur in the requested tree
    #[error("A nutroot blind-me key does not occur in the requested tree")]
    NutrootBlindKeyNotInTree,
    /// A received proof does not match the nutroot request
    #[error("Payment does not match the nutroot request: {0}")]
    NutrootMismatch(&'static str),
    /// Slot derivation error
    #[error(transparent)]
    Nut28(#[from] crate::nuts::nut28::Error),
    /// Spend info error
    #[error(transparent)]
    SpendInfo(#[from] crate::nuts::nut00::spend_info::Error),
}
