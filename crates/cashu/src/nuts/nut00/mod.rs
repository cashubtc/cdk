//! NUT-00: Notation and Models
//!
//! <https://github.com/cashubtc/nuts/blob/main/00.md>

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;
use std::string::FromUtf8Error;
use std::sync::Arc;

#[cfg(feature = "mint")]
use bitcoin::hashes::Hash as BitcoinHash;
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;

use super::nut02::{KeySetVersion, ShortKeysetId};
#[cfg(feature = "wallet")]
use super::nut10;
use super::nut10::nutroot::{NutrootWitness, RawNutrootWitness};
#[cfg(feature = "wallet")]
use crate::amount::FeeAndAmounts;
#[cfg(feature = "wallet")]
use crate::amount::SplitTarget;
#[cfg(feature = "wallet")]
use crate::dhke::blind_secret;
use crate::dhke::hash_secret_to_curve;
#[cfg(feature = "wallet")]
use crate::nuts::nut01::BlindingFactor;
use crate::nuts::nut01::{DhkePoint, ProofId, PublicKey};
use crate::nuts::nut11::{serde_p2pk_witness, P2PKWitness};
use crate::nuts::nut12::BlindSignatureDleq;
use crate::nuts::nut14::{serde_htlc_witness, HTLCWitness};
use crate::nuts::{Id, ProofDleq};
use crate::secret::Secret;
use crate::Amount;

pub mod pq;
pub mod spend_info;
pub mod tlv;
pub mod token;
pub mod transaction;
pub use spend_info::SpendInfo;
pub use token::{Token, TokenV3, TokenV4};
pub use transaction::{Transaction, TransactionInput, TransactionOutput};

/// List of [Proof]
pub type Proofs = Vec<Proof>;

/// Utility methods for [Proofs]
pub trait ProofsMethods {
    /// Count proofs by keyset
    fn count_by_keyset(&self) -> HashMap<Id, u64>;

    /// Sum proofs by keyset
    fn sum_by_keyset(&self) -> HashMap<Id, Amount>;

    /// Try to sum up the amounts of all [Proof]s
    fn total_amount(&self) -> Result<Amount, Error>;

    /// Try to fetch the pubkeys of all [Proof]s
    fn ys(&self) -> Result<Vec<ProofId>, Error>;

    /// Create a copy of proofs without dleqs
    fn without_dleqs(&self) -> Proofs;

    /// Create a copy of proofs without P2BK nonce
    fn without_p2pk_e(&self) -> Proofs;

    /// Create a copy of proofs without spend info, which is for tokens only
    /// and never goes to the mint
    fn without_spend_info(&self) -> Proofs;
}

impl ProofsMethods for Proofs {
    fn count_by_keyset(&self) -> HashMap<Id, u64> {
        count_by_keyset(self.iter())
    }

    fn sum_by_keyset(&self) -> HashMap<Id, Amount> {
        sum_by_keyset(self.iter())
    }

    fn total_amount(&self) -> Result<Amount, Error> {
        total_amount(self.iter())
    }

    fn ys(&self) -> Result<Vec<ProofId>, Error> {
        ys(self.iter())
    }

    fn without_dleqs(&self) -> Proofs {
        self.iter()
            .map(|p| {
                let mut p = p.clone();
                p.dleq = None;
                p
            })
            .collect()
    }

    fn without_p2pk_e(&self) -> Proofs {
        self.iter()
            .map(|p| {
                let mut p = p.clone();
                p.p2pk_e = None;
                p
            })
            .collect()
    }

    fn without_spend_info(&self) -> Proofs {
        self.iter()
            .map(|p| {
                let mut p = p.clone();
                p.spend_info = None;
                p
            })
            .collect()
    }
}

impl ProofsMethods for HashSet<Proof> {
    fn count_by_keyset(&self) -> HashMap<Id, u64> {
        count_by_keyset(self.iter())
    }

    fn sum_by_keyset(&self) -> HashMap<Id, Amount> {
        sum_by_keyset(self.iter())
    }

    fn total_amount(&self) -> Result<Amount, Error> {
        total_amount(self.iter())
    }

    fn ys(&self) -> Result<Vec<ProofId>, Error> {
        ys(self.iter())
    }

    fn without_dleqs(&self) -> Proofs {
        self.iter()
            .map(|p| {
                let mut p = p.clone();
                p.dleq = None;
                p
            })
            .collect()
    }

    fn without_p2pk_e(&self) -> Proofs {
        self.iter()
            .map(|p| {
                let mut p = p.clone();
                p.p2pk_e = None;
                p
            })
            .collect()
    }

    fn without_spend_info(&self) -> Proofs {
        self.iter()
            .map(|p| {
                let mut p = p.clone();
                p.spend_info = None;
                p
            })
            .collect()
    }
}

fn count_by_keyset<'a, I: Iterator<Item = &'a Proof>>(proofs: I) -> HashMap<Id, u64> {
    let mut counts = HashMap::new();
    for proof in proofs {
        *counts.entry(proof.keyset_id).or_insert(0) += 1;
    }
    counts
}

fn sum_by_keyset<'a, I: Iterator<Item = &'a Proof>>(proofs: I) -> HashMap<Id, Amount> {
    let mut sums = HashMap::new();
    for proof in proofs {
        *sums.entry(proof.keyset_id).or_insert(Amount::ZERO) += proof.amount;
    }
    sums
}

fn total_amount<'a, I: Iterator<Item = &'a Proof>>(proofs: I) -> Result<Amount, Error> {
    Amount::try_sum(proofs.map(|p| p.amount)).map_err(Into::into)
}

fn ys<'a, I: Iterator<Item = &'a Proof>>(proofs: I) -> Result<Vec<ProofId>, Error> {
    proofs.map(Proof::y).collect::<Result<Vec<ProofId>, _>>()
}

/// Strip wallet-only metadata (`dleq`, `p2pk_e`, and `spend_info`) from owned proofs in one pass
/// before sending them in a mint request.
pub(super) fn strip_wallet_metadata(mut proofs: Proofs) -> Proofs {
    for proof in &mut proofs {
        proof.dleq = None;
        proof.p2pk_e = None;
        proof.spend_info = None;
    }
    proofs
}

/// NUT00 Error
#[derive(Debug, Error)]
pub enum Error {
    /// Proofs required
    #[error("Proofs required in token")]
    ProofsRequired,
    /// Unsupported token
    #[error("Unsupported token")]
    UnsupportedToken,
    /// Unsupported token
    #[error("Unsupported unit")]
    UnsupportedUnit,
    /// Unsupported token
    #[error("Unsupported payment method")]
    UnsupportedPaymentMethod,
    /// More proofs than the receiver accepts
    #[error("Token contains {actual} proofs, maximum {max}")]
    TooManyProofs {
        /// Number of proofs across all groups
        actual: usize,
        /// Receiver limit
        max: usize,
    },
    /// Duplicate proofs in token
    #[error("Duplicate proofs in token")]
    DuplicateProofs,
    /// Random or blank outputs requested on a v3 keyset
    ///
    /// A v3 secret is a point whose private key spends the proof; these
    /// constructors keep no key, so their outputs would be unspendable.
    #[error("Random outputs are not supported on v3 keyset {0}")]
    RandomOutputsOnV3Keyset(Id),
    /// Serde Json error
    #[error(transparent)]
    SerdeJsonError(#[from] serde_json::Error),
    /// Utf8 parse error
    #[error(transparent)]
    Utf8ParseError(#[from] FromUtf8Error),
    /// Base64 error
    #[error(transparent)]
    Base64Error(#[from] bitcoin::base64::DecodeError),
    /// Ciborium deserialization error
    #[error(transparent)]
    CiboriumError(#[from] ciborium::de::Error<std::io::Error>),
    /// Ciborium serialization error
    #[error(transparent)]
    CiboriumSerError(#[from] ciborium::ser::Error<std::io::Error>),
    /// Amount Error
    #[error(transparent)]
    Amount(#[from] crate::amount::Error),
    /// Secret error
    #[error(transparent)]
    Secret(#[from] crate::secret::Error),
    /// DHKE error
    #[error(transparent)]
    DHKE(#[from] crate::dhke::Error),
    /// NUT10 error
    #[error(transparent)]
    NUT10(#[from] crate::nuts::nut10::Error),
    /// NUT11 error
    #[error(transparent)]
    NUT11(#[from] crate::nuts::nut11::Error),
    /// Short keyset id -> id error
    #[error(transparent)]
    NUT02(#[from] crate::nuts::nut02::Error),
    #[cfg(feature = "wallet")]
    #[error(transparent)]
    /// NUT28 P2BK error
    NUT28(#[from] crate::nuts::nut28::Error),
}

/// Blinded Message (also called `output`)
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct BlindedMessage {
    /// Amount
    ///
    /// The value for the requested [BlindSignature]
    pub amount: Amount,
    /// Keyset ID
    ///
    /// ID from which we expect a signature.
    #[serde(rename = "id")]
    pub keyset_id: Id,
    /// Blinded secret message (B_)
    ///
    /// The blinded secret message generated by the sender.
    #[serde(rename = "B_")]
    pub blinded_secret: DhkePoint,
    /// Witness
    ///
    /// <https://github.com/cashubtc/nuts/blob/main/11.md>
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness: Option<Witness>,
    /// V4 post-quantum blinded commitment.
    #[serde(rename = "B_pq", default, skip_serializing_if = "Option::is_none")]
    pub b_pq: Option<pq::Bytes<32>>,
}

impl<'de> Deserialize<'de> for BlindedMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct EncodedBlindedMessage {
            amount: Amount,
            #[serde(rename = "id")]
            keyset_id: Id,
            #[serde(rename = "B_")]
            blinded_secret: String,
            #[serde(default)]
            witness: Option<Witness>,
            #[serde(rename = "B_pq", default, deserialize_with = "pq::present")]
            b_pq: Option<pq::Bytes<32>>,
        }

        let encoded = EncodedBlindedMessage::deserialize(deserializer)?;
        let blinded_secret = DhkePoint::from_hex_for_version(
            encoded.blinded_secret,
            encoded.keyset_id.get_version(),
        )
        .map_err(serde::de::Error::custom)?;
        if encoded.b_pq.is_some() != (encoded.keyset_id.get_version() == KeySetVersion::Version03) {
            return Err(serde::de::Error::custom(
                "inconsistent NUT-501 signature fields",
            ));
        }
        Ok(Self {
            b_pq: encoded.b_pq,
            amount: encoded.amount,
            keyset_id: encoded.keyset_id,
            blinded_secret,
            witness: encoded.witness,
        })
    }
}

impl BlindedMessage {
    /// Compose new blinded message
    #[inline]
    pub fn new<P>(amount: Amount, keyset_id: Id, blinded_secret: P) -> Self
    where
        P: Into<DhkePoint>,
    {
        Self {
            b_pq: None,
            amount,
            keyset_id,
            blinded_secret: blinded_secret.into(),
            witness: None,
        }
    }

    /// Build an output and attach the independent commitment for V4 keysets.
    pub fn from_blinding(
        amount: Amount,
        id: Id,
        point: DhkePoint,
        secret: &Secret,
        r: &BlindingFactor,
    ) -> Result<Self, crate::dhke::Error> {
        let output = Self::new(amount, id, point);
        #[cfg(not(feature = "nut501"))]
        let _ = (secret, r);
        if id.get_version() == KeySetVersion::Version03 {
            #[cfg(feature = "nut501")]
            {
                let BlindingFactor::Hybrid(_, pq) = r else {
                    return Err(super::nut501::Error::Structure.into());
                };
                let x = secret
                    .v3_point()
                    .map_err(|_| super::nut501::Error::Structure)?
                    .to_bytes();
                let mut output = output;
                output.b_pq = Some(pq::Bytes(
                    vole_mole_cashu::blind(&x, pq.bytes()).map_err(super::nut501::Error::from)?,
                ));
                return Ok(output);
            }
            #[cfg(not(feature = "nut501"))]
            return Err(crate::dhke::Error::TokenNotVerified);
        }
        Ok(output)
    }

    /// Add witness
    #[inline]
    pub fn witness(&mut self, witness: Witness) {
        self.witness = Some(witness);
    }
}

/// Blind Signature (also called `promise`)
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlindSignature {
    /// Amount
    ///
    /// The value of the blinded token.
    pub amount: Amount,
    /// Keyset ID
    ///
    /// ID of the mint keys that signed the token.
    #[serde(rename = "id")]
    pub keyset_id: Id,
    /// Blinded signature (C_)
    ///
    /// The blinded signature on the secret message `B_` of [BlindedMessage].
    #[serde(rename = "C_")]
    pub c: DhkePoint,
    /// DLEQ Proof
    ///
    /// <https://github.com/cashubtc/nuts/blob/main/12.md>
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dleq: Option<BlindSignatureDleq>,
    /// V4 post-quantum issuance signature.
    #[serde(rename = "C_pq_", default, skip_serializing_if = "Option::is_none")]
    pub c_pq: Option<pq::Bytes<119>>,
    /// Original PQ commitment for atomic mint storage and exact restore.
    #[serde(skip)]
    pub issued_commitment: Option<pq::Bytes<32>>,
}

impl<'de> Deserialize<'de> for BlindSignature {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct EncodedBlindSignature {
            amount: Amount,
            #[serde(rename = "id")]
            keyset_id: Id,
            #[serde(rename = "C_")]
            c: String,
            #[serde(default)]
            dleq: Option<BlindSignatureDleq>,
            #[serde(rename = "C_pq_", default, deserialize_with = "pq::present")]
            c_pq: Option<pq::Bytes<119>>,
        }

        let encoded = EncodedBlindSignature::deserialize(deserializer)?;
        let c = DhkePoint::from_hex_for_version(encoded.c, encoded.keyset_id.get_version())
            .map_err(serde::de::Error::custom)?;
        if encoded.c_pq.is_some() != (encoded.keyset_id.get_version() == KeySetVersion::Version03) {
            return Err(serde::de::Error::custom(
                "inconsistent NUT-501 signature fields",
            ));
        }
        Ok(Self {
            issued_commitment: None,
            c_pq: encoded.c_pq,
            amount: encoded.amount,
            keyset_id: encoded.keyset_id,
            c,
            dleq: encoded.dleq,
        })
    }
}

impl Ord for BlindSignature {
    fn cmp(&self, other: &Self) -> Ordering {
        self.amount.cmp(&other.amount)
    }
}

impl PartialOrd for BlindSignature {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Witness
///
/// Pre-v3 witnesses deserialize by shape. A v3 (nutroot) key-path witness
/// has the same shape as a P2PK witness, so generic deserialization never
/// yields [`Witness::Nutroot`]: parse by keyset version with
/// [`Witness::from_value_for_version`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Witness {
    /// HTLC Witness
    #[serde(with = "serde_htlc_witness")]
    HTLCWitness(HTLCWitness),
    /// P2PK Witness
    #[serde(with = "serde_p2pk_witness")]
    P2PKWitness(P2PKWitness),
    /// Nutroot witness of a v3 proof, kept as received
    #[serde(skip_deserializing)]
    Nutroot(RawNutrootWitness),
}

impl From<NutrootWitness> for Witness {
    fn from(witness: NutrootWitness) -> Self {
        Self::Nutroot(witness.into())
    }
}

impl From<P2PKWitness> for Witness {
    fn from(witness: P2PKWitness) -> Self {
        Self::P2PKWitness(witness)
    }
}

impl From<HTLCWitness> for Witness {
    fn from(witness: HTLCWitness) -> Self {
        Self::HTLCWitness(witness)
    }
}

impl Witness {
    /// Parse a proof's `witness` value by its keyset version
    ///
    /// A v3 witness is a string holding a serialized [`NutrootWitness`];
    /// pre-v3 witnesses parse as P2PK or HTLC witnesses.
    pub fn from_value_for_version(
        value: serde_json::Value,
        version: KeySetVersion,
    ) -> Result<Self, serde_json::Error> {
        match version {
            KeySetVersion::Version00 | KeySetVersion::Version01 => serde_json::from_value(value),
            KeySetVersion::Version02 | KeySetVersion::Version03 => {
                Ok(Self::Nutroot(serde_json::from_value(value)?))
            }
        }
    }

    /// Parse a witness serialized with `serde_json::to_string(&witness)`
    /// (a JSON string) by its keyset version
    pub fn from_json_for_version(
        json: &str,
        version: KeySetVersion,
    ) -> Result<Self, serde_json::Error> {
        Self::from_value_for_version(serde_json::from_str(json)?, version)
    }

    /// Parse a stored witness of a proof in `keyset_id`
    ///
    /// Storage backends persist witnesses with `serde_json::to_string(&witness)`
    /// and must read them back by keyset version: generic deserialization
    /// misreads a v3 witness as a P2PK witness.
    pub fn from_stored_json(json: &str, keyset_id: &Id) -> Result<Self, serde_json::Error> {
        Self::from_json_for_version(json, keyset_id.get_version())
    }

    /// Add signatures to [`Witness`]
    ///
    /// Not supported for nutroot witnesses, whose signatures are typed:
    /// build a [`NutrootWitness`] instead.
    pub fn add_signatures(&mut self, signatures: Vec<String>) {
        match self {
            Self::P2PKWitness(p2pk_witness) => p2pk_witness.signatures.extend(signatures),
            Self::HTLCWitness(htlc_witness) => match &mut htlc_witness.signatures {
                Some(sigs) => sigs.extend(signatures),
                None => htlc_witness.signatures = Some(signatures),
            },
            Self::Nutroot(_) => {
                tracing::warn!("Cannot add untyped signatures to a nutroot witness");
            }
        }
    }

    /// Get signatures on [`Witness`]
    pub fn signatures(&self) -> Option<Vec<String>> {
        match self {
            Self::P2PKWitness(witness) => Some(witness.signatures.clone()),
            Self::HTLCWitness(witness) => witness.signatures.clone(),
            Self::Nutroot(witness) => witness
                .parse()
                .ok()
                .map(|witness| witness.signatures.iter().map(ToString::to_string).collect()),
        }
    }

    /// Get preimage from [`Witness`]
    pub fn preimage(&self) -> Option<String> {
        match self {
            Self::P2PKWitness(_witness) => None,
            Self::HTLCWitness(witness) => Some(witness.preimage.clone()),
            Self::Nutroot(witness) => witness
                .parse()
                .ok()
                .and_then(|witness| witness.preimage)
                .map(crate::util::hex::encode),
        }
    }

    /// The nutroot witness, if this is one
    pub fn as_nutroot(&self) -> Option<&RawNutrootWitness> {
        match self {
            Self::Nutroot(witness) => Some(witness),
            _ => None,
        }
    }
}

impl std::fmt::Display for Witness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            serde_json::to_string(self).map_err(|_| std::fmt::Error)?
        )
    }
}

/// Proofs
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Proof {
    /// Amount
    pub amount: Amount,
    /// `Keyset id`
    #[serde(rename = "id")]
    pub keyset_id: Id,
    /// Secret message
    pub secret: Secret,
    /// Unblinded signature
    #[serde(rename = "C")]
    pub c: DhkePoint,
    /// Witness
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness: Option<Witness>,
    /// DLEQ Proof
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dleq: Option<ProofDleq>,
    /// P2BK Ephemeral Public Key (NUT-28)
    /// Used for Pay-to-Blinded-Key privacy feature
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p2pk_e: Option<PublicKey>,
    /// Spend info of a v3 proof, carried in tokens (NUT-00)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_info: Option<SpendInfo>,
    /// V4 standalone transfer proof. An indexed aggregate may cover this input instead.
    #[serde(rename = "C_pq", default, skip_serializing_if = "pq::omit_standalone")]
    pub c_pq: Option<pq::TransferProof>,
}

impl<'de> Deserialize<'de> for Proof {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct EncodedProof {
            amount: Amount,
            #[serde(rename = "id")]
            keyset_id: Id,
            secret: Secret,
            #[serde(rename = "C")]
            c: String,
            #[serde(default)]
            witness: Option<serde_json::Value>,
            #[serde(default)]
            dleq: Option<ProofDleq>,
            #[serde(default)]
            p2pk_e: Option<PublicKey>,
            #[serde(default)]
            spend_info: Option<serde_json::Value>,
            #[serde(rename = "C_pq", default, deserialize_with = "pq::present")]
            c_pq: Option<pq::TransferProof>,
        }

        let encoded = EncodedProof::deserialize(deserializer)?;
        let version = encoded.keyset_id.get_version();
        let c = DhkePoint::from_hex_for_version(encoded.c, version)
            .map_err(serde::de::Error::custom)?;
        let witness = encoded
            .witness
            .filter(|value| !value.is_null())
            .map(|value| Witness::from_value_for_version(value, version))
            .transpose()
            .map_err(serde::de::Error::custom)?;
        let spend_info = match version {
            KeySetVersion::Version02 | KeySetVersion::Version03 => encoded
                .spend_info
                .filter(|value| !value.is_null())
                .map(serde_json::from_value::<SpendInfo>)
                .transpose()
                .map_err(serde::de::Error::custom)?,
            KeySetVersion::Version00 | KeySetVersion::Version01 => None,
        };
        if (encoded.c_pq.is_some() && version != KeySetVersion::Version03)
            || (version == KeySetVersion::Version03 && encoded.dleq.is_some())
        {
            return Err(serde::de::Error::custom(
                "inconsistent NUT-501 signature fields",
            ));
        }
        Ok(Self {
            c_pq: encoded.c_pq,
            amount: encoded.amount,
            keyset_id: encoded.keyset_id,
            secret: encoded.secret,
            c,
            witness,
            dleq: encoded.dleq,
            p2pk_e: encoded.p2pk_e,
            spend_info,
        })
    }
}

impl Proof {
    /// Create new [`Proof`]
    pub fn new<P>(amount: Amount, keyset_id: Id, secret: Secret, c: P) -> Self
    where
        P: Into<DhkePoint>,
    {
        Proof {
            c_pq: None,
            amount,
            keyset_id,
            secret,
            c: c.into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        }
    }

    /// Check if proof is in active keyset `Id`s
    pub fn is_active(&self, active_keyset_ids: &[Id]) -> bool {
        active_keyset_ids.contains(&self.keyset_id)
    }

    /// Get y from proof
    ///
    /// Where y is `hash_to_curve(secret)` for secp256k1 keysets and BLS G1
    /// hash-to-curve for v3 keysets.
    pub fn y(&self) -> Result<ProofId, Error> {
        Ok(hash_secret_to_curve(&self.secret, self.keyset_id.get_version())?.into())
    }
}

impl Hash for Proof {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.secret.hash(state);
    }
}

impl Ord for Proof {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.amount.cmp(&other.amount)
    }
}

impl PartialOrd for Proof {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Proof V4
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofV4 {
    /// Amount in satoshi
    #[serde(rename = "a")]
    pub amount: Amount,
    /// Secret message
    #[serde(rename = "s")]
    pub secret: Secret,
    /// Unblinded signature
    #[serde(
        serialize_with = "serialize_v4_pubkey",
        deserialize_with = "deserialize_v4_pubkey"
    )]
    pub c: DhkePoint,
    /// Witness
    ///
    /// NUT-00 names this field `w`. Earlier versions wrote `witness`, which is
    /// still accepted when decoding.
    #[serde(
        rename = "w",
        alias = "witness",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub witness: Option<Witness>,
    /// DLEQ Proof
    #[serde(rename = "d", default, skip_serializing_if = "Option::is_none")]
    pub dleq: Option<ProofDleq>,
    /// P2BK Ephemeral Public Key (NUT-28)
    #[serde(
        rename = "pe",
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_v4_pubkey_option",
        deserialize_with = "deserialize_v4_pubkey_option"
    )]
    pub p2pk_e: Option<PublicKey>,
    /// Spend info of a v3 proof (NUT-00)
    #[serde(
        rename = "si",
        default,
        skip_serializing_if = "Option::is_none",
        with = "spend_info::serde_v4"
    )]
    pub spend_info: Option<SpendInfo>,
    /// Standalone V4 transfer proof.
    #[serde(rename = "cpq", default, skip_serializing_if = "pq::omit_standalone")]
    pub c_pq: Option<pq::TransferProof>,
}

impl ProofV4 {
    /// [`ProofV4`] into [`Proof`]
    pub fn into_proof(&self, keyset_id: &Id) -> Proof {
        Proof {
            c_pq: self.c_pq.clone(),
            amount: self.amount,
            keyset_id: *keyset_id,
            secret: self.secret.clone(),
            c: self.c,
            witness: self.witness.clone(),
            dleq: self.dleq.clone(),
            p2pk_e: self.p2pk_e,
            spend_info: self.spend_info.clone(),
        }
    }
}

impl Hash for ProofV4 {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.secret.hash(state);
    }
}

impl From<Proof> for ProofV4 {
    fn from(proof: Proof) -> ProofV4 {
        let Proof {
            amount,
            keyset_id,
            secret,
            c,
            witness,
            dleq,
            p2pk_e,
            spend_info,
            c_pq,
        } = proof;
        ProofV4 {
            c_pq,
            amount,
            secret,
            c,
            // v3 proofs in tokens never carry a witness (NUT-00).
            witness: match keyset_id.get_version() {
                KeySetVersion::Version02 | KeySetVersion::Version03 => None,
                _ => witness,
            },
            dleq,
            p2pk_e,
            spend_info,
        }
    }
}

impl From<ProofV3> for ProofV4 {
    fn from(proof: ProofV3) -> Self {
        let witness = match proof.keyset_id.get_version() {
            KeySetVersion::Version02 | KeySetVersion::Version03 => None,
            _ => proof.witness,
        };
        Self {
            c_pq: None,
            amount: proof.amount,
            secret: proof.secret,
            c: proof.c,
            witness,
            dleq: proof.dleq,
            p2pk_e: None,
            spend_info: proof.spend_info,
        }
    }
}

/// Proof v3 with short keyset id
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProofV3 {
    /// Amount
    pub amount: Amount,
    /// Short keyset id
    #[serde(rename = "id")]
    pub keyset_id: ShortKeysetId,
    /// Secret message
    pub secret: Secret,
    /// Unblinded signature
    #[serde(rename = "C")]
    pub c: DhkePoint,
    /// Witness
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness: Option<Witness>,
    /// DLEQ Proof
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dleq: Option<ProofDleq>,
    /// Spend info of a v3 proof (NUT-00)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_info: Option<SpendInfo>,
}

impl<'de> Deserialize<'de> for ProofV3 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct EncodedProofV3 {
            amount: Amount,
            #[serde(rename = "id")]
            keyset_id: ShortKeysetId,
            secret: Secret,
            #[serde(rename = "C")]
            c: String,
            #[serde(default)]
            witness: Option<serde_json::Value>,
            #[serde(default)]
            dleq: Option<ProofDleq>,
            #[serde(default)]
            spend_info: Option<serde_json::Value>,
        }

        let encoded = EncodedProofV3::deserialize(deserializer)?;
        let version = encoded.keyset_id.get_version();
        let c = DhkePoint::from_hex_for_version(encoded.c, version)
            .map_err(serde::de::Error::custom)?;
        // ProofV3 only appears in tokens, where v3 proofs carry no witness.
        let witness = match version {
            KeySetVersion::Version02 | KeySetVersion::Version03 => None,
            _ => encoded
                .witness
                .filter(|value| !value.is_null())
                .map(|value| Witness::from_value_for_version(value, version))
                .transpose()
                .map_err(serde::de::Error::custom)?,
        };
        let spend_info = match version {
            KeySetVersion::Version02 | KeySetVersion::Version03 => encoded
                .spend_info
                .filter(|value| !value.is_null())
                .map(serde_json::from_value::<SpendInfo>)
                .transpose()
                .map_err(serde::de::Error::custom)?,
            KeySetVersion::Version00 | KeySetVersion::Version01 => None,
        };
        Ok(Self {
            amount: encoded.amount,
            keyset_id: encoded.keyset_id,
            secret: encoded.secret,
            c,
            witness,
            dleq: encoded.dleq,
            spend_info,
        })
    }
}

impl ProofV3 {
    /// [`ProofV3`] into [`Proof`]
    pub fn into_proof(&self, keyset_id: &Id) -> Proof {
        Proof {
            c_pq: None,
            amount: self.amount,
            keyset_id: *keyset_id,
            secret: self.secret.clone(),
            c: self.c,
            witness: self.witness.clone(),
            dleq: self.dleq.clone(),
            p2pk_e: None,
            spend_info: self.spend_info.clone(),
        }
    }
}

impl From<Proof> for ProofV3 {
    fn from(proof: Proof) -> ProofV3 {
        let Proof {
            amount,
            keyset_id,
            secret,
            c,
            witness,
            dleq,
            spend_info,
            ..
        } = proof;
        ProofV3 {
            amount,
            secret,
            c,
            // v3 proofs in tokens never carry a witness (NUT-00).
            witness: match keyset_id.get_version() {
                KeySetVersion::Version02 | KeySetVersion::Version03 => None,
                _ => witness,
            },
            dleq,
            keyset_id: keyset_id.into(),
            spend_info,
        }
    }
}

impl Hash for ProofV3 {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.secret.hash(state);
    }
}

fn serialize_v4_pubkey<S>(key: &DhkePoint, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_bytes(&key.to_bytes())
}

fn deserialize_v4_pubkey<'de, D>(deserializer: D) -> Result<DhkePoint, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // A V4 proof decoded on its own has no keyset id to select the curve.
    // `TokenV4Token` does not use this path: it decodes `c` with the token's
    // keyset version.
    let bytes = Vec::<u8>::deserialize(deserializer)?;
    DhkePoint::from_slice_any_curve(&bytes).map_err(serde::de::Error::custom)
}

/// NUT-28 V4 tokens carry `pe` as a 33-byte CBOR bstr, like `c`, not as the
/// hex string used by human-readable formats.
fn serialize_v4_pubkey_option<S>(key: &Option<PublicKey>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match key {
        Some(key) => serializer.serialize_bytes(&key.to_bytes()),
        None => serializer.serialize_none(),
    }
}

fn deserialize_v4_pubkey_option<'de, D>(deserializer: D) -> Result<Option<PublicKey>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Older CDK releases emitted hex text. Dispatch on the wire type so that
    // byte strings containing valid UTF-8 are still parsed as public key bytes.
    struct PeVisitor;

    impl<'de> serde::de::Visitor<'de> for PeVisitor {
        type Value = Option<PublicKey>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("public key bytes, a legacy hex public key, or null")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_any(self)
        }

        fn visit_bytes<E>(self, bytes: &[u8]) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            PublicKey::from_slice(bytes).map(Some).map_err(E::custom)
        }

        fn visit_str<E>(self, hex: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            PublicKey::from_hex(hex).map(Some).map_err(E::custom)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut bytes = Vec::new();
            while let Some(byte) = seq.next_element::<u8>()? {
                bytes.push(byte);
            }
            PublicKey::from_slice(&bytes)
                .map(Some)
                .map_err(serde::de::Error::custom)
        }
    }

    deserializer.deserialize_option(PeVisitor)
}

/// Currency Unit
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum CurrencyUnit {
    /// Sat
    #[default]
    Sat,
    /// Msat
    Msat,
    /// Usd
    Usd,
    /// Euro
    Eur,
    /// Auth
    Auth,
    /// Custom currency unit
    Custom(Arc<str>),
}

impl CurrencyUnit {
    /// Construct a custom unit, normalizing to lowercase and trimming whitespace.
    pub fn custom<S: AsRef<str>>(value: S) -> Self {
        Self::Custom(normalize_custom_unit(value.as_ref()).into())
    }
}

#[cfg(feature = "mint")]
impl CurrencyUnit {
    /// Derivation index mint will use for unit
    #[deprecated(
        since = "0.15.0",
        note = "This function is outdated; use `hashed_derivation_index` instead."
    )]
    pub fn derivation_index(&self) -> Option<u32> {
        match self {
            Self::Sat => Some(0),
            Self::Msat => Some(1),
            Self::Usd => Some(2),
            Self::Eur => Some(3),
            Self::Auth => Some(4),
            _ => None,
        }
    }

    ///  Big endian encoded integer of the first 4 bytes of the sha256 hash of the unit string.
    pub fn hashed_derivation_index(&self) -> u32 {
        use bitcoin::hashes::sha256;

        // transform to uppercase
        let unit_str = self.to_string().to_uppercase();

        let bytes = <sha256::Hash as BitcoinHash>::hash(unit_str.as_bytes());
        // Take the first 4 bytes and convert to u32 (big endian) make sure the integer
        u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) & !(1 << 31)
    }
}

fn normalize_custom_unit(value: &str) -> String {
    let trimmed = value.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\r' | '\n'));
    trimmed
        .chars()
        .flat_map(char::to_lowercase)
        .nfc()
        .collect::<String>()
}

impl FromStr for CurrencyUnit {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.eq_ignore_ascii_case("sat") {
            Ok(Self::Sat)
        } else if value.eq_ignore_ascii_case("msat") {
            Ok(Self::Msat)
        } else if value.eq_ignore_ascii_case("usd") {
            Ok(Self::Usd)
        } else if value.eq_ignore_ascii_case("eur") {
            Ok(Self::Eur)
        } else if value.eq_ignore_ascii_case("auth") {
            Ok(Self::Auth)
        } else {
            Ok(Self::custom(value))
        }
    }
}

impl fmt::Display for CurrencyUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Sat => "sat",
            Self::Msat => "msat",
            Self::Usd => "usd",
            Self::Eur => "eur",
            Self::Auth => "auth",
            Self::Custom(unit) => {
                let normalized = normalize_custom_unit(unit);
                return match f.width() {
                    Some(width) => write!(f, "{normalized:width$}"),
                    None => f.write_str(&normalized),
                };
            }
        };

        match f.width() {
            Some(width) => write!(f, "{s:width$}"),
            None => f.write_str(s),
        }
    }
}

impl Serialize for CurrencyUnit {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Sat => serializer.serialize_str("sat"),
            Self::Msat => serializer.serialize_str("msat"),
            Self::Usd => serializer.serialize_str("usd"),
            Self::Eur => serializer.serialize_str("eur"),
            Self::Auth => serializer.serialize_str("auth"),
            Self::Custom(unit) => serializer.serialize_str(&normalize_custom_unit(unit)),
        }
    }
}

impl<'de> Deserialize<'de> for CurrencyUnit {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let currency: String = String::deserialize(deserializer)?;
        Self::from_str(&currency).map_err(|_| serde::de::Error::custom("Unsupported unit"))
    }
}

/// Known payment methods
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KnownMethod {
    /// Lightning BOLT11
    Bolt11,
    /// Lightning BOLT12
    Bolt12,
    /// Onchain Bitcoin
    Onchain,
}

impl KnownMethod {
    /// Get the method name as a string
    pub fn as_str(&self) -> &str {
        match self {
            Self::Bolt11 => "bolt11",
            Self::Bolt12 => "bolt12",
            Self::Onchain => "onchain",
        }
    }
}

impl fmt::Display for KnownMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for KnownMethod {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_lowercase().as_str() {
            "bolt11" => Ok(Self::Bolt11),
            "bolt12" => Ok(Self::Bolt12),
            "onchain" => Ok(Self::Onchain),
            _ => Err(Error::UnsupportedPaymentMethod),
        }
    }
}

/// Payment Method
///
/// Represents either a known payment method (bolt11, bolt12) or a custom payment method.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PaymentMethod {
    /// Known payment method (bolt11, bolt12)
    Known(KnownMethod),
    /// Custom payment method (e.g., "paypal", "stripe")
    Custom(String),
}

impl PaymentMethod {
    /// BOLT11 payment method
    pub const BOLT11: Self = Self::Known(KnownMethod::Bolt11);
    /// BOLT12 payment method
    pub const BOLT12: Self = Self::Known(KnownMethod::Bolt12);

    /// Create a new PaymentMethod from a string
    pub fn new(method: String) -> Self {
        Self::from_str(&method).unwrap_or_else(|_| Self::Custom(method.to_lowercase()))
    }

    /// Returns true when a custom payment method name is safe to use as a URL path segment.
    pub fn is_valid_custom_method_name(method: &str) -> bool {
        !method.is_empty()
            && method
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }

    /// Returns true when this payment method is safe to use in wallet HTTP routes.
    pub fn is_valid_method_name(&self) -> bool {
        match self {
            Self::Known(_) => true,
            Self::Custom(method) => Self::is_valid_custom_method_name(method),
        }
    }

    /// Get the method name as a string
    pub fn as_str(&self) -> &str {
        match self {
            Self::Known(known) => known.as_str(),
            Self::Custom(custom) => custom.as_str(),
        }
    }

    /// Derive a human-readable payment method name.
    ///
    /// This is the fallback wallets should use when NUT-04 or NUT-05
    /// `method_name` is omitted or null.
    pub fn derived_method_name(&self) -> String {
        self.as_str()
            .split(['_', '-'])
            .map(|word| {
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) => {
                        let mut title = String::new();
                        title.extend(first.to_uppercase());
                        title.extend(chars.flat_map(char::to_lowercase));
                        title
                    }
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Check if this is a known method
    pub fn is_known(&self) -> bool {
        matches!(self, Self::Known(_))
    }

    /// Check if this is a custom method
    pub fn is_custom(&self) -> bool {
        matches!(self, Self::Custom(_))
    }

    /// Check if this is bolt11
    pub fn is_bolt11(&self) -> bool {
        matches!(self, Self::Known(KnownMethod::Bolt11))
    }

    /// Check if this is bolt12
    pub fn is_bolt12(&self) -> bool {
        matches!(self, Self::Known(KnownMethod::Bolt12))
    }

    /// Check if this is onchain
    pub fn is_onchain(&self) -> bool {
        matches!(self, Self::Known(KnownMethod::Onchain))
    }
}

impl FromStr for PaymentMethod {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match KnownMethod::from_str(value) {
            Ok(known) => Ok(Self::Known(known)),
            Err(_) => Ok(Self::Custom(value.to_lowercase())),
        }
    }
}

impl fmt::Display for PaymentMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl From<String> for PaymentMethod {
    fn from(s: String) -> Self {
        Self::from_str(&s).unwrap_or_else(|_| Self::Custom(s.to_lowercase()))
    }
}

impl From<&str> for PaymentMethod {
    fn from(s: &str) -> Self {
        Self::from_str(s).unwrap_or_else(|_| Self::Custom(s.to_lowercase()))
    }
}

impl From<KnownMethod> for PaymentMethod {
    fn from(known: KnownMethod) -> Self {
        Self::Known(known)
    }
}

// Implement PartialEq with &str for ergonomic comparisons
impl PartialEq<&str> for PaymentMethod {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<str> for PaymentMethod {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<PaymentMethod> for &str {
    fn eq(&self, other: &PaymentMethod) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<KnownMethod> for PaymentMethod {
    fn eq(&self, other: &KnownMethod) -> bool {
        matches!(self, Self::Known(k) if k == other)
    }
}

impl PartialEq<PaymentMethod> for KnownMethod {
    fn eq(&self, other: &PaymentMethod) -> bool {
        matches!(other, PaymentMethod::Known(k) if k == self)
    }
}

impl Serialize for PaymentMethod {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PaymentMethod {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let payment_method: String = String::deserialize(deserializer)?;
        Ok(Self::from_str(&payment_method).unwrap_or(Self::Custom(payment_method)))
    }
}

/// PreMint
#[cfg(feature = "wallet")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreMint {
    /// Blinded message
    pub blinded_message: BlindedMessage,
    /// Secret
    pub secret: Secret,
    /// R
    pub r: BlindingFactor,
    /// Amount
    pub amount: Amount,
    /// NUT-13 derivation index for deterministic secrets.
    #[serde(skip)]
    pub derivation_index: Option<u32>,
}

#[cfg(feature = "wallet")]
impl Ord for PreMint {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.amount.cmp(&other.amount)
    }
}

#[cfg(feature = "wallet")]
impl PartialOrd for PreMint {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Premint Secrets
#[cfg(feature = "wallet")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreMintSecrets {
    /// Secrets
    pub secrets: Vec<PreMint>,
    /// Keyset Id
    pub keyset_id: Id,
}

#[cfg(feature = "wallet")]
impl PreMintSecrets {
    /// Create new [`PreMintSecrets`]
    pub fn new(keyset_id: Id) -> Self {
        Self {
            secrets: Vec::new(),
            keyset_id,
        }
    }

    /// Outputs for specified amount with random secrets
    ///
    /// Pre-v3 keysets only: a v3 keyset is refused with
    /// [`Error::RandomOutputsOnV3Keyset`], since no secret key would be kept
    /// to spend the outputs. Use deterministic (NUT-13) or
    /// [`PreMintSecrets::from_secrets`] outputs for v3 keysets.
    pub fn random(
        keyset_id: Id,
        amount: Amount,
        amount_split_target: &SplitTarget,
        fee_and_amounts: &FeeAndAmounts,
    ) -> Result<Self, Error> {
        Self::refuse_v3(keyset_id)?;
        let amount_split = amount.split_targeted(amount_split_target, fee_and_amounts)?;

        let mut output = Vec::with_capacity(amount_split.len());

        for amount in amount_split {
            let (secret, _) = Secret::generate_for_version(keyset_id.get_version());
            let (blinded, r) = blind_secret(&secret, None, keyset_id.get_version())?;

            let blinded_message =
                BlindedMessage::from_blinding(amount, keyset_id, blinded, &secret, &r)?;

            output.push(PreMint {
                secret,
                blinded_message,
                r,
                amount,
                derivation_index: None,
            });
        }

        Ok(PreMintSecrets {
            secrets: output,
            keyset_id,
        })
    }

    /// Outputs from pre defined secrets
    pub fn from_secrets(
        keyset_id: Id,
        amounts: Vec<Amount>,
        secrets: Vec<Secret>,
    ) -> Result<Self, Error> {
        let mut output = Vec::with_capacity(secrets.len());

        for (secret, amount) in secrets.into_iter().zip(amounts) {
            let (blinded, r) = blind_secret(&secret, None, keyset_id.get_version())?;

            let blinded_message =
                BlindedMessage::from_blinding(amount, keyset_id, blinded, &secret, &r)?;

            output.push(PreMint {
                secret,
                blinded_message,
                r,
                amount,
                derivation_index: None,
            });
        }

        Ok(PreMintSecrets {
            secrets: output,
            keyset_id,
        })
    }

    /// Refuse a v3 keyset for constructors that keep no secret keys
    fn refuse_v3(keyset_id: Id) -> Result<(), Error> {
        match keyset_id.get_version() {
            super::nut02::KeySetVersion::Version02 | super::nut02::KeySetVersion::Version03 => {
                Err(Error::RandomOutputsOnV3Keyset(keyset_id))
            }
            _ => Ok(()),
        }
    }

    /// Blank Outputs used for NUT-08 change
    ///
    /// Pre-v3 keysets only: a v3 keyset is refused with
    /// [`Error::RandomOutputsOnV3Keyset`], since no secret key would be kept
    /// to spend the change.
    pub fn blank(keyset_id: Id, fee_reserve: Amount) -> Result<Self, Error> {
        Self::refuse_v3(keyset_id)?;
        let count = ((u64::from(fee_reserve) as f64).log2().ceil() as u64).max(1);

        let mut output = Vec::with_capacity(count as usize);

        for _i in 0..count {
            let (secret, _) = Secret::generate_for_version(keyset_id.get_version());
            let (blinded, r) = blind_secret(&secret, None, keyset_id.get_version())?;

            let blinded_message =
                BlindedMessage::from_blinding(Amount::ZERO, keyset_id, blinded, &secret, &r)?;

            output.push(PreMint {
                secret,
                blinded_message,
                r,
                amount: Amount::ZERO,
                derivation_index: None,
            })
        }

        Ok(PreMintSecrets {
            secrets: output,
            keyset_id,
        })
    }

    /// Outputs with P2BK spending conditions
    #[cfg(feature = "wallet")]
    pub fn with_p2bk(
        keyset_id: Id,
        amount: Amount,
        amount_split_target: &SplitTarget,
        receiver_pubkey: PublicKey,
        conditions: Option<crate::nuts::nut10::Conditions>,
        ephemeral_keys: &[crate::nuts::nut01::SecretKey],
        fee_and_amounts: &FeeAndAmounts,
    ) -> Result<Self, Error> {
        use crate::nuts::nut10::spending_conditions::{check_locking_slots, validate_p2pk};
        use crate::nuts::nut28::{blind_public_key, ecdh_kdf};

        let amount_split = amount.split_targeted(amount_split_target, fee_and_amounts)?;

        validate_p2pk(receiver_pubkey, conditions.as_ref())?;

        if let Some(conditions) = conditions.as_ref() {
            check_locking_slots(
                conditions.pubkeys.as_ref().map(Vec::len).unwrap_or(0),
                conditions.refund_keys.as_deref(),
            )?;
        }

        let mut output = Vec::with_capacity(amount_split.len());

        let is_sig_all = conditions
            .as_ref()
            .is_some_and(|c| c.sig_flag == crate::nuts::nut11::SigFlag::SigAll);
        if !is_sig_all && ephemeral_keys.len() != amount_split.len() {
            return Err(Error::NUT28(
                crate::nuts::nut28::Error::InvalidCanonicalSlot(255),
            ));
        }

        for (i, amount) in amount_split.into_iter().enumerate() {
            let ephemeral_key = if is_sig_all {
                &ephemeral_keys[0]
            } else {
                &ephemeral_keys[i]
            };

            // Blind data pubkey (slot 0)
            let r0 = ecdh_kdf(ephemeral_key, &receiver_pubkey, 0).map_err(Error::NUT28)?;
            let blinded_pubkey = blind_public_key(&receiver_pubkey, &r0).map_err(Error::NUT28)?;

            let mut blinded_conditions = conditions.clone();

            // Blind tags pubkeys
            if let Some(ref mut cond) = blinded_conditions {
                let mut slot_idx = 1;

                if let Some(ref mut pubkeys) = cond.pubkeys {
                    for pk in pubkeys.iter_mut() {
                        let r = ecdh_kdf(ephemeral_key, pk, slot_idx).map_err(Error::NUT28)?;
                        *pk = blind_public_key(pk, &r).map_err(Error::NUT28)?;
                        slot_idx += 1;
                    }
                }

                if let Some(ref mut refund_keys) = cond.refund_keys {
                    for pk in refund_keys.iter_mut() {
                        let r = ecdh_kdf(ephemeral_key, pk, slot_idx).map_err(Error::NUT28)?;
                        *pk = blind_public_key(pk, &r).map_err(Error::NUT28)?;
                        slot_idx += 1;
                    }
                }
            }

            let p2pk_conditions = crate::nuts::SpendingConditions::P2PKConditions {
                data: blinded_pubkey,
                conditions: blinded_conditions,
            };

            let secret: crate::nuts::nut10::Secret = p2pk_conditions.try_into()?;
            let secret: Secret = secret.try_into()?;
            let (blinded, rs) = blind_secret(&secret, None, keyset_id.get_version())?;

            let blinded_message =
                BlindedMessage::from_blinding(amount, keyset_id, blinded, &secret, &rs)?;

            output.push(PreMint {
                secret,
                blinded_message,
                r: rs,
                amount,
                derivation_index: None,
            });
        }

        Ok(PreMintSecrets {
            secrets: output,
            keyset_id,
        })
    }

    /// Outputs with specific spending conditions
    pub fn with_conditions(
        keyset_id: Id,
        amount: Amount,
        amount_split_target: &SplitTarget,
        conditions: &nut10::SpendingConditions,
        fee_and_amounts: &FeeAndAmounts,
    ) -> Result<Self, Error> {
        let amount_split = amount.split_targeted(amount_split_target, fee_and_amounts)?;

        let mut output = Vec::with_capacity(amount_split.len());

        for amount in amount_split {
            let secret: nut10::Secret = conditions.clone().try_into()?;

            let secret: Secret = secret.try_into()?;
            let (blinded, r) = blind_secret(&secret, None, keyset_id.get_version())?;

            let blinded_message =
                BlindedMessage::from_blinding(amount, keyset_id, blinded, &secret, &r)?;

            output.push(PreMint {
                secret,
                blinded_message,
                r,
                amount,
                derivation_index: None,
            });
        }

        Ok(PreMintSecrets {
            secrets: output,
            keyset_id,
        })
    }

    /// Iterate over secrets
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = &PreMint> {
        self.secrets.iter()
    }

    /// Length of secrets
    #[inline]
    pub fn len(&self) -> usize {
        self.secrets.len()
    }

    /// If secrets is empty
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }

    /// Totoal amount of secrets
    pub fn total_amount(&self) -> Result<Amount, Error> {
        Ok(Amount::try_sum(
            self.secrets.iter().map(|PreMint { amount, .. }| *amount),
        )?)
    }

    /// [`BlindedMessage`]s from [`PreMintSecrets`]
    #[inline]
    pub fn blinded_messages(&self) -> Vec<BlindedMessage> {
        self.iter().map(|pm| pm.blinded_message.clone()).collect()
    }

    /// [`Secret`]s from [`PreMintSecrets`]
    #[inline]
    pub fn secrets(&self) -> Vec<Secret> {
        self.iter().map(|pm| pm.secret.clone()).collect()
    }

    /// Blinding factor from [`PreMintSecrets`]
    #[inline]
    pub fn rs(&self) -> Vec<BlindingFactor> {
        self.iter().map(|pm| pm.r.clone()).collect()
    }

    /// Amounts from [`PreMintSecrets`]
    #[inline]
    pub fn amounts(&self) -> Vec<Amount> {
        self.iter().map(|pm| pm.amount).collect()
    }

    /// Combine [`PreMintSecrets`]
    #[inline]
    pub fn combine(&mut self, mut other: Self) {
        self.secrets.append(&mut other.secrets)
    }

    /// Sort [`PreMintSecrets`] by [`Amount`]
    #[inline]
    pub fn sort_secrets(&mut self) {
        self.secrets.sort();
    }
}

// Implement Iterator for PreMintSecrets
#[cfg(feature = "wallet")]
impl Iterator for PreMintSecrets {
    type Item = PreMint;

    fn next(&mut self) -> Option<Self::Item> {
        // Use the iterator of the vector
        if self.secrets.is_empty() {
            return None;
        }
        Some(self.secrets.remove(0))
    }
}

#[cfg(feature = "wallet")]
impl Ord for PreMintSecrets {
    fn cmp(&self, other: &Self) -> Ordering {
        self.secrets.cmp(&other.secrets)
    }
}

#[cfg(feature = "wallet")]
impl PartialOrd for PreMintSecrets {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::hash_map::DefaultHasher;
    use std::collections::HashSet;
    use std::hash::{Hash, Hasher};
    use std::str::FromStr;

    use super::*;
    use crate::nuts::nut01::SecretKey;

    fn keyset_id(version: KeySetVersion) -> Id {
        match version {
            KeySetVersion::Version00 => {
                Id::from_bytes(&[vec![version.to_byte()], vec![1; 7]].concat())
            }
            KeySetVersion::Version01 | KeySetVersion::Version02 | KeySetVersion::Version03 => {
                Id::from_bytes(&[vec![version.to_byte()], vec![1; 32]].concat())
            }
        }
        .expect("valid keyset id")
    }

    #[test]
    fn proof_y_matches_keyset_version() {
        let secret = Secret::from_str("test proof secret").expect("secret");
        let (point_secret, _) = Secret::generate_v3();
        let secp_c = crate::nuts::SecretKey::generate().public_key();
        let bls_c: DhkePoint =
            crate::nuts::nut01::BlsG1PublicKey::hash_to_curve(b"signature").into();

        let v0_y = Proof::new(
            Amount::from(1),
            keyset_id(KeySetVersion::Version00),
            secret.clone(),
            secp_c,
        )
        .y()
        .expect("v0 y");
        let v1_y = Proof::new(
            Amount::from(1),
            keyset_id(KeySetVersion::Version01),
            secret.clone(),
            secp_c,
        )
        .y()
        .expect("v1 y");
        let v2_y = Proof::new(
            Amount::from(1),
            keyset_id(KeySetVersion::Version02),
            point_secret.clone(),
            bls_c,
        )
        .y()
        .expect("v2 y");

        assert_eq!(v0_y.as_bytes().len(), 33);
        assert_eq!(v1_y.as_bytes().len(), 33);
        assert_eq!(v2_y.as_bytes().len(), 48);

        // v3 hashes the 33 decoded point bytes, not the hex string.
        let point = point_secret.v3_point().expect("point");
        assert_eq!(
            v2_y.as_bytes(),
            crate::nuts::nut01::BlsG1PublicKey::hash_to_curve(&point.to_bytes())
                .to_bytes()
                .as_slice()
        );

        // A v3 proof whose secret is not a point has no Y.
        assert!(Proof::new(
            Amount::from(1),
            keyset_id(KeySetVersion::Version02),
            secret,
            bls_c,
        )
        .y()
        .is_err());
    }

    /// Shared test fixture carrying a P2PK witness signature plus wallet-only
    /// metadata (`dleq` and `p2pk_e`).
    pub(crate) fn proof_with_wallet_metadata() -> Proof {
        let mut proof: Proof = serde_json::from_str(
            r#"{
                "amount": 2,
                "id": "00bfa73302d12ffd",
                "secret": "[\"P2PK\",{\"nonce\":\"c7f280eb55c1e8564e03db06973e94bc9b666d9e1ca42ad278408fe625950303\",\"data\":\"030d8acedfe072c9fa449a1efe0817157403fbec460d8e79f957966056e5dd76c1\",\"tags\":[[\"sigflag\",\"SIG_ALL\"]]}]",
                "C": "02c97ee3d1db41cf0a3ddb601724be8711a032950811bf326f8219c50c4808d3cd",
                "witness": "{\"signatures\":[\"ce017ca25b1b97df2f72e4b49f69ac26a240ce14b3690a8fe619d41ccc42d3c1282e073f85acd36dc50011638906f35b56615f24e4d03e8effe8257f6a808538\"]}"
            }"#,
        )
        .unwrap();
        proof.dleq = Some(ProofDleq::new(
            crate::nuts::nut01::SecretKey::from_slice(&[1; 32]).unwrap(),
            crate::nuts::nut01::SecretKey::from_slice(&[2; 32]).unwrap(),
            crate::nuts::nut01::SecretKey::from_slice(&[3; 32])
                .unwrap()
                .into(),
        ));
        proof.p2pk_e = Some(
            PublicKey::from_str(
                "038ec853d65ae1b79b5cdbc2774150b2cb288d6d26e12958a16fb33c32d9a86c39",
            )
            .unwrap(),
        );
        proof
    }

    /// v3 witnesses parse by keyset version, kept as received
    #[test]
    fn witness_parses_by_keyset_version() {
        let sig = "3c2ce5dc36aea01a9b9f44287ef12e67a7fb0e0113720c3a000b5942835426e6635b09c087dbd30bde77ddf03b43b87858b3d2bf29d4b3ca7895f73e4839d3c2";
        let raw = format!(r#"{{"signatures":["{sig}"]}}"#);
        let proof_json = |id: &str, c: &str, witness: serde_json::Value| {
            serde_json::json!({
                "amount": 8, "id": id,
                "secret": "0240c186f3e19f6f8cd00db81c5266d5c74ddca48ff848efd0e3e125b2846f30d9",
                "C": c, "witness": witness,
            })
        };
        let v3 = "022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701";
        let bls_c = "a33dd4de26ea950060ae5c45bdc408d72aaf51ba9f4ccdeee4a040df067ca87c799a406fec88c2a328b75b290e27f7b6";
        let v0 = "009a1f293253e41e";
        let secp_c = "02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea";

        let proof: Proof =
            serde_json::from_value(proof_json(v3, bls_c, serde_json::json!(raw))).unwrap();
        let Some(Witness::Nutroot(witness)) = &proof.witness else {
            panic!("expected a nutroot witness");
        };
        assert_eq!(witness.as_str(), raw);
        // Serialized back exactly as received.
        assert_eq!(
            serde_json::to_value(&proof).unwrap()["witness"],
            serde_json::json!(raw)
        );

        // The same shape on a pre-v3 keyset is a P2PK witness.
        let proof: Proof =
            serde_json::from_value(proof_json(v0, secp_c, serde_json::json!(raw))).unwrap();
        assert!(matches!(proof.witness, Some(Witness::P2PKWitness(_))));

        // Null is no witness.
        let proof: Proof =
            serde_json::from_value(proof_json(v3, bls_c, serde_json::Value::Null)).unwrap();
        assert!(proof.witness.is_none());

        // A v3 witness must be a string holding a valid witness.
        for bad in [
            serde_json::json!({"signatures": [sig]}),
            serde_json::json!(r#"{"signatures":["00"]}"#),
            serde_json::json!(format!(r#"{{"signatures":["{sig}"],"extra":1}}"#)),
            serde_json::json!(r#"{"signatures":["00"],"preimage":"00"}"#),
        ] {
            assert!(
                serde_json::from_value::<Proof>(proof_json(v3, bls_c, bad.clone())).is_err(),
                "accepted {bad}"
            );
        }

        // Stored witnesses re-parse by version.
        let stored = serde_json::to_string(
            &Witness::from_json_for_version(
                &serde_json::to_string(&raw).unwrap(),
                KeySetVersion::Version02,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            Witness::from_json_for_version(&stored, KeySetVersion::Version02),
            Ok(Witness::Nutroot(_))
        ));
        assert!(matches!(
            Witness::from_json_for_version(&stored, KeySetVersion::Version00),
            Ok(Witness::P2PKWitness(_))
        ));
    }

    #[test]
    fn test_proof_serialize() {
        let proof = "[{\"id\":\"009a1f293253e41e\",\"amount\":2,\"secret\":\"407915bc212be61a77e3e6d2aeb4c727980bda51cd06a6afc29e2861768a7837\",\"C\":\"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea\"},{\"id\":\"009a1f293253e41e\",\"amount\":8,\"secret\":\"fe15109314e61d7756b0f8ee0f23a624acaa3f4e042f61433c728c7057b931be\",\"C\":\"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059\"}]";
        let proof: Proofs = serde_json::from_str(proof).unwrap();

        assert_eq!(
            proof[0].clone().keyset_id,
            Id::from_str("009a1f293253e41e").unwrap()
        );

        assert_eq!(proof.len(), 2);
    }

    #[test]
    #[cfg(feature = "wallet")]
    fn test_blank_blinded_messages() {
        let b = PreMintSecrets::blank(
            Id::from_str("009a1f293253e41e").unwrap(),
            Amount::from(1000),
        )
        .unwrap();
        assert_eq!(b.len(), 10);

        let b = PreMintSecrets::blank(Id::from_str("009a1f293253e41e").unwrap(), Amount::from(1))
            .unwrap();
        assert_eq!(b.len(), 1);
    }

    /// Random and blank outputs keep no secret keys, so v3 keysets refuse them
    #[test]
    #[cfg(feature = "wallet")]
    fn random_and_blank_refuse_v3_keysets() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1, 2, 4, 8]).into();
        let v3 = Id::from_str("022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701")
            .unwrap();
        assert!(matches!(
            PreMintSecrets::random(v3, Amount::from(8), &SplitTarget::None, &fee_and_amounts),
            Err(Error::RandomOutputsOnV3Keyset(id)) if id == v3
        ));
        assert!(matches!(
            PreMintSecrets::blank(v3, Amount::from(8)),
            Err(Error::RandomOutputsOnV3Keyset(id)) if id == v3
        ));

        // Pre-v3 keysets are unaffected.
        let v2 = Id::from_str("015ba18a8adcd02e715a58358eb618da4a4b3791151a4bee5e968bb88406ccf76a")
            .unwrap();
        for keyset_id in [Id::from_str("009a1f293253e41e").unwrap(), v2] {
            PreMintSecrets::random(
                keyset_id,
                Amount::from(8),
                &SplitTarget::None,
                &fee_and_amounts,
            )
            .unwrap();
            PreMintSecrets::blank(keyset_id, Amount::from(8)).unwrap();
        }
    }

    #[test]
    #[cfg(feature = "wallet")]
    fn test_premint_secrets_accessors_and_total_amount() {
        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
        let amounts = vec![
            Amount::from(1_u64),
            Amount::from(2_u64),
            Amount::from(4_u64),
        ];
        let secrets = vec![Secret::generate(), Secret::generate(), Secret::generate()];

        let premint_secrets =
            PreMintSecrets::from_secrets(keyset_id, amounts.clone(), secrets.clone()).unwrap();

        assert_eq!(premint_secrets.total_amount().unwrap(), Amount::from(7_u64));
        assert_eq!(premint_secrets.amounts(), amounts);
        assert_eq!(premint_secrets.secrets(), secrets);

        let blinded_messages = premint_secrets.blinded_messages();
        assert_eq!(blinded_messages.len(), 3);
        assert_eq!(blinded_messages[0].amount, Amount::from(1_u64));
        assert_eq!(blinded_messages[1].amount, Amount::from(2_u64));
        assert_eq!(blinded_messages[2].amount, Amount::from(4_u64));
        assert!(blinded_messages
            .iter()
            .all(|message| message.keyset_id == keyset_id));

        let rs = premint_secrets.rs();
        assert_eq!(rs.len(), 3);
        assert_eq!(rs[0], premint_secrets.secrets[0].r);
        assert_eq!(rs[1], premint_secrets.secrets[1].r);
        assert_eq!(rs[2], premint_secrets.secrets[2].r);
    }

    #[test]
    #[cfg(feature = "wallet")]
    fn test_premint_secrets_combine_and_sort() {
        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
        let mut combined = PreMintSecrets::from_secrets(
            keyset_id,
            vec![Amount::from(8_u64), Amount::from(2_u64)],
            vec![Secret::generate(), Secret::generate()],
        )
        .unwrap();
        let other = PreMintSecrets::from_secrets(
            keyset_id,
            vec![Amount::from(4_u64), Amount::from(1_u64)],
            vec![Secret::generate(), Secret::generate()],
        )
        .unwrap();

        combined.combine(other);

        assert_eq!(combined.len(), 4);
        assert_eq!(
            combined.amounts(),
            vec![
                Amount::from(8_u64),
                Amount::from(2_u64),
                Amount::from(4_u64),
                Amount::from(1_u64)
            ]
        );

        combined.sort_secrets();

        assert_eq!(
            combined.amounts(),
            vec![
                Amount::from(1_u64),
                Amount::from(2_u64),
                Amount::from(4_u64),
                Amount::from(8_u64)
            ]
        );
    }

    #[test]
    #[cfg(feature = "wallet")]
    fn test_premint_secrets_iterator_next_yields_all_items() {
        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
        let premint_secrets = PreMintSecrets::from_secrets(
            keyset_id,
            vec![
                Amount::from(1_u64),
                Amount::from(2_u64),
                Amount::from(4_u64),
            ],
            vec![Secret::generate(), Secret::generate(), Secret::generate()],
        )
        .unwrap();
        let expected = premint_secrets.secrets.clone();
        let mut iterated = premint_secrets.clone();

        assert_eq!(iterated.next(), Some(expected[0].clone()));
        assert_eq!(iterated.next(), Some(expected[1].clone()));
        assert_eq!(iterated.next(), Some(expected[2].clone()));
        assert_eq!(iterated.next(), None);
        assert!(iterated.is_empty());
    }

    #[test]
    fn custom_unit_ser_der() {
        let unit = CurrencyUnit::from_str("BADCOIN").unwrap();
        let serialized = serde_json::to_string(&unit).unwrap();
        let deserialized: CurrencyUnit = serde_json::from_str(&serialized).unwrap();
        let deserialized_uppercase: CurrencyUnit = serde_json::from_str(r#""BADCOIN""#).unwrap();

        assert_eq!(unit, CurrencyUnit::Custom("badcoin".into()));
        assert_eq!(unit, CurrencyUnit::from_str("badcoin").unwrap());
        assert_eq!(unit, CurrencyUnit::custom("BADCOIN"));
        assert_eq!(unit.to_string(), "badcoin");
        assert_eq!(serialized, r#""badcoin""#);
        assert_eq!(unit, deserialized);
        assert_eq!(unit, deserialized_uppercase);
    }

    #[test]
    fn test_currency_unit_custom_normalizes_and_stays_custom() {
        let unit = CurrencyUnit::custom(" usd\n");

        assert_eq!(unit, CurrencyUnit::Custom("usd".into()));
        assert_ne!(unit, CurrencyUnit::default());
        assert_eq!(unit.to_string(), "usd");
    }

    #[test]
    fn test_currency_unit_parsing() {
        assert_eq!(CurrencyUnit::from_str("sat").unwrap(), CurrencyUnit::Sat);
        assert_eq!(CurrencyUnit::from_str("SAT").unwrap(), CurrencyUnit::Sat);
        assert_eq!(CurrencyUnit::from_str("msat").unwrap(), CurrencyUnit::Msat);
        assert_eq!(CurrencyUnit::from_str("MSAT").unwrap(), CurrencyUnit::Msat);
        assert_eq!(CurrencyUnit::from_str("usd").unwrap(), CurrencyUnit::Usd);
        assert_eq!(CurrencyUnit::from_str("USD").unwrap(), CurrencyUnit::Usd);
        assert_eq!(CurrencyUnit::from_str("eur").unwrap(), CurrencyUnit::Eur);
        assert_eq!(CurrencyUnit::from_str("EUR").unwrap(), CurrencyUnit::Eur);
        assert_eq!(CurrencyUnit::from_str("auth").unwrap(), CurrencyUnit::Auth);
        assert_eq!(CurrencyUnit::from_str("AUTH").unwrap(), CurrencyUnit::Auth);

        // Custom
        assert_eq!(
            CurrencyUnit::from_str("custom").unwrap(),
            CurrencyUnit::Custom("custom".into())
        );
        assert_eq!(
            CurrencyUnit::from_str("CuStOm").unwrap(),
            CurrencyUnit::Custom("custom".into())
        );
    }

    #[test]
    #[cfg(feature = "mint")]
    fn four_bytes_hash_currency_unit() {
        let unit = CurrencyUnit::Sat;
        let index = unit.hashed_derivation_index();
        assert_eq!(index, 1967237907);

        let unit = CurrencyUnit::Msat;
        let index = unit.hashed_derivation_index();
        assert_eq!(index, 142929756);

        let unit = CurrencyUnit::Eur;
        let index = unit.hashed_derivation_index();
        assert_eq!(index, 1473545324);

        let unit = CurrencyUnit::Usd;
        let index = unit.hashed_derivation_index();
        assert_eq!(index, 577560378);

        let unit = CurrencyUnit::Auth;
        let index = unit.hashed_derivation_index();

        assert_eq!(index, 1222349093)
    }

    #[test]
    fn test_payment_method_parsing() {
        // Test known methods (case insensitive)
        assert_eq!(
            PaymentMethod::from_str("bolt11").unwrap(),
            PaymentMethod::BOLT11
        );
        assert_eq!(
            PaymentMethod::from_str("BOLT11").unwrap(),
            PaymentMethod::BOLT11
        );
        assert_eq!(
            PaymentMethod::from_str("Bolt11").unwrap(),
            PaymentMethod::Known(KnownMethod::Bolt11)
        );

        assert_eq!(
            PaymentMethod::from_str("bolt12").unwrap(),
            PaymentMethod::BOLT12
        );
        assert_eq!(
            PaymentMethod::from_str("BOLT12").unwrap(),
            PaymentMethod::Known(KnownMethod::Bolt12)
        );

        // Test custom methods
        assert_eq!(
            PaymentMethod::from_str("custom").unwrap(),
            PaymentMethod::Custom("custom".to_string())
        );
        assert_eq!(
            PaymentMethod::from_str("PAYPAL").unwrap(),
            PaymentMethod::Custom("paypal".to_string())
        );

        // Test string conversion
        assert_eq!(PaymentMethod::BOLT11.as_str(), "bolt11");
        assert_eq!(PaymentMethod::BOLT12.as_str(), "bolt12");
        assert_eq!(PaymentMethod::from("paypal").as_str(), "paypal");

        // Test ergonomic comparisons with strings
        assert!(PaymentMethod::BOLT11 == "bolt11");
        assert!(PaymentMethod::BOLT12 == "bolt12");
        assert!(PaymentMethod::Custom("paypal".to_string()) == "paypal");

        // Test comparison with KnownMethod
        assert!(PaymentMethod::BOLT11 == KnownMethod::Bolt11);
        assert!(PaymentMethod::BOLT12 == KnownMethod::Bolt12);

        // Test serialization/deserialization consistency
        let methods = vec![
            PaymentMethod::BOLT11,
            PaymentMethod::BOLT12,
            PaymentMethod::Custom("test".to_string()),
        ];

        for method in methods {
            let serialized = serde_json::to_string(&method).unwrap();
            let deserialized: PaymentMethod = serde_json::from_str(&serialized).unwrap();
            assert_eq!(method, deserialized);
        }
    }

    #[test]
    fn test_payment_method_custom_name_validation() {
        for method in ["paypal", "pay-pal", "pay_pal", "pay123", "Pay-123_USD"] {
            assert!(
                PaymentMethod::is_valid_custom_method_name(method),
                "{method} should be valid"
            );
        }

        for method in [
            "",
            "pay pal",
            "pay/pal",
            "pay.pal",
            "pay:pal",
            "\u{00fc}mlaut",
        ] {
            assert!(
                !PaymentMethod::is_valid_custom_method_name(method),
                "{method} should be invalid"
            );
        }
    }

    #[test]
    fn test_payment_method_name_validation() {
        assert!(PaymentMethod::BOLT11.is_valid_method_name());
        assert!(PaymentMethod::Known(KnownMethod::Onchain).is_valid_method_name());
        assert!(PaymentMethod::Custom("pay-pal_123".to_string()).is_valid_method_name());
        assert!(!PaymentMethod::Custom("pay/pal".to_string()).is_valid_method_name());
    }

    #[test]
    fn test_payment_method_derived_method_name() {
        assert_eq!(PaymentMethod::BOLT11.derived_method_name(), "Bolt11");
        assert_eq!(
            PaymentMethod::Custom("apple-pay".to_string()).derived_method_name(),
            "Apple Pay"
        );
        assert_eq!(
            PaymentMethod::Custom("pay_pal".to_string()).derived_method_name(),
            "Pay Pal"
        );
    }

    /// Tests that is_bolt12 correctly identifies BOLT12 payment methods.
    ///
    /// This is critical for code that needs to distinguish between BOLT11 and BOLT12.
    /// If is_bolt12 always returns true or false, the wrong payment flow may be used.
    ///
    /// Mutant testing: Kills mutations that:
    /// - Replace is_bolt12 with true
    /// - Replace is_bolt12 with false
    #[test]
    fn test_is_bolt12_with_bolt12() {
        // BOLT12 should return true
        let method = PaymentMethod::BOLT12;
        assert!(method.is_bolt12());

        // Known BOLT12 should also return true
        let method = PaymentMethod::Known(KnownMethod::Bolt12);
        assert!(method.is_bolt12());
    }

    #[test]
    fn test_is_bolt12_with_non_bolt12() {
        // BOLT11 should return false
        let method = PaymentMethod::BOLT11;
        assert!(!method.is_bolt12());

        // Known BOLT11 should return false
        let method = PaymentMethod::Known(KnownMethod::Bolt11);
        assert!(!method.is_bolt12());

        // Custom methods should return false
        let method = PaymentMethod::Custom("paypal".to_string());
        assert!(!method.is_bolt12());

        let method = PaymentMethod::Custom("bolt12".to_string());
        assert!(!method.is_bolt12()); // String match is not the same as actual BOLT12
    }

    /// Tests that is_bolt12 correctly distinguishes between all payment method variants.
    #[test]
    fn test_is_bolt12_comprehensive() {
        // Test all variants
        assert!(PaymentMethod::BOLT12.is_bolt12());
        assert!(PaymentMethod::Known(KnownMethod::Bolt12).is_bolt12());

        assert!(!PaymentMethod::BOLT11.is_bolt12());
        assert!(!PaymentMethod::Known(KnownMethod::Bolt11).is_bolt12());
        assert!(!PaymentMethod::Custom("anything".to_string()).is_bolt12());
        assert!(!PaymentMethod::Custom("bolt12".to_string()).is_bolt12());
    }

    /// Tests that is_onchain correctly identifies onchain payment methods.
    ///
    /// Mutant testing: Kills mutations that:
    /// - Replace is_onchain with true
    /// - Replace is_onchain with false
    #[test]
    fn test_is_onchain_comprehensive() {
        assert!(PaymentMethod::Known(KnownMethod::Onchain).is_onchain());

        assert!(!PaymentMethod::BOLT11.is_onchain());
        assert!(!PaymentMethod::BOLT12.is_onchain());
        assert!(!PaymentMethod::Known(KnownMethod::Bolt11).is_onchain());
        assert!(!PaymentMethod::Known(KnownMethod::Bolt12).is_onchain());
        assert!(!PaymentMethod::Custom("anything".to_string()).is_onchain());
        assert!(!PaymentMethod::Custom("onchain".to_string()).is_onchain());
    }

    #[test]
    fn test_witness_serialization() {
        let htlc_witness = HTLCWitness {
            preimage: "preimage".to_string(),
            signatures: Some(vec!["sig1".to_string()]),
        };
        let witness = Witness::HTLCWitness(htlc_witness);

        let serialized = serde_json::to_string(&witness).unwrap();
        let deserialized: Witness = serde_json::from_str(&serialized).unwrap();

        assert!(matches!(deserialized, Witness::HTLCWitness(_)));

        let p2pk_witness = P2PKWitness {
            signatures: vec!["sig1".to_string(), "sig2".to_string()],
        };
        let witness = Witness::P2PKWitness(p2pk_witness);

        let serialized = serde_json::to_string(&witness).unwrap();
        let deserialized: Witness = serde_json::from_str(&serialized).unwrap();

        assert!(matches!(deserialized, Witness::P2PKWitness(_)));
    }

    #[test]
    fn test_proofs_methods_count_by_keyset() {
        let proofs: Proofs = serde_json::from_str(
            r#"[
                {"id":"009a1f293253e41e","amount":2,"secret":"secret1","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"},
                {"id":"009a1f293253e41e","amount":8,"secret":"secret2","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"},
                {"id":"00ad268c4d1f5826","amount":4,"secret":"secret3","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"}
            ]"#,
        ).unwrap();

        let counts = proofs.count_by_keyset();
        assert_eq!(counts.len(), 2);
        assert_eq!(counts[&Id::from_str("009a1f293253e41e").unwrap()], 2);
        assert_eq!(counts[&Id::from_str("00ad268c4d1f5826").unwrap()], 1);
    }

    #[test]
    fn test_proofs_methods_sum_by_keyset() {
        let proofs: Proofs = serde_json::from_str(
            r#"[
                {"id":"009a1f293253e41e","amount":2,"secret":"secret1","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"},
                {"id":"009a1f293253e41e","amount":8,"secret":"secret2","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"},
                {"id":"00ad268c4d1f5826","amount":4,"secret":"secret3","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"}
            ]"#,
        ).unwrap();

        let sums = proofs.sum_by_keyset();
        assert_eq!(sums.len(), 2);
        assert_eq!(
            sums[&Id::from_str("009a1f293253e41e").unwrap()],
            Amount::from(10)
        );
        assert_eq!(
            sums[&Id::from_str("00ad268c4d1f5826").unwrap()],
            Amount::from(4)
        );
    }

    #[test]
    fn test_proofs_methods_total_amount() {
        let proofs: Proofs = serde_json::from_str(
            r#"[
                {"id":"009a1f293253e41e","amount":2,"secret":"secret1","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"},
                {"id":"009a1f293253e41e","amount":8,"secret":"secret2","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"},
                {"id":"00ad268c4d1f5826","amount":4,"secret":"secret3","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"}
            ]"#,
        ).unwrap();

        let total = proofs.total_amount().unwrap();
        assert_eq!(total, Amount::from(14));
    }

    #[test]
    fn test_proofs_methods_ys() {
        let proofs: Proofs = serde_json::from_str(
            r#"[
                {"id":"009a1f293253e41e","amount":2,"secret":"secret1","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"},
                {"id":"009a1f293253e41e","amount":8,"secret":"secret2","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"}
            ]"#,
        ).unwrap();

        let ys = proofs.ys().unwrap();
        assert_eq!(ys.len(), 2);
        // Each Y is hash_to_curve of the secret, verify they're different
        assert_ne!(ys[0], ys[1]);
    }

    #[test]
    fn test_proofs_methods_hashset() {
        let proofs: Proofs = serde_json::from_str(
            r#"[
                {"id":"009a1f293253e41e","amount":2,"secret":"secret1","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"},
                {"id":"009a1f293253e41e","amount":8,"secret":"secret2","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"},
                {"id":"00ad268c4d1f5826","amount":4,"secret":"secret3","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"}
            ]"#,
        ).unwrap();

        let proof_set: HashSet<Proof> = proofs.into_iter().collect();

        // Test HashSet implementation of ProofsMethods
        let counts = proof_set.count_by_keyset();
        assert_eq!(counts.len(), 2);

        let sums = proof_set.sum_by_keyset();
        assert_eq!(sums.len(), 2);
        // Total should be 14 (2 + 8 + 4)
        let total: u64 = sums.values().map(|a| u64::from(*a)).sum();
        assert_eq!(total, 14);
    }

    #[test]
    fn test_hashset_total_amount() {
        let proofs: Proofs = serde_json::from_str(
            r#"[
                {"id":"009a1f293253e41e","amount":2,"secret":"secret1","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"},
                {"id":"009a1f293253e41e","amount":8,"secret":"secret2","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"},
                {"id":"00ad268c4d1f5826","amount":4,"secret":"secret3","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"}
            ]"#,
        )
        .unwrap();

        let proof_set: HashSet<Proof> = proofs.into_iter().collect();

        // Test total_amount directly on HashSet
        let total = proof_set.total_amount().unwrap();
        assert_eq!(total, Amount::from(14));
    }

    #[test]
    fn test_hashset_ys() {
        let proofs: Proofs = serde_json::from_str(
            r#"[
                {"id":"009a1f293253e41e","amount":2,"secret":"secret1","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"},
                {"id":"009a1f293253e41e","amount":8,"secret":"secret2","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"}
            ]"#,
        )
        .unwrap();

        let proof_set: HashSet<Proof> = proofs.into_iter().collect();

        // Test ys() directly on HashSet - should return 2 public keys
        let ys = proof_set.ys().unwrap();
        assert_eq!(ys.len(), 2);
        // Each Y is hash_to_curve of the secret, verify they're different
        assert_ne!(ys[0], ys[1]);
    }

    #[test]
    fn test_hashset_without_dleqs() {
        let proofs: Proofs = serde_json::from_str(
            r#"[
                {"id":"009a1f293253e41e","amount":2,"secret":"secret1","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"},
                {"id":"009a1f293253e41e","amount":8,"secret":"secret2","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"}
            ]"#,
        )
        .unwrap();

        let dleq = ProofDleq::new(
            SecretKey::from_slice(&[1; 32]).unwrap(),
            SecretKey::from_slice(&[2; 32]).unwrap(),
            SecretKey::from_slice(&[3; 32]).unwrap().into(),
        );
        let proof_set: HashSet<Proof> = proofs
            .into_iter()
            .map(|mut proof| {
                proof.dleq = Some(dleq.clone());
                proof
            })
            .collect();
        assert!(proof_set.iter().all(|proof| proof.dleq.is_some()));

        // Test without_dleqs() directly on HashSet
        let proofs_without_dleqs = proof_set.without_dleqs();
        assert_eq!(proofs_without_dleqs.len(), 2);
        // Verify all dleqs are None
        for proof in &proofs_without_dleqs {
            assert!(proof.dleq.is_none());
        }
    }

    #[test]
    fn test_proofs_without_dleqs_preserves_other_fields() {
        let mut proofs: Proofs = serde_json::from_str(
            r#"[
                {"id":"009a1f293253e41e","amount":2,"secret":"secret1","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"},
                {"id":"00ad268c4d1f5826","amount":8,"secret":"secret2","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"}
            ]"#,
        )
        .unwrap();
        let dleq = ProofDleq::new(
            SecretKey::from_slice(&[1; 32]).unwrap(),
            SecretKey::from_slice(&[2; 32]).unwrap(),
            SecretKey::from_slice(&[3; 32]).unwrap().into(),
        );
        proofs[0].dleq = Some(dleq.clone());
        proofs[1].dleq = Some(dleq.clone());

        let stripped = proofs.without_dleqs();

        assert_eq!(stripped.len(), proofs.len());
        assert!(stripped.iter().all(|proof| proof.dleq.is_none()));
        for (stripped, original) in stripped.iter().zip(&proofs) {
            assert_eq!(stripped.amount, original.amount);
            assert_eq!(stripped.keyset_id, original.keyset_id);
            assert_eq!(stripped.secret, original.secret);
            assert_eq!(stripped.c, original.c);
            assert_eq!(original.dleq, Some(dleq.clone()));
        }
    }

    #[test]
    fn test_proofs_without_p2pk_e_preserves_other_fields() {
        let p2pk_e = PublicKey::from_str(
            "02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea",
        )
        .unwrap();
        let mut proofs: Proofs = serde_json::from_str(
            r#"[
                {"id":"009a1f293253e41e","amount":2,"secret":"secret1","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"},
                {"id":"00ad268c4d1f5826","amount":8,"secret":"secret2","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"}
            ]"#,
        )
        .unwrap();
        proofs[0].p2pk_e = Some(p2pk_e);
        proofs[1].p2pk_e = Some(p2pk_e);

        let stripped = proofs.without_p2pk_e();

        assert_eq!(stripped.len(), proofs.len());
        assert!(stripped.iter().all(|proof| proof.p2pk_e.is_none()));
        assert_eq!(stripped[0].amount, proofs[0].amount);
        assert_eq!(stripped[0].keyset_id, proofs[0].keyset_id);
        assert_eq!(stripped[0].secret, proofs[0].secret);
        assert_eq!(stripped[0].c, proofs[0].c);
        assert_eq!(proofs[0].p2pk_e, Some(p2pk_e));
        assert_eq!(proofs[1].p2pk_e, Some(p2pk_e));
    }

    #[test]
    fn test_hashset_without_p2pk_e_preserves_all_proofs() {
        let p2pk_e = PublicKey::from_str(
            "02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea",
        )
        .unwrap();
        let mut proofs: Proofs = serde_json::from_str(
            r#"[
                {"id":"009a1f293253e41e","amount":2,"secret":"secret1","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"},
                {"id":"00ad268c4d1f5826","amount":8,"secret":"secret2","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"}
            ]"#,
        )
        .unwrap();
        proofs[0].p2pk_e = Some(p2pk_e);
        proofs[1].p2pk_e = Some(p2pk_e);

        let proof_set: HashSet<Proof> = proofs.clone().into_iter().collect();
        let stripped = proof_set.without_p2pk_e();

        assert_eq!(stripped.len(), proof_set.len());
        assert!(stripped.iter().all(|proof| proof.p2pk_e.is_none()));

        let stripped_keys: HashSet<_> = stripped.iter().map(|proof| proof.secret.clone()).collect();
        let original_keys: HashSet<_> = proofs.iter().map(|proof| proof.secret.clone()).collect();
        assert_eq!(stripped_keys, original_keys);
    }

    #[test]
    #[cfg(feature = "wallet")]
    fn test_with_p2bk_rejects_mismatched_ephemeral_keys_when_not_sig_all() {
        use crate::amount::{FeeAndAmounts, SplitTarget};
        use crate::nuts::nut11::SigFlag;
        use crate::Conditions;

        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
        let receiver_secret_key = crate::nuts::nut01::SecretKey::generate();
        let receiver_pubkey = receiver_secret_key.public_key();
        let conditions =
            Conditions::new(None, None, None, None, Some(SigFlag::SigInputs), None).unwrap();
        let ephemeral_keys = vec![crate::nuts::nut01::SecretKey::generate()];
        let fee_and_amounts = FeeAndAmounts::from((0, (0..32).map(|x| 2u64.pow(x)).collect()));

        let result = PreMintSecrets::with_p2bk(
            keyset_id,
            Amount::from(3_u64),
            &SplitTarget::default(),
            receiver_pubkey,
            Some(conditions),
            &ephemeral_keys,
            &fee_and_amounts,
        );

        assert!(result.is_err());
    }

    #[test]
    #[cfg(feature = "wallet")]
    fn test_with_p2bk_allows_single_ephemeral_key_for_sig_all() {
        use crate::amount::{FeeAndAmounts, SplitTarget};
        use crate::nuts::nut11::SigFlag;
        use crate::{Conditions, SpendingConditions};

        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
        let receiver_secret_key = crate::nuts::nut01::SecretKey::generate();
        let receiver_pubkey = receiver_secret_key.public_key();
        let conditions =
            Conditions::new(None, None, None, None, Some(SigFlag::SigAll), None).unwrap();
        let ephemeral_key = crate::nuts::nut01::SecretKey::generate();
        let fee_and_amounts = FeeAndAmounts::from((0, (0..32).map(|x| 2u64.pow(x)).collect()));

        let result = PreMintSecrets::with_p2bk(
            keyset_id,
            Amount::from(3_u64),
            &SplitTarget::default(),
            receiver_pubkey,
            Some(conditions),
            &[ephemeral_key],
            &fee_and_amounts,
        )
        .unwrap();

        assert_eq!(result.len(), 2);
        for premint in result.iter() {
            let spending_conditions = SpendingConditions::try_from(&premint.secret).unwrap();
            match spending_conditions {
                SpendingConditions::P2PKConditions { data, conditions } => {
                    assert_ne!(data, receiver_pubkey);
                    assert_eq!(conditions.unwrap().sig_flag, SigFlag::SigAll);
                }
                SpendingConditions::HTLCConditions { .. } => panic!("expected P2PK conditions"),
            }
        }
    }

    #[test]
    #[cfg(feature = "wallet")]
    fn test_with_p2bk_allows_one_ephemeral_key_per_output_when_not_sig_all() {
        use crate::amount::{FeeAndAmounts, SplitTarget};
        use crate::nuts::nut11::SigFlag;
        use crate::{Conditions, SpendingConditions};

        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
        let receiver_secret_key = crate::nuts::nut01::SecretKey::generate();
        let receiver_pubkey = receiver_secret_key.public_key();
        let conditions =
            Conditions::new(None, None, None, None, Some(SigFlag::SigInputs), None).unwrap();
        let ephemeral_keys = vec![
            crate::nuts::nut01::SecretKey::generate(),
            crate::nuts::nut01::SecretKey::generate(),
        ];
        let fee_and_amounts = FeeAndAmounts::from((0, (0..32).map(|x| 2u64.pow(x)).collect()));

        let result = PreMintSecrets::with_p2bk(
            keyset_id,
            Amount::from(3_u64),
            &SplitTarget::default(),
            receiver_pubkey,
            Some(conditions),
            &ephemeral_keys,
            &fee_and_amounts,
        )
        .unwrap();

        assert_eq!(result.len(), 2);
        for premint in result.iter() {
            let spending_conditions = SpendingConditions::try_from(&premint.secret).unwrap();
            match spending_conditions {
                SpendingConditions::P2PKConditions { data, conditions } => {
                    assert_ne!(data, receiver_pubkey);
                    assert_eq!(conditions.unwrap().sig_flag, SigFlag::SigInputs);
                }
                SpendingConditions::HTLCConditions { .. } => panic!("expected P2PK conditions"),
            }
        }
    }

    #[test]
    #[cfg(feature = "wallet")]
    fn test_with_p2bk_uses_canonical_slots_for_pubkeys_and_refund_keys() {
        use crate::amount::{FeeAndAmounts, SplitTarget};
        use crate::nuts::nut11::SigFlag;
        use crate::nuts::nut28::{blind_public_key, ecdh_kdf};
        use crate::{Conditions, SpendingConditions};

        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
        let receiver_secret_key = crate::nuts::nut01::SecretKey::generate();
        let receiver_pubkey = receiver_secret_key.public_key();
        let additional_key_1 = crate::nuts::nut01::SecretKey::generate().public_key();
        let additional_key_2 = crate::nuts::nut01::SecretKey::generate().public_key();
        let refund_key_1 = crate::nuts::nut01::SecretKey::generate().public_key();
        let refund_key_2 = crate::nuts::nut01::SecretKey::generate().public_key();
        let conditions = Conditions::new(
            Some(crate::util::unix_time() + 3600),
            Some(vec![additional_key_1, additional_key_2]),
            Some(vec![refund_key_1, refund_key_2]),
            Some(1),
            Some(SigFlag::SigAll),
            Some(1),
        )
        .unwrap();
        let ephemeral_key = crate::nuts::nut01::SecretKey::generate();
        let fee_and_amounts = FeeAndAmounts::from((0, (0..32).map(|x| 2u64.pow(x)).collect()));

        let premint_secrets = PreMintSecrets::with_p2bk(
            keyset_id,
            Amount::from(1_u64),
            &SplitTarget::default(),
            receiver_pubkey,
            Some(conditions.clone()),
            std::slice::from_ref(&ephemeral_key),
            &fee_and_amounts,
        )
        .unwrap();

        let premint = premint_secrets.iter().next().unwrap();
        let spending_conditions = SpendingConditions::try_from(&premint.secret).unwrap();

        match spending_conditions {
            SpendingConditions::P2PKConditions { data, conditions } => {
                let blinded_conditions = conditions.unwrap();

                let expected_primary = blind_public_key(
                    &receiver_pubkey,
                    &ecdh_kdf(&ephemeral_key, &receiver_pubkey, 0).unwrap(),
                )
                .unwrap();
                let expected_additional = vec![
                    blind_public_key(
                        &additional_key_1,
                        &ecdh_kdf(&ephemeral_key, &additional_key_1, 1).unwrap(),
                    )
                    .unwrap(),
                    blind_public_key(
                        &additional_key_2,
                        &ecdh_kdf(&ephemeral_key, &additional_key_2, 2).unwrap(),
                    )
                    .unwrap(),
                ];
                let expected_refund = vec![
                    blind_public_key(
                        &refund_key_1,
                        &ecdh_kdf(&ephemeral_key, &refund_key_1, 3).unwrap(),
                    )
                    .unwrap(),
                    blind_public_key(
                        &refund_key_2,
                        &ecdh_kdf(&ephemeral_key, &refund_key_2, 4).unwrap(),
                    )
                    .unwrap(),
                ];

                assert_eq!(data, expected_primary);
                assert_eq!(blinded_conditions.pubkeys.unwrap(), expected_additional);
                assert_eq!(blinded_conditions.refund_keys.unwrap(), expected_refund);
                assert_eq!(blinded_conditions.sig_flag, SigFlag::SigAll);
            }
            SpendingConditions::HTLCConditions { .. } => panic!("expected P2PK conditions"),
        }
    }

    /// Each key is blinded under its own slot, so a repeated key would blind
    /// into two different keys and hide the duplicate from verification. The
    /// rejection has to land before any output is built.
    #[test]
    #[cfg(feature = "wallet")]
    fn test_with_p2bk_rejects_duplicate_pubkeys_before_blinding() {
        use crate::amount::{FeeAndAmounts, SplitTarget};
        use crate::nuts::nut11::SigFlag;
        use crate::Conditions;

        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
        let receiver_secret_key = crate::nuts::nut01::SecretKey::generate();
        let mut bytes = receiver_secret_key.public_key().to_bytes();
        bytes[0] = 0x02;
        let pk_02 = PublicKey::from_slice(&bytes).unwrap();
        bytes[0] = 0x03;
        let pk_03 = PublicKey::from_slice(&bytes).unwrap();

        let conditions = Conditions {
            locktime: None,
            pubkeys: Some(vec![pk_03]),
            refund_keys: None,
            num_sigs: None,
            sig_flag: SigFlag::SigAll,
            num_sigs_refund: None,
        };
        let ephemeral_key = crate::nuts::nut01::SecretKey::generate();
        let fee_and_amounts = FeeAndAmounts::from((0, (0..32).map(|x| 2u64.pow(x)).collect()));

        let err = PreMintSecrets::with_p2bk(
            keyset_id,
            Amount::from(1_u64),
            &SplitTarget::default(),
            pk_02,
            Some(conditions),
            std::slice::from_ref(&ephemeral_key),
            &fee_and_amounts,
        )
        .expect_err("duplicate key should be rejected before blinding");

        assert!(
            matches!(
                err,
                Error::NUT10(crate::nuts::nut10::Error::NUT11(
                    crate::nuts::nut11::Error::DuplicatePubkey
                ))
            ),
            "Expected DuplicatePubkey, got: {err:?}"
        );
    }

    /// Every output in the batch carries the same conditions, so the batch has
    /// to be rejected before the first secret is built.
    #[test]
    #[cfg(feature = "wallet")]
    fn test_with_conditions_rejects_duplicate_pubkeys() {
        use crate::amount::{FeeAndAmounts, SplitTarget};
        use crate::nuts::nut11::SigFlag;
        use crate::{Conditions, SpendingConditions};

        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
        let pubkey = crate::nuts::nut01::SecretKey::generate().public_key();

        let conditions = Conditions {
            locktime: None,
            pubkeys: Some(vec![pubkey]),
            refund_keys: None,
            num_sigs: None,
            sig_flag: SigFlag::SigInputs,
            num_sigs_refund: None,
        };
        let fee_and_amounts = FeeAndAmounts::from((0, (0..32).map(|x| 2u64.pow(x)).collect()));

        let err = PreMintSecrets::with_conditions(
            keyset_id,
            Amount::from(2_u64),
            &SplitTarget::default(),
            &SpendingConditions::P2PKConditions {
                data: pubkey,
                conditions: Some(conditions),
            },
            &fee_and_amounts,
        )
        .expect_err("duplicate key should be rejected for the whole batch");

        assert!(
            matches!(
                err,
                Error::NUT10(crate::nuts::nut10::Error::NUT11(
                    crate::nuts::nut11::Error::DuplicatePubkey
                ))
            ),
            "Expected DuplicatePubkey, got: {err:?}"
        );
    }

    /// Primary and refund keys share the eleven-slot budget. Twelve slots
    /// have to fail as TooManyPubkeys, not as the
    /// InvalidCanonicalSlot the key derivation would raise on its own.
    #[test]
    #[cfg(feature = "wallet")]
    fn test_with_p2bk_enforces_shared_nut28_slot_limit() {
        use crate::amount::{FeeAndAmounts, SplitTarget};
        use crate::nuts::nut11::SigFlag;
        use crate::Conditions;

        for (pubkey_count, refund_count) in [(10, 0), (11, 0), (5, 5), (5, 6)] {
            let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
            let receiver_pubkey = crate::nuts::nut01::SecretKey::generate().public_key();
            let pubkeys: Vec<PublicKey> = (0..pubkey_count)
                .map(|_| crate::nuts::nut01::SecretKey::generate().public_key())
                .collect();

            let refund_keys = (refund_count > 0).then(|| {
                (0..refund_count)
                    .map(|_| crate::nuts::nut01::SecretKey::generate().public_key())
                    .collect()
            });
            let conditions = Conditions {
                locktime: Some(u64::MAX),
                pubkeys: Some(pubkeys),
                refund_keys,
                num_sigs: Some(1),
                sig_flag: SigFlag::SigAll,
                num_sigs_refund: None,
            };
            let ephemeral_key = crate::nuts::nut01::SecretKey::generate();
            let fee_and_amounts = FeeAndAmounts::from((0, (0..32).map(|x| 2u64.pow(x)).collect()));

            let result = PreMintSecrets::with_p2bk(
                keyset_id,
                Amount::from(1_u64),
                &SplitTarget::default(),
                receiver_pubkey,
                Some(conditions),
                std::slice::from_ref(&ephemeral_key),
                &fee_and_amounts,
            );
            if pubkey_count + refund_count == 10 {
                assert_eq!(result.expect("eleven slots should be accepted").len(), 1);
                continue;
            }
            let err = result.expect_err("twelve slots should be rejected");

            assert!(
                matches!(
                    err,
                    Error::NUT10(crate::nuts::nut10::Error::NUT11(
                        crate::nuts::nut11::Error::TooManyPubkeys { slots: 12 }
                    ))
                ),
                "Expected TooManyPubkeys, got: {err:?}"
            );
        }
    }

    #[test]
    fn test_blind_signature_partial_cmp() {
        let sig1 = BlindSignature {
            issued_commitment: None,
            c_pq: None,
            amount: Amount::from(10),
            keyset_id: Id::from_str("009a1f293253e41e").unwrap(),
            c: DhkePoint::from_hex_any_curve(
                "02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea",
            )
            .unwrap(),
            dleq: None,
        };
        let sig2 = BlindSignature {
            issued_commitment: None,
            c_pq: None,
            amount: Amount::from(20),
            keyset_id: Id::from_str("009a1f293253e41e").unwrap(),
            c: DhkePoint::from_hex_any_curve(
                "02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea",
            )
            .unwrap(),
            dleq: None,
        };
        let sig3 = BlindSignature {
            issued_commitment: None,
            c_pq: None,
            amount: Amount::from(10),
            keyset_id: Id::from_str("009a1f293253e41e").unwrap(),
            c: DhkePoint::from_hex_any_curve(
                "02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea",
            )
            .unwrap(),
            dleq: None,
        };

        // Test partial_cmp
        assert_eq!(sig1.partial_cmp(&sig2), Some(Ordering::Less));
        assert_eq!(sig2.partial_cmp(&sig1), Some(Ordering::Greater));
        assert_eq!(sig1.partial_cmp(&sig3), Some(Ordering::Equal));

        // Verify sorting works
        let mut sigs = [sig2.clone(), sig1.clone(), sig3.clone()];
        sigs.sort();
        assert_eq!(sigs[0].amount, Amount::from(10));
        assert_eq!(sigs[2].amount, Amount::from(20));
    }

    #[test]
    fn test_witness_preimage() {
        // Test HTLCWitness returns Some(preimage)
        let htlc_witness = HTLCWitness {
            preimage: "test_preimage".to_string(),
            signatures: Some(vec!["sig1".to_string()]),
        };
        let witness = Witness::HTLCWitness(htlc_witness);
        assert_eq!(witness.preimage(), Some("test_preimage".to_string()));

        // Test P2PKWitness returns None
        let p2pk_witness = P2PKWitness {
            signatures: vec!["sig1".to_string()],
        };
        let witness = Witness::P2PKWitness(p2pk_witness);
        assert_eq!(witness.preimage(), None);
    }

    #[test]
    fn test_proof_is_active() {
        let proof: Proof = serde_json::from_str(
            r#"{"id":"009a1f293253e41e","amount":2,"secret":"secret1","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"}"#,
        ).unwrap();

        let active_keyset_id = Id::from_str("009a1f293253e41e").unwrap();
        let inactive_keyset_id = Id::from_str("00ad268c4d1f5826").unwrap();

        // Test is_active returns true when keyset is in active list
        assert!(proof.is_active(&[active_keyset_id]));

        // Test is_active returns false when keyset is not in active list
        assert!(!proof.is_active(&[inactive_keyset_id]));

        // Test with empty list
        assert!(!proof.is_active(&[]));

        // Test with multiple active keysets
        assert!(proof.is_active(&[inactive_keyset_id, active_keyset_id]));
    }

    /// Helper function to compute hash of a value
    fn compute_hash<T: Hash>(value: &T) -> u64 {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn test_proof_hash_uses_secret() {
        // Two proofs with same secret should hash to the same value
        let proof1: Proof = serde_json::from_str(
            r#"{"id":"009a1f293253e41e","amount":2,"secret":"same_secret","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"}"#,
        ).unwrap();

        let proof2: Proof = serde_json::from_str(
            r#"{"id":"00ad268c4d1f5826","amount":8,"secret":"same_secret","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"}"#,
        ).unwrap();

        // Same secret = same hash (even with different keyset_id and amount)
        assert_eq!(compute_hash(&proof1), compute_hash(&proof2));

        // Different secret = different hash
        let proof3: Proof = serde_json::from_str(
            r#"{"id":"009a1f293253e41e","amount":2,"secret":"different_secret","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"}"#,
        ).unwrap();

        assert_ne!(compute_hash(&proof1), compute_hash(&proof3));
    }

    #[test]
    fn test_proof_v4_hash_uses_secret() {
        let proof1: Proof = serde_json::from_str(
            r#"{"id":"009a1f293253e41e","amount":2,"secret":"same_secret","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"}"#,
        ).unwrap();

        let proof2: Proof = serde_json::from_str(
            r#"{"id":"00ad268c4d1f5826","amount":8,"secret":"same_secret","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"}"#,
        ).unwrap();

        let proof_v4_1: ProofV4 = proof1.into();
        let proof_v4_2: ProofV4 = proof2.into();

        // Same secret = same hash
        assert_eq!(compute_hash(&proof_v4_1), compute_hash(&proof_v4_2));

        // Different secret = different hash
        let proof3: Proof = serde_json::from_str(
            r#"{"id":"009a1f293253e41e","amount":2,"secret":"different_secret","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"}"#,
        ).unwrap();
        let proof_v4_3: ProofV4 = proof3.into();

        assert_ne!(compute_hash(&proof_v4_1), compute_hash(&proof_v4_3));
    }

    #[test]
    fn test_proof_v3_hash_uses_secret() {
        let proof1: Proof = serde_json::from_str(
            r#"{"id":"009a1f293253e41e","amount":2,"secret":"same_secret","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"}"#,
        ).unwrap();

        let proof2: Proof = serde_json::from_str(
            r#"{"id":"00ad268c4d1f5826","amount":8,"secret":"same_secret","C":"029e8e5050b890a7d6c0968db16bc1d5d5fa040ea1de284f6ec69d61299f671059"}"#,
        ).unwrap();

        let proof_v3_1: ProofV3 = proof1.into();
        let proof_v3_2: ProofV3 = proof2.into();

        // Same secret = same hash
        assert_eq!(compute_hash(&proof_v3_1), compute_hash(&proof_v3_2));

        // Different secret = different hash
        let proof3: Proof = serde_json::from_str(
            r#"{"id":"009a1f293253e41e","amount":2,"secret":"different_secret","C":"02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea"}"#,
        ).unwrap();
        let proof_v3_3: ProofV3 = proof3.into();

        assert_ne!(compute_hash(&proof_v3_1), compute_hash(&proof_v3_3));
    }

    #[test]
    fn test_currency_unit_from_str_and_display() {
        assert_eq!(CurrencyUnit::from_str("sat").unwrap(), CurrencyUnit::Sat);
        assert_eq!(CurrencyUnit::from_str("SAT").unwrap(), CurrencyUnit::Sat);
        assert_eq!(CurrencyUnit::from_str("MsAt").unwrap(), CurrencyUnit::Msat);
        assert_eq!(CurrencyUnit::from_str("uSd").unwrap(), CurrencyUnit::Usd);
        assert_eq!(CurrencyUnit::from_str("eUr").unwrap(), CurrencyUnit::Eur);
        assert_eq!(CurrencyUnit::from_str("aUtH").unwrap(), CurrencyUnit::Auth);

        // Non-ASCII case-folding characters (e.g. U+017F long s) are treated as custom units
        assert_eq!(
            CurrencyUnit::from_str("ſat").unwrap(),
            CurrencyUnit::Custom("ſat".into())
        );

        assert_eq!(CurrencyUnit::Sat.to_string(), "sat");
        assert_eq!(format!("{:6}", CurrencyUnit::Sat), "sat   ");
        assert_eq!(
            format!("{:6}", CurrencyUnit::Custom("  BTC ".into())),
            "btc   "
        );
    }

    #[test]
    #[cfg(feature = "mint")]
    #[allow(deprecated)]
    fn test_currency_unit_derivation_index() {
        // Each currency unit should have a specific derivation index
        // These values are important for key derivation compatibility
        assert_eq!(CurrencyUnit::Sat.derivation_index(), Some(0));
        assert_eq!(CurrencyUnit::Msat.derivation_index(), Some(1));
        assert_eq!(CurrencyUnit::Usd.derivation_index(), Some(2));
        assert_eq!(CurrencyUnit::Eur.derivation_index(), Some(3));
        assert_eq!(CurrencyUnit::Auth.derivation_index(), Some(4));

        // Custom units should return None
        assert_eq!(CurrencyUnit::Custom("btc".into()).derivation_index(), None);
    }

    #[test]
    fn v3_proof_v4_conversions_strip_witness() {
        let keyset_id =
            Id::from_str("02aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .unwrap();
        let sig = "8e78d060669184b2aad25d26dc7b332c3c75c4f669d3cfcb39c203e84ebaa8db61e8b28e161b2009b524c3bd8f554aaa498e7bf583b2870948b2c17bbca0dc7e";
        let witness = Witness::Nutroot(
            crate::nuts::nut10::nutroot::RawNutrootWitness::new(format!(
                r#"{{"signatures":["{sig}"]}}"#
            ))
            .unwrap(),
        );
        let secret = Secret::from_str(&crate::SecretKey::generate().public_key().to_hex()).unwrap();
        let c = DhkePoint::from(crate::nuts::nut01::BlsG1PublicKey::hash_to_curve(
            b"test_v3_proof_v4_strip",
        ));

        let proof = Proof {
            amount: Amount::from(1),
            keyset_id,
            secret: secret.clone(),
            c,
            witness: Some(witness.clone()),
            dleq: None,
            p2pk_e: None,
            spend_info: None,
            c_pq: None,
        };
        let v4_from_proof = ProofV4::from(proof);
        assert!(v4_from_proof.witness.is_none());

        let proof_v3 = ProofV3 {
            amount: Amount::from(1),
            keyset_id: keyset_id.into(),
            secret,
            c,
            witness: Some(witness),
            dleq: None,
            spend_info: None,
        };
        let v4_from_v3 = ProofV4::from(proof_v3);
        assert!(v4_from_v3.witness.is_none());
    }
}
