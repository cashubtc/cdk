//! Hashcover BIP 360 P2MR key derivation and SHRINCS stateful/stateless signing.

use std::path::PathBuf;
use std::str::FromStr;

use bdk_wallet::bitcoin::bip32::{DerivationPath, Xpriv, Xpub};
use bdk_wallet::bitcoin::secp256k1::Secp256k1;
use bdk_wallet::bitcoin::{Network, Psbt};
use bdk_wallet::p2mr::{self, P2mrSigned};
use bdk_wallet::shrincs::{
    self, FileStateStore, KeyState, MemoryStateStore, PublicKey, SecretKey, Shape, ShrincsSigner,
    SignatureKind, StateStore, Structure, STATELESS_SIGNATURE_SIZE,
};
use bip39::Mnemonic;

use crate::error::Error;
use crate::types::{ShrincsConfig, ShrincsSigningMode, ShrincsTreeShape};

/// Remaining-signature thresholds at which operators receive escalating warnings.
const LOW_CAPACITY_WARNING_RATIO: f64 = 0.20;
const CRITICAL_CAPACITY_WARNING_COUNT: u64 = 10;

/// Read-only status snapshot of a P2MR wallet's SHRINCS signer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShrincsStatus {
    /// Hex-encoded 48-byte SHRINCS public key.
    pub public_key: String,
    /// Configured signing mode (`stateful` or `stateless`).
    pub signing_mode: ShrincsSigningMode,
    /// FXMSS tree shape committed in the public key.
    pub tree_shape: ShrincsTreeShape,
    /// FXMSS tree depth committed in the public key.
    pub tree_depth: u8,
    /// Total number of stateful signatures supported by this key's FXMSS tree.
    pub capacity: Option<u64>,
    /// Next stateful counter to be issued, if in stateful mode and not exhausted.
    pub next_counter: Option<u64>,
    /// Whether stateful signing has been permanently exhausted for this key.
    pub exhausted: bool,
    /// Remaining stateful signatures available before exhaustion.
    pub remaining_stateful_signatures: Option<u64>,
    /// Whether stateful exhaustion falls back to stateless signatures automatically.
    pub fallback_to_stateless_on_exhaustion: bool,
    /// State store directory, when configured for stateful mode.
    pub state_dir: Option<PathBuf>,
}

/// Deterministic Hashcover P2MR descriptors and SHRINCS keypair derived from a mnemonic.
pub(crate) struct P2mrWalletKeys {
    pub(crate) receive_descriptor: String,
    pub(crate) change_descriptor: String,
    pub(crate) shrincs_secret_key: SecretKey,
    pub(crate) shrincs_public_key: PublicKey,
    pub(crate) structure: Structure,
}

impl P2mrWalletKeys {
    /// Derive deterministic P2MR descriptors and SHRINCS keypair from a BIP-39 mnemonic.
    ///
    /// - ECC HD account: `m/360'/<coin>'/0'`
    /// - SHRINCS key seed: `HMAC-SHA512("bdk SHRINCS seed", privkey(m/360'/<coin>'/1'))[..48]`
    /// - Descriptors: `mr({pk_mr(<account>/0/*),pk_mr(shrincs(<pk>))})` and `/1/*`.
    pub(crate) fn derive(
        mnemonic: &Mnemonic,
        network: Network,
        structure: Structure,
    ) -> Result<Self, Error> {
        let seed = mnemonic.to_seed("");
        let secp = Secp256k1::new();
        let master = Xpriv::new_master(network, &seed)?;
        let master_fp = master.fingerprint(&secp);
        let coin_type = match network {
            Network::Bitcoin => 0,
            _ => 1,
        };

        let acct_path_str = format!("360'/{coin_type}'/0'");
        let acct_path = DerivationPath::from_str(&format!("m/{acct_path_str}"))?;
        let acct_xprv = master.derive_priv(&secp, &acct_path)?;
        let acct_xpub = Xpub::from_priv(&secp, &acct_xprv);
        let account = format!("[{master_fp}/{acct_path_str}]{acct_xpub}");

        let shrincs_path = DerivationPath::from_str(&format!("m/360'/{coin_type}'/1'"))?;
        let shrincs_seed = shrincs::seed_from_xprv(&secp, &master, &shrincs_path)?;
        let (shrincs_secret_key, shrincs_public_key) =
            shrincs::scheme::keygen(&shrincs_seed, structure)
                .map_err(|e| Error::Shrincs(e.to_string()))?;

        let (receive_descriptor, change_descriptor) =
            p2mr::wallet_descriptors(&account, &shrincs_public_key);

        Ok(Self {
            receive_descriptor,
            change_descriptor,
            shrincs_secret_key,
            shrincs_public_key,
            structure,
        })
    }
}

/// Active SHRINCS signing backend holding either a persistent stateful signer
/// or a pure stateless signer.
pub(crate) enum ShrincsSignerBackend {
    Stateful {
        signer: ShrincsSigner<FileStateStore>,
        state_dir: PathBuf,
        fallback_to_stateless_on_exhaustion: bool,
    },
    Stateless {
        signer: ShrincsSigner<MemoryStateStore>,
    },
}

impl ShrincsSignerBackend {
    /// Open or initialize the SHRINCS signer according to operator configuration.
    ///
    /// For `Stateful` mode:
    /// - A brand-new wallet (`wallet_is_new == true`) with no state file is
    ///   registered at counter `0`.
    /// - An existing wallet (`wallet_is_new == false`) whose state file is
    ///   missing is **rejected** (`Error::ShrincsStateMissing`) so a counter is
    ///   never silently reset to `0`.
    pub(crate) fn open(
        keys: &P2mrWalletKeys,
        config: &ShrincsConfig,
        default_state_dir: PathBuf,
        wallet_is_new: bool,
    ) -> Result<Self, Error> {
        let state_dir = config.state_dir.clone().unwrap_or(default_state_dir);
        let pk = keys.shrincs_public_key;

        match config.signing_mode {
            ShrincsSigningMode::Stateless => {
                let existing_state_file = state_dir.join(format!("{pk}.state"));
                if existing_state_file.exists() {
                    tracing::info!(
                        shrincs_pk = %pk,
                        state_file = %existing_state_file.display(),
                        "SHRINCS configured in stateless mode; existing stateful counter file is left untouched"
                    );
                }

                Ok(Self::Stateless {
                    signer: ShrincsSigner::stateless(keys.shrincs_secret_key.clone()),
                })
            }
            ShrincsSigningMode::Stateful => {
                let mut store = FileStateStore::open(&state_dir)
                    .map_err(|e| Error::ShrincsStateStore(e.to_string()))?;
                let existing_state = store
                    .state(&pk)
                    .map_err(|e| Error::ShrincsStateStore(e.to_string()))?;

                match (existing_state, wallet_is_new) {
                    (Some(KeyState::Next(next)), _) => {
                        tracing::info!(
                            shrincs_pk = %pk,
                            next_counter = next,
                            state_dir = %state_dir.display(),
                            "Loaded existing SHRINCS stateful counter store"
                        );
                        log_remaining_capacity(pk, keys.structure, Some(KeyState::Next(next)));
                    }
                    (Some(KeyState::Exhausted), _) => {
                        tracing::error!(
                            shrincs_pk = %pk,
                            fallback_to_stateless = config.fallback_to_stateless_on_exhaustion,
                            state_dir = %state_dir.display(),
                            "SHRINCS stateful counter store is permanently exhausted"
                        );
                    }
                    (None, true) => {
                        store
                            .register(&pk)
                            .map_err(|e| Error::ShrincsStateStore(e.to_string()))?;
                        tracing::info!(
                            shrincs_pk = %pk,
                            state_dir = %state_dir.display(),
                            capacity = keys.structure.capacity().unwrap_or(u64::MAX),
                            "Registered new SHRINCS key in stateful counter store"
                        );
                    }
                    (None, false) => {
                        return Err(Error::ShrincsStateMissing {
                            public_key: pk.to_string(),
                            state_dir,
                        });
                    }
                }

                Ok(Self::Stateful {
                    signer: ShrincsSigner::new(keys.shrincs_secret_key.clone(), store),
                    state_dir,
                    fallback_to_stateless_on_exhaustion: config.fallback_to_stateless_on_exhaustion,
                })
            }
        }
    }

    pub(crate) fn public_key(&self) -> PublicKey {
        match self {
            Self::Stateful { signer, .. } => signer.public_key(),
            Self::Stateless { signer } => signer.public_key(),
        }
    }

    pub(crate) fn structure(&self) -> Structure {
        match self {
            Self::Stateful { signer, .. } => signer.structure(),
            Self::Stateless { signer } => signer.structure(),
        }
    }

    /// Return a read-only status snapshot of this SHRINCS signer.
    pub(crate) fn status(&self) -> Result<ShrincsStatus, Error> {
        let structure = self.structure();
        let tree_shape = match structure.shape() {
            Shape::Balanced => ShrincsTreeShape::Balanced,
            Shape::Unbalanced => ShrincsTreeShape::Unbalanced,
        };
        let tree_depth = structure.depth();
        let capacity = structure.capacity();

        match self {
            Self::Stateless { signer } => Ok(ShrincsStatus {
                public_key: signer.public_key().to_string(),
                signing_mode: ShrincsSigningMode::Stateless,
                tree_shape,
                tree_depth,
                capacity,
                next_counter: None,
                exhausted: false,
                remaining_stateful_signatures: None,
                fallback_to_stateless_on_exhaustion: true,
                state_dir: None,
            }),
            Self::Stateful {
                signer,
                state_dir,
                fallback_to_stateless_on_exhaustion,
            } => {
                let pk = signer.public_key();
                let key_state = match signer.store() {
                    Some(store) => store
                        .state(&pk)
                        .map_err(|e| Error::ShrincsStateStore(e.to_string()))?,
                    None => None,
                };
                let (next_counter, exhausted, remaining) = match key_state {
                    Some(KeyState::Next(next)) => {
                        let rem = capacity.map(|cap| cap.saturating_sub(next));
                        (Some(next), rem == Some(0), rem)
                    }
                    Some(KeyState::Exhausted) | None => (None, true, Some(0)),
                };

                Ok(ShrincsStatus {
                    public_key: pk.to_string(),
                    signing_mode: ShrincsSigningMode::Stateful,
                    tree_shape,
                    tree_depth,
                    capacity,
                    next_counter,
                    exhausted,
                    remaining_stateful_signatures: remaining,
                    fallback_to_stateless_on_exhaustion: *fallback_to_stateless_on_exhaustion,
                    state_dir: Some(state_dir.clone()),
                })
            }
        }
    }

    /// Estimate the maximum SHRINCS signature size (in bytes) required to sign
    /// `input_count` inputs, without consuming state.
    pub(crate) fn signature_size_for_inputs(&self, input_count: usize) -> Result<usize, Error> {
        let count = input_count.max(1);
        match self {
            Self::Stateless { .. } => Ok(STATELESS_SIGNATURE_SIZE),
            Self::Stateful {
                signer,
                fallback_to_stateless_on_exhaustion,
                ..
            } => {
                let pk = signer.public_key();
                let structure = signer.structure();
                let state = match signer.store() {
                    Some(store) => store
                        .state(&pk)
                        .map_err(|e| Error::ShrincsStateStore(e.to_string()))?,
                    None => None,
                };

                if !fallback_to_stateless_on_exhaustion {
                    match state.and_then(|s| s.usable_counter(structure)) {
                        Some(_) => {}
                        None => {
                            return Err(Error::ShrincsStateExhausted {
                                public_key: pk.to_string(),
                            });
                        }
                    }
                }

                // Use the exact signature size (no sighash byte) since cdk-bdk
                // always signs with SIGHASH_DEFAULT.
                let sizes = signer
                    .next_signature_sizes(count)
                    .map_err(|e| Error::ShrincsStateStore(e.to_string()))?;
                Ok(sizes.into_iter().max().unwrap_or(STATELESS_SIGNATURE_SIZE))
            }
        }
    }

    /// Sign all P2MR SHRINCS inputs in `psbt`.
    ///
    /// In stateful mode with `fallback_to_stateless_on_exhaustion == false`,
    /// verifies up front that enough stateful counters remain for every input
    /// in `psbt` so a batch never silently falls back mid-signing.
    pub(crate) fn sign_psbt(&mut self, psbt: &mut Psbt) -> Result<Vec<P2mrSigned>, Error> {
        match self {
            Self::Stateless { signer } => {
                let signed =
                    p2mr::sign_shrincs(psbt, signer).map_err(|e| Error::Shrincs(e.to_string()))?;
                tracing::debug!(
                    shrincs_pk = %signer.public_key(),
                    inputs_signed = signed.len(),
                    mode = "stateless",
                    "Signed P2MR PSBT with stateless SHRINCS"
                );
                Ok(signed)
            }
            Self::Stateful {
                signer,
                fallback_to_stateless_on_exhaustion,
                ..
            } => {
                let pk = signer.public_key();
                let structure = signer.structure();
                let input_count = psbt.inputs.len();

                if !*fallback_to_stateless_on_exhaustion && input_count > 0 {
                    let state = match signer.store() {
                        Some(store) => store
                            .state(&pk)
                            .map_err(|e| Error::ShrincsStateStore(e.to_string()))?,
                        None => None,
                    };
                    let has_capacity = match state {
                        Some(KeyState::Next(next)) => next
                            .checked_add((input_count - 1) as u64)
                            .is_some_and(|last| structure.leaf_position(last).is_some()),
                        _ => false,
                    };
                    if !has_capacity {
                        return Err(Error::ShrincsStateExhausted {
                            public_key: pk.to_string(),
                        });
                    }
                }

                let signed =
                    p2mr::sign_shrincs(psbt, signer).map_err(|e| Error::Shrincs(e.to_string()))?;

                let stateless_count = signed
                    .iter()
                    .filter(|s| s.shrincs == Some(SignatureKind::Stateless))
                    .count();
                let stateful_count = signed.len().saturating_sub(stateless_count);

                if stateless_count > 0 {
                    tracing::warn!(
                        shrincs_pk = %pk,
                        stateful_count,
                        stateless_count,
                        "Signed P2MR PSBT with stateless SHRINCS fallback due to exhausted stateful state"
                    );
                } else {
                    tracing::debug!(
                        shrincs_pk = %pk,
                        stateful_count,
                        "Signed P2MR PSBT with stateful SHRINCS"
                    );
                }

                if let Some(store) = signer.store() {
                    if let Ok(state) = store.state(&pk) {
                        log_remaining_capacity(pk, structure, state);
                    }
                }

                Ok(signed)
            }
        }
    }

    /// Compare the highest stateful counter observed on chain against the local
    /// store. If `highest_on_chain >= local_next`, immediately mark the key
    /// permanently exhausted to prevent one-time key reuse after a rollback or
    /// concurrent signer incident.
    pub(crate) fn check_on_chain_counter(
        &mut self,
        highest_on_chain: Option<u64>,
    ) -> Result<(), Error> {
        let Some(on_chain_counter) = highest_on_chain else {
            return Ok(());
        };

        let Self::Stateful {
            signer, state_dir, ..
        } = self
        else {
            return Ok(());
        };

        let pk = signer.public_key();
        let current_state = match signer.store() {
            Some(store) => store
                .state(&pk)
                .map_err(|e| Error::ShrincsStateStore(e.to_string()))?,
            None => None,
        };

        if let Some(KeyState::Next(local_next_counter)) = current_state {
            if on_chain_counter >= local_next_counter {
                let mut store = FileStateStore::open(state_dir.as_path())
                    .map_err(|e| Error::ShrincsStateStore(e.to_string()))?;
                store
                    .mark_exhausted(&pk)
                    .map_err(|e| Error::ShrincsStateStore(e.to_string()))?;

                tracing::error!(
                    shrincs_pk = %pk,
                    on_chain_counter,
                    local_next_counter,
                    "SHRINCS counter rollback or dual-signer detected; key permanently marked exhausted"
                );

                return Err(Error::ShrincsStateRollbackDetected {
                    public_key: pk.to_string(),
                    on_chain_counter,
                    local_next_counter,
                });
            }
        }

        Ok(())
    }

    /// Permanently mark the stateful SHRINCS key exhausted so all future spends
    /// either fall back to stateless signing or fail closed.
    pub(crate) fn mark_exhausted(&mut self) -> Result<(), Error> {
        match self {
            Self::Stateless { .. } => Ok(()),
            Self::Stateful {
                signer, state_dir, ..
            } => {
                let pk = signer.public_key();
                let mut store = FileStateStore::open(state_dir.as_path())
                    .map_err(|e| Error::ShrincsStateStore(e.to_string()))?;
                store
                    .mark_exhausted(&pk)
                    .map_err(|e| Error::ShrincsStateStore(e.to_string()))?;
                tracing::warn!(
                    shrincs_pk = %pk,
                    "SHRINCS key permanently marked exhausted by operator action"
                );
                Ok(())
            }
        }
    }
}

fn log_remaining_capacity(pk: PublicKey, structure: Structure, state: Option<KeyState>) {
    let Some(capacity) = structure.capacity() else {
        return;
    };
    if capacity == 0 {
        return;
    }

    match state {
        Some(KeyState::Exhausted) | None => {
            tracing::error!(
                shrincs_pk = %pk,
                capacity,
                "SHRINCS stateful capacity exhausted (0 remaining)"
            );
        }
        Some(KeyState::Next(next)) => {
            let remaining = capacity.saturating_sub(next);
            if remaining == 0 {
                tracing::error!(
                    shrincs_pk = %pk,
                    capacity,
                    "SHRINCS stateful capacity exhausted (0 remaining)"
                );
            } else if remaining <= CRITICAL_CAPACITY_WARNING_COUNT {
                tracing::error!(
                    shrincs_pk = %pk,
                    remaining,
                    capacity,
                    "SHRINCS stateful capacity critically low; prepare key rotation or stateless mode"
                );
            } else if (remaining as f64) / (capacity as f64) <= LOW_CAPACITY_WARNING_RATIO {
                tracing::warn!(
                    shrincs_pk = %pk,
                    remaining,
                    capacity,
                    "SHRINCS stateful capacity below 20%"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::str::FromStr;
    use std::sync::Arc;

    use bdk_wallet::bitcoin::hashes::Hash as _;
    use bdk_wallet::bitcoin::{
        absolute, transaction, Address, Amount as BtcAmount, FeeRate, Network, OutPoint, Sequence,
        Transaction, TxIn, TxOut, Txid, Witness,
    };
    use bdk_wallet::KeychainKind;
    use bip39::Mnemonic;
    use cdk_common::common::FeeReserve;
    use cdk_common::payment::{MintPayment, OnchainOutgoingPaymentOptions, OutgoingPaymentOptions};
    use cdk_common::{Amount, CurrencyUnit, MeltQuoteState, QuoteId};

    use super::*;
    use crate::{
        validate_existing_wallet_with_descriptor, CdkBdk, ChainSource, EsploraConfig, PaymentTier,
        WalletDescriptorConfig,
    };

    const TEST_MNEMONIC: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    const OTHER_TEST_MNEMONIC: &str =
        "legal winner thank year wave sausage worth useful legal winner thank yellow";

    async fn build_p2mr_backend(
        storage_dir: &std::path::Path,
        network: Network,
        shrincs_config: ShrincsConfig,
    ) -> Result<CdkBdk, Error> {
        let mnemonic = Mnemonic::from_str(TEST_MNEMONIC).expect("valid test mnemonic");
        let kv = cdk_sqlite::mint::memory::empty()
            .await
            .expect("in-memory kv store");
        let chain_source = ChainSource::Esplora(EsploraConfig {
            url: "http://127.0.0.1:1".to_string(),
            parallel_requests: 1,
        });
        let fee_reserve = FeeReserve {
            min_fee_reserve: Amount::new(1, CurrencyUnit::Sat).into(),
            percent_fee_reserve: 0.0,
        };

        CdkBdk::new_with_descriptor(
            mnemonic,
            network,
            chain_source,
            storage_dir.to_string_lossy().into_owned(),
            fee_reserve,
            Arc::new(kv),
            None,
            1,
            0,
            546,
            60,
            Some(5),
            None,
            WalletDescriptorConfig::P2mr(shrincs_config),
        )
    }

    async fn fund_wallet(backend: &CdkBdk, amounts_sat: &[u64]) -> Vec<String> {
        let mut wallet_with_db = backend.wallet_with_db.lock().await;
        let mut addresses = Vec::with_capacity(amounts_sat.len());
        let mut outputs = Vec::with_capacity(amounts_sat.len());

        for &amount in amounts_sat {
            let info = wallet_with_db
                .wallet
                .reveal_next_address(KeychainKind::External);
            addresses.push(info.address.to_string());
            outputs.push(TxOut {
                value: BtcAmount::from_sat(amount),
                script_pubkey: info.address.script_pubkey(),
            });
        }

        let funding = Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::all_zeros(), 0),
                script_sig: Default::default(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: outputs,
        };
        wallet_with_db
            .wallet
            .apply_unconfirmed_txs([(funding, crate::util::unix_now())]);
        wallet_with_db.persist().expect("persist funding tx");
        addresses
    }

    #[tokio::test]
    async fn p2mr_wallet_generates_bech32m_v2_addresses_and_validates_existing_wallet() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let stateful_cfg = ShrincsConfig {
            signing_mode: ShrincsSigningMode::Stateful,
            tree_shape: ShrincsTreeShape::Balanced,
            tree_depth: 3,
            state_dir: None,
            fallback_to_stateless_on_exhaustion: true,
        };
        let backend = build_p2mr_backend(tempdir.path(), Network::Signet, stateful_cfg.clone())
            .await
            .expect("create P2MR signet wallet");

        let deposit_addr = backend
            .create_operator_deposit_address()
            .await
            .expect("create deposit address");
        assert!(
            deposit_addr.starts_with("tb1z"),
            "expected Signet P2MR tb1z address, got {deposit_addr}"
        );
        let parsed = Address::from_str(&deposit_addr)
            .expect("valid address")
            .require_network(Network::Signet)
            .expect("signet network");
        assert!(p2mr::is_p2mr(&parsed.script_pubkey()));

        drop(backend);

        let mnemonic = Mnemonic::from_str(TEST_MNEMONIC).expect("mnemonic");
        let other_mnemonic = Mnemonic::from_str(OTHER_TEST_MNEMONIC).expect("other mnemonic");

        // Matching config succeeds
        validate_existing_wallet_with_descriptor(
            mnemonic.clone(),
            Network::Signet,
            tempdir.path(),
            &WalletDescriptorConfig::P2mr(stateful_cfg.clone()),
        )
        .expect("matching P2MR wallet should validate");

        // Switching signing mode (stateful -> stateless) keeps the exact same descriptor
        let stateless_same_tree = ShrincsConfig {
            signing_mode: ShrincsSigningMode::Stateless,
            ..stateful_cfg.clone()
        };
        validate_existing_wallet_with_descriptor(
            mnemonic.clone(),
            Network::Signet,
            tempdir.path(),
            &WalletDescriptorConfig::P2mr(stateless_same_tree),
        )
        .expect("stateless mode shares the same descriptor and should validate");

        // Mismatched descriptor type (BIP84) fails
        assert!(matches!(
            validate_existing_wallet_with_descriptor(
                mnemonic.clone(),
                Network::Signet,
                tempdir.path(),
                &WalletDescriptorConfig::Bip84,
            ),
            Err(Error::Wallet(_))
        ));

        // Mismatched tree depth changes sf_root and fails
        let wrong_depth = ShrincsConfig {
            tree_depth: 4,
            ..stateful_cfg.clone()
        };
        assert!(matches!(
            validate_existing_wallet_with_descriptor(
                mnemonic.clone(),
                Network::Signet,
                tempdir.path(),
                &WalletDescriptorConfig::P2mr(wrong_depth),
            ),
            Err(Error::Wallet(_))
        ));

        // Mismatched tree shape changes sf_root and fails
        let wrong_shape = ShrincsConfig {
            tree_shape: ShrincsTreeShape::Unbalanced,
            ..stateful_cfg.clone()
        };
        assert!(matches!(
            validate_existing_wallet_with_descriptor(
                mnemonic.clone(),
                Network::Signet,
                tempdir.path(),
                &WalletDescriptorConfig::P2mr(wrong_shape),
            ),
            Err(Error::Wallet(_))
        ));

        // Mismatched mnemonic fails
        assert!(matches!(
            validate_existing_wallet_with_descriptor(
                other_mnemonic,
                Network::Signet,
                tempdir.path(),
                &WalletDescriptorConfig::P2mr(stateful_cfg),
            ),
            Err(Error::Wallet(_))
        ));
    }

    #[tokio::test]
    async fn stateful_shrincs_signs_verifies_advances_counter_and_survives_reload() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let cfg = ShrincsConfig {
            signing_mode: ShrincsSigningMode::Stateful,
            tree_shape: ShrincsTreeShape::Balanced,
            tree_depth: 3, // 8 stateful signatures, 579 bytes each
            state_dir: None,
            fallback_to_stateless_on_exhaustion: false,
        };
        let backend = build_p2mr_backend(tempdir.path(), Network::Signet, cfg.clone())
            .await
            .expect("create stateful P2MR wallet");

        let initial_status = backend
            .shrincs_status()
            .await
            .expect("status")
            .expect("P2MR status");
        assert_eq!(initial_status.signing_mode, ShrincsSigningMode::Stateful);
        assert_eq!(initial_status.next_counter, Some(0));
        assert_eq!(initial_status.capacity, Some(8));
        assert_eq!(initial_status.remaining_stateful_signatures, Some(8));
        assert!(!initial_status.exhausted);

        let addrs = fund_wallet(&backend, &[100_000, 100_000]).await;
        let recipient = Address::from_str(&addrs[0])
            .expect("recipient")
            .require_network(Network::Signet)
            .expect("signet");
        let fee_rate = FeeRate::from_sat_per_vb_u32(2);

        let expected_sig_size = Structure::balanced(3)
            .expect("balanced(3)")
            .signature_size(Some(0));

        // Build & sign first stateful spend
        let mut psbt1 = {
            let sig_size = backend
                .shrincs_signature_size_for_inputs(1)
                .await
                .expect("sig size")
                .expect("P2MR sig size");
            assert_eq!(sig_size, expected_sig_size);
            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            let mut builder = wallet_with_db.wallet.build_tx();
            builder
                .add_recipient(recipient.script_pubkey(), BtcAmount::from_sat(30_000))
                .shrincs_signature_size(sig_size)
                .fee_rate(fee_rate);
            builder.finish().expect("build stateful PSBT 1")
        };

        assert!(backend
            .sign_and_finalize_psbt(&mut psbt1)
            .await
            .expect("sign & finalize stateful PSBT 1"));
        let tx1 = psbt1.clone().extract_tx().expect("extract tx1");
        assert_eq!(tx1.input.len(), 1);
        assert_eq!(
            tx1.input[0].witness.nth(0).expect("sig witness").len(),
            expected_sig_size
        );

        let fee1 = psbt1.fee().expect("fee1");
        let min_fee1 = fee_rate.fee_wu(tx1.weight()).expect("min fee");
        let one_vb = fee_rate.fee_vb(1).expect("1 vB");
        assert!(
            fee1 >= min_fee1 && fee1 - min_fee1 <= one_vb,
            "stateful fee {fee1} outside [{min_fee1}, {}]",
            min_fee1 + one_vb
        );

        // Apply tx1 so its UTXO is spent, then reload wallet from disk
        {
            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            wallet_with_db
                .wallet
                .apply_unconfirmed_txs([(tx1, crate::util::unix_now())]);
            wallet_with_db.persist().expect("persist tx1");
        }
        let status_after_1 = backend
            .shrincs_status()
            .await
            .expect("status")
            .expect("P2MR status");
        assert_eq!(status_after_1.next_counter, Some(1));
        assert_eq!(status_after_1.remaining_stateful_signatures, Some(7));
        drop(backend);

        // Reload wallet and confirm counter continues from 1 -> 2
        let reloaded = build_p2mr_backend(tempdir.path(), Network::Signet, cfg)
            .await
            .expect("reload stateful P2MR wallet");
        let reloaded_status = reloaded
            .shrincs_status()
            .await
            .expect("status")
            .expect("P2MR status");
        assert_eq!(reloaded_status.next_counter, Some(1));

        let mut psbt2 = {
            let sig_size = reloaded
                .shrincs_signature_size_for_inputs(1)
                .await
                .expect("sig size")
                .expect("P2MR sig size");
            let mut wallet_with_db = reloaded.wallet_with_db.lock().await;
            let mut builder = wallet_with_db.wallet.build_tx();
            builder
                .add_recipient(recipient.script_pubkey(), BtcAmount::from_sat(25_000))
                .shrincs_signature_size(sig_size)
                .fee_rate(fee_rate);
            builder.finish().expect("build stateful PSBT 2")
        };
        assert!(reloaded
            .sign_and_finalize_psbt(&mut psbt2)
            .await
            .expect("sign & finalize stateful PSBT 2"));
        let status_after_2 = reloaded
            .shrincs_status()
            .await
            .expect("status")
            .expect("P2MR status");
        assert_eq!(status_after_2.next_counter, Some(2));
    }

    #[tokio::test]
    async fn stateless_shrincs_signs_5777_byte_witness_without_state_store() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let cfg = ShrincsConfig {
            signing_mode: ShrincsSigningMode::Stateless,
            tree_shape: ShrincsTreeShape::Balanced,
            tree_depth: 3,
            state_dir: None,
            fallback_to_stateless_on_exhaustion: true,
        };
        let backend = build_p2mr_backend(tempdir.path(), Network::Signet, cfg)
            .await
            .expect("create stateless P2MR wallet");

        let status = backend
            .shrincs_status()
            .await
            .expect("status")
            .expect("P2MR status");
        assert_eq!(status.signing_mode, ShrincsSigningMode::Stateless);
        assert_eq!(status.next_counter, None);
        assert!(!tempdir.path().join("bdk_wallet/shrincs_state").exists());

        let addrs = fund_wallet(&backend, &[100_000]).await;
        let recipient = Address::from_str(&addrs[0])
            .expect("recipient")
            .require_network(Network::Signet)
            .expect("signet");
        let fee_rate = FeeRate::from_sat_per_vb_u32(2);

        let mut psbt = {
            let sig_size = backend
                .shrincs_signature_size_for_inputs(1)
                .await
                .expect("sig size")
                .expect("P2MR sig size");
            assert_eq!(sig_size, STATELESS_SIGNATURE_SIZE);
            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            let mut builder = wallet_with_db.wallet.build_tx();
            builder
                .add_recipient(recipient.script_pubkey(), BtcAmount::from_sat(30_000))
                .shrincs_signature_size(sig_size)
                .fee_rate(fee_rate);
            builder.finish().expect("build stateless PSBT")
        };

        assert!(backend
            .sign_and_finalize_psbt(&mut psbt)
            .await
            .expect("sign & finalize stateless PSBT"));
        let tx = psbt.extract_tx().expect("extract stateless tx");
        assert_eq!(
            tx.input[0].witness.nth(0).expect("sig witness").len(),
            STATELESS_SIGNATURE_SIZE
        );
        assert!(!tempdir.path().join("bdk_wallet/shrincs_state").exists());
    }

    #[tokio::test]
    async fn stateful_missing_state_dir_on_existing_wallet_is_rejected() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let cfg = ShrincsConfig {
            signing_mode: ShrincsSigningMode::Stateful,
            tree_shape: ShrincsTreeShape::Unbalanced,
            tree_depth: 4,
            state_dir: None,
            fallback_to_stateless_on_exhaustion: true,
        };
        let backend = build_p2mr_backend(tempdir.path(), Network::Signet, cfg.clone())
            .await
            .expect("create stateful P2MR wallet");
        drop(backend);

        // Simulate state loss (e.g., restored SQLite without live state directory).
        fs::remove_dir_all(tempdir.path().join("bdk_wallet/shrincs_state"))
            .expect("remove state dir");

        let err = build_p2mr_backend(tempdir.path(), Network::Signet, cfg.clone())
            .await
            .expect_err("reopening existing wallet without state must fail");
        assert!(
            matches!(err, Error::ShrincsStateMissing { .. }),
            "expected ShrincsStateMissing, got {err}"
        );

        // Switching to stateless mode on the exact same wallet succeeds safely.
        let stateless_cfg = ShrincsConfig {
            signing_mode: ShrincsSigningMode::Stateless,
            ..cfg
        };
        let recovered = build_p2mr_backend(tempdir.path(), Network::Signet, stateless_cfg)
            .await
            .expect("stateless recovery should succeed");
        assert_eq!(
            recovered
                .shrincs_status()
                .await
                .expect("status")
                .expect("P2MR")
                .signing_mode,
            ShrincsSigningMode::Stateless
        );
    }

    #[tokio::test]
    async fn stateful_rollback_detected_on_chain_marks_key_exhausted() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let cfg = ShrincsConfig {
            signing_mode: ShrincsSigningMode::Stateful,
            tree_shape: ShrincsTreeShape::Unbalanced,
            tree_depth: 4,
            state_dir: None,
            fallback_to_stateless_on_exhaustion: false,
        };
        let backend = build_p2mr_backend(tempdir.path(), Network::Signet, cfg.clone())
            .await
            .expect("create stateful P2MR wallet");
        let pk = backend
            .shrincs_status()
            .await
            .expect("status")
            .expect("P2MR")
            .public_key;
        let addrs = fund_wallet(&backend, &[100_000]).await;
        let recipient = Address::from_str(&addrs[0])
            .expect("recipient")
            .require_network(Network::Signet)
            .expect("signet");

        // Consume counter 0 and record tx in wallet graph
        let mut psbt = {
            let sig_size = backend
                .shrincs_signature_size_for_inputs(1)
                .await
                .expect("sig size")
                .expect("P2MR");
            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            let mut builder = wallet_with_db.wallet.build_tx();
            builder
                .add_recipient(recipient.script_pubkey(), BtcAmount::from_sat(30_000))
                .shrincs_signature_size(sig_size)
                .fee_rate(FeeRate::from_sat_per_vb_u32(2));
            builder.finish().expect("build PSBT")
        };
        assert!(backend
            .sign_and_finalize_psbt(&mut psbt)
            .await
            .expect("sign PSBT"));
        let tx = psbt.extract_tx().expect("extract tx");
        {
            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            wallet_with_db
                .wallet
                .apply_unconfirmed_txs([(tx, crate::util::unix_now())]);
            wallet_with_db.persist().expect("persist tx");
        }
        drop(backend);

        // Simulate filesystem rollback of shrincs_state back to counter 0
        let state_dir = tempdir.path().join("bdk_wallet/shrincs_state");
        fs::remove_dir_all(&state_dir).expect("clear state dir");
        let mut rolled_back_store = FileStateStore::open(&state_dir).expect("reopen store");
        let parsed_pk = PublicKey::from_str(&pk).expect("parse pk");
        rolled_back_store
            .register(&parsed_pk)
            .expect("register rolled-back state at 0");
        drop(rolled_back_store);

        // Reopening must detect on-chain counter 0 >= local next 0 and permanently exhaust key
        let err = build_p2mr_backend(tempdir.path(), Network::Signet, cfg)
            .await
            .expect_err("rollback must be detected at startup");
        assert!(
            matches!(
                err,
                Error::ShrincsStateRollbackDetected {
                    on_chain_counter: 0,
                    local_next_counter: 0,
                    ..
                }
            ),
            "expected ShrincsStateRollbackDetected, got {err}"
        );
        assert!(
            state_dir.join(format!("{pk}.exhausted")).exists(),
            "rollback must write permanent .exhausted marker"
        );
    }

    #[tokio::test]
    async fn stateful_exhaustion_respects_fallback_config() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let cfg = ShrincsConfig {
            signing_mode: ShrincsSigningMode::Stateful,
            tree_shape: ShrincsTreeShape::Unbalanced,
            tree_depth: 1, // capacity = 2 (counters 0 and 1)
            state_dir: None,
            fallback_to_stateless_on_exhaustion: true,
        };
        let backend = build_p2mr_backend(tempdir.path(), Network::Signet, cfg.clone())
            .await
            .expect("create wallet");
        let addrs = fund_wallet(&backend, &[100_000, 100_000, 100_000]).await;
        let recipient = Address::from_str(&addrs[0])
            .expect("recipient")
            .require_network(Network::Signet)
            .expect("signet");
        let fee_rate = FeeRate::from_sat_per_vb_u32(2);

        // Sign 2 spends to exhaust counters 0 and 1
        for expected_next in [1_u64, 2_u64] {
            let sig_size = backend
                .shrincs_signature_size_for_inputs(1)
                .await
                .expect("sig size")
                .expect("P2MR");
            assert!(sig_size < STATELESS_SIGNATURE_SIZE);
            let mut psbt = {
                let mut wallet_with_db = backend.wallet_with_db.lock().await;
                let mut builder = wallet_with_db.wallet.build_tx();
                builder
                    .add_recipient(recipient.script_pubkey(), BtcAmount::from_sat(30_000))
                    .shrincs_signature_size(sig_size)
                    .fee_rate(fee_rate);
                builder.finish().expect("build PSBT")
            };
            assert!(backend
                .sign_and_finalize_psbt(&mut psbt)
                .await
                .expect("sign stateful PSBT"));
            let tx = psbt.extract_tx().expect("tx");
            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            wallet_with_db
                .wallet
                .apply_unconfirmed_txs([(tx, crate::util::unix_now())]);
            wallet_with_db.persist().expect("persist");
            drop(wallet_with_db);

            let status = backend
                .shrincs_status()
                .await
                .expect("status")
                .expect("P2MR");
            if expected_next < 2 {
                assert_eq!(status.next_counter, Some(expected_next));
                assert!(!status.exhausted);
            } else {
                assert!(status.exhausted);
                assert_eq!(status.remaining_stateful_signatures, Some(0));
            }
        }

        // With fallback_to_stateless_on_exhaustion = true, next spend falls back to stateless (5777B)
        let fallback_sig_size = backend
            .shrincs_signature_size_for_inputs(1)
            .await
            .expect("fallback sig size")
            .expect("P2MR");
        assert_eq!(fallback_sig_size, STATELESS_SIGNATURE_SIZE);

        let mut psbt_fallback = {
            let mut wallet_with_db = backend.wallet_with_db.lock().await;
            let mut builder = wallet_with_db.wallet.build_tx();
            builder
                .add_recipient(recipient.script_pubkey(), BtcAmount::from_sat(30_000))
                .shrincs_signature_size(fallback_sig_size)
                .fee_rate(fee_rate);
            builder.finish().expect("build fallback PSBT")
        };
        assert!(backend
            .sign_and_finalize_psbt(&mut psbt_fallback)
            .await
            .expect("fallback stateless spend should succeed"));
        let fallback_tx = psbt_fallback.extract_tx().expect("fallback tx");
        assert_eq!(
            fallback_tx.input[0]
                .witness
                .nth(0)
                .expect("sig witness")
                .len(),
            STATELESS_SIGNATURE_SIZE
        );
        drop(backend);

        // Reopen with fallback_to_stateless_on_exhaustion = false: fail closed
        let fail_closed_cfg = ShrincsConfig {
            fallback_to_stateless_on_exhaustion: false,
            ..cfg
        };
        let fail_closed = build_p2mr_backend(tempdir.path(), Network::Signet, fail_closed_cfg)
            .await
            .expect("reopen fail-closed wallet");
        assert!(matches!(
            fail_closed.shrincs_signature_size_for_inputs(1).await,
            Err(Error::ShrincsStateExhausted { .. })
        ));
    }

    #[tokio::test]
    async fn fee_estimation_reflects_stateful_vs_stateless_shrincs_and_accepts_p2mr_recipient() {
        let dir_sf = tempfile::tempdir().expect("tempdir stateful");
        let dir_sl = tempfile::tempdir().expect("tempdir stateless");

        let sf = build_p2mr_backend(
            dir_sf.path(),
            Network::Signet,
            ShrincsConfig {
                signing_mode: ShrincsSigningMode::Stateful,
                tree_shape: ShrincsTreeShape::Balanced,
                tree_depth: 3,
                state_dir: None,
                fallback_to_stateless_on_exhaustion: true,
            },
        )
        .await
        .expect("stateful backend");

        let sl = build_p2mr_backend(
            dir_sl.path(),
            Network::Signet,
            ShrincsConfig {
                signing_mode: ShrincsSigningMode::Stateless,
                tree_shape: ShrincsTreeShape::Balanced,
                tree_depth: 3,
                state_dir: None,
                fallback_to_stateless_on_exhaustion: true,
            },
        )
        .await
        .expect("stateless backend");

        let addrs_sf = fund_wallet(&sf, &[500_000]).await;
        let _ = fund_wallet(&sl, &[500_000]).await;
        let p2mr_recipient = &addrs_sf[0];

        // Dust validation accepts Bech32m v2 P2MR recipient addresses
        sf.validate_send_amount_against_dust(p2mr_recipient, 546)
            .expect("546 sats is above P2MR dust limit");

        let sf_est = sf
            .estimate_onchain_fee_reserve(p2mr_recipient, 50_000, PaymentTier::Immediate)
            .await
            .expect("stateful fee estimate");
        let sl_est = sl
            .estimate_onchain_fee_reserve(p2mr_recipient, 50_000, PaymentTier::Immediate)
            .await
            .expect("stateless fee estimate");

        assert!(
            sl_est.raw_fee_sat > sf_est.raw_fee_sat * 4,
            "expected stateless raw fee ({}) to be >4x stateful raw fee ({})",
            sl_est.raw_fee_sat,
            sf_est.raw_fee_sat
        );

        // Omitting max_fee_amount on stateless SHRINCS should succeed (not fail against old 1000-sat default)
        let response = sl
            .make_payment(
                &CurrencyUnit::Sat,
                OutgoingPaymentOptions::Onchain(Box::new(OnchainOutgoingPaymentOptions {
                    quote_id: QuoteId::new(),
                    address: p2mr_recipient.clone(),
                    amount: Amount::new(50_000, CurrencyUnit::Sat),
                    max_fee_amount: None,
                    fee_index: Some(0),
                    metadata: None,
                })),
            )
            .await
            .expect("stateless make_payment");
        assert_eq!(response.status, MeltQuoteState::Pending);
    }
}
