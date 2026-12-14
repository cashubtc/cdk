//! JSON issuance messages for hybrid outputs.
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{BlsG1PublicKey, KeysetId};
use crate::util::hex;
use crate::Amount;

pub(super) fn decode_fixed<'de, const N: usize, D: Deserializer<'de>>(
    d: D,
) -> Result<[u8; N], D::Error> {
    let value = String::deserialize(d)?;
    if value.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(serde::de::Error::custom("expected lowercase hexadecimal"));
    }
    let mut bytes = [0; N];
    hex::decode_to_slice(value, &mut bytes).map_err(serde::de::Error::custom)?;
    Ok(bytes)
}

fn encode_fixed<const N: usize, S: Serializer>(bytes: &[u8; N], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&hex::encode(bytes))
}

fn decode_point<'de, D: Deserializer<'de>>(d: D) -> Result<BlsG1PublicKey, D::Error> {
    BlsG1PublicKey::from_bytes(&decode_fixed::<48, _>(d)?).map_err(serde::de::Error::custom)
}

fn encode_point<S: Serializer>(point: &BlsG1PublicKey, s: S) -> Result<S::Ok, S::Error> {
    encode_fixed(&point.to_bytes(), s)
}

/// A wallet's hybrid blinded output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlindedMessage {
    /// Requested denomination, or zero for a blank output.
    pub amount: Amount,
    /// Full V4 keyset identifier.
    pub id: KeysetId,
    /// Classical commitment.
    #[serde(
        rename = "B_",
        serialize_with = "encode_point",
        deserialize_with = "decode_point"
    )]
    pub b: BlsG1PublicKey,
    /// Amount-independent PQ commitment.
    #[serde(
        rename = "B_pq",
        serialize_with = "encode_fixed",
        deserialize_with = "decode_fixed"
    )]
    pub b_pq: [u8; 32],
}

/// The mint's hybrid issuance response.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlindSignature {
    /// Signed denomination.
    pub amount: Amount,
    /// Full V4 keyset identifier.
    pub id: KeysetId,
    /// Classical blinded signature.
    #[serde(
        rename = "C_",
        serialize_with = "encode_point",
        deserialize_with = "decode_point"
    )]
    pub c: BlsG1PublicKey,
    /// Private UOV issuance signature.
    #[serde(
        rename = "C_pq_",
        serialize_with = "encode_fixed",
        deserialize_with = "decode_fixed"
    )]
    pub c_pq: [u8; 119],
}

impl core::fmt::Debug for BlindSignature {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BlindSignature")
            .field("amount", &self.amount)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

pub(super) fn encode_proof<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&hex::encode(bytes))
}

pub(super) fn decode_proof<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    let value = String::deserialize(d)?;
    let max = vole_mole_cashu::proof_bytes(vole_mole_cashu::MAX_BATCH_NOTES)
        .map_err(serde::de::Error::custom)?;
    if value.len() > max * 2 || value.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(serde::de::Error::custom("invalid NUT-501 proof encoding"));
    }
    hex::decode(value).map_err(serde::de::Error::custom)
}
