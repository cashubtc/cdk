//! Wallet Types

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use bitcoin::bip32::DerivationPath;
use bitcoin::hashes::{sha256, Hash, HashEngine};
use cashu::amount::SplitTarget;
use cashu::nuts::nut01::ProofId;
use cashu::util::hex;
use cashu::{nut00, PaymentMethod, Proof, Proofs, PublicKey};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::mint_quote::quote_state_from_amounts;
use crate::mint_url::MintUrl;
use crate::nuts::{
    CurrencyUnit, MeltQuoteState, MintQuoteState, SecretKey, SpendingConditions, State,
};
use crate::{Amount, Error};

pub mod saga;

pub use saga::{
    IssueSagaState, MeltOperationData, MeltSagaState, MintOperationData, OperationData,
    ReceiveOperationData, ReceiveSagaState, SendOperationData, SendSagaState, SwapOperationData,
    SwapOutput, SwapSagaState, WalletSaga, WalletSagaState,
};

/// Wallet Key
#[derive(Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WalletKey {
    /// Mint Url
    pub mint_url: MintUrl,
    /// Currency Unit
    pub unit: CurrencyUnit,
}

impl fmt::Display for WalletKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "mint_url: {}, unit: {}", self.mint_url, self.unit,)
    }
}

impl WalletKey {
    /// Create new [`WalletKey`]
    pub fn new(mint_url: MintUrl, unit: CurrencyUnit) -> Self {
        Self { mint_url, unit }
    }
}

/// Proof info
#[derive(Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofInfo {
    /// Proof
    #[serde(with = "stored_proof")]
    pub proof: Proof,
    /// y
    pub y: ProofId,
    /// Mint Url
    pub mint_url: MintUrl,
    /// Proof State
    pub state: State,
    /// Proof Spending Conditions
    pub spending_condition: Option<SpendingConditions>,
    /// Unit
    pub unit: CurrencyUnit,
    /// NUT-13 derivation index for deterministic proofs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derivation_index: Option<u32>,
    /// Operation ID that is using/spending this proof
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_by_operation: Option<Uuid>,
    /// Operation ID that created this proof
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_operation: Option<Uuid>,
}

// Local proof records keep aggregate members recoverable outside a request.
mod stored_proof {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Proof;
    use crate::nut00::pq::TransferProof;
    #[derive(Serialize)]
    struct Record<'a> {
        #[serde(flatten)]
        proof: &'a Proof,
        #[serde(skip_serializing_if = "Option::is_none")]
        indexed_pq: Option<String>,
    }
    pub(super) fn serialize<S: Serializer>(proof: &Proof, s: S) -> Result<S::Ok, S::Error> {
        let indexed_pq = proof
            .c_pq
            .as_ref()
            .filter(|p| !p.is_standalone())
            .map(|p| crate::util::hex::encode(p.to_storage()));
        Record { proof, indexed_pq }.serialize(s)
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Proof, D::Error> {
        #[derive(Deserialize)]
        struct Owned {
            #[serde(flatten)]
            proof: Proof,
            indexed_pq: Option<String>,
        }
        let Owned {
            mut proof,
            indexed_pq,
        } = Owned::deserialize(d)?;
        if let Some(storage) = indexed_pq {
            use serde::de::Error as _;
            if proof.c_pq.is_some() {
                return Err(D::Error::custom("duplicate local proof"));
            }
            let bytes = crate::util::hex::decode(storage).map_err(D::Error::custom)?;
            proof.c_pq = Some(TransferProof::from_storage(bytes).map_err(D::Error::custom)?);
        }
        Ok(proof)
    }
    pub(super) mod optional_list {
        use super::*;
        #[derive(Serialize)]
        #[serde(transparent)]
        struct Borrowed<'a>(#[serde(serialize_with = "super::serialize")] &'a Proof);
        #[derive(Deserialize)]
        #[serde(transparent)]
        struct Owned(#[serde(deserialize_with = "super::deserialize")] Proof);
        pub(crate) fn serialize<S: Serializer>(
            proofs: &Option<Vec<Proof>>,
            s: S,
        ) -> Result<S::Ok, S::Error> {
            proofs
                .as_ref()
                .map(|ps| ps.iter().map(Borrowed).collect::<Vec<_>>())
                .serialize(s)
        }
        pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
            d: D,
        ) -> Result<Option<Vec<Proof>>, D::Error> {
            Ok(Option::<Vec<Owned>>::deserialize(d)?
                .map(|ps| ps.into_iter().map(|p| p.0).collect()))
        }
    }
}

impl fmt::Debug for ProofInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProofInfo")
            .field("amount", &self.proof.amount)
            .field("keyset_id", &self.proof.keyset_id)
            .field("proof", &"[REDACTED]")
            .field("y", &self.y)
            .field("mint_url", &self.mint_url)
            .field("state", &self.state)
            .field("spending_condition", &self.spending_condition)
            .field("unit", &self.unit)
            .field("used_by_operation", &self.used_by_operation)
            .field("created_by_operation", &self.created_by_operation)
            .finish()
    }
}

impl ProofInfo {
    /// Create new [`ProofInfo`]
    pub fn new(
        proof: Proof,
        mint_url: MintUrl,
        state: State,
        unit: CurrencyUnit,
    ) -> Result<Self, Error> {
        let y = proof.y()?;

        let spending_condition: Option<SpendingConditions> = (&proof.secret).try_into().ok();

        Ok(Self {
            proof,
            y,
            mint_url,
            state,
            spending_condition,
            unit,
            derivation_index: None,
            used_by_operation: None,
            created_by_operation: None,
        })
    }

    /// Create new [`ProofInfo`] with operation tracking
    pub fn new_with_operations(
        proof: Proof,
        mint_url: MintUrl,
        state: State,
        unit: CurrencyUnit,
        used_by_operation: Option<Uuid>,
        created_by_operation: Option<Uuid>,
    ) -> Result<Self, Error> {
        let y = proof.y()?;

        let spending_condition: Option<SpendingConditions> = (&proof.secret).try_into().ok();

        Ok(Self {
            proof,
            y,
            mint_url,
            state,
            spending_condition,
            unit,
            derivation_index: None,
            used_by_operation,
            created_by_operation,
        })
    }

    /// Set the NUT-13 derivation index for this proof.
    pub fn with_derivation_index(mut self, derivation_index: u32) -> Self {
        self.derivation_index = Some(derivation_index);
        self
    }

    /// Check if [`Proof`] matches conditions
    pub fn matches_conditions(
        &self,
        mint_url: &Option<MintUrl>,
        unit: &Option<CurrencyUnit>,
        state: &Option<Vec<State>>,
        spending_conditions: &Option<Vec<SpendingConditions>>,
    ) -> bool {
        if let Some(mint_url) = mint_url {
            if mint_url.ne(&self.mint_url) {
                return false;
            }
        }

        if let Some(unit) = unit {
            if unit.ne(&self.unit) {
                return false;
            }
        }

        if let Some(state) = state {
            if !state.contains(&self.state) {
                return false;
            }
        }

        if let Some(spending_conditions) = spending_conditions {
            match &self.spending_condition {
                None => {
                    if !spending_conditions.is_empty() {
                        return false;
                    }
                }
                Some(s) => {
                    if !spending_conditions.contains(s) {
                        return false;
                    }
                }
            }
        }

        true
    }
}

/// Mint Quote Info
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MintQuote {
    /// Quote id
    pub id: String,
    /// Mint Url
    pub mint_url: MintUrl,
    /// Payment method
    pub payment_method: PaymentMethod,
    /// Requested or fixed quote amount, when defined by the payment method.
    ///
    /// Variable-amount methods such as onchain leave this unset and track
    /// funds through `amount_paid` and `amount_issued`.
    pub amount: Option<Amount>,
    /// Unit of quote
    pub unit: CurrencyUnit,
    /// Quote payment request e.g. bolt11
    pub request: String,
    /// Quote state
    pub state: MintQuoteState,
    /// Expiration time of quote
    pub expiry: u64,
    /// Secretkey for signing mint quotes [NUT-20]
    pub secret_key: Option<SecretKey>,
    /// Amount minted
    #[serde(default)]
    pub amount_issued: Amount,
    /// Amount paid to the mint for the quote
    #[serde(default)]
    pub amount_paid: Amount,
    /// Unix timestamp indicating when the mint quote was last updated
    #[serde(default)]
    pub updated_at: u64,
    /// Estimated confirmation target in blocks for onchain quotes
    pub estimated_blocks: Option<u32>,
    /// Operation ID that has reserved this quote (for saga pattern)
    #[serde(default)]
    pub used_by_operation: Option<String>,
    /// Version for optimistic locking
    #[serde(default)]
    pub version: u32,
}

/// Melt Quote Info
#[derive(Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeltQuote {
    /// Quote id
    pub id: String,
    /// Mint Url
    pub mint_url: Option<MintUrl>,
    /// Quote unit
    pub unit: CurrencyUnit,
    /// Quote amount
    pub amount: Amount,
    /// Quote Payment request e.g. bolt11
    pub request: String,
    /// Quote fee reserve
    pub fee_reserve: Amount,
    /// Quote state
    pub state: MeltQuoteState,
    /// Expiration time of quote
    pub expiry: u64,
    /// Payment proof (e.g. Lightning preimage or onchain outpoint)
    #[serde(alias = "payment_preimage")]
    pub payment_proof: Option<String>,
    /// Estimated confirmation target in blocks for onchain quotes
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_blocks: Option<u32>,
    /// Selected fee option index for onchain quotes
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_index: Option<u32>,
    /// Payment method
    pub payment_method: PaymentMethod,
    /// Operation ID that has reserved this quote (for saga pattern)
    #[serde(default)]
    pub used_by_operation: Option<String>,
    /// Version for optimistic locking
    #[serde(default)]
    pub version: u32,
}

impl fmt::Debug for MeltQuote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeltQuote")
            .field("id", &self.id)
            .field("mint_url", &self.mint_url)
            .field("unit", &self.unit)
            .field("amount", &self.amount)
            .field("request", &self.request)
            .field("fee_reserve", &self.fee_reserve)
            .field("state", &self.state)
            .field("expiry", &self.expiry)
            .field(
                "payment_proof",
                &self.payment_proof.as_ref().map(|_| "[REDACTED]"),
            )
            .field("estimated_blocks", &self.estimated_blocks)
            .field("fee_index", &self.fee_index)
            .field("payment_method", &self.payment_method)
            .field("used_by_operation", &self.used_by_operation)
            .field("version", &self.version)
            .finish()
    }
}

/// Quotes and fee information for a maximum cross-mint Lightning transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossMintTransferQuote {
    /// Quote used to receive the Lightning payment at the destination mint.
    pub mint_quote: MintQuote,
    /// Quote used to pay the destination invoice from the source mint.
    pub melt_quote: MeltQuote,
    /// Input fee for spending all currently unspent source proofs.
    pub input_fee: Amount,
}

impl MintQuote {
    /// Create a new MintQuote
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        mint_url: MintUrl,
        payment_method: PaymentMethod,
        amount: Option<Amount>,
        unit: CurrencyUnit,
        request: String,
        expiry: u64,
        secret_key: Option<SecretKey>,
    ) -> Self {
        Self {
            id,
            mint_url,
            payment_method,
            amount,
            unit,
            request,
            state: MintQuoteState::Unpaid,
            expiry,
            secret_key,
            amount_issued: Amount::ZERO,
            amount_paid: Amount::ZERO,
            updated_at: 0,
            estimated_blocks: None,
            used_by_operation: None,
            version: 0,
        }
    }

    /// Calculate the total amount including any fees
    pub fn total_amount(&self) -> Amount {
        self.amount_paid
    }

    /// Derive quote state from the tracked payment and issuance counters.
    pub fn state_from_amounts(&self) -> MintQuoteState {
        quote_state_from_amounts(self.amount_paid, self.amount_issued).unwrap_or(self.state)
    }

    /// Update quote state from the tracked payment and issuance counters.
    pub fn update_state_from_amounts(&mut self) {
        self.state = self.state_from_amounts();
    }

    /// Check if the quote has expired
    pub fn is_expired(&self, current_time: u64) -> bool {
        current_time > self.expiry
    }

    /// Amount that can be minted
    pub fn amount_mintable(&self) -> Amount {
        if self.payment_method == PaymentMethod::BOLT11 {
            // BOLT11 is all-or-nothing: mint full amount when state is Paid
            if self.state == MintQuoteState::Paid {
                self.amount.unwrap_or(Amount::ZERO)
            } else {
                Amount::ZERO
            }
        } else {
            // Other payment methods track incremental payments
            self.amount_paid
                .checked_sub(self.amount_issued)
                .unwrap_or(Amount::ZERO)
        }
    }
}

/// Amounts recovered during a restore operation
#[derive(Debug, Clone, Hash, PartialEq, Eq, Default)]
pub struct Restored {
    /// Amount in the restore that has already been spent
    pub spent: Amount,
    /// Amount restored that is unspent
    pub unspent: Amount,
    /// Amount restored that is pending
    pub pending: Amount,
}

/// Options for restoring a wallet from seed.
///
/// Defaults match the NUT-13 spec recommendation
/// (<https://github.com/cashubtc/nuts/blob/main/13.md#generate-blindedmessages>):
/// a batch of 100 blinded messages and three consecutive empty batches to
/// signal end-of-history. Callers that need more conservative pacing or
/// different gap tolerance can override either field.
#[derive(Debug, Clone)]
pub struct NUT13Options {
    /// Number of blinded messages to request per batch.
    pub batch_size: u32,
    /// Number of consecutive empty batches that terminate the scan.
    pub max_gap: u32,
}

impl Default for NUT13Options {
    fn default() -> Self {
        Self {
            batch_size: Self::DEFAULT_BATCH_SIZE,
            max_gap: Self::DEFAULT_MAX_GAP,
        }
    }
}

impl NUT13Options {
    /// NUT-13 default restore batch size.
    pub const DEFAULT_BATCH_SIZE: u32 = 100;

    /// NUT-13 default restore gap limit.
    pub const DEFAULT_MAX_GAP: u32 = 3;

    /// Create new NUT-13 restore options.
    pub fn new(batch_size: u32, max_gap: u32) -> Result<Self, Error> {
        let opts = Self {
            batch_size,
            max_gap,
        };
        opts.validate()?;
        Ok(opts)
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.batch_size == 0 {
            return Err(Error::InvalidNut13Options {
                field: "batch_size",
                reason: "must be greater than zero",
            });
        }

        if self.max_gap == 0 {
            return Err(Error::InvalidNut13Options {
                field: "max_gap",
                reason: "must be greater than zero",
            });
        }

        Ok(())
    }
}

/// Send options
#[derive(Clone, Default)]
pub struct SendOptions {
    /// Memo
    pub memo: Option<SendMemo>,
    /// NUT-10 spending conditions (P2PK or HTLC) to lock the sent proofs to.
    /// Pre-v3 keysets only; on a v3 keyset, lock with `nutroot`.
    pub conditions: Option<SpendingConditions>,
    /// Amount split target
    pub amount_split_target: SplitTarget,
    /// Send kind
    pub send_kind: SendKind,
    /// Include fee
    pub include_fee: bool,
    /// Maximum number of proofs to include in the token
    pub max_proofs: Option<usize>,
    /// Metadata
    pub metadata: HashMap<String, String>,
    /// Blind the P2PK `conditions` (NUT-28). Pre-v3 keysets only.
    pub use_p2bk: bool,
    /// Signing keys for locked input proofs: P2PK conditions on pre-v3
    /// keysets and nutroot locks on v3 keysets. Auto-detected from the
    /// wallet keyring if omitted.
    pub signing_keys: Vec<SecretKey>,
    /// How P2PK-locked input proofs should be handled during send. Pre-v3
    /// keysets only.
    pub p2pk_locked_proof_send_mode: P2PKLockedProofSendMode,
    /// Lock the sent v3 proofs to a NUT-18 `nutroot` option; the send swaps
    /// into the payer-built secrets and carries their spend info
    pub nutroot: Option<crate::nuts::nut18::NutrootOption>,
}

impl fmt::Debug for SendOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SendOptions")
            .field("memo", &self.memo)
            .field("conditions", &self.conditions)
            .field("amount_split_target", &self.amount_split_target)
            .field("send_kind", &self.send_kind)
            .field("include_fee", &self.include_fee)
            .field("max_proofs", &self.max_proofs)
            .field("metadata", &self.metadata)
            .field("use_p2bk", &self.use_p2bk)
            .field("signing_keys", &"[redacted]")
            .field(
                "p2pk_locked_proof_send_mode",
                &self.p2pk_locked_proof_send_mode,
            )
            .field("nutroot", &self.nutroot)
            .finish()
    }
}

/// Send behavior for selected P2PK-locked input proofs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum P2PKLockedProofSendMode {
    /// Swap locked proofs into fresh proofs before creating the token
    #[default]
    Swap,
    /// Sign locked proofs and include them directly in the token
    SignAndSend,
}

/// Send memo
#[derive(Debug, Clone)]
pub struct SendMemo {
    /// Memo
    pub memo: String,
    /// Include memo in token
    pub include_memo: bool,
}

impl SendMemo {
    /// Create a new send memo
    pub fn for_token(memo: &str) -> Self {
        Self {
            memo: memo.to_string(),
            include_memo: true,
        }
    }
}

/// Receive options
#[derive(Clone, Default)]
pub struct ReceiveOptions {
    /// Amount split target
    pub amount_split_target: SplitTarget,
    /// Signing keys for locked proofs: P2PK and HTLC conditions on pre-v3
    /// keysets, and nutroot locks on v3 keysets
    pub signing_keys: Vec<SecretKey>,
    /// Preimages for HTLC conditions on pre-v3 keysets and hashlock leaves
    /// on v3 keysets
    pub preimages: Vec<String>,
    /// Metadata
    pub metadata: HashMap<String, String>,
    /// Optional leaf policy for a generic v3 key-path sweep. When set,
    /// refund leaves must open at least this many seconds from now, and
    /// threshold and hashlock leaves are refused. By default the wallet
    /// attempts the swap immediately and credits it on success.
    pub v3_min_refund_horizon: Option<u64>,
    /// The locking options of the NUT-18 request these proofs pay. When it
    /// carries an option, every proof must match the option for its keyset:
    /// a v3 proof the `nutroot` option exactly (NUT-18 payee checks, with the
    /// requested tree replacing the generic leaf policy), a pre-v3 proof the
    /// spending conditions of the `nut10` option. A proof whose keyset has
    /// no option in the request is refused.
    pub payment_request_lock: Option<crate::nuts::nut18::PaymentRequestLock>,
    /// Accept v3 proofs the wallet can spend only through a disclosed leaf
    /// (eg a refund, hashlock or multisig party claiming a token), using
    /// `signing_keys` and `preimages`. Off by default: whoever holds the
    /// key path, or another leaf, can spend such a proof first, so it is
    /// received only if the swap succeeds.
    pub v3_script_path: bool,
}

impl fmt::Debug for ReceiveOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReceiveOptions")
            .field("amount_split_target", &self.amount_split_target)
            .field("signing_keys", &"[redacted]")
            .field("preimages", &"[redacted]")
            .field("metadata", &self.metadata)
            .field("v3_min_refund_horizon", &self.v3_min_refund_horizon)
            .field("payment_request_lock", &self.payment_request_lock)
            .field("v3_script_path", &self.v3_script_path)
            .finish()
    }
}

/// Melt prepare options
#[derive(Clone, Default)]
pub struct MeltPrepareOptions {
    /// Signing keys for locked input proofs: P2PK and HTLC conditions on
    /// pre-v3 keysets, and nutroot locks on v3 keysets. Keys known to the
    /// wallet are merged in automatically.
    pub signing_keys: Vec<SecretKey>,
    /// Preimages for HTLC-locked input proofs on pre-v3 keysets
    pub preimages: Vec<String>,
    /// Metadata
    pub metadata: HashMap<String, String>,
}

impl fmt::Debug for MeltPrepareOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeltPrepareOptions")
            .field("signing_keys", &"[redacted]")
            .field("preimages", &"[redacted]")
            .field("metadata", &self.metadata)
            .finish()
    }
}

/// Send Kind
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SendKind {
    #[default]
    /// Allow online swap before send if wallet does not have exact amount
    OnlineExact,
    /// Prefer offline send if difference is less then tolerance
    OnlineTolerance(Amount),
    /// Wallet cannot do an online swap and selected proof must be exactly send amount
    OfflineExact,
    /// Wallet must remain offline but can over pay if below tolerance
    OfflineTolerance(Amount),
}

impl SendKind {
    /// Check if send kind is online
    pub fn is_online(&self) -> bool {
        matches!(self, Self::OnlineExact | Self::OnlineTolerance(_))
    }

    /// Check if send kind is offline
    pub fn is_offline(&self) -> bool {
        matches!(self, Self::OfflineExact | Self::OfflineTolerance(_))
    }

    /// Check if send kind is exact
    pub fn is_exact(&self) -> bool {
        matches!(self, Self::OnlineExact | Self::OfflineExact)
    }

    /// Check if send kind has tolerance
    pub fn has_tolerance(&self) -> bool {
        matches!(self, Self::OnlineTolerance(_) | Self::OfflineTolerance(_))
    }
}

/// Wallet Transaction
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Transaction {
    /// Mint Url
    pub mint_url: MintUrl,
    /// Transaction direction
    pub direction: TransactionDirection,
    /// Amount
    pub amount: Amount,
    /// Fee
    pub fee: Amount,
    /// Currency Unit
    pub unit: CurrencyUnit,
    /// Proof Ys
    pub ys: Vec<ProofId>,
    /// Unix timestamp
    pub timestamp: u64,
    /// Memo
    pub memo: Option<String>,
    /// User-defined metadata
    pub metadata: HashMap<String, String>,
    /// Quote ID if this is a mint or melt transaction
    pub quote_id: Option<String>,
    /// Payment request (e.g., BOLT11 invoice, BOLT12 offer)
    pub payment_request: Option<String>,
    /// Payment proof (e.g., preimage for Lightning melt transactions)
    #[serde(alias = "payment_preimage")]
    pub payment_proof: Option<String>,
    /// Payment method (e.g., Bolt11, Bolt12) for mint/melt transactions
    #[serde(default)]
    pub payment_method: Option<PaymentMethod>,
    /// Saga ID if this transaction was part of a saga
    #[serde(default)]
    pub saga_id: Option<Uuid>,
    /// Transaction status
    #[serde(default)]
    pub status: TransactionStatus,
}

impl fmt::Debug for Transaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transaction")
            .field("mint_url", &self.mint_url)
            .field("direction", &self.direction)
            .field("amount", &self.amount)
            .field("fee", &self.fee)
            .field("unit", &self.unit)
            .field("ys", &self.ys)
            .field("timestamp", &self.timestamp)
            .field("memo", &self.memo)
            .field("metadata", &self.metadata)
            .field("quote_id", &self.quote_id)
            .field("payment_request", &self.payment_request)
            .field(
                "payment_proof",
                &self.payment_proof.as_ref().map(|_| "[REDACTED]"),
            )
            .field("payment_method", &self.payment_method)
            .field("saga_id", &self.saga_id)
            .field("status", &self.status)
            .finish()
    }
}

impl Transaction {
    /// Transaction ID.
    ///
    /// Saga-managed transactions are identified by their saga ID so that
    /// separate wallet operations involving the same proofs do not collide.
    /// Legacy transactions without a saga ID retain their proof-derived ID.
    pub fn id(&self) -> TransactionId {
        match self.saga_id {
            Some(saga_id) => match self.metadata.get("batch_quote_id") {
                Some(quote_id) => TransactionId::from_batch_quote(saga_id, quote_id),
                None => TransactionId::from_saga_id(saga_id),
            },
            None => TransactionId::new(self.ys.clone()),
        }
    }

    /// Check if transaction matches conditions
    pub fn matches_conditions(
        &self,
        mint_url: &Option<MintUrl>,
        direction: &Option<TransactionDirection>,
        unit: &Option<CurrencyUnit>,
    ) -> bool {
        if let Some(mint_url) = mint_url {
            if &self.mint_url != mint_url {
                return false;
            }
        }
        if let Some(direction) = direction {
            if &self.direction != direction {
                return false;
            }
        }
        if let Some(unit) = unit {
            if &self.unit != unit {
                return false;
            }
        }
        true
    }
}

impl PartialOrd for Transaction {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Transaction {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.timestamp
            .cmp(&other.timestamp)
            .reverse()
            .then_with(|| self.id().cmp(&other.id()))
    }
}

/// Transaction Direction
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransactionDirection {
    /// Incoming transaction (i.e., receive or mint)
    Incoming,
    /// Outgoing transaction (i.e., send or melt)
    Outgoing,
}

/// Wallet transaction status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TransactionStatus {
    /// The transaction is still in progress.
    Pending,
    /// The transaction completed successfully.
    #[default]
    Completed,
    /// The transaction failed or was revoked.
    Failed,
}

impl fmt::Display for TransactionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending => write!(f, "pending"),
            Self::Completed => write!(f, "completed"),
            Self::Failed => write!(f, "failed"),
        }
    }
}

impl FromStr for TransactionStatus {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pending" => Ok(Self::Pending),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            _ => Err(Error::InvalidTransactionStatus),
        }
    }
}

impl std::fmt::Display for TransactionDirection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransactionDirection::Incoming => write!(f, "Incoming"),
            TransactionDirection::Outgoing => write!(f, "Outgoing"),
        }
    }
}

impl FromStr for TransactionDirection {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "Incoming" => Ok(Self::Incoming),
            "Outgoing" => Ok(Self::Outgoing),
            _ => Err(Error::InvalidTransactionDirection),
        }
    }
}

/// Transaction ID
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TransactionId([u8; 32]);

impl TransactionId {
    /// Create a legacy proof-derived [`TransactionId`].
    ///
    /// Saga-managed transactions use [`Self::from_saga_id`] instead.
    pub fn new(ys: Vec<ProofId>) -> Self {
        let mut ys = ys;
        ys.sort();
        let mut hasher = sha256::Hash::engine();
        for y in ys {
            hasher.input(y.as_bytes());
        }
        let hash = sha256::Hash::from_engine(hasher);
        Self(hash.to_byte_array())
    }

    /// Create a legacy proof-derived [`TransactionId`] from proofs.
    ///
    /// Saga-managed transactions use [`Self::from_saga_id`] instead.
    pub fn from_proofs(proofs: Proofs) -> Result<Self, nut00::Error> {
        let ys = proofs
            .iter()
            .map(|proof| proof.y())
            .collect::<Result<Vec<ProofId>, nut00::Error>>()?;
        Ok(Self::new(ys))
    }

    /// Create a [`TransactionId`] from a wallet saga ID.
    ///
    /// The UUID's canonical 32-character representation preserves the existing
    /// 32-byte transaction ID storage format and is portable across backends.
    pub fn from_saga_id(saga_id: Uuid) -> Self {
        let mut bytes = [0_u8; 32];
        let encoded = saga_id.simple().to_string();
        for (destination, source) in bytes.iter_mut().zip(encoded.bytes()) {
            *destination = source;
        }
        Self(bytes)
    }

    /// Create a stable transaction ID for one quote within a batch saga.
    pub fn from_batch_quote(saga_id: Uuid, quote_id: &str) -> Self {
        let mut hasher = sha256::Hash::engine();
        hasher.input(saga_id.as_bytes());
        hasher.input(quote_id.as_bytes());
        Self(sha256::Hash::from_engine(hasher).to_byte_array())
    }

    /// From bytes
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// From hex string
    pub fn from_hex(value: &str) -> Result<Self, Error> {
        let bytes = hex::decode(value)?;
        if bytes.len() != 32 {
            return Err(Error::InvalidTransactionId);
        }
        let mut array = [0u8; 32];
        array.copy_from_slice(&bytes);
        Ok(Self(array))
    }

    /// From slice
    pub fn from_slice(slice: &[u8]) -> Result<Self, Error> {
        if slice.len() != 32 {
            return Err(Error::InvalidTransactionId);
        }
        let mut array = [0u8; 32];
        array.copy_from_slice(slice);
        Ok(Self(array))
    }

    /// Get inner value
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Get inner value as slice
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Display for TransactionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", hex::encode(self.0))
    }
}

impl FromStr for TransactionId {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::from_hex(value)
    }
}

impl TryFrom<Proofs> for TransactionId {
    type Error = nut00::Error;

    fn try_from(proofs: Proofs) -> Result<Self, Self::Error> {
        Self::from_proofs(proofs)
    }
}

/// Wallet operation kind
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    /// Send operation
    Send,
    /// Receive operation
    Receive,
    /// Swap operation
    Swap,
    /// Mint operation
    Mint,
    /// Melt operation
    Melt,
}

impl fmt::Display for OperationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OperationKind::Send => write!(f, "send"),
            OperationKind::Receive => write!(f, "receive"),
            OperationKind::Swap => write!(f, "swap"),
            OperationKind::Mint => write!(f, "mint"),
            OperationKind::Melt => write!(f, "melt"),
        }
    }
}

impl FromStr for OperationKind {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "send" => Ok(OperationKind::Send),
            "receive" => Ok(OperationKind::Receive),
            "swap" => Ok(OperationKind::Swap),
            "mint" => Ok(OperationKind::Mint),
            "melt" => Ok(OperationKind::Melt),
            _ => Err(Error::InvalidOperationKind),
        }
    }
}

/// Filter for keyset queries
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeysetFilter {
    /// Only return active keysets
    Active,
    /// Return all keysets (active and inactive)
    All,
}

/// Policy controlling how keysets are loaded.
///
/// Determines the data-fetching strategy for keyset queries:
/// memory cache, local database, and/or network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum KeysetLoadPolicy {
    /// Use in-memory cache and local database only. Never contacts the network.
    /// Returns an error if neither cache nor database has data.
    CacheOnly,
    /// Return cached data when fresh (TTL not expired). When the cache is
    /// empty, tries the database first, then the network. When the cache is
    /// populated but stale (TTL expired), fetches directly from the network,
    /// falling back to the stale cache if the network call fails.
    /// Operations requiring public keys may refresh from the mint when listed
    /// keysets are missing public keys, even when the metadata is fresh. This
    /// is the default.
    #[default]
    CacheThenNetwork,
    /// Fetch data from the mint over the network and update the cache.
    /// Falls back to stale cached data if the network call fails;
    /// only returns an error when no cached data exists at all.
    Refresh,
}

/// Public key generated for proof signing
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct P2PKSigningKey {
    /// Public key
    pub pubkey: PublicKey,
    /// Derivation path
    pub derivation_path: DerivationPath,
    /// Derivation index
    pub derivation_index: u32,
    /// Created time
    pub created_time: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nuts::Id;
    use crate::secret::Secret;

    #[test]
    fn test_transaction_id_from_hex() {
        let hex_str = "a1b2c3d4e5f60718293a0b1c2d3e4f506172839a0b1c2d3e4f506172839a0b1c";
        let transaction_id = TransactionId::from_hex(hex_str).unwrap();
        assert_eq!(transaction_id.to_string(), hex_str);
    }

    #[test]
    fn test_transaction_id_from_hex_empty_string() {
        let hex_str = "";
        let res = TransactionId::from_hex(hex_str);
        assert!(matches!(res, Err(Error::InvalidTransactionId)));
    }

    #[test]
    fn test_transaction_id_from_hex_longer_string() {
        let hex_str = "a1b2c3d4e5f60718293a0b1c2d3e4f506172839a0b1c2d3e4f506172839a0b1ca1b2";
        let res = TransactionId::from_hex(hex_str);
        assert!(matches!(res, Err(Error::InvalidTransactionId)));
    }

    #[test]
    fn transaction_id_from_saga_id_uses_canonical_uuid_bytes() {
        let saga_id =
            Uuid::parse_str("019fa338-b72f-7f21-9bb2-a504cdd5927b").expect("valid saga ID");
        let transaction_id = TransactionId::from_saga_id(saga_id);

        assert_eq!(
            transaction_id.as_bytes(),
            b"019fa338b72f7f219bb2a504cdd5927b"
        );
    }

    #[test]
    fn batch_quote_transaction_ids_are_stable_and_distinct() {
        let saga_id =
            Uuid::parse_str("019fa338-b72f-7f21-9bb2-a504cdd5927b").expect("valid saga ID");

        let first = TransactionId::from_batch_quote(saga_id, "quote-a");
        let first_again = TransactionId::from_batch_quote(saga_id, "quote-a");
        let second = TransactionId::from_batch_quote(saga_id, "quote-b");

        assert_eq!(first, first_again);
        assert_ne!(first, second);
        assert_ne!(first, TransactionId::from_saga_id(saga_id));
    }

    #[test]
    fn saga_managed_transactions_with_the_same_ys_have_distinct_ids() {
        let ys = vec![SecretKey::generate().public_key().into()];
        let transaction = Transaction {
            mint_url: MintUrl::from_str("https://mint.example.com").expect("valid mint URL"),
            direction: TransactionDirection::Outgoing,
            amount: Amount::from(10),
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys,
            timestamp: 42,
            memo: None,
            metadata: HashMap::new(),
            quote_id: None,
            payment_request: None,
            payment_proof: None,
            payment_method: None,
            saga_id: Some(Uuid::new_v4()),
            status: TransactionStatus::Pending,
        };
        let mut received = transaction.clone();
        received.direction = TransactionDirection::Incoming;
        received.saga_id = Some(Uuid::new_v4());

        assert_ne!(transaction.id(), received.id());
    }

    #[test]
    fn test_matches_conditions() {
        let keyset_id = Id::from_str("00deadbeef123456").unwrap();
        let proof = Proof::new(
            Amount::from(64),
            keyset_id,
            Secret::new("test_secret"),
            PublicKey::from_hex(
                "02deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            )
            .unwrap(),
        );

        let mint_url = MintUrl::from_str("https://example.com").unwrap();
        let proof_info =
            ProofInfo::new(proof, mint_url.clone(), State::Unspent, CurrencyUnit::Sat).unwrap();

        // Test matching mint_url
        assert!(proof_info.matches_conditions(&Some(mint_url.clone()), &None, &None, &None));
        assert!(!proof_info.matches_conditions(
            &Some(MintUrl::from_str("https://different.com").unwrap()),
            &None,
            &None,
            &None
        ));

        // Test matching unit
        assert!(proof_info.matches_conditions(&None, &Some(CurrencyUnit::Sat), &None, &None));
        assert!(!proof_info.matches_conditions(&None, &Some(CurrencyUnit::Msat), &None, &None));

        // Test matching state
        assert!(proof_info.matches_conditions(&None, &None, &Some(vec![State::Unspent]), &None));
        assert!(proof_info.matches_conditions(
            &None,
            &None,
            &Some(vec![State::Unspent, State::Spent]),
            &None
        ));
        assert!(!proof_info.matches_conditions(&None, &None, &Some(vec![State::Spent]), &None));

        // Test with no conditions (should match)
        assert!(proof_info.matches_conditions(&None, &None, &None, &None));

        // Test with multiple conditions
        assert!(proof_info.matches_conditions(
            &Some(mint_url),
            &Some(CurrencyUnit::Sat),
            &Some(vec![State::Unspent]),
            &None
        ));
    }

    #[test]
    fn test_matches_conditions_with_spending_conditions() {
        // This test would need to be expanded with actual SpendingConditions
        // implementation, but we can test the basic case where no spending
        // conditions are present

        let keyset_id = Id::from_str("00deadbeef123456").unwrap();
        let proof = Proof::new(
            Amount::from(64),
            keyset_id,
            Secret::new("test_secret"),
            PublicKey::from_hex(
                "02deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            )
            .unwrap(),
        );

        let mint_url = MintUrl::from_str("https://example.com").unwrap();
        let proof_info =
            ProofInfo::new(proof, mint_url, State::Unspent, CurrencyUnit::Sat).unwrap();

        // Test with empty spending conditions (should match when proof has none)
        assert!(proof_info.matches_conditions(&None, &None, &None, &Some(vec![])));

        // Test with non-empty spending conditions (should not match when proof has none)
        let dummy_condition = SpendingConditions::P2PKConditions {
            data: SecretKey::generate().public_key(),
            conditions: None,
        };
        assert!(!proof_info.matches_conditions(&None, &None, &None, &Some(vec![dummy_condition])));
    }

    #[test]
    fn wallet_record_debug_redacts_spendable_secrets() {
        let proof_secret = "wallet-proof-secret";
        let payment_proof = "wallet-payment-preimage";
        let keyset_id = Id::from_str("00deadbeef123456").expect("valid keyset ID");
        let proof = Proof::new(
            Amount::from(64),
            keyset_id,
            Secret::new(proof_secret),
            PublicKey::from_hex(
                "02deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            )
            .expect("valid public key"),
        );
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("valid mint URL");
        let proof_info = ProofInfo::new(proof, mint_url.clone(), State::Unspent, CurrencyUnit::Sat)
            .expect("valid proof");
        let melt_quote = MeltQuote {
            id: "public-quote-id".to_string(),
            mint_url: Some(mint_url.clone()),
            unit: CurrencyUnit::Sat,
            amount: Amount::from(10),
            request: "public-payment-request".to_string(),
            fee_reserve: Amount::from(1),
            state: MeltQuoteState::Paid,
            expiry: 1_000,
            payment_proof: Some(payment_proof.to_string()),
            estimated_blocks: None,
            fee_index: None,
            payment_method: PaymentMethod::BOLT11,
            used_by_operation: None,
            version: 0,
        };
        let transaction = Transaction {
            mint_url,
            direction: TransactionDirection::Outgoing,
            amount: Amount::from(10),
            fee: Amount::from(1),
            unit: CurrencyUnit::Sat,
            ys: vec![],
            timestamp: 42,
            memo: None,
            metadata: HashMap::new(),
            quote_id: Some("public-quote-id".to_string()),
            payment_request: None,
            payment_proof: Some(payment_proof.to_string()),
            payment_method: Some(PaymentMethod::BOLT11),
            saga_id: None,
            status: TransactionStatus::Completed,
        };

        for debug in [
            format!("{proof_info:?}"),
            format!("{melt_quote:?}"),
            format!("{transaction:?}"),
        ] {
            assert!(debug.contains("[REDACTED]"));
            assert!(!debug.contains(proof_secret));
            assert!(!debug.contains(payment_proof));
        }
    }

    #[test]
    fn test_wallet_options_debug_redacts_signing_keys() {
        let secret_key = SecretKey::generate();
        let secret_hex = secret_key.to_secret_hex();
        let preimage = "super_secret_htlc_preimage_xyz";

        let send_options = SendOptions {
            signing_keys: vec![secret_key.clone()],
            ..Default::default()
        };
        let receive_options = ReceiveOptions {
            signing_keys: vec![secret_key],
            preimages: vec![preimage.to_string()],
            ..Default::default()
        };

        let send_debug = format!("{:?}", send_options);
        let receive_debug = format!("{:?}", receive_options);

        assert!(!send_debug.contains(&secret_hex));
        assert!(send_debug.contains("[redacted]"));
        assert!(!receive_debug.contains(&secret_hex));
        assert!(!receive_debug.contains(preimage));
        assert!(receive_debug.contains("[redacted]"));
    }

    #[test]
    fn nut13_options_defaults_match_nut13_spec() {
        // NUT-13 recommends batch_size=100 and gap_limit=3.
        // https://github.com/cashubtc/nuts/blob/main/13.md#generate-blindedmessages
        let opts = NUT13Options::default();
        assert_eq!(opts.batch_size, NUT13Options::DEFAULT_BATCH_SIZE);
        assert_eq!(opts.max_gap, NUT13Options::DEFAULT_MAX_GAP);
    }

    #[test]
    fn nut13_options_new_accepts_custom_values() {
        let opts = NUT13Options::new(25, 2).unwrap();
        let cloned = opts.clone();
        assert_eq!(cloned.batch_size, 25);
        assert_eq!(cloned.max_gap, 2);
    }

    #[test]
    fn nut13_options_reject_zero_batch_size() {
        let err = NUT13Options::new(0, 2).unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidNut13Options {
                field: "batch_size",
                ..
            }
        ));
    }

    #[test]
    fn nut13_options_reject_zero_max_gap() {
        let err = NUT13Options::new(25, 0).unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidNut13Options {
                field: "max_gap",
                ..
            }
        ));
    }

    #[test]
    fn transaction_status_round_trips_and_rejects_unknown_values() {
        for status in [
            TransactionStatus::Pending,
            TransactionStatus::Completed,
            TransactionStatus::Failed,
        ] {
            assert_eq!(
                TransactionStatus::from_str(&status.to_string()).expect("valid status"),
                status
            );
        }

        assert!(matches!(
            TransactionStatus::from_str("unknown"),
            Err(Error::InvalidTransactionStatus)
        ));
    }

    #[test]
    fn transaction_without_status_defaults_to_completed() {
        let transaction = Transaction {
            mint_url: MintUrl::from_str("https://mint.example.com").expect("valid mint URL"),
            direction: TransactionDirection::Incoming,
            amount: Amount::from(10),
            fee: Amount::ZERO,
            unit: CurrencyUnit::Sat,
            ys: vec![SecretKey::generate().public_key().into()],
            timestamp: 42,
            memo: None,
            metadata: HashMap::new(),
            quote_id: None,
            payment_request: None,
            payment_proof: None,
            payment_method: None,
            saga_id: None,
            status: TransactionStatus::Pending,
        };
        let mut value = serde_json::to_value(transaction).expect("serialize transaction");
        value
            .as_object_mut()
            .expect("transaction serializes as an object")
            .remove("status");

        let decoded: Transaction =
            serde_json::from_value(value).expect("deserialize legacy transaction");

        assert_eq!(decoded.status, TransactionStatus::Completed);
    }
}
