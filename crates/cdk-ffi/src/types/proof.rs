//! Proof-related FFI types

use std::fmt;
use std::str::FromStr;

use cdk::nuts::State as CdkState;
use serde::{Deserialize, Serialize};

use super::amount::{Amount, CurrencyUnit};
use super::mint::MintUrl;
use crate::error::FfiError;

/// FFI-compatible Proof state
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
pub enum ProofState {
    Unspent,
    Pending,
    Spent,
    Reserved,
    PendingSpent,
}

impl From<CdkState> for ProofState {
    fn from(state: CdkState) -> Self {
        match state {
            CdkState::Unspent => ProofState::Unspent,
            CdkState::Pending => ProofState::Pending,
            CdkState::Spent => ProofState::Spent,
            CdkState::Reserved => ProofState::Reserved,
            CdkState::PendingSpent => ProofState::PendingSpent,
        }
    }
}

impl From<ProofState> for CdkState {
    fn from(state: ProofState) -> Self {
        match state {
            ProofState::Unspent => CdkState::Unspent,
            ProofState::Pending => CdkState::Pending,
            ProofState::Spent => CdkState::Spent,
            ProofState::Reserved => CdkState::Reserved,
            ProofState::PendingSpent => CdkState::PendingSpent,
        }
    }
}

/// FFI-compatible Proof
#[derive(Clone, Serialize, Deserialize, uniffi::Record)]
pub struct Proof {
    /// Standalone NUT-501 proof, encoded as lowercase hex.
    pub c_pq: Option<String>,
    /// Proof amount
    pub amount: Amount,
    /// Secret (as string)
    pub secret: String,
    /// Unblinded signature C (as hex string)
    pub c: String,
    /// Keyset ID (as hex string)
    pub keyset_id: String,
    /// Optional witness
    pub witness: Option<Witness>,
    /// Optional DLEQ proof
    pub dleq: Option<ProofDleq>,
    /// Optional P2BK Ephemeral Public Key (NUT-28)
    pub p2pk_e: Option<String>,
    /// Spend info of a v3 proof, as NUT-00 JSON (`k`, `E`, `K`, `tree`, `u`)
    #[serde(default)]
    #[uniffi(default = None)]
    pub spend_info: Option<String>,
}

impl fmt::Debug for Proof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Proof")
            .field("amount", &self.amount)
            .field("secret", &"[REDACTED]")
            .field("c", &self.c)
            .field("keyset_id", &self.keyset_id)
            .field("witness", &self.witness)
            .field("dleq", &self.dleq)
            .field("p2pk_e", &self.p2pk_e)
            .field(
                "spend_info",
                &self.spend_info.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl From<cdk::nuts::Proof> for Proof {
    fn from(proof: cdk::nuts::Proof) -> Self {
        Self {
            c_pq: proof.c_pq.map(|p| cdk::util::hex::encode(p.to_storage())),
            amount: proof.amount.into(),
            secret: proof.secret.to_string(),
            c: proof.c.to_string(),
            keyset_id: proof.keyset_id.to_string(),
            witness: proof.witness.map(|w| w.into()),
            dleq: proof.dleq.map(|d| d.into()),
            p2pk_e: proof.p2pk_e.map(|p| p.to_string()),
            spend_info: to_json_field(proof.spend_info.as_ref()),
        }
    }
}

impl TryFrom<Proof> for cdk::nuts::Proof {
    type Error = FfiError;

    fn try_from(proof: Proof) -> Result<Self, Self::Error> {
        use std::str::FromStr;

        use cdk::nuts::Id;

        let keyset_id = Id::from_str(&proof.keyset_id)
            .map_err(|e| FfiError::internal(format!("Invalid keyset ID: {}", e)))?;
        let cdk_proof = Self {
            c_pq: proof
                .c_pq
                .map(|s| {
                    cdk::nuts::nut00::pq::TransferProof::from_storage(
                        cdk::util::hex::decode(s).map_err(|e| FfiError::internal(e.to_string()))?,
                    )
                    .map_err(FfiError::internal)
                })
                .transpose()?,
            amount: proof.amount.into(),
            secret: cdk::secret::Secret::from_str(&proof.secret)
                .map_err(|e| FfiError::internal(format!("Invalid secret: {}", e)))?,
            c: cdk::nuts::DhkePoint::from_hex_for_version(&proof.c, keyset_id.get_version())
                .map_err(|e| FfiError::internal(format!("Invalid DHKE point: {}", e)))?,
            keyset_id,
            witness: proof.witness.map(TryInto::try_into).transpose()?,
            dleq: proof.dleq.map(TryInto::try_into).transpose()?,
            p2pk_e: proof
                .p2pk_e
                .map(|p| cdk::nuts::PublicKey::from_str(&p))
                .transpose()
                .map_err(|e| FfiError::internal(format!("Invalid p2pk_e: {}", e)))?,
            spend_info: parse_json_field(proof.spend_info, "spend_info")?,
        };
        cdk_proof
            .ensure_dleq_allowed()
            .map_err(FfiError::internal)?;
        Ok(cdk_proof)
    }
}

/// Parse a JSON value passed across the FFI, naming the field on error
pub(crate) fn parse_json_field<T>(json: Option<String>, field: &str) -> Result<Option<T>, FfiError>
where
    T: serde::de::DeserializeOwned,
{
    json.map(|json| {
        serde_json::from_str(&json).map_err(|e| FfiError::internal(format!("Invalid {field}: {e}")))
    })
    .transpose()
}

/// Serialize a value as JSON for the FFI
pub(crate) fn to_json_field<T>(value: Option<&T>) -> Option<String>
where
    T: Serialize,
{
    value.and_then(|value| serde_json::to_string(value).ok())
}

/// Get the Y value (hash_to_curve of secret) for a proof
#[uniffi::export]
pub fn proof_y(proof: &Proof) -> Result<String, FfiError> {
    // Convert to CDK proof to calculate Y
    let cdk_proof: cdk::nuts::Proof = proof.clone().try_into()?;
    Ok(cdk_proof.y()?.to_string())
}

/// Check if proof is active with given keyset IDs
#[uniffi::export]
pub fn proof_is_active(proof: &Proof, active_keyset_ids: Vec<String>) -> bool {
    use cdk::nuts::Id;
    let ids: Vec<Id> = active_keyset_ids
        .into_iter()
        .filter_map(|id| Id::from_str(&id).ok())
        .collect();

    // A proof is active if its keyset_id is in the active list
    if let Ok(keyset_id) = Id::from_str(&proof.keyset_id) {
        ids.contains(&keyset_id)
    } else {
        false
    }
}

/// Check if proof has DLEQ proof
#[uniffi::export]
pub fn proof_has_dleq(proof: &Proof) -> bool {
    proof.dleq.is_some()
}

/// Verify HTLC witness on a proof
#[uniffi::export]
pub fn proof_verify_htlc(proof: &Proof) -> Result<(), FfiError> {
    let cdk_proof: cdk::nuts::Proof = proof.clone().try_into()?;
    cdk_proof.verify_htlc().map_err(FfiError::internal)
}

/// Verify the mint's signature on a proof using only the mint's public key
///
/// A proof from a secp256k1 keyset must carry a valid DLEQ proof. A proof from
/// a v3 (BLS12-381) keyset is verified with a pairing check and never carries
/// a DLEQ proof.
#[uniffi::export]
pub fn proof_verify_signature(
    proof: &Proof,
    mint_pubkey: super::keys::PublicKey,
) -> Result<(), FfiError> {
    let cdk_proof: cdk::nuts::Proof = proof.clone().try_into()?;
    let cdk_pubkey: cdk::nuts::MintPublicKey = mint_pubkey.try_into()?;
    cdk_proof
        .verify_signature(cdk_pubkey, cdk::nuts::LegacyDleq::Required)
        .map_err(FfiError::internal)
}

/// Verify DLEQ proof on a proof
///
/// Deprecated: use `proof_verify_signature` instead.
#[uniffi::export]
pub fn proof_verify_dleq(
    proof: &Proof,
    mint_pubkey: super::keys::PublicKey,
) -> Result<(), FfiError> {
    proof_verify_signature(proof, mint_pubkey)
}

/// Sign a P2PK proof with a secret key, returning a new signed proof
///
/// This is a low-level helper: it signs the proof's secret with exactly the key
/// you pass and appends the signature to the proof's witness. It does not look
/// at the proof's spending conditions, so a successful call does not mean the
/// proof is now spendable.
///
/// # P2BK (NUT-28) proofs
///
/// A proof that carries `p2pk_e` is locked to a blinded public key, so its
/// spending key is derived from the receiver's key, the ephemeral key and the
/// key's slot in the conditions. This helper does not do that derivation.
/// Passing the receiver's base key here signs with the wrong key, and the
/// signature will not verify against the blinded key. The caller must pass the
/// already-derived signing key.
///
/// To receive P2BK proofs without deriving anything yourself, put the base
/// key(s) in `ReceiveOptions.signing_keys` and receive through the wallet,
/// which derives the signing key per proof and signs for you.
#[uniffi::export]
pub fn proof_sign_p2pk(proof: Proof, secret_key_hex: String) -> Result<Proof, FfiError> {
    let mut cdk_proof: cdk::nuts::Proof = proof.try_into()?;
    let secret_key = cdk::nuts::SecretKey::from_hex(&secret_key_hex)
        .map_err(|e| FfiError::internal(format!("Invalid secret key: {}", e)))?;

    cdk_proof
        .sign_p2pk(secret_key)
        .map_err(FfiError::internal)?;

    Ok(cdk_proof.into())
}

/// FFI-compatible Proofs (vector of Proof)
pub type Proofs = Vec<Proof>;

/// FFI-compatible DLEQ proof for proofs
#[derive(Clone, Serialize, Deserialize, uniffi::Record)]
pub struct ProofDleq {
    /// e value (hex-encoded SecretKey)
    pub e: String,
    /// s value (hex-encoded SecretKey)
    pub s: String,
    /// r value - blinding factor (hex-encoded SecretKey)
    pub r: String,
}

impl fmt::Debug for ProofDleq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProofDleq")
            .field("e", &"[REDACTED]")
            .field("s", &"[REDACTED]")
            .field("r", &"[REDACTED]")
            .finish()
    }
}

/// FFI-compatible DLEQ proof for blind signatures
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct BlindSignatureDleq {
    /// e value (hex-encoded SecretKey)
    pub e: String,
    /// s value (hex-encoded SecretKey)
    pub s: String,
}

impl From<cdk::nuts::ProofDleq> for ProofDleq {
    fn from(dleq: cdk::nuts::ProofDleq) -> Self {
        Self {
            e: dleq.e.to_secret_hex(),
            s: dleq.s.to_secret_hex(),
            r: dleq.r.to_secret_hex(),
        }
    }
}

impl TryFrom<ProofDleq> for cdk::nuts::ProofDleq {
    type Error = FfiError;

    fn try_from(dleq: ProofDleq) -> Result<Self, Self::Error> {
        Ok(Self {
            e: cdk::nuts::SecretKey::from_hex(&dleq.e)
                .map_err(|e| FfiError::internal(format!("Invalid dleq e: {}", e)))?,
            s: cdk::nuts::SecretKey::from_hex(&dleq.s)
                .map_err(|e| FfiError::internal(format!("Invalid dleq s: {}", e)))?,
            r: cdk::nuts::BlindingFactor::from_hex(&dleq.r)
                .map_err(|e| FfiError::internal(format!("Invalid dleq r: {}", e)))?,
        })
    }
}

impl From<cdk::nuts::BlindSignatureDleq> for BlindSignatureDleq {
    fn from(dleq: cdk::nuts::BlindSignatureDleq) -> Self {
        Self {
            e: dleq.e.to_secret_hex(),
            s: dleq.s.to_secret_hex(),
        }
    }
}

impl TryFrom<BlindSignatureDleq> for cdk::nuts::BlindSignatureDleq {
    type Error = FfiError;

    fn try_from(dleq: BlindSignatureDleq) -> Result<Self, Self::Error> {
        Ok(Self {
            e: cdk::nuts::SecretKey::from_hex(&dleq.e).map_err(|e| {
                FfiError::internal(format!("Invalid blind signature dleq e: {}", e))
            })?,
            s: cdk::nuts::SecretKey::from_hex(&dleq.s).map_err(|e| {
                FfiError::internal(format!("Invalid blind signature dleq s: {}", e))
            })?,
        })
    }
}

/// Helper function to calculate total amount of proofs
#[uniffi::export]
pub fn proofs_total_amount(proofs: &Proofs) -> Result<Amount, FfiError> {
    let cdk_proofs: Result<Vec<cdk::nuts::Proof>, _> =
        proofs.iter().map(|p| p.clone().try_into()).collect();
    let cdk_proofs = cdk_proofs?;
    use cdk::nuts::ProofsMethods;
    Ok(cdk_proofs.total_amount()?.into())
}

/// FFI-compatible Conditions (for spending conditions)
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct Conditions {
    /// Unix locktime after which refund keys can be used
    pub locktime: Option<u64>,
    /// Additional Public keys (as hex strings)
    pub pubkeys: Vec<String>,
    /// Refund keys (as hex strings)
    pub refund_keys: Vec<String>,
    /// Number of signatures required (default 1)
    pub num_sigs: Option<u64>,
    /// Signature flag (0 = SigInputs, 1 = SigAll)
    pub sig_flag: u8,
    /// Number of refund signatures required (default 1)
    pub num_sigs_refund: Option<u64>,
}

impl From<cdk::nuts::nut10::Conditions> for Conditions {
    fn from(conditions: cdk::nuts::nut10::Conditions) -> Self {
        Self {
            locktime: conditions.locktime,
            pubkeys: conditions
                .pubkeys
                .unwrap_or_default()
                .into_iter()
                .map(|p| p.to_string())
                .collect(),
            refund_keys: conditions
                .refund_keys
                .unwrap_or_default()
                .into_iter()
                .map(|p| p.to_string())
                .collect(),
            num_sigs: conditions.num_sigs,
            sig_flag: match conditions.sig_flag {
                cdk::nuts::nut11::SigFlag::SigInputs => 0,
                cdk::nuts::nut11::SigFlag::SigAll => 1,
            },
            num_sigs_refund: conditions.num_sigs_refund,
        }
    }
}

impl TryFrom<Conditions> for cdk::nuts::nut10::Conditions {
    type Error = FfiError;

    fn try_from(conditions: Conditions) -> Result<Self, Self::Error> {
        let pubkeys = if conditions.pubkeys.is_empty() {
            None
        } else {
            Some(
                conditions
                    .pubkeys
                    .into_iter()
                    .map(|s| {
                        s.parse()
                            .map_err(|e| FfiError::internal(format!("Invalid pubkey: {}", e)))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )
        };

        let refund_keys = if conditions.refund_keys.is_empty() {
            None
        } else {
            Some(
                conditions
                    .refund_keys
                    .into_iter()
                    .map(|s| {
                        s.parse()
                            .map_err(|e| FfiError::internal(format!("Invalid refund key: {}", e)))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )
        };

        let sig_flag = match conditions.sig_flag {
            0 => cdk::nuts::nut11::SigFlag::SigInputs,
            1 => cdk::nuts::nut11::SigFlag::SigAll,
            _ => return Err(FfiError::internal("Invalid sig_flag value")),
        };

        Ok(Self {
            locktime: conditions.locktime,
            pubkeys,
            refund_keys,
            num_sigs: conditions.num_sigs,
            sig_flag,
            num_sigs_refund: conditions.num_sigs_refund,
        })
    }
}

impl Conditions {
    /// Convert Conditions to JSON string
    pub fn to_json(&self) -> Result<String, FfiError> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Decode Conditions from JSON string
#[uniffi::export]
pub fn decode_conditions(json: String) -> Result<Conditions, FfiError> {
    Ok(serde_json::from_str(&json)?)
}

/// Encode Conditions to JSON string
#[uniffi::export]
pub fn encode_conditions(conditions: Conditions) -> Result<String, FfiError> {
    Ok(serde_json::to_string(&conditions)?)
}

/// FFI-compatible Witness
#[derive(Clone, Serialize, Deserialize, uniffi::Enum)]
pub enum Witness {
    /// P2PK Witness
    P2PK {
        /// Signatures
        signatures: Vec<String>,
    },
    /// HTLC Witness
    HTLC {
        /// Preimage
        preimage: String,
        /// Optional signatures
        signatures: Option<Vec<String>>,
    },
    /// Nutroot witness of a v3 proof
    Nutroot {
        /// The serialized witness JSON
        witness: String,
    },
}

impl fmt::Debug for Witness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::P2PK { signatures } => f
                .debug_struct("P2PK")
                .field("signatures", signatures)
                .finish(),
            Self::HTLC {
                preimage: _,
                signatures,
            } => f
                .debug_struct("HTLC")
                .field("preimage", &"[REDACTED]")
                .field("signatures", signatures)
                .finish(),
            Self::Nutroot { .. } => f
                .debug_struct("Nutroot")
                .field("witness", &"[REDACTED]")
                .finish(),
        }
    }
}

impl From<cdk::nuts::Witness> for Witness {
    fn from(witness: cdk::nuts::Witness) -> Self {
        match witness {
            cdk::nuts::Witness::P2PKWitness(p2pk) => Self::P2PK {
                signatures: p2pk.signatures,
            },
            cdk::nuts::Witness::HTLCWitness(htlc) => Self::HTLC {
                preimage: htlc.preimage,
                signatures: htlc.signatures,
            },
            cdk::nuts::Witness::Nutroot(witness) => Self::Nutroot {
                witness: witness.to_string(),
            },
        }
    }
}

impl TryFrom<Witness> for cdk::nuts::Witness {
    type Error = FfiError;

    fn try_from(witness: Witness) -> Result<Self, Self::Error> {
        Ok(match witness {
            Witness::P2PK { signatures } => {
                Self::P2PKWitness(cdk::nuts::nut11::P2PKWitness { signatures })
            }
            Witness::HTLC {
                preimage,
                signatures,
            } => Self::HTLCWitness(cdk::nuts::nut14::HTLCWitness {
                preimage,
                signatures,
            }),
            Witness::Nutroot { witness } => Self::Nutroot(
                cdk::nuts::nut10::nutroot::RawNutrootWitness::new(witness)
                    .map_err(|e| FfiError::internal(format!("Invalid nutroot witness: {e}")))?,
            ),
        })
    }
}

/// FFI-compatible SpendingConditions
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Enum)]
pub enum SpendingConditions {
    /// P2PK (Pay to Public Key) conditions
    P2PK {
        /// The public key (as hex string)
        pubkey: String,
        /// Additional conditions
        conditions: Option<Conditions>,
    },
    /// HTLC (Hash Time Locked Contract) conditions
    HTLC {
        /// Hash of the preimage (as hex string)
        hash: String,
        /// Additional conditions
        conditions: Option<Conditions>,
    },
}

impl From<cdk::nuts::SpendingConditions> for SpendingConditions {
    fn from(spending_conditions: cdk::nuts::SpendingConditions) -> Self {
        match spending_conditions {
            cdk::nuts::SpendingConditions::P2PKConditions { data, conditions } => Self::P2PK {
                pubkey: data.to_string(),
                conditions: conditions.map(Into::into),
            },
            cdk::nuts::SpendingConditions::HTLCConditions { data, conditions } => Self::HTLC {
                hash: data.to_string(),
                conditions: conditions.map(Into::into),
            },
        }
    }
}

impl TryFrom<SpendingConditions> for cdk::nuts::SpendingConditions {
    type Error = FfiError;

    fn try_from(spending_conditions: SpendingConditions) -> Result<Self, Self::Error> {
        match spending_conditions {
            SpendingConditions::P2PK { pubkey, conditions } => {
                let pubkey = pubkey
                    .parse()
                    .map_err(|e| FfiError::internal(format!("Invalid pubkey: {}", e)))?;
                let conditions = conditions.map(|c| c.try_into()).transpose()?;
                Ok(Self::P2PKConditions {
                    data: pubkey,
                    conditions,
                })
            }
            SpendingConditions::HTLC { hash, conditions } => {
                let hash = hash
                    .parse()
                    .map_err(|e| FfiError::internal(format!("Invalid hash: {}", e)))?;
                let conditions = conditions.map(|c| c.try_into()).transpose()?;
                Ok(Self::HTLCConditions {
                    data: hash,
                    conditions,
                })
            }
        }
    }
}

/// FFI-compatible ProofInfo
#[derive(Debug, Clone, uniffi::Record)]
pub struct ProofInfo {
    /// Proof
    pub proof: Proof,
    /// Y value (hash_to_curve of secret)
    pub y: super::keys::PublicKey,
    /// Mint URL
    pub mint_url: MintUrl,
    /// Proof state
    pub state: ProofState,
    /// Proof Spending Conditions
    pub spending_condition: Option<SpendingConditions>,
    /// Currency unit
    pub unit: CurrencyUnit,
    /// NUT-13 derivation index for deterministic proofs, if known.
    ///
    /// Wallet-internal metadata used to prefer older deterministic proofs
    /// during coin selection. Custom database implementations may persist
    /// this field; leaving it unset keeps legacy selection behavior.
    #[uniffi(default)]
    pub derivation_index: Option<u32>,
    /// Operation ID that is using/spending this proof
    pub used_by_operation: Option<String>,
    /// Operation ID that created this proof
    pub created_by_operation: Option<String>,
}

impl From<cdk::types::ProofInfo> for ProofInfo {
    fn from(info: cdk::types::ProofInfo) -> Self {
        Self {
            proof: info.proof.into(),
            y: info.y.into(),
            mint_url: info.mint_url.into(),
            state: info.state.into(),
            spending_condition: info.spending_condition.map(Into::into),
            unit: info.unit.into(),
            derivation_index: info.derivation_index,
            used_by_operation: info.used_by_operation.map(|u| u.to_string()),
            created_by_operation: info.created_by_operation.map(|u| u.to_string()),
        }
    }
}

impl TryFrom<ProofInfo> for cdk::types::ProofInfo {
    type Error = FfiError;

    fn try_from(info: ProofInfo) -> Result<Self, Self::Error> {
        Ok(Self {
            proof: info.proof.try_into()?,
            y: info.y.try_into()?,
            mint_url: info.mint_url.try_into()?,
            state: info.state.into(),
            spending_condition: info.spending_condition.map(TryInto::try_into).transpose()?,
            unit: info.unit.into(),
            derivation_index: info.derivation_index,
            used_by_operation: info
                .used_by_operation
                .map(|id| uuid::Uuid::parse_str(&id))
                .transpose()
                .map_err(FfiError::internal)?,
            created_by_operation: info
                .created_by_operation
                .map(|id| uuid::Uuid::parse_str(&id))
                .transpose()
                .map_err(FfiError::internal)?,
        })
    }
}

/// Decode ProofInfo from JSON string
#[uniffi::export]
pub fn decode_proof_info(json: String) -> Result<ProofInfo, FfiError> {
    let info: cdk::types::ProofInfo = serde_json::from_str(&json)?;
    Ok(info.into())
}

/// Encode ProofInfo to JSON string
#[uniffi::export]
pub fn encode_proof_info(info: ProofInfo) -> Result<String, FfiError> {
    let cdk_info: cdk::types::ProofInfo = info.try_into()?;
    Ok(serde_json::to_string(&cdk_info)?)
}

/// FFI-compatible ProofStateUpdate
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct ProofStateUpdate {
    /// Y value (hash_to_curve of secret)
    pub y: String,
    /// Current state
    pub state: ProofState,
    /// Optional witness data
    pub witness: Option<Witness>,
    /// Input digest the witness signed, as hex (v3 proofs only)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub input_digest: Option<String>,
}

impl From<cdk::nuts::nut07::ProofState> for ProofStateUpdate {
    fn from(proof_state: cdk::nuts::nut07::ProofState) -> Self {
        Self {
            y: proof_state.y.to_string(),
            state: proof_state.state.into(),
            witness: proof_state.witness.map(Into::into),
            input_digest: proof_state.input_digest.map(cdk::util::hex::encode),
        }
    }
}

impl ProofStateUpdate {
    /// Convert ProofStateUpdate to JSON string
    pub fn to_json(&self) -> Result<String, FfiError> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Decode ProofStateUpdate from JSON string
#[uniffi::export]
pub fn decode_proof_state_update(json: String) -> Result<ProofStateUpdate, FfiError> {
    Ok(serde_json::from_str(&json)?)
}

/// Encode ProofStateUpdate to JSON string
#[uniffi::export]
pub fn encode_proof_state_update(update: ProofStateUpdate) -> Result<String, FfiError> {
    Ok(serde_json::to_string(&update)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn htlc_witness_debug_redacts_preimage() {
        let secret = "htlc-witness-preimage";
        let witness = Witness::HTLC {
            preimage: secret.to_string(),
            signatures: Some(vec!["public-signature".to_string()]),
        };

        let debug = format!("{witness:?}");

        assert!(debug.contains("public-signature"));
        assert!(!debug.contains(secret));
        assert!(debug.contains("preimage: \"[REDACTED]\""));
    }

    #[test]
    fn proof_state_update_debug_redacts_htlc_preimage() {
        let secret = "htlc-preimage-that-authorizes-spending";
        let proof_state = cdk::nuts::nut07::ProofState {
            y: cdk::nuts::SecretKey::generate().public_key().into(),
            state: CdkState::Spent,
            witness: Some(cdk::nuts::Witness::HTLCWitness(
                cdk::nuts::nut14::HTLCWitness {
                    preimage: secret.to_string(),
                    signatures: Some(vec!["public-signature".to_string()]),
                },
            )),
            input_digest: None,
        };

        let update: ProofStateUpdate = proof_state.into();
        match update.witness.as_ref() {
            Some(Witness::HTLC {
                preimage,
                signatures,
            }) => {
                assert_eq!(preimage, secret);
                assert_eq!(signatures, &Some(vec!["public-signature".to_string()]));
            }
            witness => panic!("expected HTLC witness, got {witness:?}"),
        }

        let debug = format!("{update:?}");

        assert!(debug.contains("public-signature"));
        assert!(!debug.contains(secret));
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn proof_state_update_keeps_v3_witness_and_input_digest() {
        let raw = cdk::nuts::nut10::nutroot::NutrootWitness::key_path(
            cdk::nuts::nut10::nutroot::sign_digest(&cdk::nuts::SecretKey::generate(), &[1u8; 32]),
        )
        .to_string();
        let digest = [7u8; 32];
        let proof_state = cdk::nuts::nut07::ProofState {
            y: cdk::nuts::nut01::BlsG1PublicKey::hash_to_curve(b"y").into(),
            state: CdkState::Spent,
            witness: Some(cdk::nuts::Witness::Nutroot(
                cdk::nuts::nut10::nutroot::RawNutrootWitness::new(raw.clone()).expect("witness"),
            )),
            input_digest: Some(digest),
        };

        let update: ProofStateUpdate = proof_state.into();
        assert_eq!(
            update.input_digest.as_deref(),
            Some(cdk::util::hex::encode(digest).as_str())
        );
        match update.witness.as_ref() {
            Some(Witness::Nutroot { witness }) => assert_eq!(witness, &raw),
            witness => panic!("expected nutroot witness, got {witness:?}"),
        }

        let json = encode_proof_state_update(update.clone()).expect("encode");
        assert!(json.contains("input_digest"));
        let decoded = decode_proof_state_update(json).expect("decode");
        assert_eq!(decoded.input_digest, update.input_digest);
        match decoded.witness {
            Some(Witness::Nutroot { witness }) => assert_eq!(witness, raw),
            witness => panic!("expected nutroot witness, got {witness:?}"),
        }

        // JSON from before the digest was exported still decodes.
        let legacy = r#"{"y":"02","state":"Unspent","witness":null}"#;
        let decoded = decode_proof_state_update(legacy.to_string()).expect("decode legacy");
        assert!(decoded.input_digest.is_none());
    }

    #[test]
    fn proof_debug_redacts_spending_secret_and_dleq_scalars() {
        let proof = Proof {
            c_pq: None,
            amount: Amount::new(1),
            secret: "spendable-proof-secret".to_string(),
            c: "public-signature".to_string(),
            keyset_id: "public-keyset-id".to_string(),
            witness: None,
            dleq: Some(ProofDleq {
                e: "dleq-e-scalar".to_string(),
                s: "dleq-s-scalar".to_string(),
                r: "secret-blinding-factor".to_string(),
            }),
            p2pk_e: None,
            spend_info: None,
        };

        let debug = format!("{proof:?}");

        assert!(debug.contains("public-signature"));
        assert!(debug.contains("public-keyset-id"));
        assert!(!debug.contains("spendable-proof-secret"));
        assert!(!debug.contains("dleq-e-scalar"));
        assert!(!debug.contains("dleq-s-scalar"));
        assert!(!debug.contains("secret-blinding-factor"));
    }

    #[test]
    fn v3_proof_try_from_rejects_dleq() {
        let bls_point = cdk::nuts::nut01::BlsG1PublicKey::hash_to_curve(b"ffi-v3-proof");
        let v3_id = format!("02{}", "11".repeat(32));
        let (v3_secret, _) = cdk::secret::Secret::generate_v3();

        let proof_without_dleq = Proof {
            c_pq: None,
            amount: Amount::new(1),
            secret: v3_secret.to_string(),
            c: cdk::nuts::DhkePoint::from(bls_point).to_hex(),
            keyset_id: v3_id.clone(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        };
        assert!(cdk::nuts::Proof::try_from(proof_without_dleq.clone()).is_ok());

        let scalar = cdk::nuts::SecretKey::generate().to_secret_hex();
        let proof_with_dleq = Proof {
            dleq: Some(ProofDleq {
                e: scalar.clone(),
                s: scalar.clone(),
                r: scalar,
            }),
            ..proof_without_dleq
        };
        assert!(cdk::nuts::Proof::try_from(proof_with_dleq).is_err());
    }

    #[test]
    fn spend_info_round_trips_as_json() {
        let json = r#"{"k":"930c88ad9dc8531c147862d4ef9c0981200ff1f510c0a9e1c024db725a1d56c6"}"#;
        let proof = cdk::nuts::Proof {
            c_pq: None,
            amount: 8.into(),
            keyset_id: cdk::nuts::Id::from_bytes(&[[2u8].as_slice(), &[1; 32]].concat()).unwrap(),
            secret: cdk::secret::Secret::new(
                "0240c186f3e19f6f8cd00db81c5266d5c74ddca48ff848efd0e3e125b2846f30d9",
            ),
            c: cdk::nuts::nut01::BlsG1PublicKey::hash_to_curve(b"c").into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: Some(serde_json::from_str(json).unwrap()),
        };
        let ffi = Proof::from(proof.clone());
        assert_eq!(ffi.spend_info.as_deref(), Some(json));
        assert_eq!(cdk::nuts::Proof::try_from(ffi.clone()).unwrap(), proof);

        let mut bad = ffi;
        bad.spend_info = Some("{\"k\":\"00\"}".to_string());
        assert!(cdk::nuts::Proof::try_from(bad).is_err());
    }
}
