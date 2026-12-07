//! Canonical chain evidence and conservative federation UTXO materialization.
//!
//! Member-local BDK scans remain untrusted input. Only bounded observations
//! ordered by consensus enter this state machine, and no single observation can
//! make a deposit spendable when the configured member quorum is greater than
//! one.

use std::collections::{BTreeMap, BTreeSet};

use bitcoin::hashes::{sha256, Hash, HashEngine};
use bitcoin::{BlockHash, OutPoint, Script, TxOut};
use serde::{Deserialize, Serialize};

use super::canonical::canonical_json_bytes;
use super::state_table::{
    ensure_federation_state_index_initialized_kv, is_federation_state_index_initialized_kv,
    read_federation_state_kv,
};
use super::{
    decode_row, digest_row_key, insert_row, outpoint_row_key, row_kind, unknown_row_kind,
    FederationAddressAllocation, FederationAddressAllocationScope, FederationAddressKeychain,
    FederationError, FederationFrostApplicationId, FederationOperationId, FederationStateRows,
    FederationStateTable, MemberId, Result, FEDERATION_STATE_PRIMARY_NAMESPACE,
};
use crate::database;
use crate::database::mint::{
    DynMintDatabase, DynMintTransaction, KVStoreDatabase, KVStoreTransaction,
};
use crate::error::Error;

const MAX_QUOTE_ID_BYTES: usize = 256;
const MAX_SOURCE_ID_BYTES: usize = 128;
const ONCHAIN_QUOTE_PAYMENT_DOMAIN: &[u8] = b"cdk-federation-onchain-quote-payment-v1";

/// Whether multiple members are backed by one operational chain source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationChainSourceScope {
    /// This source is independently operated for one member.
    Independent,
    /// This source is intentionally shared by multiple members.
    Shared,
}

impl core::fmt::Display for FederationChainSourceScope {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(match self {
            Self::Independent => "independent",
            Self::Shared => "shared",
        })
    }
}

/// Bounded, non-secret chain-source identity used only for diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationChainSourceDescriptor {
    /// Operational independence classification.
    pub scope: FederationChainSourceScope,
    /// Stable opaque identifier; never an endpoint or credential.
    pub source_id: String,
}

impl FederationChainSourceDescriptor {
    /// Construct a safe diagnostic source descriptor.
    pub fn new(scope: FederationChainSourceScope, source_id: impl Into<String>) -> Result<Self> {
        let source = Self {
            scope,
            source_id: source_id.into(),
        };
        source.validate()?;
        Ok(source)
    }

    fn validate(&self) -> Result<()> {
        if self.source_id.is_empty()
            || self.source_id.len() > MAX_SOURCE_ID_BYTES
            || !self
                .source_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(invalid_observation(
                "chain source id must be non-empty, bounded, and opaque",
            ));
        }
        Ok(())
    }
}

/// Immutable reference to one consensus-allocated descriptor address.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationAllocatedAddressRef {
    /// Registered CDK on-chain application.
    pub application_id: FederationFrostApplicationId,
    /// Descriptor application key epoch.
    pub application_key_epoch: u64,
    /// Mint quote/allocation key.
    pub quote: String,
    /// Descriptor branch.
    pub keychain: FederationAddressKeychain,
    /// Accepted non-hardened descriptor index.
    pub derivation_index: u32,
}

impl FederationAllocatedAddressRef {
    /// Return the application/epoch allocation namespace.
    #[must_use]
    pub fn scope(&self) -> FederationAddressAllocationScope {
        FederationAddressAllocationScope {
            application_id: self.application_id,
            application_key_epoch: self.application_key_epoch,
        }
    }

    /// Validate this reference against the accepted allocation projection.
    pub fn validate_allocation(&self, allocation: &FederationAddressAllocation) -> Result<()> {
        if self.application_key_epoch == 0
            || self.quote.is_empty()
            || self.quote.len() > MAX_QUOTE_ID_BYTES
            || self.quote != allocation.quote
            || self.keychain != allocation.keychain
            || self.derivation_index != allocation.derivation_index
        {
            return Err(invalid_observation(
                "deposit does not match its accepted address allocation",
            ));
        }
        Ok(())
    }
}

/// Agreed block anchor and claimed confirmation depth for one observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationDepositConfirmation {
    /// Block containing the transaction.
    pub block_hash: BlockHash,
    /// Height of the containing block.
    pub block_height: u32,
    /// Confirmation depth seen by this observer.
    pub confirmation_depth: u32,
}

impl FederationDepositConfirmation {
    fn validate(self) -> Result<()> {
        if self.confirmation_depth == 0 {
            return Err(invalid_observation(
                "confirmed deposit evidence must have non-zero depth",
            ));
        }
        Ok(())
    }
}

/// One member's bounded observation of a wallet transaction output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationDepositObservation {
    /// Consensus allocation that owns the output script.
    pub allocation: FederationAllocatedAddressRef,
    /// Observed transaction output identifier.
    pub outpoint: OutPoint,
    /// Exact amount and script at the outpoint.
    pub txout: TxOut,
    /// Block evidence, or `None` while unconfirmed.
    pub confirmation: Option<FederationDepositConfirmation>,
    /// Consensus observation epoch for this output.
    pub observation_epoch: u64,
    /// Federation member reporting its local chain view.
    pub observer: MemberId,
    /// Non-secret source-independence diagnostic.
    pub source: FederationChainSourceDescriptor,
}

impl FederationDepositObservation {
    /// Validate bounded operation-local fields.
    pub fn validate(&self) -> Result<()> {
        if self.allocation.application_key_epoch == 0
            || self.allocation.quote.is_empty()
            || self.allocation.quote.len() > MAX_QUOTE_ID_BYTES
            || self.txout.value.to_sat() == 0
            || self.txout.script_pubkey.is_empty()
        {
            return Err(invalid_observation(
                "deposit allocation, value, or script is invalid",
            ));
        }
        self.source.validate()?;
        if let Some(confirmation) = self.confirmation {
            confirmation.validate()?;
        }
        Ok(())
    }

    /// Return true for evidence submitted after block inclusion.
    #[must_use]
    pub fn is_confirmed(&self) -> bool {
        self.confirmation.is_some()
    }

    fn same_output(&self, other: &Self) -> bool {
        self.allocation == other.allocation
            && self.outpoint == other.outpoint
            && self.txout == other.txout
    }
}

/// Conservative evidence that a previously accepted block anchor disconnected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationDepositReorgObservation {
    /// Output whose containing block disconnected.
    pub outpoint: OutPoint,
    /// Previously accepted containing block hash.
    pub disconnected_block_hash: BlockHash,
    /// Previously accepted containing block height.
    pub disconnected_block_height: u32,
    /// Consensus observation epoch invalidated by this reorg evidence.
    pub observation_epoch: u64,
    /// Federation member reporting its local chain view.
    pub observer: MemberId,
    /// Non-secret source-independence diagnostic.
    pub source: FederationChainSourceDescriptor,
}

impl FederationDepositReorgObservation {
    /// Validate bounded operation-local fields.
    pub fn validate(&self) -> Result<()> {
        self.source.validate()
    }
}

/// Canonical chain evidence admitted to federation consensus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum FederationChainObservation {
    /// A member observed an allocated wallet output.
    Deposit(FederationDepositObservation),
    /// A member observed disconnection of its accepted block anchor.
    Reorg(FederationDepositReorgObservation),
}

impl FederationChainObservation {
    /// Validate bounded operation-local fields.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Deposit(observation) => observation.validate(),
            Self::Reorg(observation) => observation.validate(),
        }
    }

    /// Member whose authorization must match this observation.
    #[must_use]
    pub fn observer(&self) -> MemberId {
        match self {
            Self::Deposit(observation) => observation.observer,
            Self::Reorg(observation) => observation.observer,
        }
    }

    /// Output affected by this evidence.
    #[must_use]
    pub fn outpoint(&self) -> OutPoint {
        match self {
            Self::Deposit(observation) => observation.outpoint,
            Self::Reorg(observation) => observation.outpoint,
        }
    }
}

/// Consensus wallet lifecycle state for one outpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationWalletUtxoState {
    /// Seen without a block anchor.
    Observed,
    /// Confirmed, but below depth or observer quorum.
    Confirmed,
    /// Confirmation and member quorums are satisfied.
    Spendable,
    /// Reserved by an accepted transaction proposal (used by later milestones).
    Reserved,
    /// Spent by an accepted transaction (used by later milestones).
    Spent,
    /// The accepted block anchor disconnected.
    Reorged,
    /// Conflicting immutable evidence requires operator review.
    Quarantined,
}

impl core::fmt::Display for FederationWalletUtxoState {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(match self {
            Self::Observed => "observed",
            Self::Confirmed => "confirmed",
            Self::Spendable => "spendable",
            Self::Reserved => "reserved",
            Self::Spent => "spent",
            Self::Reorged => "reorged",
            Self::Quarantined => "quarantined",
        })
    }
}

/// Durable journal provenance for one member observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationChainObservationEvidence {
    /// Accepted observation payload.
    pub observation: FederationChainObservation,
    /// Accepted operation identifier.
    pub operation_id: FederationOperationId,
    /// Accepted journal index.
    pub operation_index: u64,
}

/// Canonical materialized record for one wallet UTXO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationWalletUtxo {
    /// Output identifier.
    pub outpoint: OutPoint,
    /// Accepted amount and allocated script.
    pub txout: TxOut,
    /// Accepted address allocation.
    pub allocation: FederationAllocatedAddressRef,
    /// First non-conflicting block anchor.
    pub block: Option<(BlockHash, u32)>,
    /// Current conservative lifecycle state.
    pub state: FederationWalletUtxoState,
    /// Member count required for spendability.
    pub required_observers: u16,
    /// Confirmation depth required for spendability.
    pub minimum_confirmations: u32,
    /// Current consensus observation epoch for this output.
    pub observation_epoch: u64,
    /// Latest non-conflicting deposit evidence from each member.
    pub observations: BTreeMap<MemberId, FederationChainObservationEvidence>,
    /// Latest reorg evidence from each member.
    pub reorg_observations: BTreeMap<MemberId, FederationChainObservationEvidence>,
    /// Members that supplied conflicting immutable evidence.
    pub conflicting_observers: BTreeSet<MemberId>,
    /// Whether Cashu liability has been associated with this UTXO.
    pub liability_issued: bool,
    /// Sticky alarm when unsafe evidence arrives after liability issuance.
    pub liability_alarm: bool,
    /// Journal index of the operation that spent the output.
    ///
    /// A spent output is terminal: operations see only its
    /// [`FederationSpentWalletUtxo`] tombstone from then on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent_operation_index: Option<u64>,
}

/// Permanent tombstone of a spent wallet output.
///
/// Once an output is spent, operations read only this: a replayed or late
/// deposit or reorg observation of the outpoint changes nothing, and the
/// output can never be reserved again. It also keeps the output's share of
/// its quote's cumulative on-chain payment, which counts every output ever
/// paid to the quote's address, spent or not. History retention deletes the
/// full record below the retention floor and keeps this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationSpentWalletUtxo {
    /// Spent output.
    pub outpoint: OutPoint,
    /// The output's contribution to its quote's payment, when it counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_payment: Option<FederationSpentWalletUtxoPayment>,
}

/// A spent output's contribution to its quote's cumulative on-chain payment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationSpentWalletUtxoPayment {
    /// Quote that owns the output's address allocation.
    pub quote: String,
    /// Exact accepted amount and script.
    pub txout: TxOut,
    /// Journal operation index at which the UTXO reached spendability quorum.
    #[serde(default)]
    pub confirmed_operation_index: u64,
}

impl FederationSpentWalletUtxo {
    /// The tombstone a spent output leaves.
    ///
    /// A spent output never receives evidence again, so its contribution to
    /// any payment evaluation at or after its confirmation index is fixed.
    fn of(utxo: &FederationWalletUtxo) -> Self {
        Self {
            outpoint: utxo.outpoint,
            quote_payment: utxo_confirmed_operation_index(utxo).map(|confirmed_operation_index| {
                FederationSpentWalletUtxoPayment {
                    quote: utxo.allocation.quote.clone(),
                    txout: utxo.txout.clone(),
                    confirmed_operation_index,
                }
            }),
        }
    }
}

/// Immutable UTXO field set that member observers vote on with their
/// deposit evidence: exact output contents, allocation, and block anchor.
type UtxoFieldSet = (
    TxOut,
    FederationAllocatedAddressRef,
    Option<(BlockHash, u32)>,
);

impl FederationWalletUtxo {
    /// Number of distinct members reporting sufficient confirmations.
    ///
    /// Only evidence matching the established immutable fields counts toward
    /// the spendability quorum: conflicting retained votes are diagnostic
    /// until a quorum-backed set is adopted.
    #[must_use]
    pub fn matching_confirmed_observers(&self) -> u16 {
        self.observations
            .values()
            .filter(|evidence| match &evidence.observation {
                FederationChainObservation::Deposit(observation) => {
                    observation.observation_epoch == self.observation_epoch
                        && observation.txout == self.txout
                        && observation.allocation == self.allocation
                        && observation.confirmation.is_some_and(|confirmation| {
                            confirmation.confirmation_depth >= self.minimum_confirmations
                                && self.block
                                    == Some((confirmation.block_hash, confirmation.block_height))
                        })
                }
                FederationChainObservation::Reorg(_) => false,
            })
            .count()
            .try_into()
            .unwrap_or(u16::MAX)
    }

    /// Quorum-backed immutable field set among current-epoch observers, when
    /// exactly one distinct set reaches the spendability quorum. Conflicting
    /// evidence stays recorded either way; this only determines whether one
    /// alternative field set is backed by enough members to be adopted over
    /// a minority-fixed one.
    #[must_use]
    fn quorum_backed_field_set(&self) -> Option<UtxoFieldSet> {
        let mut votes: Vec<(UtxoFieldSet, BTreeSet<MemberId>)> = Vec::new();
        for evidence in self.observations.values() {
            let FederationChainObservation::Deposit(observation) = &evidence.observation else {
                continue;
            };
            if observation.observation_epoch != self.observation_epoch {
                continue;
            }
            let block = observation
                .confirmation
                .map(|confirmation| (confirmation.block_hash, confirmation.block_height));
            let fields = (
                observation.txout.clone(),
                observation.allocation.clone(),
                block,
            );
            match votes.iter_mut().find(|(candidate, _)| *candidate == fields) {
                Some((_, observers)) => {
                    observers.insert(observation.observer);
                }
                None => votes.push((fields, BTreeSet::from([observation.observer]))),
            }
        }
        let mut quorum_sets = votes
            .into_iter()
            .filter(|(_, observers)| observers.len() >= usize::from(self.required_observers));
        match (quorum_sets.next(), quorum_sets.next()) {
            (Some(((txout, allocation, block), _)), None) => Some((txout, allocation, block)),
            _ => None,
        }
    }

    /// Distinct diagnostic source identities represented in accepted evidence.
    #[must_use]
    pub fn source_summary(&self) -> FederationChainSourceSummary {
        let sources =
            self.observations
                .values()
                .filter_map(|evidence| match &evidence.observation {
                    FederationChainObservation::Deposit(observation)
                        if observation.observation_epoch == self.observation_epoch =>
                    {
                        Some(observation.source.clone())
                    }
                    FederationChainObservation::Deposit(_)
                    | FederationChainObservation::Reorg(_) => None,
                })
                .collect::<BTreeSet<_>>();
        FederationChainSourceSummary {
            independent_sources: sources
                .iter()
                .filter(|source| source.scope == FederationChainSourceScope::Independent)
                .count()
                .try_into()
                .unwrap_or(u16::MAX),
            shared_sources: sources
                .iter()
                .filter(|source| source.scope == FederationChainSourceScope::Shared)
                .count()
                .try_into()
                .unwrap_or(u16::MAX),
        }
    }

    /// Number of distinct members reporting a reorg for the current epoch.
    #[must_use]
    pub fn matching_current_epoch_reorg_observers(&self) -> u16 {
        self.reorg_observations
            .values()
            .filter(|evidence| {
                matches!(
                    &evidence.observation,
                    FederationChainObservation::Reorg(observation)
                        if observation.observation_epoch == self.observation_epoch
                )
            })
            .count()
            .try_into()
            .unwrap_or(u16::MAX)
    }

    /// Return whether accepted reorg evidence invalidates the current epoch.
    ///
    /// One member cannot reorg accepted funds: the current epoch is
    /// invalidated only when the accepted reorg evidence reaches the same
    /// observer quorum that spendability requires.
    #[must_use]
    pub fn has_current_epoch_reorg(&self) -> bool {
        usize::from(self.required_observers)
            <= usize::from(self.matching_current_epoch_reorg_observers())
    }

    /// Return the epoch a new local deposit observation should use.
    ///
    /// A pre-liability reorg requires a new epoch. Once one recovery
    /// observation advances the UTXO, the remaining members join that epoch.
    /// Pre-liability quarantines keep the current epoch so honest observers
    /// keep reporting and can repair the UTXO through the matching quorum.
    pub fn next_deposit_observation_epoch(&self) -> Result<Option<u64>> {
        match self.state {
            FederationWalletUtxoState::Reorged if self.liability_issued => Ok(None),
            FederationWalletUtxoState::Reorged if self.has_current_epoch_reorg() => self
                .observation_epoch
                .checked_add(1)
                .map(Some)
                .ok_or_else(|| invalid_state("wallet observation epoch overflow")),
            FederationWalletUtxoState::Reorged => Ok(Some(self.observation_epoch)),
            FederationWalletUtxoState::Quarantined if self.liability_issued => Ok(None),
            FederationWalletUtxoState::Quarantined => Ok(Some(self.observation_epoch)),
            FederationWalletUtxoState::Reserved | FederationWalletUtxoState::Spent => Ok(None),
            FederationWalletUtxoState::Observed
            | FederationWalletUtxoState::Confirmed
            | FederationWalletUtxoState::Spendable => Ok(Some(self.observation_epoch)),
        }
    }
}

/// Redacted source-independence diagnostics for an accepted UTXO.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationChainSourceSummary {
    /// Distinct independently operated source IDs.
    pub independent_sources: u16,
    /// Distinct explicitly shared source IDs.
    pub shared_sources: u16,
}

/// Exact accepted wallet outputs that currently fund one on-chain mint quote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FederationOnchainQuotePayment {
    /// Cumulative amount credited to the quote in satoshis.
    pub amount_sat: u64,
    /// Canonically ordered outputs contributing to the cumulative amount.
    pub outpoints: Vec<OutPoint>,
    /// Domain-separated commitment used as the normal payment identifier.
    pub payment_id: [u8; 32],
}

/// Result of applying one accepted chain observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FederationChainObservationOutcome {
    /// State or evidence changed.
    Updated(FederationWalletUtxoState),
    /// Replayed or stale evidence did not change state.
    Existing(FederationWalletUtxoState),
    /// Conflicting evidence moved the UTXO into quarantine.
    Quarantined,
}

/// Complete versioned consensus projection for wallet UTXOs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FederationChainObservationState {
    utxos: BTreeMap<String, FederationWalletUtxo>,
    spent: BTreeMap<String, FederationSpentWalletUtxo>,
}

impl Default for FederationChainObservationState {
    fn default() -> Self {
        Self::new()
    }
}

impl FederationChainObservationState {
    /// Construct an empty current-version state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            utxos: BTreeMap::new(),
            spent: BTreeMap::new(),
        }
    }

    /// Look up one materialized UTXO. A spent output reduced to its
    /// tombstone has none.
    #[must_use]
    pub fn utxo(&self, outpoint: OutPoint) -> Option<&FederationWalletUtxo> {
        self.utxos.get(&outpoint.to_string())
    }

    /// Iterate over materialized UTXOs in canonical outpoint order.
    pub fn utxos(&self) -> impl Iterator<Item = &FederationWalletUtxo> {
        self.utxos.values()
    }

    /// Look up the tombstone of a spent output.
    #[must_use]
    pub fn spent_utxo(&self, outpoint: OutPoint) -> Option<&FederationSpentWalletUtxo> {
        self.spent.get(&outpoint.to_string())
    }

    /// Whether the output was spent: its full record is spent, or only its
    /// tombstone is left. Both decide every operation the same way.
    #[must_use]
    pub fn is_spent(&self, outpoint: OutPoint) -> bool {
        let key = outpoint.to_string();
        self.spent.contains_key(&key)
            || self
                .utxos
                .get(&key)
                .is_some_and(|utxo| utxo.state == FederationWalletUtxoState::Spent)
    }

    /// Return the canonical cumulative payment for a quote at a journal boundary.
    ///
    /// Only outputs whose accepted evidence already satisfies confirmation and
    /// member-observation policy are included. Reorged or quarantined outputs
    /// fail closed and do not contribute.
    pub fn quote_payment_at_or_before(
        &self,
        quote: &str,
        max_operation_index: u64,
    ) -> Result<Option<FederationOnchainQuotePayment>> {
        if quote.is_empty() || quote.len() > MAX_QUOTE_ID_BYTES {
            return Err(invalid_state("on-chain quote payment key is invalid"));
        }
        self.validate()?;
        if self
            .utxos
            .values()
            .any(|utxo| utxo.allocation.quote == quote && utxo.liability_alarm)
        {
            return Err(invalid_state(
                "on-chain quote payment is halted by a liability alarm",
            ));
        }

        let mut amount_sat = 0_u64;
        let mut outpoints = Vec::new();
        let mut engine = sha256::Hash::engine();
        engine.input(ONCHAIN_QUOTE_PAYMENT_DOMAIN);
        engine.input(&(quote.len() as u64).to_be_bytes());
        engine.input(quote.as_bytes());

        // A spent output counts through its tombstone whether or not its
        // full record still exists, in the same canonical outpoint order.
        let mut contributions = self
            .utxos
            .iter()
            .filter(|(_, utxo)| {
                utxo.allocation.quote == quote
                    && utxo_is_spendable_at_or_before(utxo, max_operation_index)
            })
            .map(|(key, utxo)| (key, (utxo.outpoint, &utxo.txout)))
            .chain(self.spent.iter().filter_map(|(key, spent)| {
                spent
                    .quote_payment
                    .as_ref()
                    .filter(|payment| {
                        payment.quote == quote
                            && payment.confirmed_operation_index <= max_operation_index
                    })
                    .map(|payment| (key, (spent.outpoint, &payment.txout)))
            }))
            .collect::<Vec<_>>();
        contributions.sort_by(|left, right| left.0.cmp(right.0));
        for (_, (outpoint, txout)) in contributions {
            amount_sat = amount_sat
                .checked_add(txout.value.to_sat())
                .ok_or_else(|| invalid_state("on-chain quote payment amount overflow"))?;
            outpoints.push(outpoint);
            engine.input(&outpoint.txid.to_byte_array());
            engine.input(&outpoint.vout.to_be_bytes());
            engine.input(&txout.value.to_sat().to_be_bytes());
            engine.input(&(txout.script_pubkey.len() as u64).to_be_bytes());
            engine.input(txout.script_pubkey.as_bytes());
        }

        if outpoints.is_empty() {
            return Ok(None);
        }

        Ok(Some(FederationOnchainQuotePayment {
            amount_sat,
            outpoints,
            payment_id: sha256::Hash::from_engine(engine).to_byte_array(),
        }))
    }

    /// Atomically associate accepted Cashu liability with an exact quote payment.
    ///
    /// The expected amount and commitment prevent a stale or synthetic payment
    /// observation from marking a different set of wallet outputs.
    pub fn mark_quote_liability_issued_at_or_before(
        &mut self,
        quote: &str,
        max_operation_index: u64,
        expected_amount_sat: u64,
        expected_payment_id: [u8; 32],
    ) -> Result<Vec<OutPoint>> {
        let payment = self
            .quote_payment_at_or_before(quote, max_operation_index)?
            .ok_or_else(|| invalid_state("liability has no accepted on-chain quote payment"))?;
        if payment.amount_sat != expected_amount_sat || payment.payment_id != expected_payment_id {
            return Err(invalid_state(
                "liability does not match the accepted on-chain quote payment",
            ));
        }
        for outpoint in &payment.outpoints {
            // A spent output's liability no longer decides anything.
            if !self.is_spent(*outpoint) {
                self.mark_liability_issued(*outpoint)?;
            }
        }
        Ok(payment.outpoints)
    }

    /// Apply one accepted deposit observation after allocation/script validation.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_deposit(
        &mut self,
        observation: &FederationDepositObservation,
        allocation: &FederationAddressAllocation,
        expected_script: &Script,
        required_observers: u16,
        minimum_confirmations: u32,
        operation_id: FederationOperationId,
        operation_index: u64,
    ) -> Result<FederationChainObservationOutcome> {
        observation.validate()?;
        observation.allocation.validate_allocation(allocation)?;
        if observation.txout.script_pubkey.as_script() != expected_script {
            return Err(invalid_observation(
                "deposit script does not match the accepted descriptor allocation",
            ));
        }
        if required_observers == 0 || minimum_confirmations == 0 {
            return Err(invalid_state("deposit quorum policy is invalid"));
        }
        self.validate()?;
        // A spent output is final: a replayed or late observation of it
        // changes nothing and can never recreate it.
        if self.is_spent(observation.outpoint) {
            return Ok(FederationChainObservationOutcome::Existing(
                FederationWalletUtxoState::Spent,
            ));
        }

        let key = observation.outpoint.to_string();
        if !self.utxos.contains_key(&key) && observation.observation_epoch != 0 {
            return Err(invalid_observation(
                "initial deposit observation must use epoch zero",
            ));
        }
        let evidence = FederationChainObservationEvidence {
            observation: FederationChainObservation::Deposit(observation.clone()),
            operation_id,
            operation_index,
        };
        let utxo = self
            .utxos
            .entry(key)
            .or_insert_with(|| FederationWalletUtxo {
                outpoint: observation.outpoint,
                txout: observation.txout.clone(),
                allocation: observation.allocation.clone(),
                block: observation
                    .confirmation
                    .map(|confirmation| (confirmation.block_hash, confirmation.block_height)),
                state: if observation.confirmation.is_some() {
                    FederationWalletUtxoState::Confirmed
                } else {
                    FederationWalletUtxoState::Observed
                },
                required_observers,
                minimum_confirmations,
                observation_epoch: 0,
                observations: BTreeMap::new(),
                reorg_observations: BTreeMap::new(),
                conflicting_observers: BTreeSet::new(),
                liability_issued: false,
                liability_alarm: false,
                spent_operation_index: None,
            });

        if utxo.required_observers != required_observers
            || utxo.minimum_confirmations != minimum_confirmations
            || utxo.outpoint != observation.outpoint
        {
            let changed = record_conflict(utxo, observation.observer);
            let outcome_state = utxo.state;
            self.validate()?;
            return Ok(if outcome_state == FederationWalletUtxoState::Quarantined {
                FederationChainObservationOutcome::Quarantined
            } else if changed {
                FederationChainObservationOutcome::Updated(outcome_state)
            } else {
                FederationChainObservationOutcome::Existing(outcome_state)
            });
        }

        if observation.observation_epoch < utxo.observation_epoch {
            return Ok(FederationChainObservationOutcome::Existing(utxo.state));
        }

        let next_epoch = utxo.next_deposit_observation_epoch()?;
        if observation.observation_epoch > utxo.observation_epoch {
            if next_epoch != Some(observation.observation_epoch) {
                return Err(invalid_observation(
                    "deposit observation skips the expected recovery epoch",
                ));
            }
            let sufficiently_confirmed = observation.confirmation.is_some_and(|confirmation| {
                confirmation.confirmation_depth >= utxo.minimum_confirmations
            });
            if !sufficiently_confirmed {
                return Err(invalid_observation(
                    "recovery deposit must satisfy the confirmation policy",
                ));
            }
        } else if !utxo.liability_issued
            && next_epoch == Some(utxo.observation_epoch)
            && (utxo.state == FederationWalletUtxoState::Reorged
                || (utxo.state == FederationWalletUtxoState::Quarantined
                    && utxo.observation_epoch > 0))
            && !observation.confirmation.is_some_and(|confirmation| {
                confirmation.confirmation_depth >= utxo.minimum_confirmations
            })
        {
            return Err(invalid_observation(
                "recovery deposit must satisfy the confirmation policy",
            ));
        }

        if let Some(existing) = utxo.observations.get(&observation.observer) {
            let FederationChainObservation::Deposit(existing_observation) = &existing.observation
            else {
                return Err(invalid_state("deposit evidence contains a reorg payload"));
            };
            if !observation.same_output(existing_observation) {
                let changed = record_conflict(utxo, observation.observer);
                let outcome_state = utxo.state;
                self.validate()?;
                return Ok(if outcome_state == FederationWalletUtxoState::Quarantined {
                    FederationChainObservationOutcome::Quarantined
                } else if changed {
                    FederationChainObservationOutcome::Updated(outcome_state)
                } else {
                    FederationChainObservationOutcome::Existing(outcome_state)
                });
            }
            if observation.observation_epoch < existing_observation.observation_epoch
                || (observation.observation_epoch == existing_observation.observation_epoch
                    && confirmation_depth(observation) <= confirmation_depth(existing_observation))
            {
                return Ok(FederationChainObservationOutcome::Existing(utxo.state));
            }
        }

        // Conflicting immutable evidence is retained as a per-observer field
        // vote instead of being discarded: a quorum-backed field set can then
        // be adopted over a minority-fixed one before liability issuance.
        let fields_match =
            utxo.txout == observation.txout && utxo.allocation == observation.allocation;
        let block_conflict = match (utxo.block, observation.confirmation) {
            (Some(block), Some(confirmation)) => {
                block != (confirmation.block_hash, confirmation.block_height)
            }
            _ => false,
        };
        if fields_match && !block_conflict {
            if let Some(confirmation) = observation.confirmation {
                if utxo.block.is_none() {
                    utxo.block = Some((confirmation.block_hash, confirmation.block_height));
                }
            }
        }
        utxo.observations.insert(observation.observer, evidence);
        utxo.observation_epoch = observation.observation_epoch;
        if !fields_match || block_conflict {
            record_conflict(utxo, observation.observer);
        }

        // Pre-liability quorum adoption: when exactly one current-epoch
        // field set reaches the spendability quorum and it differs from the
        // established fields, adopt it and recompute the conflict diagnostic
        // so a first liar cannot permanently fix incorrect fields. A
        // confirmed block is never replaced by unconfirmed votes, and a
        // reserved UTXO's fields are never rewritten.
        if !utxo.liability_issued && utxo.state != FederationWalletUtxoState::Reserved {
            if let Some((txout, allocation, block)) = utxo.quorum_backed_field_set() {
                let block_adoption_allowed = block.is_some() || utxo.block.is_none();
                if block_adoption_allowed
                    && (utxo.txout != txout || utxo.allocation != allocation || utxo.block != block)
                {
                    utxo.txout = txout;
                    utxo.allocation = allocation;
                    utxo.block = block;
                    utxo.conflicting_observers = utxo
                        .observations
                        .values()
                        .filter_map(|evidence| match &evidence.observation {
                            FederationChainObservation::Deposit(observation)
                                if observation.observation_epoch == utxo.observation_epoch
                                    && (observation.txout != utxo.txout
                                        || observation.allocation != utxo.allocation
                                        || observation.confirmation.is_some_and(
                                            |confirmation| {
                                                Some((
                                                    confirmation.block_hash,
                                                    confirmation.block_height,
                                                )) != utxo.block
                                            },
                                        )) =>
                            {
                                Some(observation.observer)
                            }
                            _ => None,
                        })
                        .collect();
                }
            }
        }

        // One member cannot permanently quarantine accepted funds: while no
        // liability is issued, a matching observer quorum repairs the UTXO
        // and recomputes its state unless conflicts themselves reached quorum.
        // Post-liability quarantines remain sticky.
        let repair_quarantine = utxo.state == FederationWalletUtxoState::Quarantined
            && !utxo.liability_issued
            && (utxo.conflicting_observers.is_empty()
                || (usize::from(utxo.required_observers)
                    <= usize::from(utxo.matching_confirmed_observers())
                    && utxo.conflicting_observers.len() < usize::from(utxo.required_observers)));
        if !(matches!(
            utxo.state,
            FederationWalletUtxoState::Quarantined
                | FederationWalletUtxoState::Reserved
                | FederationWalletUtxoState::Spent
        ) || utxo.state == FederationWalletUtxoState::Reorged && utxo.liability_issued)
            || repair_quarantine
        {
            utxo.state = if utxo.has_current_epoch_reorg() {
                FederationWalletUtxoState::Reorged
            } else if utxo.matching_confirmed_observers() >= required_observers {
                FederationWalletUtxoState::Spendable
            } else if utxo.state == FederationWalletUtxoState::Reorged {
                FederationWalletUtxoState::Reorged
            } else if utxo.block.is_some() {
                FederationWalletUtxoState::Confirmed
            } else {
                FederationWalletUtxoState::Observed
            };
        }
        let outcome_state = utxo.state;
        self.validate()?;
        if outcome_state == FederationWalletUtxoState::Quarantined
            && (!fields_match || block_conflict)
        {
            return Ok(FederationChainObservationOutcome::Quarantined);
        }
        Ok(FederationChainObservationOutcome::Updated(outcome_state))
    }

    /// Apply one accepted reorg observation and fail closed immediately.
    pub fn apply_reorg(
        &mut self,
        observation: &FederationDepositReorgObservation,
        operation_id: FederationOperationId,
        operation_index: u64,
    ) -> Result<FederationChainObservationOutcome> {
        observation.validate()?;
        self.validate()?;
        if self.is_spent(observation.outpoint) {
            return Ok(FederationChainObservationOutcome::Existing(
                FederationWalletUtxoState::Spent,
            ));
        }
        let utxo = self
            .utxos
            .get_mut(&observation.outpoint.to_string())
            .ok_or_else(|| invalid_observation("reorg references an unknown wallet outpoint"))?;
        // Stale or already recorded evidence changes nothing. Checked before
        // the block anchor: an operation re-ordered after its validity window
        // may name a block the output has since left, and must not
        // quarantine the output it already reorged.
        if observation.observation_epoch < utxo.observation_epoch
            || utxo
                .reorg_observations
                .get(&observation.observer)
                .is_some_and(|existing| {
                    matches!(
                        &existing.observation,
                        FederationChainObservation::Reorg(recorded) if recorded == observation
                    )
                })
        {
            return Ok(FederationChainObservationOutcome::Existing(utxo.state));
        }
        if utxo.block
            != Some((
                observation.disconnected_block_hash,
                observation.disconnected_block_height,
            ))
        {
            let changed = record_conflict(utxo, observation.observer);
            let outcome_state = utxo.state;
            self.validate()?;
            return Ok(if outcome_state == FederationWalletUtxoState::Quarantined {
                FederationChainObservationOutcome::Quarantined
            } else if changed {
                FederationChainObservationOutcome::Updated(outcome_state)
            } else {
                FederationChainObservationOutcome::Existing(outcome_state)
            });
        }
        if observation.observation_epoch > utxo.observation_epoch {
            return Err(invalid_observation(
                "reorg observation references a future observation epoch",
            ));
        }
        if let Some(existing) = utxo.reorg_observations.get(&observation.observer) {
            let FederationChainObservation::Reorg(existing_observation) = &existing.observation
            else {
                return Err(invalid_state("reorg evidence contains a deposit payload"));
            };
            if existing_observation.observation_epoch >= observation.observation_epoch {
                return Ok(FederationChainObservationOutcome::Existing(utxo.state));
            }
        }
        utxo.reorg_observations.insert(
            observation.observer,
            FederationChainObservationEvidence {
                observation: FederationChainObservation::Reorg(observation.clone()),
                operation_id,
                operation_index,
            },
        );
        // One member cannot reorg or alarm accepted funds: the fail-closed
        // transition and the post-liability alarm require the same observer
        // quorum that spendability requires. Minority reorg evidence is
        // retained as diagnostic only.
        if utxo.has_current_epoch_reorg() {
            if utxo.state != FederationWalletUtxoState::Reserved {
                utxo.state = FederationWalletUtxoState::Reorged;
            }
            utxo.liability_alarm |= utxo.liability_issued;
        }
        let outcome_state = utxo.state;
        self.validate()?;
        Ok(FederationChainObservationOutcome::Updated(outcome_state))
    }

    /// Mark that later accepted mint logic associated Cashu liability with an output.
    ///
    /// Milestone 9 calls this only from its accepted mint-payment projection.
    pub fn mark_liability_issued(&mut self, outpoint: OutPoint) -> Result<()> {
        if self.spent.contains_key(&outpoint.to_string()) {
            return Ok(());
        }
        let utxo = self
            .utxos
            .get_mut(&outpoint.to_string())
            .ok_or_else(|| invalid_state("liability references an unknown wallet outpoint"))?;
        if !matches!(
            utxo.state,
            FederationWalletUtxoState::Spendable
                | FederationWalletUtxoState::Reserved
                | FederationWalletUtxoState::Spent
        ) {
            return Err(invalid_state(
                "liability cannot be issued from a non-spendable wallet output",
            ));
        }
        utxo.liability_issued = true;
        self.validate()
    }

    /// Atomically move an exact set of spendable UTXOs into sticky reservation.
    ///
    /// Reservation ownership is tracked by the separate transaction projection.
    /// This state only records that no later proposal may select the output.
    pub fn reserve_utxos(&mut self, outpoints: &[OutPoint]) -> Result<()> {
        if outpoints.is_empty() {
            return Err(invalid_state("wallet reservation set is empty"));
        }
        let unique = outpoints.iter().copied().collect::<BTreeSet<_>>();
        if unique.len() != outpoints.len() {
            return Err(invalid_state("wallet reservation set contains duplicates"));
        }
        for outpoint in outpoints {
            if self.is_spent(*outpoint) {
                return Err(invalid_state(
                    "reservation references a non-spendable wallet UTXO",
                ));
            }
            let utxo = self
                .utxos
                .get(&outpoint.to_string())
                .ok_or_else(|| invalid_state("reservation references an unknown wallet UTXO"))?;
            if utxo.state != FederationWalletUtxoState::Spendable || utxo.liability_alarm {
                return Err(invalid_state(
                    "reservation references a non-spendable wallet UTXO",
                ));
            }
        }
        for outpoint in outpoints {
            let utxo = self
                .utxos
                .get_mut(&outpoint.to_string())
                .ok_or_else(|| invalid_state("reservation wallet UTXO disappeared"))?;
            utxo.state = FederationWalletUtxoState::Reserved;
        }
        self.validate()
    }

    /// Atomically mark an exact set of sticky reservations as spent by the
    /// operation at journal index `operation_index`.
    ///
    /// Application-specific reservation ownership must be checked by the
    /// caller in the same durable transaction before invoking this neutral
    /// lifecycle transition. A spent output is terminal: later operations see
    /// only its tombstone.
    pub fn spend_reserved_utxos(
        &mut self,
        outpoints: &[OutPoint],
        operation_index: u64,
    ) -> Result<()> {
        if outpoints.is_empty() {
            return Err(invalid_state("wallet spent reservation set is empty"));
        }
        let unique = outpoints.iter().copied().collect::<BTreeSet<_>>();
        if unique.len() != outpoints.len() {
            return Err(invalid_state(
                "wallet spent reservation set contains duplicates",
            ));
        }
        for outpoint in outpoints {
            if self.is_spent(*outpoint) {
                return Err(invalid_state(
                    "spent reservation references a non-reserved wallet UTXO",
                ));
            }
            let utxo = self
                .utxos
                .get(&outpoint.to_string())
                .ok_or_else(|| invalid_state("spent reservation references an unknown UTXO"))?;
            if utxo.state != FederationWalletUtxoState::Reserved {
                return Err(invalid_state(
                    "spent reservation references a non-reserved wallet UTXO",
                ));
            }
        }
        for outpoint in outpoints {
            let utxo = self
                .utxos
                .get_mut(&outpoint.to_string())
                .ok_or_else(|| invalid_state("spent reservation wallet UTXO disappeared"))?;
            utxo.state = FederationWalletUtxoState::Spent;
            utxo.spent_operation_index = Some(operation_index);
        }
        self.validate()
    }

    /// Validate all durable invariants and fail closed on corrupted state.
    pub fn validate(&self) -> Result<()> {
        for (key, utxo) in &self.utxos {
            if key != &utxo.outpoint.to_string() {
                return Err(invalid_state("wallet UTXO identity or policy is invalid"));
            }
            validate_wallet_utxo(utxo)?;
        }
        for (key, spent) in &self.spent {
            if key != &spent.outpoint.to_string() || self.utxos.contains_key(key) {
                return Err(invalid_state(
                    "spent wallet UTXO tombstone identity mismatch",
                ));
            }
            validate_spent_wallet_utxo(spent)?;
        }
        Ok(())
    }
}

fn validate_wallet_utxo(utxo: &FederationWalletUtxo) -> Result<()> {
    if utxo.required_observers == 0
        || utxo.minimum_confirmations == 0
        || utxo.txout.value.to_sat() == 0
        || utxo.txout.script_pubkey.is_empty()
    {
        return Err(invalid_state("wallet UTXO identity or policy is invalid"));
    }
    for (observer, evidence) in &utxo.observations {
        let FederationChainObservation::Deposit(observation) = &evidence.observation else {
            return Err(invalid_state("deposit evidence contains a reorg payload"));
        };
        observation.validate()?;
        if observer != &observation.observer
            || observation.outpoint != utxo.outpoint
            || observation.observation_epoch > utxo.observation_epoch
        {
            return Err(invalid_state("wallet UTXO evidence identity mismatch"));
        }
    }
    // Conflicting per-observer field votes are retained so a quorum-backed set
    // can be adopted; the established fields must still be backed by at least
    // one stored observation.
    let established_fields_backed = utxo.observations.values().any(|evidence| {
        matches!(
            &evidence.observation,
            FederationChainObservation::Deposit(observation)
                if observation.txout == utxo.txout
                    && observation.allocation == utxo.allocation
        )
    });
    if !established_fields_backed {
        return Err(invalid_state("wallet UTXO fields have no backing evidence"));
    }
    for (observer, evidence) in &utxo.reorg_observations {
        let FederationChainObservation::Reorg(observation) = &evidence.observation else {
            return Err(invalid_state("reorg evidence contains a deposit payload"));
        };
        if observer != &observation.observer
            || observation.outpoint != utxo.outpoint
            || observation.observation_epoch > utxo.observation_epoch
        {
            return Err(invalid_state("wallet reorg evidence identity mismatch"));
        }
    }
    if utxo.state == FederationWalletUtxoState::Spendable
        && (utxo.has_current_epoch_reorg()
            || utxo.matching_confirmed_observers() < utxo.required_observers)
    {
        return Err(invalid_state(
            "spendable UTXO does not have observation quorum",
        ));
    }
    if utxo.state == FederationWalletUtxoState::Reorged && utxo.reorg_observations.is_empty() {
        return Err(invalid_state("reorged UTXO has no reorg evidence"));
    }
    if utxo.state == FederationWalletUtxoState::Quarantined && utxo.conflicting_observers.is_empty()
    {
        return Err(invalid_state(
            "quarantined UTXO has no conflicting observer",
        ));
    }
    if utxo.liability_alarm && !utxo.liability_issued {
        return Err(invalid_state("liability alarm has no issued liability"));
    }
    if (utxo.state == FederationWalletUtxoState::Spent) != utxo.spent_operation_index.is_some() {
        return Err(invalid_state(
            "wallet UTXO spend position does not match its state",
        ));
    }
    Ok(())
}

fn validate_spent_wallet_utxo(spent: &FederationSpentWalletUtxo) -> Result<()> {
    if spent.quote_payment.as_ref().is_some_and(|payment| {
        payment.quote.is_empty()
            || payment.quote.len() > MAX_QUOTE_ID_BYTES
            || payment.txout.value.to_sat() == 0
            || payment.txout.script_pubkey.is_empty()
    }) {
        return Err(invalid_state(
            "spent wallet UTXO tombstone payment is invalid",
        ));
    }
    Ok(())
}

fn confirmation_depth(observation: &FederationDepositObservation) -> u32 {
    observation
        .confirmation
        .map_or(0, |confirmation| confirmation.confirmation_depth)
}

fn utxo_confirmed_operation_index(utxo: &FederationWalletUtxo) -> Option<u64> {
    let required = usize::from(utxo.required_observers);
    if required == 0 || utxo.state == FederationWalletUtxoState::Quarantined {
        return None;
    }
    let current_epoch_reorg_observers = utxo
        .reorg_observations
        .values()
        .filter(|evidence| {
            matches!(
                &evidence.observation,
                FederationChainObservation::Reorg(observation)
                    if observation.observation_epoch == utxo.observation_epoch
            )
        })
        .count();
    if current_epoch_reorg_observers >= required {
        return None;
    }

    let mut confirming_indices = utxo
        .observations
        .values()
        .filter_map(|evidence| {
            matches!(
                &evidence.observation,
                FederationChainObservation::Deposit(observation)
                    if observation.observation_epoch == utxo.observation_epoch
                        && observation.txout == utxo.txout
                        && observation.allocation == utxo.allocation
                        && observation.confirmation.is_some_and(|confirmation| {
                            confirmation.confirmation_depth >= utxo.minimum_confirmations
                                && utxo.block
                                    == Some((confirmation.block_hash, confirmation.block_height))
                        })
            )
            .then_some(evidence.operation_index)
        })
        .collect::<Vec<_>>();
    if confirming_indices.len() < required {
        return None;
    }
    confirming_indices.sort_unstable();
    confirming_indices.get(required - 1).copied()
}

fn utxo_is_spendable_at_or_before(utxo: &FederationWalletUtxo, max_operation_index: u64) -> bool {
    let current_epoch_reorg_observers = utxo
        .reorg_observations
        .values()
        .filter(|evidence| {
            evidence.operation_index <= max_operation_index
                && matches!(
                    &evidence.observation,
                    FederationChainObservation::Reorg(observation)
                        if observation.observation_epoch == utxo.observation_epoch
                )
        })
        .count();
    if utxo.state == FederationWalletUtxoState::Quarantined
        || current_epoch_reorg_observers >= usize::from(utxo.required_observers)
    {
        return false;
    }

    utxo.observations
        .values()
        .filter(|evidence| {
            evidence.operation_index <= max_operation_index
                && matches!(
                    &evidence.observation,
                    FederationChainObservation::Deposit(observation)
                        if observation.observation_epoch == utxo.observation_epoch
                            && observation.txout == utxo.txout
                            && observation.allocation == utxo.allocation
                            && observation.confirmation.is_some_and(|confirmation| {
                                confirmation.confirmation_depth >= utxo.minimum_confirmations
                                    && utxo.block
                                        == Some((confirmation.block_hash, confirmation.block_height))
                            })
                )
        })
        .count()
        >= usize::from(utxo.required_observers)
}

/// Record a conflicting observer on `utxo`.
///
/// Reserved and spent UTXOs never leave their sticky/terminal state due to
/// conflicting observations, and an already quorum-established UTXO is only
/// quarantined (and post-liability alarmed) once conflicting observers
/// themselves reach the required observer quorum. Returns whether any field on
/// `utxo` changed.
fn record_conflict(utxo: &mut FederationWalletUtxo, observer: MemberId) -> bool {
    let inserted = utxo.conflicting_observers.insert(observer);
    if matches!(
        utxo.state,
        FederationWalletUtxoState::Reserved | FederationWalletUtxoState::Spent
    ) {
        return inserted;
    }
    let has_confirmed_quorum = utxo.matching_confirmed_observers() >= utxo.required_observers;
    let conflict_quorum_reached =
        utxo.conflicting_observers.len() >= usize::from(utxo.required_observers);
    if !has_confirmed_quorum || conflict_quorum_reached {
        let changed = inserted
            || utxo.state != FederationWalletUtxoState::Quarantined
            || (utxo.liability_issued && !utxo.liability_alarm);
        utxo.state = FederationWalletUtxoState::Quarantined;
        utxo.liability_alarm |= utxo.liability_issued;
        return changed;
    }
    inserted
}

const UTXO_ROW: &str = "utxo";
const SPENT_ROW: &str = "spent";
const QUOTE_INDEX_ROW: &str = "quote";

/// Secondary key-value namespace holding O(1) quote-to-outpoint indexes.
pub const FEDERATION_CHAIN_OBSERVATION_INDEX_NAMESPACE: &str = "chain_observation_idx";

fn quote_index_key(quote: &str) -> String {
    digest_row_key(QUOTE_INDEX_ROW, &[quote.as_bytes()])
}

fn decode_utxo_row(key: &str, bytes: &[u8]) -> Result<FederationWalletUtxo> {
    decode_row(key, bytes, |utxo: &FederationWalletUtxo| {
        Ok(outpoint_row_key(UTXO_ROW, &utxo.outpoint))
    })
}

fn decode_spent_row(key: &str, bytes: &[u8]) -> Result<FederationSpentWalletUtxo> {
    decode_row(key, bytes, |spent: &FederationSpentWalletUtxo| {
        Ok(outpoint_row_key(SPENT_ROW, &spent.outpoint))
    })
}

enum LoadedOutpoint {
    Absent,
    Live(FederationWalletUtxo),
    Spent(FederationSpentWalletUtxo),
}

fn decode_loaded_outpoint(
    utxo_key: &str,
    utxo_bytes: Option<Vec<u8>>,
    spent_key: &str,
    spent_bytes: Option<Vec<u8>>,
) -> Result<LoadedOutpoint> {
    match (utxo_bytes, spent_bytes) {
        (Some(_), Some(_)) => Err(invalid_state(
            "spent wallet UTXO tombstone identity mismatch",
        )),
        (None, Some(bytes)) => {
            let spent = decode_spent_row(spent_key, &bytes)?;
            validate_spent_wallet_utxo(&spent)?;
            Ok(LoadedOutpoint::Spent(spent))
        }
        (Some(bytes), None) => {
            let utxo = decode_utxo_row(utxo_key, &bytes)?;
            validate_wallet_utxo(&utxo)?;
            if utxo.state == FederationWalletUtxoState::Spent {
                Ok(LoadedOutpoint::Spent(FederationSpentWalletUtxo::of(&utxo)))
            } else {
                Ok(LoadedOutpoint::Live(utxo))
            }
        }
        (None, None) => Ok(LoadedOutpoint::Absent),
    }
}

async fn load_outpoint_in_tx<T>(
    transaction: &mut T,
    outpoint: OutPoint,
) -> std::result::Result<LoadedOutpoint, Error>
where
    T: KVStoreTransaction<database::Error> + ?Sized + Send,
{
    let utxo_key = outpoint_row_key(UTXO_ROW, &outpoint);
    let spent_key = outpoint_row_key(SPENT_ROW, &outpoint);
    let utxo_bytes = transaction
        .kv_read(
            FEDERATION_STATE_PRIMARY_NAMESPACE,
            FederationChainObservationState::SECONDARY_NAMESPACE,
            &utxo_key,
        )
        .await?;
    let spent_bytes = transaction
        .kv_read(
            FEDERATION_STATE_PRIMARY_NAMESPACE,
            FederationChainObservationState::SECONDARY_NAMESPACE,
            &spent_key,
        )
        .await?;
    Ok(decode_loaded_outpoint(
        &utxo_key,
        utxo_bytes,
        &spent_key,
        spent_bytes,
    )?)
}

async fn read_outpoint<D>(db: &D, outpoint: OutPoint) -> std::result::Result<LoadedOutpoint, Error>
where
    D: KVStoreDatabase<Err = database::Error> + ?Sized + Sync,
{
    let utxo_key = outpoint_row_key(UTXO_ROW, &outpoint);
    let spent_key = outpoint_row_key(SPENT_ROW, &outpoint);
    let utxo_bytes = db
        .kv_read(
            FEDERATION_STATE_PRIMARY_NAMESPACE,
            FederationChainObservationState::SECONDARY_NAMESPACE,
            &utxo_key,
        )
        .await?;
    let spent_bytes = db
        .kv_read(
            FEDERATION_STATE_PRIMARY_NAMESPACE,
            FederationChainObservationState::SECONDARY_NAMESPACE,
            &spent_key,
        )
        .await?;
    Ok(decode_loaded_outpoint(
        &utxo_key,
        utxo_bytes,
        &spent_key,
        spent_bytes,
    )?)
}

fn insert_loaded_outpoint(state: &mut FederationChainObservationState, loaded: LoadedOutpoint) {
    match loaded {
        LoadedOutpoint::Absent => {}
        LoadedOutpoint::Live(utxo) => {
            state.utxos.insert(utxo.outpoint.to_string(), utxo);
        }
        LoadedOutpoint::Spent(spent) => {
            state.spent.insert(spent.outpoint.to_string(), spent);
        }
    }
}

fn decode_quote_outpoints(bytes: &[u8]) -> Result<Vec<OutPoint>> {
    serde_json::from_slice(bytes).map_err(FederationError::from)
}

async fn update_quote_index_in_tx<T>(
    transaction: &mut T,
    quote: &str,
    outpoint: OutPoint,
    add: bool,
) -> std::result::Result<(), Error>
where
    T: KVStoreTransaction<database::Error> + ?Sized + Send,
{
    let index_key = quote_index_key(quote);
    let mut outpoints = match transaction
        .kv_read(
            FEDERATION_STATE_PRIMARY_NAMESPACE,
            FEDERATION_CHAIN_OBSERVATION_INDEX_NAMESPACE,
            &index_key,
        )
        .await?
    {
        Some(bytes) => decode_quote_outpoints(&bytes)?,
        None => Vec::new(),
    };
    let original_len = outpoints.len();
    if add {
        if !outpoints.contains(&outpoint) {
            outpoints.push(outpoint);
            outpoints.sort_by_key(ToString::to_string);
            let encoded = canonical_json_bytes(&outpoints)?;
            transaction
                .kv_write(
                    FEDERATION_STATE_PRIMARY_NAMESPACE,
                    FEDERATION_CHAIN_OBSERVATION_INDEX_NAMESPACE,
                    &index_key,
                    &encoded,
                )
                .await?;
        }
    } else {
        outpoints.retain(|candidate| *candidate != outpoint);
        if outpoints.len() != original_len {
            if outpoints.is_empty() {
                transaction
                    .kv_remove(
                        FEDERATION_STATE_PRIMARY_NAMESPACE,
                        FEDERATION_CHAIN_OBSERVATION_INDEX_NAMESPACE,
                        &index_key,
                    )
                    .await?;
            } else {
                let encoded = canonical_json_bytes(&outpoints)?;
                transaction
                    .kv_write(
                        FEDERATION_STATE_PRIMARY_NAMESPACE,
                        FEDERATION_CHAIN_OBSERVATION_INDEX_NAMESPACE,
                        &index_key,
                        &encoded,
                    )
                    .await?;
            }
        }
    }
    Ok(())
}

/// Load a targeted subset of wallet UTXOs inside `transaction` in O(|outpoints|).
pub async fn load_federation_chain_utxos_in_tx(
    transaction: &mut DynMintTransaction,
    outpoints: &[OutPoint],
) -> std::result::Result<FederationChainObservationState, Error> {
    load_federation_chain_utxos_kv(&mut **transaction, outpoints).await
}

pub(crate) async fn load_federation_chain_utxos_kv<T>(
    transaction: &mut T,
    outpoints: &[OutPoint],
) -> std::result::Result<FederationChainObservationState, Error>
where
    T: KVStoreTransaction<database::Error> + ?Sized + Send,
{
    let mut state = FederationChainObservationState::new();
    let unique = outpoints.iter().copied().collect::<BTreeSet<_>>();
    for outpoint in unique {
        let loaded = load_outpoint_in_tx(transaction, outpoint).await?;
        insert_loaded_outpoint(&mut state, loaded);
    }
    state.validate()?;
    Ok(state)
}

/// Read a targeted subset of wallet UTXOs outside a transaction in O(|outpoints|).
pub async fn read_federation_chain_utxos(
    db: &DynMintDatabase,
    outpoints: &[OutPoint],
) -> std::result::Result<FederationChainObservationState, Error> {
    read_federation_chain_utxos_kv(db.as_ref(), outpoints).await
}

pub(crate) async fn read_federation_chain_utxos_kv<D>(
    db: &D,
    outpoints: &[OutPoint],
) -> std::result::Result<FederationChainObservationState, Error>
where
    D: KVStoreDatabase<Err = database::Error> + ?Sized + Sync,
{
    let mut state = FederationChainObservationState::new();
    let unique = outpoints.iter().copied().collect::<BTreeSet<_>>();
    for outpoint in unique {
        let loaded = read_outpoint(db, outpoint).await?;
        insert_loaded_outpoint(&mut state, loaded);
    }
    state.validate()?;
    Ok(state)
}

/// Apply one accepted deposit observation inside `transaction` in O(1).
#[allow(clippy::too_many_arguments)]
pub async fn apply_federation_deposit_observation_in_tx(
    transaction: &mut DynMintTransaction,
    observation: &FederationDepositObservation,
    allocation: &FederationAddressAllocation,
    expected_script: &Script,
    required_observers: u16,
    minimum_confirmations: u32,
    operation_id: FederationOperationId,
    operation_index: u64,
) -> std::result::Result<FederationChainObservationOutcome, Error> {
    apply_federation_deposit_observation_kv(
        &mut **transaction,
        observation,
        allocation,
        expected_script,
        required_observers,
        minimum_confirmations,
        operation_id,
        operation_index,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_federation_deposit_observation_kv<T>(
    transaction: &mut T,
    observation: &FederationDepositObservation,
    allocation: &FederationAddressAllocation,
    expected_script: &Script,
    required_observers: u16,
    minimum_confirmations: u32,
    operation_id: FederationOperationId,
    operation_index: u64,
) -> std::result::Result<FederationChainObservationOutcome, Error>
where
    T: KVStoreTransaction<database::Error> + ?Sized + Send,
{
    ensure_federation_state_index_initialized_kv::<FederationChainObservationState, _>(transaction)
        .await?;
    let loaded = load_outpoint_in_tx(transaction, observation.outpoint).await?;
    let previous_quote = match &loaded {
        LoadedOutpoint::Live(utxo) => Some(utxo.allocation.quote.clone()),
        LoadedOutpoint::Absent | LoadedOutpoint::Spent(_) => None,
    };
    let mut subset = FederationChainObservationState::new();
    insert_loaded_outpoint(&mut subset, loaded);

    let outcome = subset.apply_deposit(
        observation,
        allocation,
        expected_script,
        required_observers,
        minimum_confirmations,
        operation_id,
        operation_index,
    )?;

    if !matches!(outcome, FederationChainObservationOutcome::Existing(_)) {
        let updated = subset
            .utxo(observation.outpoint)
            .ok_or_else(|| invalid_state("updated deposit UTXO disappeared"))?;
        let key = outpoint_row_key(UTXO_ROW, &updated.outpoint);
        let encoded = canonical_json_bytes(updated)?;
        transaction
            .kv_write(
                FEDERATION_STATE_PRIMARY_NAMESPACE,
                FederationChainObservationState::SECONDARY_NAMESPACE,
                &key,
                &encoded,
            )
            .await?;
        let new_quote = updated.allocation.quote.as_str();
        if previous_quote.as_deref() != Some(new_quote) {
            if let Some(prev_quote) = previous_quote.as_deref() {
                update_quote_index_in_tx(transaction, prev_quote, updated.outpoint, false).await?;
            }
            update_quote_index_in_tx(transaction, new_quote, updated.outpoint, true).await?;
        }
    }

    Ok(outcome)
}

/// Apply one accepted reorg observation inside `transaction` in O(1).
pub async fn apply_federation_reorg_observation_in_tx(
    transaction: &mut DynMintTransaction,
    observation: &FederationDepositReorgObservation,
    operation_id: FederationOperationId,
    operation_index: u64,
) -> std::result::Result<FederationChainObservationOutcome, Error> {
    apply_federation_reorg_observation_kv(
        &mut **transaction,
        observation,
        operation_id,
        operation_index,
    )
    .await
}

pub(crate) async fn apply_federation_reorg_observation_kv<T>(
    transaction: &mut T,
    observation: &FederationDepositReorgObservation,
    operation_id: FederationOperationId,
    operation_index: u64,
) -> std::result::Result<FederationChainObservationOutcome, Error>
where
    T: KVStoreTransaction<database::Error> + ?Sized + Send,
{
    ensure_federation_state_index_initialized_kv::<FederationChainObservationState, _>(transaction)
        .await?;
    let loaded = load_outpoint_in_tx(transaction, observation.outpoint).await?;
    let mut subset = FederationChainObservationState::new();
    insert_loaded_outpoint(&mut subset, loaded);

    let outcome = subset.apply_reorg(observation, operation_id, operation_index)?;
    if !matches!(outcome, FederationChainObservationOutcome::Existing(_)) {
        let updated = subset
            .utxo(observation.outpoint)
            .ok_or_else(|| invalid_state("updated reorg UTXO disappeared"))?;
        let key = outpoint_row_key(UTXO_ROW, &updated.outpoint);
        let encoded = canonical_json_bytes(updated)?;
        transaction
            .kv_write(
                FEDERATION_STATE_PRIMARY_NAMESPACE,
                FederationChainObservationState::SECONDARY_NAMESPACE,
                &key,
                &encoded,
            )
            .await?;
    }
    Ok(outcome)
}

/// Atomically reserve an exact set of spendable UTXOs inside `transaction` in
/// O(|outpoints|).
pub async fn reserve_federation_chain_utxos_in_tx(
    transaction: &mut DynMintTransaction,
    outpoints: &[OutPoint],
) -> std::result::Result<(), Error> {
    reserve_federation_chain_utxos_kv(&mut **transaction, outpoints).await
}

pub(crate) async fn reserve_federation_chain_utxos_kv<T>(
    transaction: &mut T,
    outpoints: &[OutPoint],
) -> std::result::Result<(), Error>
where
    T: KVStoreTransaction<database::Error> + ?Sized + Send,
{
    ensure_federation_state_index_initialized_kv::<FederationChainObservationState, _>(transaction)
        .await?;
    let mut subset = load_federation_chain_utxos_kv(transaction, outpoints).await?;
    subset.reserve_utxos(outpoints)?;
    for outpoint in outpoints {
        let utxo = subset
            .utxo(*outpoint)
            .ok_or_else(|| invalid_state("reserved wallet UTXO disappeared"))?;
        let key = outpoint_row_key(UTXO_ROW, outpoint);
        let encoded = canonical_json_bytes(utxo)?;
        transaction
            .kv_write(
                FEDERATION_STATE_PRIMARY_NAMESPACE,
                FederationChainObservationState::SECONDARY_NAMESPACE,
                &key,
                &encoded,
            )
            .await?;
    }
    Ok(())
}

/// Atomically mark an exact set of reserved UTXOs as spent inside `transaction`
/// in O(|outpoints|).
pub async fn spend_reserved_federation_chain_utxos_in_tx(
    transaction: &mut DynMintTransaction,
    outpoints: &[OutPoint],
    operation_index: u64,
) -> std::result::Result<(), Error> {
    spend_reserved_federation_chain_utxos_kv(&mut **transaction, outpoints, operation_index).await
}

pub(crate) async fn spend_reserved_federation_chain_utxos_kv<T>(
    transaction: &mut T,
    outpoints: &[OutPoint],
    operation_index: u64,
) -> std::result::Result<(), Error>
where
    T: KVStoreTransaction<database::Error> + ?Sized + Send,
{
    ensure_federation_state_index_initialized_kv::<FederationChainObservationState, _>(transaction)
        .await?;
    let mut subset = load_federation_chain_utxos_kv(transaction, outpoints).await?;
    subset.spend_reserved_utxos(outpoints, operation_index)?;
    for outpoint in outpoints {
        let utxo = subset
            .utxo(*outpoint)
            .ok_or_else(|| invalid_state("spent wallet UTXO disappeared"))?;
        let key = outpoint_row_key(UTXO_ROW, outpoint);
        let encoded = canonical_json_bytes(utxo)?;
        transaction
            .kv_write(
                FEDERATION_STATE_PRIMARY_NAMESPACE,
                FederationChainObservationState::SECONDARY_NAMESPACE,
                &key,
                &encoded,
            )
            .await?;
    }
    Ok(())
}

/// Compute the canonical cumulative on-chain payment for one quote outside a
/// transaction in O(outputs for quote).
pub async fn read_federation_quote_payment_at_or_before(
    db: &DynMintDatabase,
    quote: &str,
    max_operation_index: u64,
) -> std::result::Result<Option<FederationOnchainQuotePayment>, Error> {
    read_federation_quote_payment_at_or_before_kv(db.as_ref(), quote, max_operation_index).await
}

pub(crate) async fn read_federation_quote_payment_at_or_before_kv<D>(
    db: &D,
    quote: &str,
    max_operation_index: u64,
) -> std::result::Result<Option<FederationOnchainQuotePayment>, Error>
where
    D: KVStoreDatabase<Err = database::Error> + ?Sized + Sync,
{
    if quote.is_empty() || quote.len() > MAX_QUOTE_ID_BYTES {
        return Err(invalid_state("on-chain quote payment key is invalid").into());
    }
    if !is_federation_state_index_initialized_kv::<FederationChainObservationState, _>(db).await? {
        return Ok(
            read_federation_state_kv::<FederationChainObservationState, _>(db)
                .await?
                .quote_payment_at_or_before(quote, max_operation_index)?,
        );
    }
    let Some(bytes) = db
        .kv_read(
            FEDERATION_STATE_PRIMARY_NAMESPACE,
            FEDERATION_CHAIN_OBSERVATION_INDEX_NAMESPACE,
            &quote_index_key(quote),
        )
        .await?
    else {
        return Ok(None);
    };
    let outpoints = decode_quote_outpoints(&bytes)?;
    let subset = read_federation_chain_utxos_kv(db, &outpoints).await?;
    Ok(subset.quote_payment_at_or_before(quote, max_operation_index)?)
}

/// Compute the canonical cumulative on-chain payment for one quote inside
/// `transaction` in O(outputs for quote).
pub async fn load_federation_quote_payment_at_or_before_in_tx(
    transaction: &mut DynMintTransaction,
    quote: &str,
    max_operation_index: u64,
) -> std::result::Result<Option<FederationOnchainQuotePayment>, Error> {
    load_federation_quote_payment_at_or_before_kv(&mut **transaction, quote, max_operation_index)
        .await
}

pub(crate) async fn load_federation_quote_payment_at_or_before_kv<T>(
    transaction: &mut T,
    quote: &str,
    max_operation_index: u64,
) -> std::result::Result<Option<FederationOnchainQuotePayment>, Error>
where
    T: KVStoreTransaction<database::Error> + ?Sized + Send,
{
    if quote.is_empty() || quote.len() > MAX_QUOTE_ID_BYTES {
        return Err(invalid_state("on-chain quote payment key is invalid").into());
    }
    ensure_federation_state_index_initialized_kv::<FederationChainObservationState, _>(transaction)
        .await?;
    let Some(bytes) = transaction
        .kv_read(
            FEDERATION_STATE_PRIMARY_NAMESPACE,
            FEDERATION_CHAIN_OBSERVATION_INDEX_NAMESPACE,
            &quote_index_key(quote),
        )
        .await?
    else {
        return Ok(None);
    };
    let outpoints = decode_quote_outpoints(&bytes)?;
    let subset = load_federation_chain_utxos_kv(transaction, &outpoints).await?;
    Ok(subset.quote_payment_at_or_before(quote, max_operation_index)?)
}

/// Atomically associate accepted Cashu liability with an exact quote payment
/// inside `transaction` in O(outputs for quote).
pub async fn mark_federation_quote_liability_issued_at_or_before_in_tx(
    transaction: &mut DynMintTransaction,
    quote: &str,
    max_operation_index: u64,
    expected_amount_sat: u64,
    expected_payment_id: [u8; 32],
) -> std::result::Result<Vec<OutPoint>, Error> {
    mark_federation_quote_liability_issued_at_or_before_kv(
        &mut **transaction,
        quote,
        max_operation_index,
        expected_amount_sat,
        expected_payment_id,
    )
    .await
}

pub(crate) async fn mark_federation_quote_liability_issued_at_or_before_kv<T>(
    transaction: &mut T,
    quote: &str,
    max_operation_index: u64,
    expected_amount_sat: u64,
    expected_payment_id: [u8; 32],
) -> std::result::Result<Vec<OutPoint>, Error>
where
    T: KVStoreTransaction<database::Error> + ?Sized + Send,
{
    if quote.is_empty() || quote.len() > MAX_QUOTE_ID_BYTES {
        return Err(invalid_state("on-chain quote payment key is invalid").into());
    }
    ensure_federation_state_index_initialized_kv::<FederationChainObservationState, _>(transaction)
        .await?;
    let outpoints = match transaction
        .kv_read(
            FEDERATION_STATE_PRIMARY_NAMESPACE,
            FEDERATION_CHAIN_OBSERVATION_INDEX_NAMESPACE,
            &quote_index_key(quote),
        )
        .await?
    {
        Some(bytes) => decode_quote_outpoints(&bytes)?,
        None => Vec::new(),
    };
    let mut subset = load_federation_chain_utxos_kv(transaction, &outpoints).await?;
    let marked = subset.mark_quote_liability_issued_at_or_before(
        quote,
        max_operation_index,
        expected_amount_sat,
        expected_payment_id,
    )?;
    for outpoint in &marked {
        if let Some(utxo) = subset.utxo(*outpoint) {
            let key = outpoint_row_key(UTXO_ROW, outpoint);
            let encoded = canonical_json_bytes(utxo)?;
            transaction
                .kv_write(
                    FEDERATION_STATE_PRIMARY_NAMESPACE,
                    FederationChainObservationState::SECONDARY_NAMESPACE,
                    &key,
                    &encoded,
                )
                .await?;
        }
    }
    Ok(marked)
}

/// Replace every spent output whose spend `retire` selects by its
/// tombstone row, at most `limit` of them.
fn retire_spent_rows<F>(
    mut rows: FederationStateRows,
    limit: Option<usize>,
    retire: F,
) -> Result<FederationStateRows>
where
    F: Fn(u64) -> bool,
{
    let mut retired = Vec::new();
    for (key, bytes) in &rows {
        if row_kind(key)? != UTXO_ROW {
            continue;
        }
        let utxo = decode_utxo_row(key, bytes)?;
        if utxo.state != FederationWalletUtxoState::Spent {
            continue;
        }
        let spent_at = utxo
            .spent_operation_index
            .ok_or_else(|| invalid_state("spent wallet UTXO has no spend position"))?;
        if retire(spent_at) {
            retired.push((spent_at, key.clone(), utxo));
        }
    }
    // Oldest spends first, so a bounded batch always retires a prefix.
    retired.sort_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));
    for (_, key, utxo) in retired.into_iter().take(limit.unwrap_or(usize::MAX)) {
        rows.remove(&key);
        insert_row(
            &mut rows,
            outpoint_row_key(SPENT_ROW, &utxo.outpoint),
            &FederationSpentWalletUtxo::of(&utxo),
        )?;
    }
    Ok(rows)
}

impl FederationStateTable for FederationChainObservationState {
    const SECONDARY_NAMESPACE: &'static str = "chain_observation";
    const INDEX_SECONDARY_NAMESPACE: Option<&'static str> =
        Some(FEDERATION_CHAIN_OBSERVATION_INDEX_NAMESPACE);

    fn to_rows(&self) -> Result<FederationStateRows> {
        self.validate()?;
        let mut rows = FederationStateRows::new();
        for utxo in self.utxos.values() {
            insert_row(&mut rows, outpoint_row_key(UTXO_ROW, &utxo.outpoint), utxo)?;
        }
        for spent in self.spent.values() {
            insert_row(
                &mut rows,
                outpoint_row_key(SPENT_ROW, &spent.outpoint),
                spent,
            )?;
        }
        Ok(rows)
    }

    fn from_rows(rows: &FederationStateRows) -> Result<Self> {
        let mut state = Self::new();
        for (key, bytes) in rows {
            match row_kind(key)? {
                UTXO_ROW => {
                    let utxo = decode_utxo_row(key, bytes)?;
                    state.utxos.insert(utxo.outpoint.to_string(), utxo);
                }
                SPENT_ROW => {
                    let spent = decode_spent_row(key, bytes)?;
                    state.spent.insert(spent.outpoint.to_string(), spent);
                }
                _ => return Err(unknown_row_kind()),
            }
        }
        state.validate()?;
        Ok(state)
    }

    fn build_index_rows(stored_rows: &FederationStateRows) -> Result<FederationStateRows> {
        let retired = Self::retire_terminal_rows(stored_rows.clone())?;
        let state = Self::from_rows(&retired)?;
        let mut by_quote = BTreeMap::<String, BTreeMap<String, OutPoint>>::new();
        for utxo in state.utxos.values() {
            by_quote
                .entry(utxo.allocation.quote.clone())
                .or_default()
                .insert(utxo.outpoint.to_string(), utxo.outpoint);
        }
        for spent in state.spent.values() {
            if let Some(payment) = &spent.quote_payment {
                by_quote
                    .entry(payment.quote.clone())
                    .or_default()
                    .insert(spent.outpoint.to_string(), spent.outpoint);
            }
        }
        let mut index_rows = FederationStateRows::new();
        for (quote, outpoints) in by_quote {
            let ordered = outpoints.into_values().collect::<Vec<_>>();
            insert_row(&mut index_rows, quote_index_key(&quote), &ordered)?;
        }
        Ok(index_rows)
    }

    /// Every spent output is read through its tombstone.
    fn retire_terminal_rows(rows: FederationStateRows) -> Result<FederationStateRows> {
        retire_spent_rows(rows, None, |_| true)
    }

    fn retire_rows_below(
        rows: FederationStateRows,
        floor: u64,
        limit: Option<usize>,
    ) -> Result<FederationStateRows> {
        retire_spent_rows(rows, limit, |spent_at| spent_at < floor)
    }
}

fn invalid_observation(reason: &'static str) -> FederationError {
    FederationError::ChainObservationInvalid { reason }
}

fn invalid_state(reason: &'static str) -> FederationError {
    FederationError::ChainObservationStateInvalid { reason }
}

#[cfg(test)]
mod tests {
    use bitcoin::hashes::Hash;
    use bitcoin::{Amount, ScriptBuf, Txid};

    use super::*;

    fn member(id: u16) -> MemberId {
        MemberId::new(id).expect("member")
    }

    fn outpoint(seed: u8) -> OutPoint {
        OutPoint::new(Txid::from_byte_array([seed; 32]), 0)
    }

    fn block(seed: u8, height: u32, depth: u32) -> FederationDepositConfirmation {
        FederationDepositConfirmation {
            block_hash: BlockHash::from_byte_array([seed; 32]),
            block_height: height,
            confirmation_depth: depth,
        }
    }

    fn allocation() -> (FederationAddressAllocation, FederationAllocatedAddressRef) {
        let application_id =
            FederationFrostApplicationId::from_bytes([7; 32]).expect("application");
        let allocation = FederationAddressAllocation {
            quote: "quote-1".to_string(),
            keychain: FederationAddressKeychain::External,
            derivation_index: 4,
            operation_id: FederationOperationId::from_bytes([1; 32]),
            operation_index: 1,
        };
        let reference = FederationAllocatedAddressRef {
            application_id,
            application_key_epoch: 2,
            quote: allocation.quote.clone(),
            keychain: allocation.keychain,
            derivation_index: allocation.derivation_index,
        };
        (allocation, reference)
    }

    fn observation(
        observer: u16,
        confirmation: Option<FederationDepositConfirmation>,
        source_scope: FederationChainSourceScope,
    ) -> FederationDepositObservation {
        let (_, allocation) = allocation();
        FederationDepositObservation {
            allocation,
            outpoint: outpoint(3),
            txout: TxOut {
                value: Amount::from_sat(50_000),
                script_pubkey: ScriptBuf::from_bytes(vec![0x51]),
            },
            confirmation,
            observation_epoch: 0,
            observer: member(observer),
            source: FederationChainSourceDescriptor::new(
                source_scope,
                format!("source-{observer}"),
            )
            .expect("source"),
        }
    }

    fn apply(
        state: &mut FederationChainObservationState,
        observation: &FederationDepositObservation,
        operation: u8,
    ) -> FederationChainObservationOutcome {
        let (allocation, _) = allocation();
        state
            .apply_deposit(
                observation,
                &allocation,
                ScriptBuf::from_bytes(vec![0x51]).as_script(),
                2,
                2,
                FederationOperationId::from_bytes([operation; 32]),
                u64::from(operation),
            )
            .expect("apply observation")
    }

    fn apply_with_policy(
        state: &mut FederationChainObservationState,
        observation: &FederationDepositObservation,
        required_observers: u16,
        minimum_confirmations: u32,
        operation: u8,
    ) -> FederationChainObservationOutcome {
        let (allocation, _) = allocation();
        state
            .apply_deposit(
                observation,
                &allocation,
                ScriptBuf::from_bytes(vec![0x51]).as_script(),
                required_observers,
                minimum_confirmations,
                FederationOperationId::from_bytes([operation; 32]),
                u64::from(operation),
            )
            .expect("apply observation with policy")
    }

    #[test]
    fn confirmation_and_member_quorums_control_spendability() {
        let mut state = FederationChainObservationState::new();
        let unconfirmed = observation(1, None, FederationChainSourceScope::Independent);
        assert_eq!(
            apply(&mut state, &unconfirmed, 2),
            FederationChainObservationOutcome::Updated(FederationWalletUtxoState::Observed)
        );
        let shallow = observation(
            1,
            Some(block(9, 100, 1)),
            FederationChainSourceScope::Independent,
        );
        apply(&mut state, &shallow, 3);
        assert_eq!(
            state.utxo(outpoint(3)).expect("utxo").state,
            FederationWalletUtxoState::Confirmed
        );
        let first_deep = observation(
            1,
            Some(block(9, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        apply(&mut state, &first_deep, 4);
        assert_eq!(
            state.utxo(outpoint(3)).expect("utxo").state,
            FederationWalletUtxoState::Confirmed,
            "one member cannot make the output spendable"
        );
        let second_deep = observation(
            2,
            Some(block(9, 100, 3)),
            FederationChainSourceScope::Independent,
        );
        apply(&mut state, &second_deep, 5);
        let utxo = state.utxo(outpoint(3)).expect("utxo");
        assert_eq!(utxo.state, FederationWalletUtxoState::Spendable);
        assert_eq!(utxo.matching_confirmed_observers(), 2);
        assert_eq!(utxo.source_summary().independent_sources, 2);
    }

    #[test]
    fn quote_payment_is_cumulative_exact_and_bound_to_accepted_outputs() {
        let mut state = FederationChainObservationState::new();
        for (operation, observer) in [(2, 1), (3, 2)] {
            let evidence = observation(
                observer,
                Some(block(9, 100, 2)),
                FederationChainSourceScope::Independent,
            );
            apply(&mut state, &evidence, operation);
        }
        assert!(state
            .quote_payment_at_or_before("quote-1", 2)
            .expect("historical payment")
            .is_none());
        let first = state
            .quote_payment_at_or_before("quote-1", 3)
            .expect("first payment")
            .expect("spendable payment");
        assert_eq!(first.amount_sat, 50_000);
        assert_eq!(first.outpoints, vec![outpoint(3)]);
        assert_eq!(
            state
                .quote_payment_at_or_before("quote-1", u64::MAX)
                .expect("replayed payment")
                .expect("payment"),
            first,
            "duplicate scans cannot add a second payment"
        );

        let (accepted_allocation, _) = allocation();
        for (operation, observer) in [(4, 1), (5, 2)] {
            let mut evidence = observation(
                observer,
                Some(block(10, 101, 2)),
                FederationChainSourceScope::Independent,
            );
            evidence.outpoint = outpoint(4);
            evidence.txout.value = Amount::from_sat(20_000);
            state
                .apply_deposit(
                    &evidence,
                    &accepted_allocation,
                    ScriptBuf::from_bytes(vec![0x51]).as_script(),
                    2,
                    2,
                    FederationOperationId::from_bytes([operation; 32]),
                    u64::from(operation),
                )
                .expect("second output");
        }
        assert_eq!(
            state
                .quote_payment_at_or_before("quote-1", 4)
                .expect("delayed observer")
                .expect("first output remains")
                .amount_sat,
            50_000
        );
        let cumulative = state
            .quote_payment_at_or_before("quote-1", 5)
            .expect("cumulative payment")
            .expect("payment");
        assert_eq!(cumulative.amount_sat, 70_000);
        assert_eq!(cumulative.outpoints.len(), 2);
        assert!(state
            .mark_quote_liability_issued_at_or_before("quote-1", 5, 69_999, cumulative.payment_id,)
            .is_err());
        state
            .mark_quote_liability_issued_at_or_before(
                "quote-1",
                5,
                cumulative.amount_sat,
                cumulative.payment_id,
            )
            .expect("exact liability");
        assert!(cumulative.outpoints.iter().all(|outpoint| state
            .utxo(*outpoint)
            .expect("liability output")
            .liability_issued));

        let reorg = |observer: u16| FederationDepositReorgObservation {
            outpoint: outpoint(4),
            disconnected_block_hash: BlockHash::from_byte_array([10; 32]),
            disconnected_block_height: 101,
            observation_epoch: 0,
            observer: member(observer),
            source: FederationChainSourceDescriptor::new(
                FederationChainSourceScope::Independent,
                format!("source-{observer}"),
            )
            .expect("source"),
        };
        state
            .apply_reorg(&reorg(1), FederationOperationId::from_bytes([6; 32]), 6)
            .expect("minority reorg evidence");
        assert!(
            !state
                .utxo(outpoint(4))
                .expect("output after one reorg")
                .liability_alarm,
            "one observer's reorg evidence must not raise the alarm"
        );
        state
            .apply_reorg(&reorg(2), FederationOperationId::from_bytes([7; 32]), 7)
            .expect("reorg quorum");
        assert!(state
            .quote_payment_at_or_before("quote-1", u64::MAX)
            .is_err());
        assert!(
            state
                .utxo(outpoint(4))
                .expect("reorged output")
                .liability_alarm
        );
    }

    #[test]
    fn duplicate_stale_and_reordered_observations_are_idempotent() {
        let mut state = FederationChainObservationState::new();
        let deep = observation(
            1,
            Some(block(9, 100, 4)),
            FederationChainSourceScope::Independent,
        );
        apply(&mut state, &deep, 2);
        let bytes = state.to_rows().expect("state bytes");
        assert!(matches!(
            apply(&mut state, &deep, 3),
            FederationChainObservationOutcome::Existing(_)
        ));
        let stale = observation(
            1,
            Some(block(9, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        assert!(matches!(
            apply(&mut state, &stale, 4),
            FederationChainObservationOutcome::Existing(_)
        ));
        assert_eq!(state.to_rows().expect("stable bytes"), bytes);
    }

    #[test]
    fn conflicting_amount_script_block_and_height_quarantine() {
        for conflict in ["amount", "script", "block", "height"] {
            let mut state = FederationChainObservationState::new();
            let first = observation(
                1,
                Some(block(9, 100, 2)),
                FederationChainSourceScope::Independent,
            );
            apply(&mut state, &first, 2);
            let mut second = observation(
                2,
                Some(block(9, 100, 2)),
                FederationChainSourceScope::Independent,
            );
            match conflict {
                "amount" => second.txout.value = Amount::from_sat(49_999),
                "script" => second.txout.script_pubkey = ScriptBuf::from_bytes(vec![0x52]),
                "block" => second.confirmation = Some(block(8, 100, 2)),
                "height" => second.confirmation = Some(block(9, 101, 2)),
                _ => unreachable!(),
            }
            let (allocation, _) = allocation();
            let outcome = state
                .apply_deposit(
                    &second,
                    &allocation,
                    second.txout.script_pubkey.as_script(),
                    2,
                    2,
                    FederationOperationId::from_bytes([3; 32]),
                    3,
                )
                .expect("conflict materializes");
            assert_eq!(outcome, FederationChainObservationOutcome::Quarantined);
            assert_eq!(
                state.utxo(outpoint(3)).expect("utxo").state,
                FederationWalletUtxoState::Quarantined
            );
        }
    }

    #[test]
    fn reorg_is_conservative_and_raises_post_liability_alarm() {
        let unknown_reorg = FederationDepositReorgObservation {
            outpoint: outpoint(99),
            disconnected_block_hash: BlockHash::from_byte_array([9; 32]),
            disconnected_block_height: 100,
            observation_epoch: 0,
            observer: member(1),
            source: FederationChainSourceDescriptor::new(
                FederationChainSourceScope::Independent,
                "unknown-source",
            )
            .expect("source"),
        };
        assert!(FederationChainObservationState::new()
            .apply_reorg(
                &unknown_reorg,
                FederationOperationId::from_bytes([1; 32]),
                1,
            )
            .is_err());

        for liability in [false, true] {
            let mut state = FederationChainObservationState::new();
            for observer in 1..=2 {
                let evidence = observation(
                    observer,
                    Some(block(9, 100, 2)),
                    FederationChainSourceScope::Shared,
                );
                apply(&mut state, &evidence, observer as u8 + 1);
            }
            if liability {
                state
                    .mark_liability_issued(outpoint(3))
                    .expect("liability issued");
            }
            let first_reorg = FederationDepositReorgObservation {
                outpoint: outpoint(3),
                disconnected_block_hash: BlockHash::from_byte_array([9; 32]),
                disconnected_block_height: 100,
                observation_epoch: 0,
                observer: member(1),
                source: FederationChainSourceDescriptor::new(
                    FederationChainSourceScope::Shared,
                    "shared-source",
                )
                .expect("source"),
            };
            state
                .apply_reorg(&first_reorg, FederationOperationId::from_bytes([8; 32]), 8)
                .expect("first reorg");
            let utxo = state.utxo(outpoint(3)).expect("utxo");
            assert_eq!(
                utxo.state,
                FederationWalletUtxoState::Spendable,
                "one observer's reorg evidence must not transition the UTXO"
            );
            assert!(
                !utxo.liability_alarm,
                "one observer's reorg evidence must not raise the alarm"
            );

            let second_reorg = FederationDepositReorgObservation {
                observer: member(2),
                ..first_reorg
            };
            state
                .apply_reorg(&second_reorg, FederationOperationId::from_bytes([9; 32]), 9)
                .expect("quorum reorg");
            let utxo = state.utxo(outpoint(3)).expect("utxo");
            assert_eq!(utxo.state, FederationWalletUtxoState::Reorged);
            assert_eq!(utxo.liability_alarm, liability);

            if liability {
                let mut reconfirmed = observation(
                    1,
                    Some(block(9, 100, 2)),
                    FederationChainSourceScope::Shared,
                );
                reconfirmed.observation_epoch = 1;
                assert!(state
                    .apply_deposit(
                        &reconfirmed,
                        &allocation().0,
                        ScriptBuf::from_bytes(vec![0x51]).as_script(),
                        2,
                        2,
                        FederationOperationId::from_bytes([10; 32]),
                        10,
                    )
                    .is_err());
                let utxo = state.utxo(outpoint(3)).expect("sticky liability UTXO");
                assert_eq!(utxo.state, FederationWalletUtxoState::Reorged);
                assert!(utxo.liability_alarm);
            }
        }
    }

    #[test]
    fn pre_liability_reorg_requires_a_fresh_epoch_quorum_and_can_repeat() {
        let mut state = FederationChainObservationState::new();
        for observer in 1..=5 {
            let evidence = observation(
                observer,
                Some(block(9, 100, 1)),
                FederationChainSourceScope::Shared,
            );
            apply_with_policy(&mut state, &evidence, 4, 1, observer as u8);
        }
        assert_eq!(
            state.utxo(outpoint(3)).expect("spendable UTXO").state,
            FederationWalletUtxoState::Spendable
        );

        for (operation, observer) in [(6, 1), (7, 3), (8, 5)] {
            let reorg = FederationDepositReorgObservation {
                outpoint: outpoint(3),
                disconnected_block_hash: BlockHash::from_byte_array([9; 32]),
                disconnected_block_height: 100,
                observation_epoch: 0,
                observer: member(observer),
                source: FederationChainSourceDescriptor::new(
                    FederationChainSourceScope::Shared,
                    "shared-source",
                )
                .expect("source"),
            };
            state
                .apply_reorg(
                    &reorg,
                    FederationOperationId::from_bytes([operation; 32]),
                    u64::from(operation),
                )
                .expect("accepted reorg");
        }
        let minority_reorged = state.utxo(outpoint(3)).expect("minority reorg UTXO");
        assert_eq!(
            minority_reorged.state,
            FederationWalletUtxoState::Spendable,
            "three of four required observers must not reorg the UTXO"
        );

        let quorum_reorg = FederationDepositReorgObservation {
            outpoint: outpoint(3),
            disconnected_block_hash: BlockHash::from_byte_array([9; 32]),
            disconnected_block_height: 100,
            observation_epoch: 0,
            observer: member(2),
            source: FederationChainSourceDescriptor::new(
                FederationChainSourceScope::Shared,
                "shared-source",
            )
            .expect("source"),
        };
        state
            .apply_reorg(&quorum_reorg, FederationOperationId::from_bytes([9; 32]), 9)
            .expect("quorum reorg");
        let reorged = state.utxo(outpoint(3)).expect("reorged UTXO");
        assert_eq!(reorged.state, FederationWalletUtxoState::Reorged);
        assert_eq!(
            reorged
                .next_deposit_observation_epoch()
                .expect("recovery epoch"),
            Some(1)
        );

        for (operation, observer) in [(9, 1), (10, 2), (11, 3)] {
            let mut reconfirmed = observation(
                observer,
                Some(block(9, 100, 1)),
                FederationChainSourceScope::Shared,
            );
            reconfirmed.observation_epoch = 1;
            assert_eq!(
                apply_with_policy(&mut state, &reconfirmed, 4, 1, operation),
                FederationChainObservationOutcome::Updated(FederationWalletUtxoState::Reorged)
            );
        }
        let threshold_minus_one = state.utxo(outpoint(3)).expect("recovering UTXO");
        assert_eq!(threshold_minus_one.observation_epoch, 1);
        assert_eq!(threshold_minus_one.matching_confirmed_observers(), 3);
        assert_eq!(threshold_minus_one.reorg_observations.len(), 4);
        assert!(state
            .quote_payment_at_or_before("quote-1", u64::MAX)
            .expect("recovering quote")
            .is_none());

        let mut quorum_reconfirmation = observation(
            4,
            Some(block(9, 100, 1)),
            FederationChainSourceScope::Shared,
        );
        quorum_reconfirmation.observation_epoch = 1;
        assert_eq!(
            apply_with_policy(&mut state, &quorum_reconfirmation, 4, 1, 12),
            FederationChainObservationOutcome::Updated(FederationWalletUtxoState::Spendable)
        );
        let recovered = state.utxo(outpoint(3)).expect("recovered UTXO");
        assert_eq!(recovered.matching_confirmed_observers(), 4);
        assert_eq!(recovered.reorg_observations.len(), 4);
        assert_eq!(
            state
                .quote_payment_at_or_before("quote-1", u64::MAX)
                .expect("recovered quote")
                .expect("recovered payment")
                .amount_sat,
            50_000
        );

        let stale_confirmation = observation(
            5,
            Some(block(9, 100, 1)),
            FederationChainSourceScope::Shared,
        );
        assert_eq!(
            apply_with_policy(&mut state, &stale_confirmation, 4, 1, 13),
            FederationChainObservationOutcome::Existing(FederationWalletUtxoState::Spendable)
        );
        let stale_reorg = FederationDepositReorgObservation {
            outpoint: outpoint(3),
            disconnected_block_hash: BlockHash::from_byte_array([9; 32]),
            disconnected_block_height: 100,
            observation_epoch: 0,
            observer: member(2),
            source: FederationChainSourceDescriptor::new(
                FederationChainSourceScope::Shared,
                "shared-source",
            )
            .expect("source"),
        };
        assert_eq!(
            state
                .apply_reorg(
                    &stale_reorg,
                    FederationOperationId::from_bytes([14; 32]),
                    14,
                )
                .expect("stale reorg"),
            FederationChainObservationOutcome::Existing(FederationWalletUtxoState::Spendable)
        );
        let mut unexpected_future_confirmation = observation(
            1,
            Some(block(9, 100, 1)),
            FederationChainSourceScope::Shared,
        );
        unexpected_future_confirmation.observation_epoch = 2;
        assert!(state
            .apply_deposit(
                &unexpected_future_confirmation,
                &allocation().0,
                ScriptBuf::from_bytes(vec![0x51]).as_script(),
                4,
                1,
                FederationOperationId::from_bytes([15; 32]),
                15,
            )
            .is_err());

        let repeated_reorg = |observer: u16| FederationDepositReorgObservation {
            outpoint: outpoint(3),
            disconnected_block_hash: BlockHash::from_byte_array([9; 32]),
            disconnected_block_height: 100,
            observation_epoch: 1,
            observer: member(observer),
            source: FederationChainSourceDescriptor::new(
                FederationChainSourceScope::Shared,
                "shared-source",
            )
            .expect("source"),
        };
        assert_eq!(
            state
                .apply_reorg(
                    &repeated_reorg(1),
                    FederationOperationId::from_bytes([16; 32]),
                    16,
                )
                .expect("repeated reorg"),
            FederationChainObservationOutcome::Updated(FederationWalletUtxoState::Spendable)
        );
        assert!(
            !state
                .utxo(outpoint(3))
                .expect("one repeated reorg")
                .has_current_epoch_reorg(),
            "one observer's repeated reorg must not invalidate the epoch"
        );
        for (operation, observer) in [(17, 2), (18, 3), (19, 5)] {
            state
                .apply_reorg(
                    &repeated_reorg(observer),
                    FederationOperationId::from_bytes([operation; 32]),
                    u64::from(operation),
                )
                .expect("repeated reorg quorum");
        }
        let reorged_again = state.utxo(outpoint(3)).expect("reorged again");
        assert_eq!(reorged_again.state, FederationWalletUtxoState::Reorged);
        assert!(reorged_again.has_current_epoch_reorg());
        assert_eq!(
            reorged_again
                .next_deposit_observation_epoch()
                .expect("second recovery epoch"),
            Some(2)
        );

        let mut overflow = reorged_again.clone();
        overflow.observation_epoch = u64::MAX;
        for reorg_member in [member(1), member(2), member(3), member(5)] {
            let FederationChainObservation::Reorg(overflow_reorg) = &mut overflow
                .reorg_observations
                .get_mut(&reorg_member)
                .expect("reorg evidence")
                .observation
            else {
                panic!("reorg evidence");
            };
            overflow_reorg.observation_epoch = u64::MAX;
        }
        assert!(overflow.next_deposit_observation_epoch().is_err());
    }

    #[test]
    fn serialization_digest_rows_and_shared_source_diagnostics_are_stable() {
        let mut state = FederationChainObservationState::new();
        for observer in 1..=2 {
            let mut evidence = observation(
                observer,
                Some(block(9, 100, 2)),
                FederationChainSourceScope::Shared,
            );
            evidence.source.source_id = "shared-source".to_string();
            apply(&mut state, &evidence, observer as u8 + 1);
        }
        let decoded =
            FederationChainObservationState::from_rows(&state.to_rows().expect("state bytes"))
                .expect("state decode");
        let encoded = state
            .to_rows()
            .expect("current state")
            .into_values()
            .map(|row| String::from_utf8(row).expect("row JSON"))
            .collect::<String>();
        assert!(encoded.contains("observation_epoch"));
        assert_eq!(decoded, state);
        assert_eq!(
            decoded.utxo(outpoint(3)).expect("utxo").source_summary(),
            FederationChainSourceSummary {
                independent_sources: 0,
                shared_sources: 1,
            }
        );
        let rows = state.materialized_rows().expect("rows");
        assert!(rows.iter().all(|row| {
            let record: serde_json::Value =
                serde_json::from_str(row.fields.get("record").expect("record field"))
                    .expect("record JSON");
            record["observation_epoch"] == serde_json::json!(0)
        }));
        let mut changed = state.clone();
        let evidence = changed
            .utxos
            .get_mut(&outpoint(3).to_string())
            .expect("utxo")
            .observations
            .get_mut(&member(1))
            .expect("evidence");
        let FederationChainObservation::Deposit(observation) = &mut evidence.observation else {
            panic!("deposit evidence");
        };
        observation.source.source_id = "other-shared-source".to_string();
        assert_ne!(
            rows,
            changed.materialized_rows().expect("changed rows"),
            "state digest inputs cover policy and evidence"
        );
    }

    fn reorg_observation(
        observer: u16,
        observation_epoch: u64,
    ) -> FederationDepositReorgObservation {
        FederationDepositReorgObservation {
            outpoint: outpoint(3),
            disconnected_block_hash: BlockHash::from_byte_array([9; 32]),
            disconnected_block_height: 100,
            observation_epoch,
            observer: member(observer),
            source: FederationChainSourceDescriptor::new(
                FederationChainSourceScope::Shared,
                "shared-source",
            )
            .expect("source"),
        }
    }

    #[test]
    fn single_observer_reorg_does_not_reorg_or_block_credit_without_quorum() {
        // required_observers = 4 of 5 with one confirmation (the nocean profile).
        let mut state = FederationChainObservationState::new();
        for observer in 1..=5 {
            let evidence = observation(
                observer,
                Some(block(9, 100, 1)),
                FederationChainSourceScope::Shared,
            );
            apply_with_policy(&mut state, &evidence, 4, 1, observer as u8);
        }
        assert_eq!(
            state.utxo(outpoint(3)).expect("spendable UTXO").state,
            FederationWalletUtxoState::Spendable
        );
        state
            .mark_liability_issued(outpoint(3))
            .expect("liability issued");

        // One observer (a Byzantine member or one lagging/inconsistent chain
        // backend) reports the recorded confirmation block as disconnected.
        state
            .apply_reorg(
                &reorg_observation(5, 0),
                FederationOperationId::from_bytes([6; 32]),
                6,
            )
            .expect("reorg evidence accepted");

        let utxo = state.utxo(outpoint(3)).expect("UTXO after one reorg");
        assert_eq!(
            utxo.state,
            FederationWalletUtxoState::Spendable,
            "one observer must not reorg a quorum-established UTXO"
        );
        assert!(
            !utxo.liability_alarm,
            "one observer must not raise the liability alarm"
        );
        assert!(
            state
                .quote_payment_at_or_before("quote-1", u64::MAX)
                .expect("credit query")
                .is_some(),
            "one reorg report must not block quote credit"
        );

        // A full observer quorum reporting the same reorg still fails closed.
        for (operation, observer) in [(7, 1), (8, 2), (9, 3)] {
            state
                .apply_reorg(
                    &reorg_observation(observer, 0),
                    FederationOperationId::from_bytes([operation; 32]),
                    u64::from(operation),
                )
                .expect("reorg evidence accepted");
        }
        let utxo = state.utxo(outpoint(3)).expect("UTXO after reorg quorum");
        assert_eq!(utxo.state, FederationWalletUtxoState::Reorged);
        assert!(utxo.liability_alarm);
    }

    #[test]
    fn single_conflicting_observer_cannot_permanently_quarantine_established_utxo() {
        let mut state = FederationChainObservationState::new();
        for observer in 1..=4 {
            let evidence = observation(
                observer,
                Some(block(9, 100, 2)),
                FederationChainSourceScope::Independent,
            );
            apply_with_policy(&mut state, &evidence, 3, 2, observer as u8);
        }
        assert_eq!(
            state.utxo(outpoint(3)).expect("spendable UTXO").state,
            FederationWalletUtxoState::Spendable
        );

        // One Byzantine observer reports a conflicting value for the same
        // public outpoint. The conflicting vote is retained and recorded,
        // and because the honest quorum's stored votes already back the
        // established fields, the UTXO repairs within the same apply instead
        // of staying quarantined.
        let mut conflict = observation(
            5,
            Some(block(9, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        conflict.txout.value = Amount::from_sat(49_999);
        let outcome = state
            .apply_deposit(
                &conflict,
                &allocation().0,
                ScriptBuf::from_bytes(vec![0x51]).as_script(),
                3,
                2,
                FederationOperationId::from_bytes([5; 32]),
                5,
            )
            .expect("conflict materializes");
        assert_eq!(
            outcome,
            FederationChainObservationOutcome::Updated(FederationWalletUtxoState::Spendable)
        );
        {
            let utxo = state.utxo(outpoint(3)).expect("repaired UTXO");
            assert_eq!(
                utxo.state,
                FederationWalletUtxoState::Spendable,
                "the quorum-backed honest fields must repair the conflict immediately"
            );
            assert!(
                utxo.conflicting_observers.contains(&member(5)),
                "the conflicting observer stays recorded"
            );
            assert_eq!(utxo.txout.value, Amount::from_sat(50_000));
        }

        // Honest observers keep reporting the true fields with deepening
        // confirmations; the honest quorum must repair the UTXO.
        for (operation, observer) in [(6, 1), (7, 2), (8, 3)] {
            let evidence = observation(
                observer,
                Some(block(9, 100, 3)),
                FederationChainSourceScope::Independent,
            );
            apply_with_policy(&mut state, &evidence, 3, 2, operation);
        }
        let utxo = state.utxo(outpoint(3)).expect("repaired UTXO");
        assert_eq!(
            utxo.state,
            FederationWalletUtxoState::Spendable,
            "an honest quorum must repair a one-observer quarantine"
        );
        assert!(utxo.conflicting_observers.contains(&member(5)));
        assert!(
            state
                .quote_payment_at_or_before("quote-1", u64::MAX)
                .expect("credit query")
                .is_some(),
            "a repaired UTXO must fund quote credit again"
        );
    }

    #[test]
    fn first_lying_observer_cannot_brick_deposit_fields() {
        let mut state = FederationChainObservationState::new();

        // A Byzantine observer is the first to report a real public outpoint
        // but claims an incorrect value while keeping the correct allocated
        // script, so its report fixes the UTXO's immutable fields.
        let mut liar = observation(
            1,
            Some(block(9, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        liar.txout.value = Amount::from_sat(49_999);
        apply_with_policy(&mut state, &liar, 2, 2, 2);

        // The honest quorum then reports the true fields for the same
        // outpoint.
        for (operation, observer) in [(3, 2), (4, 3)] {
            let honest = observation(
                observer,
                Some(block(9, 100, 3)),
                FederationChainSourceScope::Independent,
            );
            apply_with_policy(&mut state, &honest, 2, 2, operation);
        }

        // The quorum-backed fields must be adopted over the minority-fixed
        // ones: the UTXO becomes spendable with the true value, and the liar
        // is the recorded conflict.
        let utxo = state.utxo(outpoint(3)).expect("utxo");
        assert_eq!(
            utxo.state,
            FederationWalletUtxoState::Spendable,
            "an honest quorum must repair a liar-first quarantine"
        );
        assert_eq!(utxo.txout.value, Amount::from_sat(50_000));
        assert!(
            utxo.conflicting_observers.contains(&member(1)),
            "the first liar must be the recorded conflict"
        );
        assert!(!utxo.conflicting_observers.contains(&member(2)));
        assert!(!utxo.conflicting_observers.contains(&member(3)));
        assert!(
            state
                .quote_payment_at_or_before("quote-1", u64::MAX)
                .expect("credit query")
                .is_some(),
            "an adopted UTXO must fund quote credit"
        );
    }

    #[test]
    fn first_lying_observer_cannot_brick_deposit_block() {
        let mut state = FederationChainObservationState::new();

        // Liar-first variant on the block anchor: the value is correct but
        // the claimed block is wrong.
        let mut liar = observation(
            1,
            Some(block(8, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        liar.confirmation = Some(block(8, 100, 2));
        apply_with_policy(&mut state, &liar, 2, 2, 2);

        for (operation, observer) in [(3, 2), (4, 3)] {
            let honest = observation(
                observer,
                Some(block(9, 100, 3)),
                FederationChainSourceScope::Independent,
            );
            apply_with_policy(&mut state, &honest, 2, 2, operation);
        }

        let utxo = state.utxo(outpoint(3)).expect("utxo");
        assert_eq!(utxo.state, FederationWalletUtxoState::Spendable);
        assert_eq!(
            utxo.block,
            Some((BlockHash::from_byte_array([9; 32]), 100,)),
            "the quorum-backed block must replace the liar's anchor"
        );
        assert!(utxo.conflicting_observers.contains(&member(1)));
    }

    #[test]
    fn lying_observer_changing_story_cannot_double_vote() {
        let mut state = FederationChainObservationState::new();

        // The liar reports one false value, then equivocates with a second
        // false value for the same outpoint.
        let mut first_story = observation(
            1,
            Some(block(9, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        first_story.txout.value = Amount::from_sat(49_999);
        apply_with_policy(&mut state, &first_story, 2, 2, 2);
        let mut second_story = first_story.clone();
        second_story.txout.value = Amount::from_sat(48_000);
        let outcome = state
            .apply_deposit(
                &second_story,
                &allocation().0,
                ScriptBuf::from_bytes(vec![0x51]).as_script(),
                2,
                2,
                FederationOperationId::from_bytes([3; 32]),
                3,
            )
            .expect("equivocation materializes");
        assert_eq!(outcome, FederationChainObservationOutcome::Quarantined);
        assert_eq!(
            state.utxo(outpoint(3)).expect("utxo").txout.value,
            Amount::from_sat(49_999),
            "an equivocating observer cannot replace its own recorded vote"
        );

        // The honest quorum repairs the UTXO; the liar's first story is the
        // recorded conflict and cannot double-vote for either false set.
        for (operation, observer) in [(4, 2), (5, 3)] {
            let honest = observation(
                observer,
                Some(block(9, 100, 3)),
                FederationChainSourceScope::Independent,
            );
            apply_with_policy(&mut state, &honest, 2, 2, operation);
        }
        let utxo = state.utxo(outpoint(3)).expect("utxo");
        assert_eq!(utxo.state, FederationWalletUtxoState::Spendable);
        assert_eq!(utxo.txout.value, Amount::from_sat(50_000));
        assert!(utxo.conflicting_observers.contains(&member(1)));
    }

    #[test]
    fn quorum_split_across_two_false_sets_adopts_the_honest_set_or_stays_closed() {
        // Two liars split across two false sets; the honest quorum still
        // reaches the spendability threshold and is adopted.
        let mut state = FederationChainObservationState::new();
        let mut false_one = observation(
            1,
            Some(block(9, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        false_one.txout.value = Amount::from_sat(49_999);
        apply_with_policy(&mut state, &false_one, 3, 2, 2);
        let mut false_two = observation(
            2,
            Some(block(9, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        false_two.txout.value = Amount::from_sat(48_000);
        apply_with_policy(&mut state, &false_two, 3, 2, 3);
        for (operation, observer) in [(4, 3), (5, 4), (6, 5)] {
            let honest = observation(
                observer,
                Some(block(9, 100, 3)),
                FederationChainSourceScope::Independent,
            );
            apply_with_policy(&mut state, &honest, 3, 2, operation);
        }
        let utxo = state.utxo(outpoint(3)).expect("utxo");
        assert_eq!(utxo.state, FederationWalletUtxoState::Spendable);
        assert_eq!(utxo.txout.value, Amount::from_sat(50_000));
        assert!(utxo.conflicting_observers.contains(&member(1)));
        assert!(utxo.conflicting_observers.contains(&member(2)));

        // Without any set reaching the quorum the UTXO fails closed and
        // stays quarantined with the conflict recorded.
        let mut stuck = FederationChainObservationState::new();
        apply_with_policy(&mut stuck, &false_one, 3, 2, 2);
        apply_with_policy(&mut stuck, &false_two, 3, 2, 3);
        let honest = observation(
            3,
            Some(block(9, 100, 3)),
            FederationChainSourceScope::Independent,
        );
        apply_with_policy(&mut stuck, &honest, 3, 2, 4);
        let utxo = stuck.utxo(outpoint(3)).expect("stuck utxo");
        assert_eq!(
            utxo.state,
            FederationWalletUtxoState::Quarantined,
            "no quorum-backed field set must keep the UTXO quarantined"
        );
        assert!(stuck
            .quote_payment_at_or_before("quote-1", u64::MAX)
            .expect("credit query")
            .is_none());
    }

    #[test]
    fn liar_first_repair_survives_restart_replay() {
        let mut state = FederationChainObservationState::new();
        let mut liar = observation(
            1,
            Some(block(9, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        liar.txout.value = Amount::from_sat(49_999);
        apply_with_policy(&mut state, &liar, 2, 2, 2);

        // Restart from the durable bytes with only the liar's fields fixed.
        let bytes = state.to_rows().expect("serialize liar-first state");
        let mut replayed = FederationChainObservationState::from_rows(&bytes)
            .expect("liar-first state must validate after replay");
        let honest = observation(
            2,
            Some(block(9, 100, 3)),
            FederationChainSourceScope::Independent,
        );
        apply_with_policy(&mut replayed, &honest, 2, 2, 3);

        // Replay again mid-repair, then finish the honest quorum.
        let bytes = replayed.to_rows().expect("serialize mid-repair state");
        let mut replayed = FederationChainObservationState::from_rows(&bytes)
            .expect("mid-repair state must validate after replay");
        let honest = observation(
            3,
            Some(block(9, 100, 4)),
            FederationChainSourceScope::Independent,
        );
        apply_with_policy(&mut replayed, &honest, 2, 2, 4);
        let utxo = replayed.utxo(outpoint(3)).expect("utxo");
        assert_eq!(utxo.state, FederationWalletUtxoState::Spendable);
        assert_eq!(utxo.txout.value, Amount::from_sat(50_000));
        assert!(utxo.conflicting_observers.contains(&member(1)));
    }

    #[test]
    fn post_liability_conflict_stays_sticky_with_alarm_and_never_adopts() {
        let mut state = FederationChainObservationState::new();
        for (operation, observer) in [(2, 1), (3, 2)] {
            let evidence = observation(
                observer,
                Some(block(9, 100, 2)),
                FederationChainSourceScope::Independent,
            );
            apply_with_policy(&mut state, &evidence, 2, 2, operation);
        }
        let payment = state
            .quote_payment_at_or_before("quote-1", u64::MAX)
            .expect("payment query")
            .expect("spendable payment");
        state
            .mark_quote_liability_issued_at_or_before(
                "quote-1",
                u64::MAX,
                payment.amount_sat,
                payment.payment_id,
            )
            .expect("issue liability");

        // A single late liar below quorum cannot freeze or alarm a post-liability
        // UTXO, and never adopts minority fields; the conflict is recorded as
        // diagnostic only.
        let mut liar = observation(
            3,
            Some(block(9, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        liar.txout.value = Amount::from_sat(49_999);
        apply_with_policy(&mut state, &liar, 2, 2, 4);
        let utxo = state.utxo(outpoint(3)).expect("utxo");
        assert_eq!(utxo.state, FederationWalletUtxoState::Spendable);
        assert!(!utxo.liability_alarm);
        assert_eq!(
            utxo.txout.value,
            Amount::from_sat(50_000),
            "post-liability fields never adopt a minority set"
        );
        assert!(utxo.conflicting_observers.contains(&member(3)));

        // Once conflicting observers reach quorum post-liability, the UTXO
        // quarantines with the alarm raised, stays sticky, and still never
        // adopts the conflicting fields.
        let mut second_conflict = observation(
            4,
            Some(block(9, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        second_conflict.txout.value = Amount::from_sat(49_999);
        apply_with_policy(&mut state, &second_conflict, 2, 2, 5);
        let utxo = state.utxo(outpoint(3)).expect("utxo");
        assert_eq!(utxo.state, FederationWalletUtxoState::Quarantined);
        assert!(utxo.liability_alarm);
        assert_eq!(
            utxo.txout.value,
            Amount::from_sat(50_000),
            "post-liability fields never adopt even a conflicting quorum"
        );
        assert!(utxo.conflicting_observers.contains(&member(3)));
        assert!(utxo.conflicting_observers.contains(&member(4)));
    }

    #[test]
    fn reservation_lifecycle_accepts_only_exact_state_transitions() {
        let mut state = FederationChainObservationState::new();
        for (operation, observer) in [(2, 1), (3, 2)] {
            let evidence = observation(
                observer,
                Some(block(9, 100, 2)),
                FederationChainSourceScope::Independent,
            );
            apply(&mut state, &evidence, operation);
        }

        let reserved = outpoint(3);
        state.reserve_utxos(&[reserved]).expect("reserve spendable");
        assert_eq!(
            state.utxo(reserved).expect("reserved UTXO").state,
            FederationWalletUtxoState::Reserved
        );
        assert!(state.reserve_utxos(&[reserved]).is_err());
        assert!(state.spend_reserved_utxos(&[outpoint(99)], 7).is_err());

        state
            .spend_reserved_utxos(&[reserved], 7)
            .expect("spend exact reservation");
        assert_eq!(
            state.utxo(reserved).expect("spent UTXO").state,
            FederationWalletUtxoState::Spent
        );
        assert!(state.spend_reserved_utxos(&[reserved], 8).is_err());
        assert!(state.reserve_utxos(&[reserved]).is_err());

        let bytes = state.to_rows().expect("state bytes");
        assert_eq!(
            FederationChainObservationState::from_rows(&bytes).expect("state replay"),
            state
        );
    }

    /// A spent output is read through its tombstone whether its full record
    /// is still stored or was deleted below the retention floor, and no
    /// replayed or late observation brings it back.
    #[test]
    fn spent_output_tombstone_decides_alike_whether_or_not_the_record_was_deleted() {
        let mut state = FederationChainObservationState::new();
        for (operation, observer) in [(2, 1), (3, 2)] {
            apply(
                &mut state,
                &observation(
                    observer,
                    Some(block(9, 100, 2)),
                    FederationChainSourceScope::Independent,
                ),
                operation,
            );
        }
        let spent = outpoint(3);
        let payment_before = state
            .quote_payment_at_or_before("quote-1", u64::MAX)
            .expect("payment before spend")
            .expect("paid quote");
        state.reserve_utxos(&[spent]).expect("reserve");
        state.spend_reserved_utxos(&[spent], 7).expect("spend");
        let stored = state.to_rows().expect("stored rows");

        // A member that kept the record and one that deleted it below a
        // floor above the spend load the same projection.
        let kept = FederationChainObservationState::from_rows(
            &FederationChainObservationState::retire_terminal_rows(stored.clone())
                .expect("retired view"),
        )
        .expect("kept member");
        let deleted_rows =
            FederationChainObservationState::retire_rows_below(stored.clone(), 8, None)
                .expect("rows below the floor");
        assert!(!deleted_rows.contains_key(&outpoint_row_key(UTXO_ROW, &spent)));
        assert!(deleted_rows.contains_key(&outpoint_row_key(SPENT_ROW, &spent)));
        let deleted = FederationChainObservationState::from_rows(
            &FederationChainObservationState::retire_terminal_rows(deleted_rows.clone())
                .expect("retired view after deletion"),
        )
        .expect("deleting member");
        assert_eq!(kept, deleted);
        assert!(kept.utxo(spent).is_none());
        assert!(kept.is_spent(spent));
        // A floor at or below the spend keeps the full record.
        assert_eq!(
            FederationChainObservationState::retire_rows_below(stored, 7, None)
                .expect("rows at the spend"),
            state.to_rows().expect("unchanged rows")
        );

        // The quote's cumulative payment still counts the spent output.
        assert_eq!(
            kept.quote_payment_at_or_before("quote-1", u64::MAX)
                .expect("payment after spend"),
            Some(payment_before)
        );

        for mut holder in [kept.clone(), deleted] {
            // Replayed deposit evidence of the spent output changes nothing.
            let replay = observation(
                1,
                Some(block(9, 100, 6)),
                FederationChainSourceScope::Independent,
            );
            assert_eq!(
                apply(&mut holder, &replay, 20),
                FederationChainObservationOutcome::Existing(FederationWalletUtxoState::Spent)
            );
            let mut recovery = replay.clone();
            recovery.observation_epoch = 1;
            assert_eq!(
                apply(&mut holder, &recovery, 21),
                FederationChainObservationOutcome::Existing(FederationWalletUtxoState::Spent)
            );
            // So does a reorg of its block.
            let reorg = FederationDepositReorgObservation {
                outpoint: spent,
                disconnected_block_hash: BlockHash::from_byte_array([9; 32]),
                disconnected_block_height: 100,
                observation_epoch: 0,
                observer: member(2),
                source: FederationChainSourceDescriptor::new(
                    FederationChainSourceScope::Independent,
                    "source-2",
                )
                .expect("source"),
            };
            assert_eq!(
                holder
                    .apply_reorg(&reorg, FederationOperationId::from_bytes([22; 32]), 22)
                    .expect("reorg of a spent output"),
                FederationChainObservationOutcome::Existing(FederationWalletUtxoState::Spent)
            );
            // It can be neither reserved nor spent again.
            assert!(holder.reserve_utxos(&[spent]).is_err());
            assert!(holder.spend_reserved_utxos(&[spent], 23).is_err());
            assert_eq!(holder, kept);
        }
    }

    #[test]
    fn single_byzantine_member_cannot_unreserve_or_quarantine_reserved_utxo() {
        for liability in [false, true] {
            let mut state = FederationChainObservationState::new();
            for (operation, observer) in [(2, 1), (3, 2)] {
                let evidence = observation(
                    observer,
                    Some(block(9, 100, 2)),
                    FederationChainSourceScope::Independent,
                );
                apply_with_policy(&mut state, &evidence, 2, 2, operation);
            }
            if liability {
                state
                    .mark_liability_issued(outpoint(3))
                    .expect("issue liability");
            }
            state
                .reserve_utxos(&[outpoint(3)])
                .expect("reserve spendable utxo");
            assert_eq!(
                state.utxo(outpoint(3)).expect("utxo").state,
                FederationWalletUtxoState::Reserved
            );

            // Single Byzantine member sends conflicting deposit value.
            let mut bad_value = observation(
                3,
                Some(block(9, 100, 2)),
                FederationChainSourceScope::Independent,
            );
            bad_value.txout.value = Amount::from_sat(49_999);
            let outcome = apply_with_policy(&mut state, &bad_value, 2, 2, 4);
            let utxo = state.utxo(outpoint(3)).expect("utxo after bad value");
            assert_eq!(
                utxo.state,
                FederationWalletUtxoState::Reserved,
                "single Byzantine deposit conflict must not change Reserved state (liability={liability}, outcome={outcome:?})"
            );
            assert!(
                !utxo.liability_alarm,
                "single Byzantine deposit conflict must not raise liability alarm on Reserved UTXO"
            );
            assert!(utxo.conflicting_observers.contains(&member(3)));

            // Single Byzantine member sends mismatched-block reorg.
            let bad_reorg = FederationDepositReorgObservation {
                outpoint: outpoint(3),
                disconnected_block_hash: BlockHash::from_byte_array([77; 32]),
                disconnected_block_height: 999,
                observation_epoch: 0,
                observer: member(3),
                source: FederationChainSourceDescriptor::new(
                    FederationChainSourceScope::Independent,
                    "source-3",
                )
                .expect("source"),
            };
            state
                .apply_reorg(&bad_reorg, FederationOperationId::from_bytes([5; 32]), 5)
                .expect("mismatched reorg recorded");
            let utxo = state.utxo(outpoint(3)).expect("utxo after bad reorg");
            assert_eq!(
                utxo.state,
                FederationWalletUtxoState::Reserved,
                "single Byzantine mismatched reorg must not change Reserved state (liability={liability})"
            );
            assert!(!utxo.liability_alarm);

            // Existing reservation remains spendable only via spend_reserved_utxos.
            assert!(state.reserve_utxos(&[outpoint(3)]).is_err());
            state
                .spend_reserved_utxos(&[outpoint(3)], 6)
                .expect("reserved utxo must remain spendable by its reservation owner");
        }
    }

    #[test]
    fn single_byzantine_member_cannot_freeze_post_liability_spendable_utxo() {
        // 1) Conflicting deposit value from single Byzantine observer (member 3, quorum=2).
        let mut state = FederationChainObservationState::new();
        for (operation, observer) in [(2, 1), (3, 2)] {
            let evidence = observation(
                observer,
                Some(block(9, 100, 2)),
                FederationChainSourceScope::Independent,
            );
            apply_with_policy(&mut state, &evidence, 2, 2, operation);
        }
        state
            .mark_liability_issued(outpoint(3))
            .expect("issue liability");

        let mut liar = observation(
            3,
            Some(block(9, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        liar.txout.value = Amount::from_sat(49_999);
        let outcome = apply_with_policy(&mut state, &liar, 2, 2, 4);
        let utxo = state.utxo(outpoint(3)).expect("utxo");
        assert_eq!(
            outcome,
            FederationChainObservationOutcome::Updated(FederationWalletUtxoState::Spendable)
        );
        assert_eq!(
            utxo.state,
            FederationWalletUtxoState::Spendable,
            "single Byzantine conflicting deposit must not freeze post-liability UTXO"
        );
        assert!(
            !utxo.liability_alarm,
            "single Byzantine conflicting deposit must not latch liability alarm"
        );
        assert!(utxo.conflicting_observers.contains(&member(3)));
        assert!(state
            .quote_payment_at_or_before("quote-1", u64::MAX)
            .expect("quote payment")
            .is_some());

        // 2) Mismatched-block reorg from single Byzantine observer (member 3).
        let bad_reorg = FederationDepositReorgObservation {
            outpoint: outpoint(3),
            disconnected_block_hash: BlockHash::from_byte_array([88; 32]),
            disconnected_block_height: 101,
            observation_epoch: 0,
            observer: member(3),
            source: FederationChainSourceDescriptor::new(
                FederationChainSourceScope::Independent,
                "source-3",
            )
            .expect("source"),
        };
        state
            .apply_reorg(&bad_reorg, FederationOperationId::from_bytes([5; 32]), 5)
            .expect("mismatched reorg recorded");
        let utxo = state.utxo(outpoint(3)).expect("utxo after bad reorg");
        assert_eq!(
            utxo.state,
            FederationWalletUtxoState::Spendable,
            "single Byzantine mismatched reorg must not freeze post-liability UTXO"
        );
        assert!(!utxo.liability_alarm);

        // 3) Equivocating deposit from an existing observer (member 2) reaches conflict quorum (2 >= 2)
        // and DOES quarantine and latch liability alarm, without ever adopting new fields.
        let mut second_conflict = observation(
            2,
            Some(block(9, 100, 2)),
            FederationChainSourceScope::Independent,
        );
        second_conflict.txout.value = Amount::from_sat(49_999);
        let outcome = apply_with_policy(&mut state, &second_conflict, 2, 2, 6);
        assert_eq!(outcome, FederationChainObservationOutcome::Quarantined);
        let utxo = state.utxo(outpoint(3)).expect("quarantined utxo");
        assert_eq!(utxo.state, FederationWalletUtxoState::Quarantined);
        assert!(utxo.liability_alarm);
        assert_eq!(utxo.txout.value, Amount::from_sat(50_000));
    }

    #[test]
    fn spent_second_deposit_tombstone_does_not_inflate_earlier_quote_payment_boundary() {
        let mut state = FederationChainObservationState::default();

        // Deposit 1 (outpoint 3, 50_000 sat) reaches 2-observer quorum at op index 12.
        for (observer, op_index) in [(1_u16, 11_u8), (2, 12)] {
            let obs = observation(
                observer,
                Some(block(9, 100, 2)),
                FederationChainSourceScope::Independent,
            );
            apply_with_policy(&mut state, &obs, 2, 2, op_index);
        }
        let payment_at_13 = state
            .quote_payment_at_or_before("quote-1", 13)
            .expect("payment at 13")
            .expect("deposit 1 spendable at 13");
        assert_eq!(payment_at_13.amount_sat, 50_000);
        assert_eq!(payment_at_13.outpoints, vec![outpoint(3)]);

        // Deposit 2 (outpoint 4, 30_000 sat) on the same quote reaches quorum at op index 22.
        for (observer, op_index) in [(1_u16, 21_u8), (2, 22)] {
            let mut obs = observation(
                observer,
                Some(block(10, 101, 2)),
                FederationChainSourceScope::Independent,
            );
            obs.outpoint = outpoint(4);
            obs.txout.value = Amount::from_sat(30_000);
            apply_with_policy(&mut state, &obs, 2, 2, op_index);
        }
        let payment_at_23 = state
            .quote_payment_at_or_before("quote-1", 23)
            .expect("payment at 23")
            .expect("deposits 1+2 spendable at 23");
        assert_eq!(payment_at_23.amount_sat, 80_000);
        assert_eq!(payment_at_23.outpoints.len(), 2);

        // Spend Deposit 2 at op index 30.
        state.reserve_utxos(&[outpoint(4)]).expect("reserve u2");
        state
            .spend_reserved_utxos(&[outpoint(4)], 30)
            .expect("spend u2");

        // Reload via rows (as state transfer does) AND after retention converts spent u2 to a tombstone.
        let reloaded =
            FederationChainObservationState::from_rows(&state.to_rows().expect("to rows"))
                .expect("from rows");
        let mut pruned_rows = state.to_rows().expect("rows for pruning");
        let spent_tombstone =
            FederationSpentWalletUtxo::of(state.utxo(outpoint(4)).expect("spent u2 before prune"));
        pruned_rows.remove(&outpoint_row_key(UTXO_ROW, &outpoint(4)));
        pruned_rows.insert(
            outpoint_row_key(SPENT_ROW, &outpoint(4)),
            canonical_json_bytes(&spent_tombstone).expect("tombstone json"),
        );
        let pruned =
            FederationChainObservationState::from_rows(&pruned_rows).expect("from pruned rows");

        // Also test decode_loaded_outpoint (which eagerly maps Spent rows to tombstones).
        let u2_key = outpoint_row_key(UTXO_ROW, &outpoint(4));
        let u2_bytes = state
            .to_rows()
            .expect("rows")
            .remove(&u2_key)
            .expect("u2 row");
        let decoded_spent = match decode_loaded_outpoint(
            &u2_key,
            Some(u2_bytes),
            &outpoint_row_key(SPENT_ROW, &outpoint(4)),
            None,
        )
        .expect("decode spent")
        {
            LoadedOutpoint::Spent(spent) => spent,
            _ => panic!("expected Spent tombstone"),
        };
        let mut eager_tombstone_state = FederationChainObservationState::default();
        eager_tombstone_state.utxos.insert(
            outpoint(3).to_string(),
            state.utxo(outpoint(3)).expect("u1").clone(),
        );
        eager_tombstone_state
            .spent
            .insert(outpoint(4).to_string(), decoded_spent);

        for (label, mut candidate) in [
            ("reloaded", reloaded),
            ("pruned", pruned),
            ("eager-tombstone", eager_tombstone_state),
        ] {
            let replayed_at_13 = candidate
                .quote_payment_at_or_before("quote-1", 13)
                .expect("replayed payment at 13")
                .expect("deposit 1 at 13");
            assert_eq!(
                replayed_at_13, payment_at_13,
                "{label}: spent later deposit must not inflate earlier payment boundary at index 13"
            );
            candidate
                .mark_quote_liability_issued_at_or_before(
                    "quote-1",
                    13,
                    payment_at_13.amount_sat,
                    payment_at_13.payment_id,
                )
                .unwrap_or_else(|err| panic!("{label}: mark liability at 13 failed: {err}"));

            let replayed_at_23 = candidate
                .quote_payment_at_or_before("quote-1", 23)
                .expect("replayed payment at 23")
                .expect("deposits 1+2 at 23");
            assert_eq!(
                replayed_at_23, payment_at_23,
                "{label}: spent deposit must still count at or after its confirmation index 22"
            );
        }
    }

    #[test]
    fn pre_liability_quorum_adoption_below_min_confirmations_clears_quarantine_cleanly() {
        let mut state = FederationChainObservationState::new();
        let (alloc, _) = allocation();
        let script = ScriptBuf::from_bytes(vec![0x51]);
        let block_a = block(1, 100, 1);
        let block_b_1 = block(2, 100, 1);
        let block_b_2 = block(2, 100, 2);

        // M1 observes BlockA at depth 1, M2 observes BlockB at depth 1 -> Quarantined.
        let m1_a = observation(1, Some(block_a), FederationChainSourceScope::Independent);
        state
            .apply_deposit(
                &m1_a,
                &alloc,
                script.as_script(),
                2,
                6,
                FederationOperationId::from_bytes([1; 32]),
                1,
            )
            .expect("m1 initial");
        let m2_b = observation(2, Some(block_b_1), FederationChainSourceScope::Independent);
        let outcome = state
            .apply_deposit(
                &m2_b,
                &alloc,
                script.as_script(),
                2,
                6,
                FederationOperationId::from_bytes([2; 32]),
                2,
            )
            .expect("m2 conflict quarantines");
        assert_eq!(outcome, FederationChainObservationOutcome::Quarantined);

        // M1 updates to BlockB at depth 2 (< minimum_confirmations 6).
        // Quorum-backed field set adopts BlockB and clears conflicting_observers;
        // state must exit Quarantined cleanly rather than failing validation.
        let m1_b = observation(1, Some(block_b_2), FederationChainSourceScope::Independent);
        let outcome = state
            .apply_deposit(
                &m1_b,
                &alloc,
                script.as_script(),
                2,
                6,
                FederationOperationId::from_bytes([3; 32]),
                3,
            )
            .expect("quorum adoption below min_confirmations must not fail validation");
        assert_eq!(
            outcome,
            FederationChainObservationOutcome::Updated(FederationWalletUtxoState::Confirmed)
        );
        let utxo = state.utxo(m1_a.outpoint).expect("utxo");
        assert_eq!(utxo.state, FederationWalletUtxoState::Confirmed);
        assert_eq!(
            utxo.block,
            Some((block_b_2.block_hash, block_b_2.block_height))
        );
        assert!(utxo.conflicting_observers.is_empty());
    }

    #[test]
    fn confirmation_index_helpers_ignore_mismatched_txout_and_allocation_votes() {
        let mut state = FederationChainObservationState::new();
        let (alloc, _) = allocation();
        let script = ScriptBuf::from_bytes(vec![0x51]);
        let confirmed = block(1, 100, 6);

        // Byzantine M1 reports fake value 99_999 sat at op index 10.
        let mut m1_fake = observation(1, Some(confirmed), FederationChainSourceScope::Independent);
        m1_fake.txout.value = Amount::from_sat(99_999);
        state
            .apply_deposit(
                &m1_fake,
                &alloc,
                script.as_script(),
                2,
                6,
                FederationOperationId::from_bytes([10; 32]),
                10,
            )
            .expect("m1 fake");

        // Honest M2 and M3 report real value 50_000 sat at op indices 15 and 16.
        let m2_real = observation(2, Some(confirmed), FederationChainSourceScope::Independent);
        state
            .apply_deposit(
                &m2_real,
                &alloc,
                script.as_script(),
                2,
                6,
                FederationOperationId::from_bytes([15; 32]),
                15,
            )
            .expect("m2 real");
        let m3_real = observation(3, Some(confirmed), FederationChainSourceScope::Independent);
        state
            .apply_deposit(
                &m3_real,
                &alloc,
                script.as_script(),
                2,
                6,
                FederationOperationId::from_bytes([16; 32]),
                16,
            )
            .expect("m3 real");

        let utxo = state.utxo(m2_real.outpoint).expect("utxo");
        assert_eq!(utxo.state, FederationWalletUtxoState::Spendable);
        assert_eq!(utxo.txout.value, Amount::from_sat(50_000));
        assert_eq!(
            utxo_confirmed_operation_index(utxo),
            Some(16),
            "Byzantine mismatched-txout vote at op 10 must not count toward confirmation index"
        );
        assert!(
            !utxo_is_spendable_at_or_before(utxo, 15),
            "UTXO must not be spendable at op 15 when only 1 honest vote existed"
        );
        assert!(
            utxo_is_spendable_at_or_before(utxo, 16),
            "UTXO must be spendable at op 16 once 2 honest votes exist"
        );
    }
}
