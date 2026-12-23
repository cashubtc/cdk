//! v3 (nutroot) inputs on the wallet
//!
//! Every v3 input signs its input digest (NUT-00). The wallet's own proofs
//! have seed-derived secrets, `k*G` for NUT-13 type `0x00` at the proof's
//! counter. Received proofs carry spend info, from which receive check 1
//! rebuilds the key.

use std::collections::{HashMap, HashSet};

use bitcoin::hashes::{sha256, Hash};
use cdk_common::nut00::spend_info::Reconstruction;
use cdk_common::nut00::transaction::Transaction;
use cdk_common::nuts::nut02::KeySetVersion;
use cdk_common::nuts::nut10::nutroot::{
    merkle_path, script_digest, sign_digest, sign_proofs_key_path, verify_proof_input, Control,
    Leaf, LeafVersion, NutrootWitness, ShrincsSecretKey, WitnessSignature, SHRINCS_SCRIPT_CTX,
};
use cdk_common::nuts::nut13::derive_v3_secret_key;
use cdk_common::nuts::nut28::slot_map::match_leaf_slots;
use cdk_common::util::unix_time;
use cdk_common::{Proof, Proofs, ProofsMethods, PublicKey, SecretKey};

use crate::{Error, Wallet};

/// Spend keys of v3 inputs, by secret point
pub(crate) type V3Keys = HashMap<PublicKey, SecretKey>;

/// Script-path signing keys for a version `0x00` or `0x01` leaf.
#[derive(Clone)]
pub(crate) enum V3ScriptSigners {
    Secp256k1(Vec<SecretKey>),
    Shrincs(Vec<ShrincsSecretKey>),
}

impl V3ScriptSigners {
    fn len(&self) -> usize {
        match self {
            Self::Secp256k1(keys) => keys.len(),
            Self::Shrincs(keys) => keys.len(),
        }
    }
}

/// Signing material selected after verifying a received proof's spend info.
#[derive(Clone)]
pub(crate) enum V3Spend {
    KeyPath(SecretKey),
    ScriptPath {
        witness: NutrootWitness,
        signers: V3ScriptSigners,
    },
}

impl core::fmt::Debug for V3Spend {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::KeyPath(_) => f.write_str("V3Spend::KeyPath([REDACTED])"),
            Self::ScriptPath { witness, signers } => f
                .debug_struct("V3Spend::ScriptPath")
                .field("witness", witness)
                .field("keys_len", &signers.len())
                .finish(),
        }
    }
}

pub(crate) type V3Spends = HashMap<PublicKey, V3Spend>;

/// Seconds an `after` leaf must have been open on the wallet's clock before
/// it is preferred over another satisfiable leaf, allowing for clock skew
/// between the wallet and the mint
pub(crate) const AFTER_LEAF_CLOCK_MARGIN: u64 = 60;

fn is_v3(proof: &Proof) -> bool {
    proof.keyset_id.get_version() == KeySetVersion::Version02
}

/// Whether a proof is a v3 proof whose spend info is not pure bearer `k`
/// (for example a receiver-keyed `E` or tree-locked proof that must be swept
/// before sending).
pub(crate) fn is_non_bearer_v3(proof: &Proof) -> bool {
    is_v3(proof)
        && proof
            .spend_info
            .as_ref()
            .is_some_and(|si| !is_pure_bearer_spend_info(si))
}

/// Whether sending `proof` requires a swap rather than direct bearer delivery.
///
/// Covers both non-bearer `spend_info` (e.g. `E` or a script tree) and external
/// Check-2 v3 proofs that have neither `spend_info` nor a local seed
/// `derivation_index`, which cannot attach a seed-derived bearer `k` directly
/// and must be swept using `signing_keys` or wallet-stored keys.
pub(crate) fn needs_v3_swap(proof: &Proof, derivation_indices: &HashMap<Proof, u32>) -> bool {
    is_non_bearer_v3(proof)
        || (is_v3(proof) && proof.spend_info.is_none() && !derivation_indices.contains_key(proof))
}

fn is_pure_bearer_spend_info(si: &cdk_common::nut00::SpendInfo) -> bool {
    si.k.is_some()
        && si.e.is_none()
        && si.tree.is_none()
        && si.u.is_none()
        && si.internal_key.is_none()
}

impl Wallet {
    /// Check lock construction requirements before reserving any inputs.
    pub(crate) async fn validate_nutroot_lock(
        &self,
        keyset_id: cdk_common::Id,
        request: &cdk_common::nuts::nut18::NutrootOption,
    ) -> Result<(), Error> {
        if keyset_id.get_version() != KeySetVersion::Version02 {
            return Err(Error::NutrootRequiresV3Keyset);
        }
        request.validate()?;
        // A lock is only built from leaf types the mint lists (NUT-10),
        // whichever key holds its key path.
        let leaves = request.l.as_deref().unwrap_or_default();
        if !leaves.is_empty() {
            let info = self.load_mint_info().await?;
            for leaf in leaves {
                let signal = leaf.parse_known()?.signal();
                if !info.nuts.nut10.supports_leaf(&signal) {
                    return Err(Error::UnsupportedNutrootLeaf { leaf: signal });
                }
            }
        }
        Ok(())
    }

    /// Spend keys for the wallet's own v3 proofs (no spend info)
    ///
    /// Each secret is re-derived from the seed at the counter it was minted
    /// with. A stored proof without a counter is keyed by the spend info it
    /// was stored with.
    pub(crate) async fn own_v3_keys(&self, proofs: &Proofs) -> Result<V3Keys, Error> {
        let own: Proofs = proofs
            .iter()
            .filter(|proof| is_v3(proof) && proof.spend_info.is_none())
            .cloned()
            .collect();
        if own.is_empty() {
            return Ok(V3Keys::new());
        }
        let stored = self.localstore.get_proofs_by_ys(own.ys()?).await?;
        let mut keys = V3Keys::new();
        for proof in &own {
            let point = proof.secret.v3_point()?;
            let info = stored
                .iter()
                .find(|info| info.proof.secret == proof.secret)
                .ok_or(Error::V3ProofNotSpendable)?;
            // A stored proof without a counter came from outside the wallet
            // and is kept with the spend info that keys it.
            let key = match (info.derivation_index, &info.proof.spend_info) {
                (Some(index), _) => derive_v3_secret_key(&self.seed, proof.keyset_id, index)?,
                (None, Some(spend_info)) => spend_info
                    .reconstruct(&point, None)?
                    .key_path_key
                    .ok_or(Error::V3ProofNotSpendable)?,
                (None, None) => return Err(Error::V3ProofNotSpendable),
            };
            if key.public_key() != point {
                return Err(Error::V3ProofNotSpendable);
            }
            keys.insert(point, key);
        }
        Ok(keys)
    }

    /// Spend keys for v3 inputs the wallet spends directly, such as melt inputs,
    /// without mutating the proofs' `spend_info`.
    ///
    /// Own seed-derived proofs are keyed from the seed; external proofs with
    /// known spend-info fields reconstruct their key path using `signing_keys`;
    /// proofs with no spend info (or unknown-only spend info) fall through to
    /// NUT-00 Check 2 against `signing_keys`. Keeping the derived key ephemeral
    /// ensures an `E`-derived private key is never persisted onto a proof.
    pub(crate) async fn resolve_v3_input_keys(
        &self,
        proofs: &[Proof],
        signing_keys: &[SecretKey],
    ) -> Result<V3Keys, Error> {
        let v3_proofs: Proofs = proofs.iter().filter(|p| is_v3(p)).cloned().collect();
        if v3_proofs.is_empty() {
            return Ok(V3Keys::new());
        }
        let stored = self.localstore.get_proofs_by_ys(v3_proofs.ys()?).await?;
        let mut keys = V3Keys::new();
        for proof in &v3_proofs {
            let secret = proof.secret.v3_point()?;
            let stored_info = stored.iter().find(|info| info.proof.secret == proof.secret);
            // 1. Own seed-derived proof (counter stored in localstore).
            if let Some(index) = stored_info.and_then(|info| info.derivation_index) {
                let key = derive_v3_secret_key(&self.seed, proof.keyset_id, index)?;
                if key.public_key() != secret {
                    return Err(Error::V3ProofNotSpendable);
                }
                keys.insert(secret, key);
                continue;
            }
            // 2. Spend info on the proof itself, or stored on the proof row.
            let spend_info = proof
                .spend_info
                .as_ref()
                .or_else(|| stored_info.and_then(|info| info.proof.spend_info.as_ref()));
            let key = match spend_info {
                Some(si) => {
                    si.validate()?;
                    match si.has_known_fields() {
                        true => reconstruct_key_path(si, &secret, signing_keys)?
                            .key_path_key
                            .ok_or(Error::V3ProofNotSpendable)?,
                        false => signing_keys
                            .iter()
                            .find(|k| k.public_key() == secret)
                            .cloned()
                            .ok_or(Error::V3ProofNotSpendable)?,
                    }
                }
                None => signing_keys
                    .iter()
                    .find(|k| k.public_key() == secret)
                    .cloned()
                    .ok_or(Error::V3ProofNotSpendable)?,
            };
            if key.public_key() != secret {
                return Err(Error::V3ProofNotSpendable);
            }
            keys.insert(secret, key);
        }
        Ok(keys)
    }

    /// Filter out v3 proofs that the wallet cannot currently spend on the key
    /// path using its seed, stored keyring keys, or `explicit_keys`.
    ///
    /// Non-v3 proofs are always retained unchanged. Seed-derived v3 proofs
    /// (with a matching `derivation_index`) are retained; external v3 proofs
    /// (such as receiver-keyed or Check-2 proofs left `Unspent` after a
    /// cancelled explicit melt) are retained only when their key path can be
    /// reconstructed or matched with the available signing keys.
    pub(crate) async fn filter_spendable_v3_proofs(
        &self,
        proofs: Proofs,
        derivation_indices: &HashMap<Proof, u32>,
        explicit_keys: &[SecretKey],
    ) -> Result<Proofs, Error> {
        let needs_external_keys = proofs
            .iter()
            .any(|p| is_v3(p) && !derivation_indices.contains_key(p));
        let signing_keys = if needs_external_keys {
            self.wallet_and_caller_signing_keys(explicit_keys).await?
        } else {
            Vec::new()
        };

        let mut spendable = Vec::with_capacity(proofs.len());
        for proof in proofs {
            if !is_v3(&proof) {
                spendable.push(proof);
                continue;
            }
            let Ok(secret) = proof.secret.v3_point() else {
                continue;
            };
            if let Some(&index) = derivation_indices.get(&proof) {
                if derive_v3_secret_key(&self.seed, proof.keyset_id, index)
                    .is_ok_and(|key| key.public_key() == secret)
                {
                    spendable.push(proof);
                }
                continue;
            }
            let can_spend = match &proof.spend_info {
                Some(si) => {
                    if si.validate().is_err() {
                        false
                    } else if si.has_known_fields() {
                        reconstruct_key_path(si, &secret, &signing_keys)
                            .ok()
                            .and_then(|r| r.key_path_key)
                            .is_some_and(|key| key.public_key() == secret)
                    } else {
                        signing_keys.iter().any(|k| k.public_key() == secret)
                    }
                }
                None => signing_keys.iter().any(|k| k.public_key() == secret),
            };
            if can_spend {
                spendable.push(proof);
            }
        }
        Ok(spendable)
    }

    /// Attach bearer spend info to the wallet's own v3 proofs for a token
    ///
    /// The key handed over is the proof's seed-derived `k`; the receiver
    /// should sweep promptly, as the sender still holds it. Refuses any v3
    /// proof carrying non-bearer spend info (e.g. receiver-keyed `E` or a
    /// script tree), which must be swept first (NUT-10).
    pub(crate) async fn with_bearer_spend_info(&self, proofs: &Proofs) -> Result<Proofs, Error> {
        let keys = self.own_v3_keys(proofs).await?;
        proofs
            .iter()
            .map(|proof| {
                let mut proof = proof.clone();
                if is_v3(&proof) {
                    match &proof.spend_info {
                        None => {
                            let key = keys
                                .get(&proof.secret.v3_point()?)
                                .ok_or(Error::V3ProofNotSpendable)?;
                            proof.spend_info =
                                Some(cdk_common::nut00::SpendInfo::bearer(key.clone()));
                        }
                        Some(si) if is_pure_bearer_spend_info(si) => {}
                        Some(_) => return Err(Error::V3ProofNotSpendable),
                    }
                    proof.witness = None;
                }
                Ok(proof)
            })
            .collect()
    }

    /// Sign the v3 inputs of a swap request
    ///
    /// `received` holds keys for received proofs (from receive check 1);
    /// the wallet's own proofs are keyed from the seed.
    pub(crate) async fn sign_v3_swap(
        &self,
        request: &mut cdk_common::SwapRequest,
        received: &V3Spends,
    ) -> Result<(), Error> {
        if !request.inputs().iter().any(is_v3) {
            return Ok(());
        }
        let transaction = request.transaction()?;
        // Recovery replays the same outputs. A persisted witness can be reused
        // only if it verifies against this exact transaction.
        let replayed: HashSet<PublicKey> = request
            .inputs()
            .iter()
            .enumerate()
            .filter(|(index, proof)| {
                is_v3(proof) && verify_proof_input(&transaction, *index, proof, unix_time()).is_ok()
            })
            .map(|(_, proof)| proof.secret.v3_point())
            .collect::<Result<_, _>>()?;
        // Received proofs are keyed by receive check 1; the request has
        // dropped their spend info, so only the rest are the wallet's own.
        let own: Proofs = request
            .inputs()
            .iter()
            .filter(|proof| {
                proof.secret.v3_point().map_or(true, |point| {
                    !received.contains_key(&point) && !replayed.contains(&point)
                })
            })
            .cloned()
            .collect();
        let keys = self.own_v3_keys(&own).await?;
        Self::sign_v3_swap_inputs(&transaction, request.inputs_mut(), keys, received)
    }

    pub(super) fn sign_v3_swap_inputs(
        transaction: &Transaction,
        inputs: &mut Proofs,
        mut keys: V3Keys,
        received: &V3Spends,
    ) -> Result<(), Error> {
        keys.extend(received.iter().filter_map(|(point, spend)| match spend {
            V3Spend::KeyPath(key) => Some((*point, key.clone())),
            V3Spend::ScriptPath { .. } => None,
        }));
        for (index, proof) in inputs.iter_mut().enumerate() {
            if !is_v3(proof) {
                continue;
            }
            if let Some(V3Spend::ScriptPath { witness, signers }) =
                received.get(&proof.secret.v3_point()?)
            {
                let mut witness = witness.clone();
                // Script-path signatures sign the script digest, which
                // binds the input digest to the revealed leaf.
                let leaf = witness.leaf.as_ref().ok_or(Error::V3ProofNotSpendable)?;
                let digest = script_digest(&transaction.input_digest(index)?, &leaf.hash());
                witness.signatures = match signers {
                    V3ScriptSigners::Secp256k1(keys) => keys
                        .iter()
                        .map(|key| WitnessSignature::from(sign_digest(key, &digest)))
                        .collect(),
                    V3ScriptSigners::Shrincs(keys) => keys
                        .iter()
                        .map(|key| {
                            let mut opt_rand = [0u8; 16];
                            let rand = getrandom::fill(&mut opt_rand).ok().map(|()| opt_rand);
                            key.sign_stateless(&digest, SHRINCS_SCRIPT_CTX, rand)
                                .map(WitnessSignature::from)
                                .map_err(Error::from)
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                };
                proof.witness = Some(witness.into());
            }
        }
        Self::sign_v3_inputs(transaction, inputs, &keys)
    }

    /// Sign every v3 input of `transaction` by the key path
    pub(crate) fn sign_v3_inputs(
        transaction: &Transaction,
        proofs: &mut Proofs,
        keys: &V3Keys,
    ) -> Result<(), Error> {
        sign_proofs_key_path(transaction, proofs, |point| keys.get(point).cloned())?;
        if proofs
            .iter()
            .any(|proof| is_v3(proof) && proof.witness.is_none())
        {
            return Err(Error::V3ProofNotSpendable);
        }
        for (index, proof) in proofs.iter().enumerate().filter(|(_, proof)| is_v3(proof)) {
            verify_proof_input(transaction, index, proof, unix_time())?;
        }
        Ok(())
    }
}

fn reconstruct_key_path(
    spend_info: &cdk_common::nut00::SpendInfo,
    secret: &PublicKey,
    receiver_keys: &[SecretKey],
) -> Result<Reconstruction, Error> {
    match (
        spend_info.k.is_none() && (spend_info.e.is_some() || spend_info.internal_key.is_some()),
        receiver_keys,
    ) {
        (true, []) => match spend_info.internal_key {
            None => Err(Error::V3ProofNotSpendable),
            Some(_) => spend_info.reconstruct(secret, None).map_err(Error::from),
        },
        (true, keys) => {
            let mut result = Err(Error::V3ProofNotSpendable);
            for receiver in keys {
                result = spend_info
                    .reconstruct(secret, Some(receiver))
                    .map_err(Error::from);
                if result
                    .as_ref()
                    .is_ok_and(|reconstruction| reconstruction.key_path_key.is_some())
                {
                    break;
                }
            }
            result
        }
        (false, _) => spend_info.reconstruct(secret, None).map_err(Error::from),
    }
}

/// Receive checks 1 and 2 for a received v3 proof
///
/// Rebuilds the secret from the spend info (trying the wallet's receiver
/// keys for a receiver-keyed proof or a disclosed `K`). Per NUT-00 Check 1,
/// when spend info is absent or carries no known fields, nothing is
/// reconstructed and Check 2 matches `receiver_keys` directly against `secret`.
/// A key-path sweep applies the caller's leaf policy only when a minimum refund
/// horizon is supplied.
///
/// Without a key-path key the proof is refused, unless `script_path` carries
/// the caller's hashlock preimages: the wallet is then a leaf party and must
/// satisfy a disclosed leaf advertised in `nut10` with its receiver keys. The
/// leaf policy does not apply there, since it guards a key-path receive against
/// other parties' leaves.
pub(crate) fn check_received_v3_proof(
    proof: &Proof,
    receiver_keys: &[SecretKey],
    shrincs_keys: &[ShrincsSecretKey],
    min_refund_horizon: Option<u64>,
    script_path: Option<&[String]>,
    nut10: &cdk_common::nuts::Nut10Settings,
) -> Result<V3Spend, Error> {
    let secret = proof.secret.v3_point()?;
    let spend_info = match &proof.spend_info {
        Some(si) => {
            si.validate()?;
            match si.has_known_fields() {
                true => si,
                false => {
                    return receiver_keys
                        .iter()
                        .find(|key| key.public_key() == secret)
                        .cloned()
                        .map(V3Spend::KeyPath)
                        .ok_or(Error::V3ProofNotSpendable);
                }
            }
        }
        None => {
            return receiver_keys
                .iter()
                .find(|key| key.public_key() == secret)
                .cloned()
                .map(V3Spend::KeyPath)
                .ok_or(Error::V3ProofNotSpendable);
        }
    };

    let key_path = reconstruct_key_path(spend_info, &secret, receiver_keys);

    match (key_path, script_path) {
        (Ok(reconstruction), _) if reconstruction.key_path_key.is_some() => {
            if let Some(horizon) = min_refund_horizon {
                check_leaf_policy(&reconstruction.leaves, unix_time(), horizon)?;
            }
            reconstruction
                .key_path_key
                .map(V3Spend::KeyPath)
                .ok_or(Error::V3ProofNotSpendable)
        }
        (Ok(_), None) => Err(Error::V3ProofNotSpendable),
        (Err(err), None) => Err(err),
        // Not the slot-0 receiver, or no key path exists: take the internal
        // key as disclosed and spend through a leaf.
        (_, Some(preimages)) => {
            let reconstruction = spend_info.reconstruct_without_key_path(&secret)?;
            script_path_spend(
                spend_info,
                &reconstruction,
                receiver_keys,
                shrincs_keys,
                preimages,
                nut10,
            )
        }
    }
}

/// The NUT-18 payee checks for a v3 proof paying `request`
///
/// The spend info must reconstruct the secret, carry `E` exactly when the
/// request blinds something and `u` exactly for a NUMS `k`, and disclose
/// exactly the requested tree. A script-only payment requires a satisfiable
/// leaf advertised in `nut10`, using the supplied signing keys and hashlock
/// preimages.
pub(crate) fn check_requested_v3_proof(
    proof: &Proof,
    request: &cdk_common::nuts::nut18::NutrootOption,
    receiver_keys: &[SecretKey],
    shrincs_keys: &[ShrincsSecretKey],
    preimages: &[String],
    nut10: &cdk_common::nuts::Nut10Settings,
) -> Result<V3Spend, Error> {
    let secret = proof.secret.v3_point()?;
    let spend_info = proof
        .spend_info
        .as_ref()
        .ok_or(Error::V3ProofNotSpendable)?;
    let mut last_err = Error::V3ProofNotSpendable;
    // Only the secret key of the request's own `k` may reconstruct a
    // receiver-keyed payment; a NUMS payment needs no receiver key.
    let candidates: Vec<Option<&SecretKey>> = match spend_info.e.is_some() && !request.is_nums() {
        true => receiver_keys
            .iter()
            .filter(|key| key.public_key() == request.k)
            .map(Some)
            .collect(),
        false => vec![None],
    };
    for receiver in candidates {
        match request.verify_payment(&secret, spend_info, receiver, receiver_keys) {
            Ok(reconstruction) => {
                return match reconstruction.key_path_key {
                    Some(key) => Ok(V3Spend::KeyPath(key)),
                    None => script_path_spend(
                        spend_info,
                        &reconstruction,
                        receiver_keys,
                        shrincs_keys,
                        preimages,
                        nut10,
                    ),
                }
            }
            Err(err) => last_err = Error::NUT18(err),
        }
    }
    Err(last_err)
}

/// Select a disclosed leaf advertised by the mint that the supplied keys and
/// preimages satisfy.
fn script_path_spend(
    spend_info: &cdk_common::nut00::SpendInfo,
    reconstruction: &Reconstruction,
    receiver_keys: &[SecretKey],
    shrincs_keys: &[ShrincsSecretKey],
    preimages: &[String],
    nut10: &cdk_common::nuts::Nut10Settings,
) -> Result<V3Spend, Error> {
    let tree = spend_info.tree.as_ref().ok_or(Error::V3ProofNotSpendable)?;
    let mut available = receiver_keys.to_vec();
    if let Some(ephemeral) = &spend_info.e {
        for key in receiver_keys {
            available.extend(
                match_leaf_slots(key, ephemeral, tree)
                    .map_err(cdk_common::nut00::spend_info::Error::from)?
                    .into_iter()
                    .map(|(_, key)| key),
            );
        }
    }
    let preimages = preimages
        .iter()
        .map(cdk_common::util::hex::decode)
        .collect::<Result<Vec<_>, _>>()?;
    let now = unix_time();
    // An `after` leaf that opened only moments ago on the wallet's clock may
    // not have opened yet on the mint's; such a leaf is used only when no
    // other leaf is satisfiable.
    let mut recently_opened = None;
    for (index, leaf) in reconstruction.leaves.iter().enumerate() {
        if !nut10.supports_leaf(&leaf.signal()) {
            continue;
        }
        let (preimage, near_open) = match leaf {
            Leaf::Commit { .. } => continue,
            Leaf::After { time, .. } | Leaf::ShrincsAfter { time, .. } if now < *time => continue,
            Leaf::After { time, .. } | Leaf::ShrincsAfter { time, .. } => {
                (None, now < time.saturating_add(AFTER_LEAF_CLOCK_MARGIN))
            }
            Leaf::Hashlock { hash, .. } | Leaf::ShrincsHashlock { hash, .. } => {
                match preimages.iter().find(|preimage| {
                    preimage.len() == 32 && sha256::Hash::hash(preimage).to_byte_array() == *hash
                }) {
                    Some(preimage) => (Some(preimage.clone()), false),
                    None => continue,
                }
            }
            Leaf::Threshold { .. } | Leaf::ShrincsThreshold { .. } => (None, false),
        };
        let required = usize::from(leaf.threshold().ok_or(Error::V3ProofNotSpendable)?);
        let signers = match leaf.version() {
            LeafVersion::V0 => {
                let keys: Vec<SecretKey> = leaf
                    .keys()
                    .iter()
                    .filter_map(|point| {
                        available
                            .iter()
                            .find(|key| {
                                key.public_key().x_only_public_key() == point.x_only_public_key()
                            })
                            .cloned()
                    })
                    .take(required)
                    .collect();
                if keys.len() != required {
                    continue;
                }
                V3ScriptSigners::Secp256k1(keys)
            }
            LeafVersion::V1 => {
                let keys: Vec<ShrincsSecretKey> = leaf
                    .shrincs_keys()
                    .iter()
                    .filter_map(|point| {
                        shrincs_keys
                            .iter()
                            .find(|key| key.public_key() == *point)
                            .cloned()
                    })
                    .take(required)
                    .collect();
                if keys.len() != required {
                    continue;
                }
                V3ScriptSigners::Shrincs(keys)
            }
        };
        let spend = V3Spend::ScriptPath {
            witness: NutrootWitness {
                signatures: vec![],
                leaf: Some(tree[index].clone()),
                control: Some(Control {
                    internal_key: reconstruction.internal_key,
                    path: merkle_path(tree, index)?,
                }),
                preimage,
            },
            signers,
        };
        match near_open {
            true => {
                recently_opened.get_or_insert(spend);
            }
            false => return Ok(spend),
        }
    }
    recently_opened.ok_or(Error::V3ProofNotSpendable)
}

/// Apply the caller's conservative policy to the leaves of a key-path sweep.
pub(crate) fn check_leaf_policy(
    leaves: &[Leaf],
    now: u64,
    min_refund_horizon: u64,
) -> Result<(), Error> {
    for leaf in leaves {
        match leaf {
            Leaf::Commit { .. } => (),
            Leaf::After { time, .. } | Leaf::ShrincsAfter { time, .. }
                if *time >= now.saturating_add(min_refund_horizon) => {}
            _ => return Err(Error::V3LeafPolicy),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(time: u64) -> Leaf {
        Leaf::After {
            n: 1,
            keys: vec![SecretKey::generate().public_key()],
            time,
        }
    }

    #[test]
    fn leaf_policy() {
        let now = 1_000_000;
        check_leaf_policy(&[], now, 3600).unwrap();
        check_leaf_policy(&[after(now + 3600)], now, 3600).unwrap();
        check_leaf_policy(&[Leaf::Commit { hash: [0; 32] }], now, 3600).unwrap();
        assert!(matches!(
            check_leaf_policy(&[after(now + 3599)], now, 3600),
            Err(Error::V3LeafPolicy)
        ));
        let threshold = Leaf::Threshold {
            n: 1,
            keys: vec![SecretKey::generate().public_key()],
        };
        assert!(matches!(
            check_leaf_policy(&[threshold], now, 3600),
            Err(Error::V3LeafPolicy)
        ));
    }

    fn core_nut10() -> cdk_common::nuts::Nut10Settings {
        cdk_common::nuts::Nut10Settings {
            supported: true,
            leaves: cdk_common::nuts::nut10::nutroot::LeafType::CORE
                .iter()
                .map(|leaf| leaf.signal())
                .collect(),
        }
    }

    #[test]
    fn requested_script_paths_require_satisfied_time_and_threshold() {
        use cdk_common::nuts::nut10::nutroot::internal_key::nums_h;
        use cdk_common::nuts::nut18::NutrootOption;

        let alice = SecretKey::generate();
        let bob = SecretKey::generate();
        let nut10 = core_nut10();
        let spend = |leaf: Leaf, keys: &[SecretKey]| {
            let request = NutrootOption {
                k: nums_h(),
                l: Some(vec![leaf.to_leaf_bytes().unwrap()]),
                b: None,
            };
            let payment = request
                .pay(&SecretKey::generate(), &SecretKey::generate())
                .unwrap();
            let reconstruction = request
                .verify_payment(&payment.secret, &payment.spend_info, None, &[])
                .unwrap();
            script_path_spend(&payment.spend_info, &reconstruction, keys, &[], &[], &nut10)
        };
        let threshold = Leaf::Threshold {
            n: 2,
            keys: vec![alice.public_key(), bob.public_key()],
        };
        assert!(spend(threshold.clone(), std::slice::from_ref(&alice)).is_err());
        assert!(spend(threshold, &[alice.clone(), bob]).is_ok());
        assert!(spend(
            Leaf::After {
                n: 1,
                keys: vec![alice.public_key()],
                time: unix_time() + 3600,
            },
            std::slice::from_ref(&alice),
        )
        .is_err());
        assert!(spend(
            Leaf::After {
                n: 1,
                keys: vec![alice.public_key()],
                time: 0,
            },
            &[alice],
        )
        .is_ok());
    }

    fn v3_proof(secret: PublicKey, spend_info: cdk_common::nut00::SpendInfo) -> Proof {
        use cdk_common::nuts::nut01::BlsG1PublicKey;
        use cdk_common::secret::Secret;

        let id: cdk_common::Id =
            "022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701"
                .parse()
                .unwrap();
        let mut proof = Proof::new(
            crate::Amount::from(1),
            id,
            Secret::from_point(&secret),
            BlsG1PublicKey::hash_to_curve(b"proof"),
        );
        proof.spend_info = Some(spend_info);
        proof
    }

    /// A receiver-keyed payment is accepted only against the request whose
    /// `k` it pays, even when the wallet holds the keys of several requests
    /// with the same tree.
    #[test]
    fn requested_payment_binds_the_request_receiver_key() {
        use cdk_common::nuts::nut18::NutrootOption;

        let first_key = SecretKey::generate();
        let second_key = SecretKey::generate();
        let leaves = Some(vec![after(unix_time() + 30 * 24 * 3600)
            .to_leaf_bytes()
            .unwrap()]);
        let first = NutrootOption {
            k: first_key.public_key(),
            l: leaves.clone(),
            b: None,
        };
        let second = NutrootOption {
            k: second_key.public_key(),
            l: leaves,
            b: None,
        };
        let payment = first
            .pay(&SecretKey::generate(), &SecretKey::generate())
            .unwrap();
        let proof = v3_proof(payment.secret, payment.spend_info);
        let held = [second_key.clone(), first_key.clone()];

        let nut10 = core_nut10();
        assert!(matches!(
            check_requested_v3_proof(&proof, &first, &held, &[], &[], &nut10),
            Ok(V3Spend::KeyPath(_))
        ));
        assert!(check_requested_v3_proof(&proof, &second, &held, &[], &[], &nut10).is_err());
        assert!(check_requested_v3_proof(&proof, &first, &[second_key], &[], &[], &nut10).is_err());
    }

    /// The payee checks the blinding of its own blind-me keys before taking
    /// either spend path.
    #[test]
    fn requested_payment_checks_owned_blind_me_keys() {
        use cdk_common::nuts::nut10::nutroot::internal_key::nums_h;
        use cdk_common::nuts::nut10::nutroot::{merkle_root, tweak, tweaked_key};
        use cdk_common::nuts::nut18::NutrootOption;

        let nut10 = core_nut10();
        let payee = SecretKey::generate();
        let leaf_key = SecretKey::generate();
        let held = [payee.clone(), leaf_key.clone()];
        let leaf = |key: PublicKey| {
            Leaf::Threshold {
                n: 1,
                keys: vec![key],
            }
            .to_leaf_bytes()
            .unwrap()
        };
        for k in [payee.public_key(), nums_h()] {
            let request = NutrootOption {
                k,
                l: Some(vec![leaf(leaf_key.public_key())]),
                b: Some(vec![leaf_key.public_key()]),
            };
            let payment = request
                .pay(&SecretKey::generate(), &SecretKey::generate())
                .unwrap();
            let honest = v3_proof(payment.secret, payment.spend_info.clone());
            match check_requested_v3_proof(&honest, &request, &held, &[], &[], &nut10).unwrap() {
                V3Spend::KeyPath(_) => assert!(!request.is_nums()),
                V3Spend::ScriptPath { .. } => assert!(request.is_nums()),
            }

            // Another party's key, or the payee's own key left unblinded.
            for substitute in [SecretKey::generate().public_key(), leaf_key.public_key()] {
                let tree = vec![leaf(substitute)];
                let internal_key = payment.spend_info.internal_key.unwrap();
                let root = merkle_root(&tree).unwrap();
                let secret =
                    tweaked_key(&internal_key, &tweak(&internal_key, Some(&root))).unwrap();
                let mut spend_info = payment.spend_info.clone();
                spend_info.tree = Some(tree);
                let proof = v3_proof(secret, spend_info);
                assert!(
                    check_requested_v3_proof(&proof, &request, &held, &[], &[], &nut10).is_err()
                );
            }
        }
    }

    /// A wallet holding only a leaf key is not the slot-0 receiver. It is
    /// refused by default and, when the caller opts in, takes the disclosed
    /// internal key and spends through the leaf its key satisfies.
    #[test]
    fn leaf_party_receives_by_script_path_only_when_opted_in() {
        use cdk_common::nuts::nut18::NutrootOption;

        let nut10 = core_nut10();
        let payee = SecretKey::generate();
        let refund = SecretKey::generate();
        for blinded in [false, true] {
            let request = NutrootOption {
                k: payee.public_key(),
                l: Some(vec![Leaf::After {
                    n: 1,
                    keys: vec![refund.public_key()],
                    time: unix_time() - 2 * AFTER_LEAF_CLOCK_MARGIN,
                }
                .to_leaf_bytes()
                .unwrap()]),
                b: blinded.then(|| vec![refund.public_key()]),
            };
            let payment = request
                .pay(&SecretKey::generate(), &SecretKey::generate())
                .unwrap();
            let proof = v3_proof(payment.secret, payment.spend_info);
            let held = std::slice::from_ref(&refund);

            assert!(check_received_v3_proof(&proof, held, &[], None, None, &nut10).is_err());
            match check_received_v3_proof(&proof, held, &[], None, Some(&[]), &nut10).unwrap() {
                V3Spend::ScriptPath { witness, signers } => {
                    assert_eq!(signers.len(), 1);
                    assert!(witness.leaf.is_some());
                }
                V3Spend::KeyPath(_) => panic!("a leaf party holds no key path"),
            }
            // A key in no leaf satisfies nothing.
            assert!(check_received_v3_proof(
                &proof,
                &[SecretKey::generate()],
                &[],
                None,
                Some(&[]),
                &nut10
            )
            .is_err());
            let payee_keys = std::slice::from_ref(&payee);
            assert!(matches!(
                check_received_v3_proof(&proof, payee_keys, &[], None, None, &nut10),
                Ok(V3Spend::KeyPath(_))
            ));
            assert!(matches!(
                check_received_v3_proof(&proof, payee_keys, &[], Some(3600), None, &nut10),
                Err(Error::V3LeafPolicy)
            ));
        }
    }

    /// An `after` leaf that has only just opened on the wallet's clock is
    /// used only when no other leaf is satisfiable.
    #[test]
    fn recently_opened_after_leaf_is_a_fallback() {
        use cdk_common::nuts::nut10::nutroot::internal_key::nums_h;
        use cdk_common::nuts::nut18::NutrootOption;

        let nut10 = core_nut10();
        let alice = SecretKey::generate();
        let just_opened = Leaf::After {
            n: 1,
            keys: vec![alice.public_key()],
            time: unix_time() - AFTER_LEAF_CLOCK_MARGIN / 2,
        };
        let threshold = Leaf::Threshold {
            n: 1,
            keys: vec![alice.public_key()],
        };
        let spent_leaf = |leaves: &[&Leaf]| {
            let request = NutrootOption {
                k: nums_h(),
                l: Some(
                    leaves
                        .iter()
                        .map(|leaf| leaf.to_leaf_bytes().unwrap())
                        .collect(),
                ),
                b: None,
            };
            let payment = request
                .pay(&SecretKey::generate(), &SecretKey::generate())
                .unwrap();
            let reconstruction = request
                .verify_payment(&payment.secret, &payment.spend_info, None, &[])
                .unwrap();
            match script_path_spend(
                &payment.spend_info,
                &reconstruction,
                std::slice::from_ref(&alice),
                &[],
                &[],
                &nut10,
            )
            .unwrap()
            {
                V3Spend::ScriptPath { witness, .. } => witness.leaf.unwrap().parse_known().unwrap(),
                V3Spend::KeyPath(_) => panic!("script-only payment"),
            }
        };

        assert_eq!(spent_leaf(&[&just_opened, &threshold]), threshold);
        assert_eq!(spent_leaf(&[&just_opened]), just_opened);
        let long_open = Leaf::After {
            n: 1,
            keys: vec![alice.public_key()],
            time: unix_time() - 10 * AFTER_LEAF_CLOCK_MARGIN,
        };
        assert_eq!(spent_leaf(&[&long_open, &threshold]), long_open);
    }

    /// Melt inputs from a token are keyed from their spend info; one whose
    /// key the wallet cannot recover is refused.
    #[tokio::test]
    async fn v3_input_keys_from_spend_info() {
        use std::sync::Arc;

        use cdk_common::nut00::SpendInfo;
        use cdk_common::nuts::nut18::NutrootOption;

        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, MockMintConnector,
        };

        let wallet = create_test_wallet_with_mock(
            create_test_db().await,
            Arc::new(MockMintConnector::new()),
        )
        .await;

        let bearer = SecretKey::generate();
        let proofs = vec![v3_proof(
            bearer.public_key(),
            SpendInfo::bearer(bearer.clone()),
        )];
        let keys = wallet.resolve_v3_input_keys(&proofs, &[]).await.unwrap();
        assert_eq!(keys.get(&bearer.public_key()), Some(&bearer));

        // A receiver-keyed proof needs its receiver key and resolves the key
        // in memory without mutating `spend_info` to a bearer `k` (NUT-10).
        let receiver = SecretKey::generate();
        let payment = NutrootOption {
            k: receiver.public_key(),
            l: None,
            b: None,
        }
        .pay(&SecretKey::generate(), &SecretKey::generate())
        .unwrap();
        let keyed = vec![v3_proof(payment.secret, payment.spend_info.clone())];
        assert!(matches!(
            wallet.resolve_v3_input_keys(&keyed, &[]).await,
            Err(Error::V3ProofNotSpendable)
        ));
        let keys = wallet
            .resolve_v3_input_keys(&keyed, std::slice::from_ref(&receiver))
            .await
            .unwrap();
        assert_eq!(
            keys.get(&payment.secret).map(SecretKey::public_key),
            Some(payment.secret)
        );
        // `spend_info` still holds `E`, never a bearer `k`.
        assert!(keyed[0].spend_info.as_ref().unwrap().k.is_none());
        assert!(keyed[0].spend_info.as_ref().unwrap().e.is_some());
        // `with_bearer_spend_info` refuses to pass an unswept `E` proof out.
        assert!(matches!(
            wallet.with_bearer_spend_info(&keyed).await,
            Err(Error::V3ProofNotSpendable)
        ));
    }

    /// An external proof left unspent by a cancelled melt has no counter;
    /// a swap that selects it signs with the key its stored spend info holds.
    #[tokio::test]
    async fn swap_signs_stored_proof_without_counter() {
        use std::sync::Arc;

        use cdk_common::common::ProofInfo;
        use cdk_common::nut00::SpendInfo;
        use cdk_common::nuts::{PreMintSecrets, State};
        use cdk_common::secret::Secret;

        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, MockMintConnector,
        };

        let wallet = create_test_wallet_with_mock(
            create_test_db().await,
            Arc::new(MockMintConnector::new()),
        )
        .await;

        let bearer = SecretKey::generate();
        let proof = v3_proof(bearer.public_key(), SpendInfo::bearer(bearer.clone()));
        let outputs = PreMintSecrets::from_secrets(
            proof.keyset_id,
            vec![crate::Amount::from(1)],
            vec![Secret::generate_v3().0],
        )
        .unwrap()
        .blinded_messages();

        // The request drops spend info, so an unknown proof cannot be keyed.
        let mut swap = cdk_common::SwapRequest::new(vec![proof.clone()], outputs);
        assert!(matches!(
            wallet.sign_v3_swap(&mut swap, &Default::default()).await,
            Err(Error::V3ProofNotSpendable)
        ));

        let info = ProofInfo::new(
            proof,
            wallet.mint_url.clone(),
            State::Unspent,
            wallet.unit.clone(),
        )
        .unwrap();
        assert!(info.derivation_index.is_none());
        wallet
            .localstore
            .update_proofs(vec![info], vec![])
            .await
            .unwrap();

        wallet
            .sign_v3_swap(&mut swap, &Default::default())
            .await
            .unwrap();
        assert!(swap.inputs()[0].witness.is_some());
        assert!(Error::V3ProofNotSpendable.is_definitive_failure());
        assert!(Error::V3LeafPolicy.is_definitive_failure());
    }

    #[tokio::test]
    async fn persisted_script_witness_replays_only_its_original_outputs() {
        use std::sync::Arc;

        use cdk_common::nuts::nut01::BlsG1PublicKey;
        use cdk_common::nuts::nut10::nutroot::internal_key::nums_h;
        use cdk_common::nuts::nut18::NutrootOption;
        use cdk_common::nuts::{Id, PreMintSecrets};
        use cdk_common::secret::Secret;

        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, MockMintConnector,
        };

        let wallet = create_test_wallet_with_mock(
            create_test_db().await,
            Arc::new(MockMintConnector::new()),
        )
        .await;
        let key = SecretKey::generate();
        let request = NutrootOption {
            k: nums_h(),
            l: Some(vec![Leaf::Threshold {
                n: 1,
                keys: vec![key.public_key()],
            }
            .to_leaf_bytes()
            .unwrap()]),
            b: None,
        };
        let payment = request
            .pay(&SecretKey::generate(), &SecretKey::generate())
            .unwrap();
        let reconstruction = request
            .verify_payment(&payment.secret, &payment.spend_info, None, &[])
            .unwrap();
        let nut10 = cdk_common::nuts::Nut10Settings {
            supported: true,
            leaves: vec!["0001".to_owned()],
        };
        let spend = script_path_spend(
            &payment.spend_info,
            &reconstruction,
            &[key],
            &[],
            &[],
            &nut10,
        )
        .unwrap();
        let id: Id = "022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701"
            .parse()
            .unwrap();
        let proof = Proof::new(
            crate::Amount::from(1),
            id,
            Secret::from_point(&payment.secret),
            BlsG1PublicKey::hash_to_curve(b"proof"),
        );
        // Only the outputs' blinded messages matter here: their keys are not kept.
        let outputs = || {
            PreMintSecrets::from_secrets(
                id,
                vec![crate::Amount::from(1)],
                vec![Secret::generate_v3().0],
            )
            .unwrap()
            .blinded_messages()
        };
        let mut swap = cdk_common::SwapRequest::new(vec![proof], outputs());
        wallet
            .sign_v3_swap(&mut swap, &HashMap::from([(payment.secret, spend)]))
            .await
            .unwrap();
        let witness = swap.inputs()[0].witness.clone();
        wallet
            .sign_v3_swap(&mut swap, &Default::default())
            .await
            .unwrap();
        assert_eq!(swap.inputs()[0].witness, witness);
        *swap.outputs_mut() = outputs();
        assert!(wallet
            .sign_v3_swap(&mut swap, &Default::default())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn lock_requires_advertised_leaf_support() {
        use std::sync::Arc;

        use cdk_common::nuts::nut10::nutroot::internal_key::nums_h;
        use cdk_common::nuts::nut18::NutrootOption;
        use cdk_common::nuts::Id;

        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, MockMintConnector,
        };

        let client = Arc::new(MockMintConnector::new());
        client.mint_info.lock().unwrap().nuts.nut10.leaves.clear();
        let wallet = create_test_wallet_with_mock(create_test_db().await, client.clone()).await;
        let id: Id = "022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701"
            .parse()
            .unwrap();
        // A script-only lock and a receiver-keyed one: either is built only
        // from leaf types the mint lists.
        for k in [nums_h(), SecretKey::generate().public_key()] {
            let request = NutrootOption {
                k,
                l: Some(vec![Leaf::Threshold {
                    n: 1,
                    keys: vec![SecretKey::generate().public_key()],
                }
                .to_leaf_bytes()
                .unwrap()]),
                b: None,
            };
            let result = wallet
                .plan_swap(
                    id,
                    &(0, vec![1]).into(),
                    Some(crate::Amount::from(1)),
                    Default::default(),
                    &Vec::new(),
                    None,
                    false,
                    false,
                    &crate::fees::ProofsFeeBreakdown {
                        total: crate::Amount::ZERO,
                        per_keyset: HashMap::new(),
                    },
                    Some(&request),
                )
                .await;
            assert!(
                matches!(result, Err(Error::UnsupportedNutrootLeaf { leaf }) if leaf == "0001")
            );
            assert!(client.captured_swap_requests().is_empty());
        }
    }

    /// A nutroot send derives only its change secrets from the seed, so only
    /// those take keyset counters (NUT-13).
    #[tokio::test]
    async fn nutroot_send_reserves_counters_for_change_only() {
        use std::sync::Arc;

        use cdk_common::nuts::nut18::NutrootOption;
        use cdk_common::nuts::Id;

        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_proof, MockMintConnector,
        };

        let client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(create_test_db().await, client).await;
        let id: Id = "022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701"
            .parse()
            .unwrap();
        let request = NutrootOption {
            k: SecretKey::generate().public_key(),
            l: None,
            b: None,
        };
        let fee_and_amounts = (0, vec![1, 2, 4]).into();
        let fee_breakdown = crate::fees::ProofsFeeBreakdown {
            total: crate::Amount::ZERO,
            per_keyset: HashMap::new(),
        };
        let proofs = vec![test_proof(id, 4)];
        // 1 is sent in one nutroot output; the rest is seed-derived change.
        let plan = wallet
            .plan_swap(
                id,
                &fee_and_amounts,
                Some(crate::Amount::from(1)),
                Default::default(),
                &proofs,
                None,
                false,
                false,
                &fee_breakdown,
                Some(&request),
            )
            .await
            .unwrap();
        let (pre_swap, _, _) = wallet
            .create_swap(id, &fee_and_amounts, proofs, plan, &fee_breakdown)
            .await
            .unwrap();
        let change_outputs = pre_swap.swap_request.outputs().len() - 1;
        assert!(change_outputs > 0);
        assert_eq!(
            wallet
                .localstore
                .increment_keyset_counter(&id, 0)
                .await
                .unwrap() as usize,
            change_outputs
        );
    }

    /// NUT-10 check 2: a wallet holding the scalar of a disclosed `K` spends
    /// by the key path (empty-tweaked, with a tree, or with `E` for leaf
    /// slots), and multiple receiver keys still find the slot-0 key path on
    /// `E` + `K` + `tree` without stopping on a route-4 fallback.
    #[test]
    fn disclosed_k_scalar_and_multi_key_receive() {
        use cdk_common::nut00::SpendInfo;
        use cdk_common::nuts::nut10::nutroot::{merkle_root, tweak, tweaked_key};
        use cdk_common::nuts::nut18::NutrootOption;

        let other = SecretKey::generate();
        let owner = SecretKey::generate();
        let nut10 = core_nut10();
        let owner_pk = owner.public_key();
        let keys = [other.clone(), owner.clone()];

        // 1. Disclosed K alone (empty tweak).
        let empty_secret = tweaked_key(&owner_pk, &tweak(&owner_pk, None)).unwrap();
        let mut empty_info = SpendInfo::default();
        empty_info.internal_key = Some(owner_pk);
        let empty_proof = v3_proof(empty_secret, empty_info);
        match check_received_v3_proof(&empty_proof, &keys, &[], None, None, &nut10).unwrap() {
            V3Spend::KeyPath(sk) => assert_eq!(sk.public_key(), empty_secret),
            V3Spend::ScriptPath { .. } => panic!("expected key path"),
        }

        // 2. Disclosed K + tree (without E and with E for leaf slots).
        let leaf = Leaf::Commit { hash: [7; 32] }.to_leaf_bytes().unwrap();
        let tree = vec![leaf];
        let root = merkle_root(&tree).unwrap();
        let tree_secret = tweaked_key(&owner_pk, &tweak(&owner_pk, Some(&root))).unwrap();
        for ephemeral in [None, Some(SecretKey::generate().public_key())] {
            let mut info = SpendInfo::default();
            info.e = ephemeral;
            info.internal_key = Some(owner_pk);
            info.tree = Some(tree.clone());
            let proof = v3_proof(tree_secret, info);
            match check_received_v3_proof(&proof, &keys, &[], None, None, &nut10).unwrap() {
                V3Spend::KeyPath(sk) => assert_eq!(sk.public_key(), tree_secret),
                V3Spend::ScriptPath { .. } => panic!("expected key path"),
            }
        }

        // 3. Receiver-keyed E + K + tree with a non-matching key listed first.
        let request = NutrootOption {
            k: owner_pk,
            l: Some(tree),
            b: None,
        };
        let payment = request
            .pay(&SecretKey::generate(), &SecretKey::generate())
            .unwrap();
        assert!(payment.spend_info.e.is_some());
        assert!(payment.spend_info.internal_key.is_some());
        let proof = v3_proof(payment.secret, payment.spend_info);
        match check_received_v3_proof(&proof, &keys, &[], None, None, &nut10).unwrap() {
            V3Spend::KeyPath(sk) => assert_eq!(sk.public_key(), payment.secret),
            V3Spend::ScriptPath { .. } => panic!("expected key path"),
        }
    }

    /// NUT-00 Check 1 / Check 2: when `spend_info` is absent, empty, or holds
    /// only unknown forward-compatibility fields, nothing is reconstructed and
    /// Check 2 matches `receiver_keys` directly against `secret`.
    #[tokio::test]
    async fn receive_and_melt_accept_missing_or_unknown_only_spend_info_when_key_held() {
        use std::sync::Arc;

        use cdk_common::nut00::SpendInfo;

        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, MockMintConnector,
        };

        let wallet = create_test_wallet_with_mock(
            create_test_db().await,
            Arc::new(MockMintConnector::new()),
        )
        .await;
        let nut10 = core_nut10();
        let owner = SecretKey::generate();
        let other = SecretKey::generate();
        let unknown_only: SpendInfo = serde_json::from_str(r#"{"x-future":1}"#).unwrap();
        assert!(!unknown_only.has_known_fields());
        assert!(unknown_only.has_unknown_fields());

        for spend_info in [None, Some(SpendInfo::default()), Some(unknown_only)] {
            let mut proof = v3_proof(owner.public_key(), SpendInfo::default());
            proof.spend_info = spend_info;

            // Without the secret's key, Check 2 refuses.
            assert!(matches!(
                check_received_v3_proof(
                    &proof,
                    std::slice::from_ref(&other),
                    &[],
                    None,
                    None,
                    &nut10
                ),
                Err(Error::V3ProofNotSpendable)
            ));
            assert!(matches!(
                wallet
                    .resolve_v3_input_keys(
                        std::slice::from_ref(&proof),
                        std::slice::from_ref(&other)
                    )
                    .await,
                Err(Error::V3ProofNotSpendable)
            ));

            // With the secret's key, Check 2 accepts.
            match check_received_v3_proof(
                &proof,
                &[other.clone(), owner.clone()],
                &[],
                None,
                None,
                &nut10,
            )
            .unwrap()
            {
                V3Spend::KeyPath(sk) => assert_eq!(sk.public_key(), owner.public_key()),
                V3Spend::ScriptPath { .. } => panic!("expected key path"),
            }
            let resolved = wallet
                .resolve_v3_input_keys(
                    std::slice::from_ref(&proof),
                    &[other.clone(), owner.clone()],
                )
                .await
                .unwrap();
            assert_eq!(resolved.get(&owner.public_key()), Some(&owner));
        }
    }

    /// NUT-10 Check 2: script-path leaf selection skips leaves whose type is
    /// not advertised in the mint's NUT-06 `"10": { "leaves": [...] }`.
    #[test]
    fn script_path_filters_leaves_by_mint_nut10_support() {
        use cdk_common::nuts::nut10::nutroot::internal_key::nums_h;
        use cdk_common::nuts::nut10::nutroot::LeafType;
        use cdk_common::nuts::nut18::NutrootOption;
        use cdk_common::nuts::Nut10Settings;

        let alice = SecretKey::generate();
        let threshold = Leaf::Threshold {
            n: 1,
            keys: vec![alice.public_key()],
        };
        let open_after = Leaf::After {
            n: 1,
            keys: vec![alice.public_key()],
            time: 0,
        };
        let request = NutrootOption {
            k: nums_h(),
            l: Some(vec![
                threshold.to_leaf_bytes().unwrap(),
                open_after.to_leaf_bytes().unwrap(),
            ]),
            b: None,
        };
        let payment = request
            .pay(&SecretKey::generate(), &SecretKey::generate())
            .unwrap();
        let proof = v3_proof(payment.secret, payment.spend_info);

        // Mint advertises only `after` (0002), not `threshold` (0001): must skip
        // the first leaf and select `after`.
        let only_after = Nut10Settings {
            supported: true,
            leaves: vec![LeafType::After.signal()],
        };
        match check_received_v3_proof(
            &proof,
            std::slice::from_ref(&alice),
            &[],
            None,
            Some(&[]),
            &only_after,
        )
        .unwrap()
        {
            V3Spend::ScriptPath { witness, .. } => {
                assert_eq!(witness.leaf.unwrap().parse_known().unwrap(), open_after);
            }
            V3Spend::KeyPath(_) => panic!("expected script path"),
        }

        // Mint advertises neither leaf type: Check 2 must fail locally.
        let none_supported = Nut10Settings {
            supported: true,
            leaves: vec![LeafType::Hashlock.signal()],
        };
        assert!(matches!(
            check_received_v3_proof(
                &proof,
                std::slice::from_ref(&alice),
                &[],
                None,
                Some(&[]),
                &none_supported,
            ),
            Err(Error::V3ProofNotSpendable)
        ));
    }

    /// NUT-XX: wallet selects and statelessly signs a version `0x01` SHRINCS leaf
    /// when the mint advertises `0101` and the caller provides the SHRINCS secret key.
    #[tokio::test]
    async fn wallet_selects_and_signs_shrincs_v1_script_path() {
        use std::sync::Arc;

        use cdk_common::nuts::nut10::nutroot::internal_key::nums_h;
        use cdk_common::nuts::nut10::nutroot::{
            shrincs_keygen, LeafType, LeafVersion, SHRINCS_NUT13_SF_STRUCTURE,
        };
        use cdk_common::nuts::nut18::NutrootOption;
        use cdk_common::nuts::{Nut10Settings, PreMintSecrets};
        use cdk_common::secret::Secret;

        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, MockMintConnector,
        };

        let wallet = create_test_wallet_with_mock(
            create_test_db().await,
            Arc::new(MockMintConnector::new()),
        )
        .await;
        let (sk, pk) = shrincs_keygen(&[0x33; 48], SHRINCS_NUT13_SF_STRUCTURE).unwrap();
        let leaf = Leaf::ShrincsThreshold {
            n: 1,
            keys: vec![pk],
        };
        let request = NutrootOption {
            k: nums_h(),
            l: Some(vec![leaf.to_leaf_bytes().unwrap()]),
            b: None,
        };
        let payment = request
            .pay(&SecretKey::generate(), &SecretKey::generate())
            .unwrap();
        let proof = v3_proof(payment.secret, payment.spend_info);

        // Mint does not advertise `0101`: Check 2 must refuse.
        let v0_only = core_nut10();
        assert!(matches!(
            check_received_v3_proof(
                &proof,
                &[],
                std::slice::from_ref(&sk),
                None,
                Some(&[]),
                &v0_only
            ),
            Err(Error::V3ProofNotSpendable)
        ));

        // Mint advertises `0101`: Check 2 selects the SHRINCS script path and signing produces a valid witness.
        let with_v1 = Nut10Settings {
            supported: true,
            leaves: vec![LeafType::Threshold.signal_for(LeafVersion::V1)],
        };
        let spend = check_received_v3_proof(
            &proof,
            &[],
            std::slice::from_ref(&sk),
            None,
            Some(&[]),
            &with_v1,
        )
        .unwrap();

        let outputs = PreMintSecrets::from_secrets(
            proof.keyset_id,
            vec![crate::Amount::from(1)],
            vec![Secret::generate_v3().0],
        )
        .unwrap()
        .blinded_messages();
        let mut swap = cdk_common::SwapRequest::new(vec![proof.clone()], outputs);
        let mut received = V3Spends::new();
        received.insert(payment.secret, spend);
        wallet.sign_v3_swap(&mut swap, &received).await.unwrap();
        let tx = swap.transaction().unwrap();
        verify_proof_input(&tx, 0, &swap.inputs()[0], unix_time()).unwrap();
    }
}
