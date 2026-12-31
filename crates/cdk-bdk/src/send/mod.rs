//! On-chain send saga for batched Bitcoin transactions
//!
//! This module implements the send-side saga for on-chain payments. The design
//! persists payment intents before transaction construction and supports
//! immediate and delayed batching through a single flow.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use bdk_wallet::bitcoin::{OutPoint, Transaction, Txid};
use bdk_wallet::{KeychainKind, LocalOutput, Wallet};

pub(crate) mod batch_transaction;
pub(crate) mod payment_intent;
pub(crate) mod service;

/// Maximum number of unconfirmed wallet-authored ancestor transactions
/// permitted across all inputs selected for an outgoing transaction.
pub(crate) const MAX_UNCONFIRMED_ANCESTORS: usize = 20;

fn is_mature_tx(tx: &Transaction, confirmation_height: Option<u32>, tip_height: u32) -> bool {
    if !tx.is_coinbase() {
        return true;
    }
    confirmation_height.is_some_and(|conf_height| {
        tip_height.saturating_sub(conf_height).saturating_add(1)
            >= bdk_wallet::bitcoin::constants::COINBASE_MATURITY
    })
}

struct CanonicalTxEntry {
    confirmation_height: Option<u32>,
    tx: Arc<Transaction>,
}

impl CanonicalTxEntry {
    fn is_confirmed(&self) -> bool {
        self.confirmation_height.is_some()
    }

    fn is_mature(&self, tip_height: u32) -> bool {
        is_mature_tx(&self.tx, self.confirmation_height, tip_height)
    }
}

/// Reusable snapshot of canonical wallet transactions for evaluating whether
/// UTXOs and multi-input selections satisfy the outgoing spendability policy
/// without repeating full BDK graph traversals per lookup.
///
/// Confirmed maturity and unconfirmed v3 checks are resolved in O(1) via
/// `wallet.tx_graph().get_tx(...)`. The full `canonical_txs` map is built
/// lazily only when unconfirmed internal ancestor verification is needed.
pub(crate) struct TrustedUtxoIndex {
    tip_height: u32,
    canonical_txs: Option<HashMap<Txid, CanonicalTxEntry>>,
    /// Cached unconfirmed ancestor sets for verified unconfirmed wallet-authored
    /// transactions (`Some(ancestors)`), or `None` when ineligible.
    unconfirmed_ancestors: HashMap<Txid, Option<HashSet<Txid>>>,
}

impl TrustedUtxoIndex {
    /// Create a lazy spendability index for the wallet's current tip.
    pub(crate) fn from_wallet(wallet: &Wallet) -> Self {
        Self {
            tip_height: wallet.latest_checkpoint().height(),
            canonical_txs: None,
            unconfirmed_ancestors: HashMap::new(),
        }
    }

    fn ensure_canonical_txs(&mut self, wallet: &Wallet) {
        if self.canonical_txs.is_none() {
            let map = wallet
                .transactions()
                .map(|wallet_tx| {
                    (
                        wallet_tx.tx_node.txid,
                        CanonicalTxEntry {
                            confirmation_height: wallet_tx
                                .chain_position
                                .confirmation_height_upper_bound(),
                            tx: Arc::clone(&wallet_tx.tx_node.tx),
                        },
                    )
                })
                .collect();
            self.canonical_txs = Some(map);
        }
    }

    /// Returns `true` when `utxo` is eligible for outgoing fee estimation and
    /// transaction construction.
    ///
    /// Confirmed non-coinbase outputs and mature coinbase outputs are eligible.
    /// Unconfirmed outputs are eligible only when they belong to the internal
    /// keychain and their enclosing transaction (and every unconfirmed ancestor
    /// up to [`MAX_UNCONFIRMED_ANCESTORS`]) spends exclusively wallet-owned
    /// inputs rooted in confirmed outputs.
    pub(crate) fn is_trusted_spendable(&mut self, wallet: &Wallet, utxo: &LocalOutput) -> bool {
        if utxo.chain_position.is_confirmed() {
            return wallet
                .tx_graph()
                .get_tx(utxo.outpoint.txid)
                .is_some_and(|tx| {
                    is_mature_tx(
                        &tx,
                        utxo.chain_position.confirmation_height_upper_bound(),
                        self.tip_height,
                    )
                });
        }

        self.pending_ancestors(wallet, utxo).is_some()
    }

    /// Verify a pending change output and return the ancestors it contributes.
    pub(crate) fn pending_ancestors(
        &mut self,
        wallet: &Wallet,
        utxo: &LocalOutput,
    ) -> Option<&HashSet<Txid>> {
        if !Self::is_pending_candidate(wallet, utxo) {
            return None;
        }
        self.unconfirmed_ancestors_for_tx(wallet, utxo.outpoint.txid)
    }

    /// Skip external deposits and v3 outputs incompatible with BDK's v2
    /// builder before spending the quote's limited ancestry checks.
    pub(crate) fn is_pending_candidate(wallet: &Wallet, utxo: &LocalOutput) -> bool {
        utxo.keychain == KeychainKind::Internal
            && wallet
                .tx_graph()
                .get_tx(utxo.outpoint.txid)
                .is_some_and(|tx| tx.version != bdk_wallet::bitcoin::transaction::Version(3))
    }

    /// Return the deduplicated set of unconfirmed ancestor txids for a
    /// wallet-authored unconfirmed transaction, or `None` if it is untrusted
    /// or exceeds [`MAX_UNCONFIRMED_ANCESTORS`].
    pub(crate) fn unconfirmed_ancestors_for_tx(
        &mut self,
        wallet: &Wallet,
        txid: Txid,
    ) -> Option<&HashSet<Txid>> {
        if !self.unconfirmed_ancestors.contains_key(&txid) {
            self.ensure_canonical_txs(wallet);
            let resolved = self.compute_unconfirmed_ancestors(wallet, txid);
            self.unconfirmed_ancestors.insert(txid, resolved);
        }

        self.unconfirmed_ancestors
            .get(&txid)
            .and_then(|entry| entry.as_ref())
    }

    fn compute_unconfirmed_ancestors(
        &self,
        wallet: &Wallet,
        root_txid: Txid,
    ) -> Option<HashSet<Txid>> {
        let canonical_txs = self.canonical_txs.as_ref()?;
        let mut queue = VecDeque::from([root_txid]);
        let mut ancestors = HashSet::new();

        while let Some(txid) = queue.pop_front() {
            if let Some(cached) = self.unconfirmed_ancestors.get(&txid) {
                let cached_ancestors = cached.as_ref()?;
                ancestors.extend(cached_ancestors.iter().copied());
                if ancestors.len() > MAX_UNCONFIRMED_ANCESTORS {
                    return None;
                }
                continue;
            }

            let entry = canonical_txs.get(&txid)?;
            if entry.is_confirmed() {
                if !entry.is_mature(self.tip_height) {
                    return None;
                }
                continue;
            }

            if !ancestors.insert(txid) {
                continue;
            }
            if ancestors.len() > MAX_UNCONFIRMED_ANCESTORS {
                return None;
            }

            if entry.tx.input.is_empty() {
                return None;
            }

            for input in &entry.tx.input {
                let prev_outpoint = input.previous_output;
                let prev_txout = wallet.tx_graph().get_txout(prev_outpoint)?;
                if !wallet.is_mine(prev_txout.script_pubkey.clone()) {
                    return None;
                }

                let parent_entry = canonical_txs.get(&prev_outpoint.txid)?;
                if parent_entry.is_confirmed() {
                    if !parent_entry.is_mature(self.tip_height) {
                        return None;
                    }
                    continue;
                }

                queue.push_back(prev_outpoint.txid);
            }
        }

        Some(ancestors)
    }
}

/// Keep quote and batch retries bounded and in the same order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Selection {
    Default,
    LargestFirst,
    ConfirmedOnly,
}

impl Selection {
    pub(crate) const ATTEMPTS: [Self; 3] = [Self::Default, Self::LargestFirst, Self::ConfirmedOnly];
}

/// Only eligible pending outputs have entries. Confirmed inputs add no ancestors.
pub(crate) fn within_ancestor_limit(
    pending: &HashMap<OutPoint, HashSet<Txid>>,
    inputs: impl IntoIterator<Item = OutPoint>,
) -> bool {
    let mut combined = HashSet::new();
    for input in inputs {
        if let Some(ancestors) = pending.get(&input) {
            combined.extend(ancestors.iter().copied());
            if combined.len() > MAX_UNCONFIRMED_ANCESTORS {
                return false;
            }
        }
    }
    true
}

/// Convenience helper for single-UTXO trust checks in tests.
#[cfg(test)]
pub(crate) fn is_trusted_spendable_utxo(wallet: &Wallet, utxo: &LocalOutput) -> bool {
    let mut index = TrustedUtxoIndex::from_wallet(wallet);
    index.is_trusted_spendable(wallet, utxo)
}
