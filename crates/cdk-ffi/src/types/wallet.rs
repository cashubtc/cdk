//! Wallet-related FFI types

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use cdk_common::bitcoin;
use serde::{Deserialize, Serialize};

use super::amount::{Amount, SplitTarget};
use super::proof::{Proofs, SpendingConditions};
use crate::error::FfiError;
use crate::token::Token;
use crate::{CurrencyUnit, MintUrl, PublicKey};

/// FFI-compatible SendMemo
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct SendMemo {
    /// Memo text
    pub memo: String,
    /// Include memo in token
    pub include_memo: bool,
}

impl From<SendMemo> for cdk::wallet::SendMemo {
    fn from(memo: SendMemo) -> Self {
        cdk::wallet::SendMemo {
            memo: memo.memo,
            include_memo: memo.include_memo,
        }
    }
}

impl From<cdk::wallet::SendMemo> for SendMemo {
    fn from(memo: cdk::wallet::SendMemo) -> Self {
        Self {
            memo: memo.memo,
            include_memo: memo.include_memo,
        }
    }
}

impl SendMemo {
    /// Convert SendMemo to JSON string
    pub fn to_json(&self) -> Result<String, FfiError> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Decode SendMemo from JSON string
#[uniffi::export]
pub fn decode_send_memo(json: String) -> Result<SendMemo, FfiError> {
    Ok(serde_json::from_str(&json)?)
}

/// Encode SendMemo to JSON string
#[uniffi::export]
pub fn encode_send_memo(memo: SendMemo) -> Result<String, FfiError> {
    Ok(serde_json::to_string(&memo)?)
}

/// FFI-compatible SendKind
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Enum)]
pub enum SendKind {
    /// Allow online swap before send if wallet does not have exact amount
    OnlineExact,
    /// Prefer offline send if difference is less than tolerance
    OnlineTolerance { tolerance: Amount },
    /// Wallet cannot do an online swap and selected proof must be exactly send amount
    OfflineExact,
    /// Wallet must remain offline but can over pay if below tolerance
    OfflineTolerance { tolerance: Amount },
}

impl From<SendKind> for cdk::wallet::SendKind {
    fn from(kind: SendKind) -> Self {
        match kind {
            SendKind::OnlineExact => cdk::wallet::SendKind::OnlineExact,
            SendKind::OnlineTolerance { tolerance } => {
                cdk::wallet::SendKind::OnlineTolerance(tolerance.into())
            }
            SendKind::OfflineExact => cdk::wallet::SendKind::OfflineExact,
            SendKind::OfflineTolerance { tolerance } => {
                cdk::wallet::SendKind::OfflineTolerance(tolerance.into())
            }
        }
    }
}

/// FFI-compatible P2PKSigningKey
#[derive(Debug, Clone, uniffi::Record)]
pub struct P2PKSigningKey {
    /// Public key
    pub pubkey: PublicKey,
    /// Derivation path as string
    pub derivation_path: String,
    /// Derivation index
    pub derivation_index: u32,
    /// Created time
    pub created_time: u64,
}

impl TryFrom<P2PKSigningKey> for cdk_common::wallet::P2PKSigningKey {
    type Error = crate::error::FfiError;

    fn try_from(key: P2PKSigningKey) -> Result<Self, FfiError> {
        Ok(Self {
            pubkey: key.pubkey.try_into()?,
            derivation_path: key
                .derivation_path
                .parse()
                .map_err(|e: bitcoin::bip32::Error| FfiError::Internal {
                    error_message: e.to_string(),
                })?,
            derivation_index: key.derivation_index,
            created_time: key.created_time,
        })
    }
}

impl From<cdk_common::wallet::P2PKSigningKey> for P2PKSigningKey {
    fn from(key: cdk_common::wallet::P2PKSigningKey) -> Self {
        Self {
            pubkey: key.pubkey.into(),
            derivation_path: key.derivation_path.to_string(),
            derivation_index: key.derivation_index,
            created_time: key.created_time,
        }
    }
}

impl From<cdk::wallet::SendKind> for SendKind {
    fn from(kind: cdk::wallet::SendKind) -> Self {
        match kind {
            cdk::wallet::SendKind::OnlineExact => SendKind::OnlineExact,
            cdk::wallet::SendKind::OnlineTolerance(tolerance) => SendKind::OnlineTolerance {
                tolerance: tolerance.into(),
            },
            cdk::wallet::SendKind::OfflineExact => SendKind::OfflineExact,
            cdk::wallet::SendKind::OfflineTolerance(tolerance) => SendKind::OfflineTolerance {
                tolerance: tolerance.into(),
            },
        }
    }
}

/// Policy controlling how keysets are loaded
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, uniffi::Enum, Default,
)]
pub enum KeysetLoadPolicy {
    /// Use in-memory cache and local database only. Never contacts the network.
    CacheOnly,
    /// Check cache first (respects TTL). Falls back to database, then network.
    #[default]
    CacheThenNetwork,
    /// Always fetch fresh data from the mint over the network.
    Refresh,
}

impl From<KeysetLoadPolicy> for cdk_common::wallet::KeysetLoadPolicy {
    fn from(policy: KeysetLoadPolicy) -> Self {
        match policy {
            KeysetLoadPolicy::CacheOnly => cdk_common::wallet::KeysetLoadPolicy::CacheOnly,
            KeysetLoadPolicy::CacheThenNetwork => {
                cdk_common::wallet::KeysetLoadPolicy::CacheThenNetwork
            }
            KeysetLoadPolicy::Refresh => cdk_common::wallet::KeysetLoadPolicy::Refresh,
        }
    }
}

impl From<cdk_common::wallet::KeysetLoadPolicy> for KeysetLoadPolicy {
    fn from(policy: cdk_common::wallet::KeysetLoadPolicy) -> Self {
        match policy {
            cdk_common::wallet::KeysetLoadPolicy::CacheOnly => KeysetLoadPolicy::CacheOnly,
            cdk_common::wallet::KeysetLoadPolicy::CacheThenNetwork => {
                KeysetLoadPolicy::CacheThenNetwork
            }
            cdk_common::wallet::KeysetLoadPolicy::Refresh => KeysetLoadPolicy::Refresh,
        }
    }
}

/// FFI-compatible P2PK locked proof send mode
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, uniffi::Enum, Default,
)]
pub enum P2PKLockedProofSendMode {
    /// Swap locked proofs into fresh proofs before creating the token
    #[default]
    Swap,
    /// Sign locked proofs and include them directly in the token
    SignAndSend,
}

impl From<P2PKLockedProofSendMode> for cdk::wallet::P2PKLockedProofSendMode {
    fn from(mode: P2PKLockedProofSendMode) -> Self {
        match mode {
            P2PKLockedProofSendMode::Swap => cdk::wallet::P2PKLockedProofSendMode::Swap,
            P2PKLockedProofSendMode::SignAndSend => {
                cdk::wallet::P2PKLockedProofSendMode::SignAndSend
            }
        }
    }
}

impl From<cdk::wallet::P2PKLockedProofSendMode> for P2PKLockedProofSendMode {
    fn from(mode: cdk::wallet::P2PKLockedProofSendMode) -> Self {
        match mode {
            cdk::wallet::P2PKLockedProofSendMode::Swap => P2PKLockedProofSendMode::Swap,
            cdk::wallet::P2PKLockedProofSendMode::SignAndSend => {
                P2PKLockedProofSendMode::SignAndSend
            }
        }
    }
}

/// FFI-compatible Send options
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct SendOptions {
    /// Memo
    pub memo: Option<SendMemo>,
    /// Spending conditions
    pub conditions: Option<SpendingConditions>,
    /// Amount split target
    pub amount_split_target: SplitTarget,
    /// Send kind
    pub send_kind: SendKind,
    /// Include fee
    pub include_fee: bool,
    pub use_p2bk: bool,
    /// Maximum number of proofs to include in the token
    pub max_proofs: Option<u32>,
    /// Metadata
    pub metadata: HashMap<String, String>,
    /// Signing keys for P2PK-locked input proofs
    #[serde(default)]
    pub p2pk_signing_keys: Vec<SecretKey>,
    /// How P2PK-locked input proofs should be handled during send
    #[serde(default)]
    pub p2pk_locked_proof_send_mode: P2PKLockedProofSendMode,
}

impl Default for SendOptions {
    fn default() -> Self {
        cdk::wallet::SendOptions::default().into()
    }
}

impl TryFrom<SendOptions> for cdk::wallet::SendOptions {
    type Error = FfiError;

    fn try_from(opts: SendOptions) -> Result<Self, Self::Error> {
        let p2pk_signing_keys = opts
            .p2pk_signing_keys
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<Vec<_>, _>>()?;

        Ok(cdk::wallet::SendOptions {
            memo: opts.memo.map(Into::into),
            conditions: opts.conditions.map(TryInto::try_into).transpose()?,
            amount_split_target: opts.amount_split_target.into(),
            send_kind: opts.send_kind.into(),
            include_fee: opts.include_fee,
            max_proofs: opts.max_proofs.map(|p| p as usize),
            metadata: opts.metadata,
            use_p2bk: opts.use_p2bk,
            p2pk_signing_keys,
            p2pk_locked_proof_send_mode: opts.p2pk_locked_proof_send_mode.into(),
        })
    }
}

impl From<cdk::wallet::SendOptions> for SendOptions {
    fn from(opts: cdk::wallet::SendOptions) -> Self {
        Self {
            memo: opts.memo.map(Into::into),
            conditions: opts.conditions.map(Into::into),
            amount_split_target: opts.amount_split_target.into(),
            send_kind: opts.send_kind.into(),
            include_fee: opts.include_fee,
            max_proofs: opts.max_proofs.map(|p| p as u32),
            metadata: opts.metadata,
            use_p2bk: opts.use_p2bk,
            p2pk_signing_keys: opts.p2pk_signing_keys.into_iter().map(Into::into).collect(),
            p2pk_locked_proof_send_mode: opts.p2pk_locked_proof_send_mode.into(),
        }
    }
}

impl SendOptions {
    /// Convert SendOptions to JSON string
    pub fn to_json(&self) -> Result<String, FfiError> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Decode SendOptions from JSON string
#[uniffi::export]
pub fn decode_send_options(json: String) -> Result<SendOptions, FfiError> {
    Ok(serde_json::from_str(&json)?)
}

/// Encode SendOptions to JSON string
#[uniffi::export]
pub fn encode_send_options(options: SendOptions) -> Result<String, FfiError> {
    Ok(serde_json::to_string(&options)?)
}

/// FFI-compatible SecretKey
#[derive(Clone, Serialize, Deserialize, uniffi::Record)]
#[serde(transparent)]
pub struct SecretKey {
    /// Hex-encoded secret key (64 characters)
    pub hex: String,
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretKey")
            .field("hex", &"[REDACTED]")
            .finish()
    }
}

impl SecretKey {
    /// Create a new SecretKey from hex string
    pub fn from_hex(hex: String) -> Result<Self, FfiError> {
        // Validate hex string length (should be 64 characters for 32 bytes)
        if hex.len() != 64 {
            return Err(FfiError::internal(
                "Secret key hex must be exactly 64 characters (32 bytes)",
            ));
        }

        // Validate hex format
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(FfiError::internal(
                "Secret key hex contains invalid characters",
            ));
        }

        Ok(Self { hex })
    }

    /// Generate a random secret key
    pub fn random() -> Self {
        use cdk::nuts::SecretKey as CdkSecretKey;
        let secret_key = CdkSecretKey::generate();
        Self {
            hex: secret_key.to_secret_hex(),
        }
    }
}

impl TryFrom<SecretKey> for cdk::nuts::SecretKey {
    type Error = FfiError;

    fn try_from(key: SecretKey) -> Result<Self, Self::Error> {
        cdk::nuts::SecretKey::from_hex(&key.hex)
            .map_err(|e| FfiError::internal(format!("Invalid secret key: {}", e)))
    }
}

impl From<cdk::nuts::SecretKey> for SecretKey {
    fn from(key: cdk::nuts::SecretKey) -> Self {
        Self {
            hex: key.to_secret_hex(),
        }
    }
}

/// FFI-compatible Receive options
#[derive(Clone, Serialize, Deserialize, uniffi::Record)]
pub struct ReceiveOptions {
    /// Amount split target
    pub amount_split_target: SplitTarget,
    /// P2PK signing keys
    #[serde(default)]
    pub p2pk_signing_keys: Vec<SecretKey>,
    /// Preimages for HTLC conditions
    pub preimages: Vec<String>,
    /// Metadata
    pub metadata: HashMap<String, String>,
}

impl fmt::Debug for ReceiveOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReceiveOptions")
            .field("amount_split_target", &self.amount_split_target)
            .field("p2pk_signing_keys", &"[REDACTED]")
            .field("preimages", &"[REDACTED]")
            .field("metadata", &self.metadata)
            .finish()
    }
}

impl Default for ReceiveOptions {
    fn default() -> Self {
        cdk::wallet::ReceiveOptions::default().into()
    }
}

impl TryFrom<ReceiveOptions> for cdk::wallet::ReceiveOptions {
    type Error = FfiError;

    fn try_from(opts: ReceiveOptions) -> Result<Self, Self::Error> {
        let p2pk_signing_keys = opts
            .p2pk_signing_keys
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<Vec<_>, _>>()?;

        Ok(cdk::wallet::ReceiveOptions {
            amount_split_target: opts.amount_split_target.into(),
            p2pk_signing_keys,
            preimages: opts.preimages,
            metadata: opts.metadata,
        })
    }
}

impl From<cdk::wallet::ReceiveOptions> for ReceiveOptions {
    fn from(opts: cdk::wallet::ReceiveOptions) -> Self {
        Self {
            amount_split_target: opts.amount_split_target.into(),
            p2pk_signing_keys: opts.p2pk_signing_keys.into_iter().map(Into::into).collect(),
            preimages: opts.preimages,
            metadata: opts.metadata,
        }
    }
}

impl ReceiveOptions {
    /// Convert ReceiveOptions to JSON string
    pub fn to_json(&self) -> Result<String, FfiError> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Decode ReceiveOptions from JSON string
#[uniffi::export]
pub fn decode_receive_options(json: String) -> Result<ReceiveOptions, FfiError> {
    Ok(serde_json::from_str(&json)?)
}

/// Encode ReceiveOptions to JSON string
#[uniffi::export]
pub fn encode_receive_options(options: ReceiveOptions) -> Result<String, FfiError> {
    Ok(serde_json::to_string(&options)?)
}

/// FFI-compatible Melt prepare options
#[derive(Clone, Default, Serialize, Deserialize, uniffi::Record)]
pub struct MeltPrepareOptions {
    /// Signing keys for P2PK/HTLC-locked input proofs; keys known to the
    /// wallet are merged in automatically
    #[serde(default)]
    pub p2pk_signing_keys: Vec<SecretKey>,
    /// Preimages for HTLC-locked input proofs
    #[serde(default)]
    pub preimages: Vec<String>,
    /// Metadata
    #[serde(default)]
    pub metadata: HashMap<String, String>,
}

impl fmt::Debug for MeltPrepareOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeltPrepareOptions")
            .field("p2pk_signing_keys", &"[REDACTED]")
            .field("preimages", &"[REDACTED]")
            .field("metadata", &self.metadata)
            .finish()
    }
}

impl TryFrom<MeltPrepareOptions> for cdk::wallet::MeltPrepareOptions {
    type Error = FfiError;

    fn try_from(opts: MeltPrepareOptions) -> Result<Self, Self::Error> {
        let p2pk_signing_keys = opts
            .p2pk_signing_keys
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<Vec<_>, _>>()?;

        Ok(cdk::wallet::MeltPrepareOptions {
            p2pk_signing_keys,
            preimages: opts.preimages,
            metadata: opts.metadata,
        })
    }
}

/// Decode MeltPrepareOptions from JSON string
#[uniffi::export]
pub fn decode_melt_prepare_options(json: String) -> Result<MeltPrepareOptions, FfiError> {
    Ok(serde_json::from_str(&json)?)
}

/// Encode MeltPrepareOptions to JSON string
#[uniffi::export]
pub fn encode_melt_prepare_options(options: MeltPrepareOptions) -> Result<String, FfiError> {
    Ok(serde_json::to_string(&options)?)
}

/// Starting position for each keyset during a seed restore.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, uniffi::Enum)]
pub enum RestoreStart {
    /// Scan every keyset from index zero.
    #[default]
    FromZero,
    /// Inclusive starting indices keyed by encoded keyset ID.
    /// Missing wallet keysets start at zero; unknown or duplicate keyset IDs
    /// are rejected. An index of `u32::MAX` indicates an exhausted keyset with
    /// nothing left to scan.
    ///
    /// Empty batches below the stored counter do not count toward the gap limit.
    /// Obtain per-keyset positions from `Restored.next_keyset_indices` after a
    /// completed restore or from `FfiError::RestoreInterrupted` after an
    /// interrupted restore.
    KeysetIndices {
        /// Map of encoded keyset IDs to inclusive starting indices.
        indices: HashMap<String, u32>,
    },
    /// Subtract a lookback from each stored next derivation index, clamped to
    /// zero. Batches before the stored counter do not count toward the gap limit.
    /// Counters track secret allocation, not completed recovery work, so this
    /// does not reliably resume an interrupted scan.
    Lookback {
        /// Number of indices to look back independently for every keyset.
        count: u32,
    },
}

impl TryFrom<RestoreStart> for cdk::wallet::RestoreStart {
    type Error = FfiError;

    fn try_from(start: RestoreStart) -> Result<Self, Self::Error> {
        match start {
            RestoreStart::FromZero => Ok(Self::FromZero),
            RestoreStart::KeysetIndices { indices } => {
                let mut parsed = HashMap::with_capacity(indices.len());
                for (raw_id, index) in indices {
                    let id = raw_id
                        .parse()
                        .map_err(|_| cdk::Error::InvalidNut13Options {
                            field: "start",
                            reason: "contains an invalid keyset ID",
                        })?;
                    if parsed.insert(id, index).is_some() {
                        return Err(cdk::Error::InvalidNut13Options {
                            field: "start",
                            reason: "contains a duplicate keyset ID",
                        }
                        .into());
                    }
                }
                Ok(Self::KeysetIndices(parsed))
            }
            RestoreStart::Lookback { count } => Ok(Self::Lookback(count)),
        }
    }
}

impl From<cdk::wallet::RestoreStart> for RestoreStart {
    fn from(start: cdk::wallet::RestoreStart) -> Self {
        match start {
            cdk::wallet::RestoreStart::FromZero => Self::FromZero,
            cdk::wallet::RestoreStart::KeysetIndices(indices) => Self::KeysetIndices {
                indices: indices
                    .into_iter()
                    .map(|(id, index)| (id.to_string(), index))
                    .collect(),
            },
            cdk::wallet::RestoreStart::Lookback(count) => Self::Lookback { count },
        }
    }
}

/// FFI-compatible NUT-13 restore options
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct NUT13Options {
    /// Number of blinded messages to request per batch
    pub batch_size: u32,
    /// Number of consecutive empty batches that terminate the scan
    pub max_gap: u32,
    /// Starting position, applied independently to each keyset.
    /// Omit or pass `None` to scan every keyset from index zero.
    #[serde(default)]
    #[uniffi(default = None)]
    pub start: Option<RestoreStart>,
}

impl Default for NUT13Options {
    fn default() -> Self {
        Self {
            batch_size: cdk::wallet::NUT13Options::DEFAULT_BATCH_SIZE,
            max_gap: cdk::wallet::NUT13Options::DEFAULT_MAX_GAP,
            start: None,
        }
    }
}

impl TryFrom<NUT13Options> for cdk::wallet::NUT13Options {
    type Error = FfiError;

    fn try_from(opts: NUT13Options) -> Result<Self, Self::Error> {
        let start = opts
            .start
            .map(TryInto::try_into)
            .transpose()?
            .unwrap_or_default();
        let cdk_opts = Self::new(opts.batch_size, opts.max_gap)?.with_start(start);
        cdk_opts.validate()?;
        Ok(cdk_opts)
    }
}

impl From<cdk::wallet::NUT13Options> for NUT13Options {
    fn from(opts: cdk::wallet::NUT13Options) -> Self {
        Self {
            batch_size: opts.batch_size,
            max_gap: opts.max_gap,
            start: Some(opts.start.into()),
        }
    }
}

/// The one confirm or cancel a prepared operation allows.
///
/// The FFI objects sit behind an `Arc` and clone their fields per call, so a
/// second call would otherwise reach the operation's proofs while the first
/// call still holds them.
#[derive(Debug)]
struct SingleUse(AtomicU8);

impl SingleUse {
    /// Nobody holds the operation.
    const FREE: u8 = 0;
    /// A call holds the operation.
    const CLAIMED: u8 = 1;
    /// The operation is past the point where a second call can reach it.
    const SPENT: u8 = 2;

    /// Start with the operation free.
    fn new() -> Self {
        Self(AtomicU8::new(Self::FREE))
    }

    /// Take the operation for this call.
    fn claim(&self, operation_id: uuid::Uuid) -> Result<(), FfiError> {
        if self
            .0
            .compare_exchange(
                Self::FREE,
                Self::CLAIMED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_err()
        {
            return Err(FfiError::PreparedOperationUsed {
                operation_id: operation_id.to_string(),
            });
        }

        Ok(())
    }

    /// Hand the operation back to the next caller.
    fn release(&self) {
        self.0.store(Self::FREE, Ordering::SeqCst);
    }

    /// Keep every later call off the operation.
    fn spend(&self) {
        self.0.store(Self::SPENT, Ordering::SeqCst);
    }
}

/// Decide what a failed confirm or cancel does to the handle it claimed, from
/// whether the operation is still prepared.
///
/// Only a failure that left the saga prepared is one the mint never acted on,
/// so only that failure can give the handle back. A state the wallet cannot
/// read is treated as the worse case, because a handle wrongly handed back
/// releases inputs the mint may have spent.
fn settle_failure(used: &SingleUse, operation_id: uuid::Uuid, prepared: Result<bool, cdk::Error>) {
    match prepared {
        Ok(true) => used.release(),
        Ok(false) => used.spend(),
        Err(err) => {
            tracing::warn!(
                "Could not read the state of operation {} after a failed call, so recovery owns it: {}",
                operation_id,
                err
            );
            used.spend();
        }
    }
}

/// Settle the claim [`SingleUse::claim`] took around `result`.
async fn settle_claim<T>(
    used: &SingleUse,
    wallet: &cdk::Wallet,
    operation_id: uuid::Uuid,
    result: Result<T, cdk::Error>,
) -> Result<T, FfiError> {
    match result {
        Ok(value) => {
            used.spend();
            Ok(value)
        }
        Err(err) => {
            let prepared = wallet.operation_is_prepared(&operation_id).await;
            settle_failure(used, operation_id, prepared);
            Err(err.into())
        }
    }
}

/// FFI-compatible PreparedSend
///
/// This wraps the data from a prepared send operation along with a reference
/// to the wallet. The actual PreparedSend<'a> from cdk has a lifetime parameter
/// that doesn't work with FFI, so we store the wallet and cached data separately.
///
/// Confirm or cancel it one time only: the operation reserves its proofs once,
/// and a later call on the same handle gets
/// [`FfiError::PreparedOperationUsed`]. A call that fails while the operation
/// is still prepared is the exception, because the mint saw nothing, and it
/// hands the handle back so the caller can cancel.
#[derive(uniffi::Object)]
pub struct PreparedSend {
    wallet: std::sync::Arc<cdk::Wallet>,
    operation_id: uuid::Uuid,
    amount: Amount,
    options: cdk::wallet::SendOptions,
    proofs_to_swap: cdk::nuts::Proofs,
    proofs_to_send: cdk::nuts::Proofs,
    swap_fee: Amount,
    send_fee: Amount,
    used: SingleUse,
}

impl std::fmt::Debug for PreparedSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedSend")
            .field("operation_id", &self.operation_id)
            .field("amount", &self.amount)
            .finish()
    }
}

impl PreparedSend {
    /// Create a new FFI PreparedSend from a cdk::wallet::PreparedSend and wallet
    pub fn new(
        wallet: std::sync::Arc<cdk::Wallet>,
        prepared: &cdk::wallet::PreparedSend<'_>,
    ) -> Self {
        Self {
            wallet,
            operation_id: prepared.operation_id(),
            amount: prepared.amount().into(),
            options: prepared.options().clone(),
            proofs_to_swap: prepared.proofs_to_swap().clone(),
            proofs_to_send: prepared.proofs_to_send().clone(),
            swap_fee: prepared.swap_fee().into(),
            send_fee: prepared.send_fee().into(),
            used: SingleUse::new(),
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl PreparedSend {
    /// Get the operation ID for this prepared send
    pub fn operation_id(&self) -> String {
        self.operation_id.to_string()
    }

    /// Get the amount to send
    pub fn amount(&self) -> Amount {
        self.amount
    }

    /// Get the proofs that will be used
    pub fn proofs(&self) -> Proofs {
        let mut all_proofs: Vec<_> = self
            .proofs_to_swap
            .iter()
            .cloned()
            .map(|p| p.into())
            .collect();
        all_proofs.extend(self.proofs_to_send.iter().cloned().map(|p| p.into()));
        all_proofs
    }

    /// Get the total fee for this send operation
    pub fn fee(&self) -> Amount {
        Amount::new(self.swap_fee.value + self.send_fee.value)
    }

    /// Confirm the prepared send and create a token
    pub async fn confirm(
        self: std::sync::Arc<Self>,
        memo: Option<String>,
    ) -> Result<Token, FfiError> {
        self.used.claim(self.operation_id)?;

        let send_memo = memo.map(|m| cdk::wallet::SendMemo::for_token(&m));
        let result = self
            .wallet
            .confirm_send(
                self.operation_id,
                self.amount.into(),
                self.options.clone(),
                self.proofs_to_swap.clone(),
                self.proofs_to_send.clone(),
                self.swap_fee.into(),
                self.send_fee.into(),
                send_memo,
            )
            .await;
        let token = settle_claim(&self.used, &self.wallet, self.operation_id, result).await?;

        Ok(token.into())
    }

    /// Cancel the prepared send operation
    pub async fn cancel(self: std::sync::Arc<Self>) -> Result<(), FfiError> {
        self.used.claim(self.operation_id)?;

        let result = self.wallet.cancel_send(self.operation_id).await;
        settle_claim(&self.used, &self.wallet, self.operation_id, result).await
    }
}

/// FFI-compatible FinalizedMelt result
#[derive(Clone, uniffi::Record)]
pub struct FinalizedMelt {
    pub quote_id: String,
    pub state: super::quote::QuoteState,
    pub preimage: Option<String>,
    pub change: Option<Proofs>,
    pub amount: Amount,
    pub fee_paid: Amount,
}

impl fmt::Debug for FinalizedMelt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FinalizedMelt")
            .field("quote_id", &self.quote_id)
            .field("state", &self.state)
            .field("preimage", &self.preimage.as_ref().map(|_| "[REDACTED]"))
            .field("change_proof_count", &self.change.as_ref().map(Vec::len))
            .field("amount", &self.amount)
            .field("fee_paid", &self.fee_paid)
            .finish()
    }
}

impl From<cdk_common::common::FinalizedMelt> for FinalizedMelt {
    fn from(finalized: cdk_common::common::FinalizedMelt) -> Self {
        Self {
            quote_id: finalized.quote_id().to_string(),
            state: finalized.state().into(),
            preimage: finalized.payment_proof().map(|s: &str| s.to_string()),
            change: finalized
                .change()
                .map(|proofs| proofs.iter().cloned().map(|p| p.into()).collect()),
            amount: finalized.amount().into(),
            fee_paid: finalized.fee_paid().into(),
        }
    }
}

/// A pending async melt accepted by the mint.
///
/// FFI callers receive this handle when the mint accepts a melt for background
/// processing. Call [`PendingMelt::wait`] from a background task/coroutine to
/// poll existing wallet recovery until the melt settles.
///
/// Mobile apps should also call [`crate::Wallet::recover_incomplete_sagas`] or
/// [`crate::Wallet::finalize_pending_melts`] on startup/resume, because
/// operating systems may suspend or cancel long-running background waits.
#[derive(uniffi::Object)]
pub struct PendingMelt {
    wallet: Arc<cdk::Wallet>,
    quote_id: String,
    operation_id: uuid::Uuid,
    payment_method: cdk_common::PaymentMethod,
}

impl std::fmt::Debug for PendingMelt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingMelt")
            .field("operation_id", &self.operation_id)
            .field("quote_id", &self.quote_id)
            .finish()
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl PendingMelt {
    /// Quote ID for this pending melt.
    pub fn quote_id(&self) -> String {
        self.quote_id.clone()
    }

    /// Operation ID for this pending melt saga.
    pub fn operation_id(&self) -> String {
        self.operation_id.to_string()
    }

    /// Wait for this pending melt to complete.
    ///
    /// This method polls the wallet's existing melt recovery path until the
    /// pending saga finalizes or fails.
    ///
    /// This can wait for an extended period. Swift/Kotlin callers should run it
    /// in a cancellable background task or coroutine, not directly in UI
    /// control flow. If the app is suspended or killed before this returns,
    /// call `Wallet::recover_incomplete_sagas()` or
    /// `Wallet::finalize_pending_melts()` after restart/resume.
    pub async fn wait(&self) -> Result<FinalizedMelt, FfiError> {
        let finalized = self
            .wallet
            .wait_pending_melt(
                self.operation_id,
                &self.quote_id,
                self.payment_method.clone(),
            )
            .await?;

        Ok(finalized.into())
    }
}

/// Result of async-preferred melt confirmation.
///
/// `Paid` means the melt finalized during confirmation. `Pending` means the
/// mint accepted the melt for asynchronous processing; call
/// [`PendingMelt::wait`] to complete the normal app flow.
#[derive(Debug, Clone, uniffi::Enum)]
pub enum MeltConfirmOutcome {
    /// Melt finalized during confirmation.
    Paid { finalized: FinalizedMelt },
    /// Mint accepted async melt processing and the payment is still pending.
    Pending { pending: Arc<PendingMelt> },
}

/// FFI-compatible PreparedMelt
///
/// This wraps the data from a prepared melt operation along with a reference
/// to the wallet. The actual PreparedMelt<'a> from cdk has a lifetime parameter
/// that doesn't work with FFI, so we store the wallet and cached data separately.
///
/// Confirm or cancel it one time only: the operation reserves its proofs once,
/// and a later call on the same handle gets
/// [`FfiError::PreparedOperationUsed`]. A call that fails while the operation
/// is still prepared is the exception, because the mint saw nothing, and it
/// hands the handle back so the caller can cancel.
#[derive(uniffi::Object)]
pub struct PreparedMelt {
    wallet: Arc<cdk::Wallet>,
    operation_id: uuid::Uuid,
    quote: cdk_common::wallet::MeltQuote,
    proofs: cdk::nuts::Proofs,
    proofs_to_swap: cdk::nuts::Proofs,
    swap_fee: Amount,
    input_fee: Amount,
    input_fee_without_swap: Amount,
    metadata: HashMap<String, String>,
    used: SingleUse,
}

impl std::fmt::Debug for PreparedMelt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedMelt")
            .field("operation_id", &self.operation_id)
            .field("quote_id", &self.quote.id)
            .field("amount", &self.quote.amount)
            .finish()
    }
}

impl PreparedMelt {
    /// Create a new FFI PreparedMelt from a cdk::wallet::PreparedMelt and wallet
    pub fn new(wallet: Arc<cdk::Wallet>, prepared: &cdk::wallet::PreparedMelt<'_>) -> Self {
        Self {
            wallet,
            operation_id: prepared.operation_id(),
            quote: prepared.quote().clone(),
            proofs: prepared.proofs().clone(),
            proofs_to_swap: prepared.proofs_to_swap().clone(),
            swap_fee: prepared.swap_fee().into(),
            input_fee: prepared.input_fee().into(),
            input_fee_without_swap: prepared.input_fee_without_swap().into(),
            metadata: prepared.metadata().clone(),
            used: SingleUse::new(),
        }
    }

    async fn confirm_prefer_async_with_options(
        &self,
        options: MeltConfirmOptions,
    ) -> Result<MeltConfirmOutcome, FfiError> {
        self.used.claim(self.operation_id)?;

        let result = self
            .wallet
            .confirm_prepared_melt_prefer_async_with_options(
                self.operation_id,
                self.quote.clone(),
                self.proofs.clone(),
                self.proofs_to_swap.clone(),
                self.input_fee.into(),
                self.input_fee_without_swap.into(),
                self.metadata.clone(),
                options.into(),
            )
            .await;
        let outcome = settle_claim(&self.used, &self.wallet, self.operation_id, result).await?;

        match outcome {
            cdk::wallet::MeltOutcome::Paid(finalized) => Ok(MeltConfirmOutcome::Paid {
                finalized: finalized.into(),
            }),
            cdk::wallet::MeltOutcome::Pending(_) => Ok(MeltConfirmOutcome::Pending {
                pending: Arc::new(PendingMelt {
                    wallet: Arc::clone(&self.wallet),
                    quote_id: self.quote.id.clone(),
                    operation_id: self.operation_id,
                    payment_method: self.quote.payment_method.clone(),
                }),
            }),
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl PreparedMelt {
    /// Get the operation ID for this prepared melt
    pub fn operation_id(&self) -> String {
        self.operation_id.to_string()
    }

    /// Get the quote ID
    pub fn quote_id(&self) -> String {
        self.quote.id.clone()
    }

    /// Get the amount to be melted
    pub fn amount(&self) -> Amount {
        self.quote.amount.into()
    }

    /// Get the fee reserve from the quote
    pub fn fee_reserve(&self) -> Amount {
        self.quote.fee_reserve.into()
    }

    /// Get the swap fee
    pub fn swap_fee(&self) -> Amount {
        self.swap_fee
    }

    /// Get the input fee
    pub fn input_fee(&self) -> Amount {
        self.input_fee
    }

    /// Get the total fee (swap fee + input fee)
    pub fn total_fee(&self) -> Amount {
        Amount::new(self.swap_fee.value + self.input_fee.value)
    }

    /// Returns true if a swap would be performed (proofs_to_swap is not empty)
    pub fn requires_swap(&self) -> bool {
        !self.proofs_to_swap.is_empty()
    }

    /// Get the total fee if swap is performed (current default behavior)
    pub fn total_fee_with_swap(&self) -> Amount {
        Amount::new(self.swap_fee.value + self.input_fee.value)
    }

    /// Get the input fee if swap is skipped (fee on all proofs sent directly)
    pub fn input_fee_without_swap(&self) -> Amount {
        self.input_fee_without_swap
    }

    /// Get the fee savings from skipping the swap
    pub fn fee_savings_without_swap(&self) -> Amount {
        let total_with = self.swap_fee.value + self.input_fee.value;
        let total_without = self.input_fee_without_swap.value;
        if total_with > total_without {
            Amount::new(total_with - total_without)
        } else {
            Amount::new(0)
        }
    }

    /// Get the expected change amount if swap is skipped
    pub fn change_amount_without_swap(&self) -> Amount {
        use cdk::nuts::nut00::ProofsMethods;
        let all_proofs_total = self.proofs.total_amount().unwrap_or(cdk::Amount::ZERO)
            + self
                .proofs_to_swap
                .total_amount()
                .unwrap_or(cdk::Amount::ZERO);
        let needed =
            self.quote.amount + self.quote.fee_reserve + self.input_fee_without_swap.into();
        all_proofs_total
            .checked_sub(needed)
            .map(|a| a.into())
            .unwrap_or(Amount::new(0))
    }

    /// Get the proofs that will be used
    pub fn proofs(&self) -> Proofs {
        self.proofs.iter().cloned().map(|p| p.into()).collect()
    }

    /// Confirm the prepared melt and execute the payment
    pub async fn confirm(&self) -> Result<FinalizedMelt, FfiError> {
        self.confirm_with_options(MeltConfirmOptions::default())
            .await
    }

    /// Confirm the prepared melt with custom options
    pub async fn confirm_with_options(
        &self,
        options: MeltConfirmOptions,
    ) -> Result<FinalizedMelt, FfiError> {
        self.used.claim(self.operation_id)?;

        let result = self
            .wallet
            .confirm_prepared_melt_with_options(
                self.operation_id,
                self.quote.clone(),
                self.proofs.clone(),
                self.proofs_to_swap.clone(),
                self.input_fee.into(),
                self.input_fee_without_swap.into(),
                self.metadata.clone(),
                options.into(),
            )
            .await;
        let finalized = settle_claim(&self.used, &self.wallet, self.operation_id, result).await?;

        Ok(finalized.into())
    }

    /// Confirm the prepared melt using NUT-05 async support when the mint accepts it.
    ///
    /// If the melt completes immediately, this returns
    /// `MeltConfirmOutcome::Paid`. If the mint accepts the payment for
    /// background processing, this returns `MeltConfirmOutcome::Pending` with a
    /// `PendingMelt` handle.
    ///
    /// FFI callers should call `PendingMelt::wait()` from a background
    /// task/coroutine to poll for completion. Mobile apps should also call
    /// `recover_incomplete_sagas()` or `finalize_pending_melts()` on
    /// startup/resume, because operating systems may suspend or cancel
    /// long-running background waits.
    pub async fn confirm_prefer_async(&self) -> Result<MeltConfirmOutcome, FfiError> {
        self.confirm_prefer_async_with_options(MeltConfirmOptions::default())
            .await
    }

    /// Cancel the prepared melt and release reserved proofs
    pub async fn cancel(&self) -> Result<(), FfiError> {
        self.used.claim(self.operation_id)?;

        let result = self.wallet.cancel_prepared_melt(self.operation_id).await;
        settle_claim(&self.used, &self.wallet, self.operation_id, result).await
    }
}

/// FFI-compatible MeltOptions
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Enum)]
pub enum MeltOptions {
    /// MPP (Multi-Part Payments) options
    Mpp { amount: Amount },
    /// Amountless options
    Amountless { amount_msat: Amount },
}

impl From<MeltOptions> for cdk::nuts::MeltOptions {
    fn from(opts: MeltOptions) -> Self {
        match opts {
            MeltOptions::Mpp { amount } => {
                let cdk_amount: cdk::Amount = amount.into();
                cdk::nuts::MeltOptions::new_mpp(cdk_amount)
            }
            MeltOptions::Amountless { amount_msat } => {
                let cdk_amount: cdk::Amount = amount_msat.into();
                cdk::nuts::MeltOptions::new_amountless(cdk_amount)
            }
        }
    }
}

impl From<cdk::nuts::MeltOptions> for MeltOptions {
    fn from(opts: cdk::nuts::MeltOptions) -> Self {
        match opts {
            cdk::nuts::MeltOptions::Mpp { mpp } => MeltOptions::Mpp {
                amount: mpp.amount.into(),
            },
            cdk::nuts::MeltOptions::Amountless { amountless } => MeltOptions::Amountless {
                amount_msat: amountless.amount_msat.into(),
            },
        }
    }
}

/// Restored Data
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct Restored {
    pub spent: Amount,
    pub unspent: Amount,
    pub pending: Amount,
    /// Next derivation index to scan for each keyset in this wallet.
    /// Pass to `RestoreStart::KeysetIndices` to continue from each keyset's
    /// next index (completed keysets still re-probe their `max_gap` empty tail).
    pub next_keyset_indices: HashMap<String, u32>,
}

impl From<cdk_common::wallet::Restored> for Restored {
    fn from(restored: cdk_common::wallet::Restored) -> Self {
        Self {
            spent: restored.spent.into(),
            unspent: restored.unspent.into(),
            pending: restored.pending.into(),
            next_keyset_indices: restored
                .next_keyset_indices
                .into_iter()
                .map(|(id, index)| (id.to_string(), index))
                .collect(),
        }
    }
}

/// Report of wallet saga recovery operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, uniffi::Record)]
pub struct RecoveryReport {
    /// Operations successfully completed after crash.
    pub recovered: u64,
    /// Operations rolled back and resources released.
    pub compensated: u64,
    /// Operations still pending and left for a later retry.
    pub skipped: u64,
    /// Operations that could not be recovered.
    pub failed: u64,
}

impl From<cdk::wallet::RecoveryReport> for RecoveryReport {
    fn from(report: cdk::wallet::RecoveryReport) -> Self {
        Self {
            recovered: report.recovered as u64,
            compensated: report.compensated as u64,
            skipped: report.skipped as u64,
            failed: report.failed as u64,
        }
    }
}

/// FFI-compatible options for confirming a melt operation
#[derive(Debug, Clone, Default, Serialize, Deserialize, uniffi::Record)]
pub struct MeltConfirmOptions {
    /// Skip the pre-melt swap and send proofs directly to melt.
    /// When true, saves swap input fees but gets change from melt instead.
    pub skip_swap: bool,
}

impl From<MeltConfirmOptions> for cdk::wallet::MeltConfirmOptions {
    fn from(opts: MeltConfirmOptions) -> Self {
        cdk::wallet::MeltConfirmOptions {
            skip_swap: opts.skip_swap,
        }
    }
}

impl From<cdk::wallet::MeltConfirmOptions> for MeltConfirmOptions {
    fn from(opts: cdk::wallet::MeltConfirmOptions) -> Self {
        Self {
            skip_swap: opts.skip_swap,
        }
    }
}

/// FFI-compatible WalletKey
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct WalletKey {
    /// Mint Url
    pub mint_url: MintUrl,
    /// Currency Unit
    pub unit: CurrencyUnit,
}

impl TryFrom<WalletKey> for cdk::WalletKey {
    type Error = FfiError;

    fn try_from(value: WalletKey) -> Result<Self, Self::Error> {
        Ok(Self {
            mint_url: value.mint_url.try_into()?,
            unit: value.unit.into(),
        })
    }
}

impl From<cdk::WalletKey> for WalletKey {
    fn from(value: cdk::WalletKey) -> Self {
        Self {
            mint_url: value.mint_url.into(),
            unit: value.unit.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::proof::Proof;

    #[test]
    fn nut13_options_convert_all_start_modes() {
        let first_id = "009a1f293253e41e".to_string();
        let second_id = "00ad268c4d1f5826".to_string();
        for start in [
            RestoreStart::FromZero,
            RestoreStart::Lookback { count: 0 },
            RestoreStart::Lookback { count: 100 },
            RestoreStart::KeysetIndices {
                indices: HashMap::from([(first_id.clone(), 1_000), (second_id, 250)]),
            },
            RestoreStart::KeysetIndices {
                indices: HashMap::from([(first_id, u32::MAX)]),
            },
        ] {
            let opts = NUT13Options {
                batch_size: 25,
                max_gap: 2,
                start: Some(start.clone()),
            };
            let converted: cdk::wallet::NUT13Options = opts.try_into().unwrap();
            let roundtrip = NUT13Options::from(converted);
            assert_eq!(roundtrip.batch_size, 25);
            assert_eq!(roundtrip.max_gap, 2);
            assert_eq!(roundtrip.start, Some(start));
        }

        let default_opts = NUT13Options::default();
        assert_eq!(default_opts.start, None);
        let converted_default: cdk::wallet::NUT13Options = default_opts.try_into().unwrap();
        assert_eq!(converted_default.start, cdk::wallet::RestoreStart::FromZero);
    }

    #[test]
    fn nut13_options_reject_invalid_keyset_ids_duplicates_and_batch_options() {
        let invalid_id = NUT13Options {
            start: Some(RestoreStart::KeysetIndices {
                indices: HashMap::from([("invalid".to_string(), 100)]),
            }),
            ..Default::default()
        };
        let err = cdk::wallet::NUT13Options::try_from(invalid_id).unwrap_err();
        assert!(
            matches!(err, FfiError::Cdk { .. }),
            "expected Cdk error, got {err:?}"
        );
        assert!(err.to_string().contains("invalid keyset ID"), "{err}");

        let duplicate_case_id = NUT13Options {
            start: Some(RestoreStart::KeysetIndices {
                indices: HashMap::from([
                    ("009a1f293253e41e".to_string(), 10),
                    ("009A1F293253E41E".to_string(), 20),
                ]),
            }),
            ..Default::default()
        };
        let err = cdk::wallet::NUT13Options::try_from(duplicate_case_id).unwrap_err();
        assert!(
            matches!(err, FfiError::Cdk { .. }),
            "expected Cdk error, got {err:?}"
        );
        assert!(err.to_string().contains("duplicate keyset ID"), "{err}");

        for (batch_size, max_gap) in [(0, 1), (1, 0)] {
            let opts = NUT13Options {
                batch_size,
                max_gap,
                start: Some(RestoreStart::Lookback { count: 100 }),
            };
            let err = cdk::wallet::NUT13Options::try_from(opts).unwrap_err();
            assert!(
                matches!(err, FfiError::Cdk { .. }),
                "expected Cdk error, got {err:?}"
            );
        }
    }

    #[test]
    fn nut13_options_json_defaults_to_a_full_scan() {
        let opts: NUT13Options = serde_json::from_str(r#"{"batch_size":25,"max_gap":2}"#).unwrap();
        assert_eq!(opts.start, None);
        let converted: cdk::wallet::NUT13Options = opts.try_into().unwrap();
        assert_eq!(converted.start, cdk::wallet::RestoreStart::FromZero);
    }

    #[test]
    fn receive_options_debug_redacts_preimages() {
        let preimage = "ffi-receive-preimage-secret";
        let options = ReceiveOptions {
            preimages: vec![preimage.to_string()],
            ..Default::default()
        };

        let debug = format!("{options:?}");

        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(preimage));
    }

    fn claimed_operation() -> (SingleUse, uuid::Uuid) {
        let used = SingleUse::new();
        let operation_id = uuid::Uuid::new_v4();
        used.claim(operation_id)
            .expect("the first call owns the operation");
        (used, operation_id)
    }

    fn assert_handle_is_used(used: &SingleUse, operation_id: uuid::Uuid) {
        let err = used
            .claim(operation_id)
            .expect_err("a second call must not reach the operation's proofs");
        assert!(
            matches!(err, FfiError::PreparedOperationUsed { .. }),
            "expected PreparedOperationUsed, got: {err:?}"
        );
    }

    #[test]
    fn a_prepared_operation_is_single_use() {
        let (used, operation_id) = claimed_operation();

        assert_handle_is_used(&used, operation_id);
    }

    #[test]
    fn a_failure_that_left_the_operation_prepared_gives_the_handle_back() {
        let (used, operation_id) = claimed_operation();

        settle_failure(&used, operation_id, Ok(true));

        used.claim(operation_id)
            .expect("a cancel still has to reach an operation the mint never saw");
    }

    #[test]
    fn a_failure_past_the_prepared_state_keeps_the_handle() {
        let (used, operation_id) = claimed_operation();

        settle_failure(&used, operation_id, Ok(false));

        assert_handle_is_used(&used, operation_id);
    }

    #[test]
    fn an_unreadable_state_keeps_the_handle() {
        let (used, operation_id) = claimed_operation();

        settle_failure(
            &used,
            operation_id,
            Err(cdk::Error::Custom("no connection".to_string())),
        );

        assert_handle_is_used(&used, operation_id);
    }

    #[test]
    fn a_call_that_succeeded_keeps_the_handle() {
        let (used, operation_id) = claimed_operation();

        used.spend();

        assert_handle_is_used(&used, operation_id);
    }

    #[test]
    fn finalized_melt_debug_redacts_preimage_and_change_proofs() {
        let preimage = "payment-preimage";
        let proof_secret = "change-proof-secret";
        let finalized = FinalizedMelt {
            quote_id: "public-melt-quote-id".to_string(),
            state: super::super::quote::QuoteState::Paid,
            preimage: Some(preimage.to_string()),
            change: Some(vec![Proof {
                amount: Amount::new(1),
                secret: proof_secret.to_string(),
                c: "public-signature".to_string(),
                keyset_id: "public-keyset-id".to_string(),
                witness: None,
                dleq: None,
                p2pk_e: None,
            }]),
            amount: Amount::new(100),
            fee_paid: Amount::new(1),
        };

        let debug = format!("{finalized:?}");

        assert!(debug.contains("public-melt-quote-id"));
        assert!(debug.contains("change_proof_count: Some(1)"));
        assert!(!debug.contains(preimage));
        assert!(!debug.contains(proof_secret));
    }
}
