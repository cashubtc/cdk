//! Byte encodings shared by NUT-501 HTTP messages, tokens and local storage.
use core::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::util::hex;

/// Exactly N bytes. JSON encodes these as lowercase hex and CBOR as a byte string.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Bytes<const N: usize>(pub [u8; N]);

impl<const N: usize> fmt::Debug for Bytes<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Bytes({N} bytes)")
    }
}
impl<const N: usize> Serialize for Bytes<N> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            s.serialize_str(&hex::encode(self.0))
        } else {
            s.serialize_bytes(&self.0)
        }
    }
}
impl<'de, const N: usize> Deserialize<'de> for Bytes<N> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        if d.is_human_readable() {
            let value = String::deserialize(d)?;
            if value.len() != N * 2 || value.bytes().any(|c| c.is_ascii_uppercase()) {
                return Err(serde::de::Error::custom("invalid NUT-501 hex encoding"));
            }
            let mut bytes = [0; N];
            hex::decode_to_slice(value, &mut bytes).map_err(serde::de::Error::custom)?;
            Ok(Self(bytes))
        } else {
            let value = serde_bytes::ByteBuf::deserialize(d)?;
            Ok(Self(value.as_ref().try_into().map_err(|_| {
                serde::de::Error::custom("invalid NUT-501 byte length")
            })?))
        }
    }
}

/// A public proof with the note's position when covered by an aggregate.
/// Notes in the same aggregate share the proof bytes in memory.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct TransferProof {
    bytes: std::sync::Arc<[u8]>,
    slot: Option<usize>,
}

impl fmt::Debug for TransferProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransferProof")
            .field("len", &self.bytes.len())
            .field("slot", &self.slot)
            .finish()
    }
}

impl TransferProof {
    /// Parse the exact size of a one-note proof.
    pub fn standalone(bytes: Vec<u8>) -> Result<Self, &'static str> {
        if bytes.len() != 9109 {
            return Err("invalid standalone proof length");
        }
        Ok(Self {
            bytes: bytes.into(),
            slot: None,
        })
    }
    /// Index within the original proving order for an indexed proof.
    pub fn position(&self) -> Option<usize> {
        self.slot
    }

    /// Whether the proof is carried directly on its input.
    pub fn is_standalone(&self) -> bool {
        self.slot.is_none()
    }
    /// Public proof bytes in proving order.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    /// Serialize a local record, retaining aggregate membership on recovery.
    pub fn to_storage(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        if let Some(slot) = self.slot {
            bytes.push(slot as u8);
        }
        bytes.extend_from_slice(self.bytes());
        bytes
    }
    /// Load a local record, including a one-note indexed batch.
    pub fn from_storage(bytes: Vec<u8>) -> Result<Self, &'static str> {
        if bytes.len() == 9109 {
            return Self::standalone(bytes);
        }
        let (&slot, proof) = bytes.split_first().ok_or("missing transfer proof")?;
        if !(1..=16).any(|k| length(k) == Some(proof.len()) && usize::from(slot) < k) {
            return Err("invalid indexed proof length or position");
        }
        Ok(Self {
            bytes: proof.into(),
            slot: Some(slot.into()),
        })
    }
}

impl Serialize for TransferProof {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.slot.is_some() {
            return Err(serde::ser::Error::custom(
                "aggregate needs its enclosing request",
            ));
        }
        if s.is_human_readable() {
            s.serialize_str(&hex::encode(self.bytes()))
        } else {
            s.serialize_bytes(self.bytes())
        }
    }
}
impl<'de> Deserialize<'de> for TransferProof {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let bytes = Bytes::<9109>::deserialize(d)?;
        Self::standalone(bytes.0.to_vec()).map_err(serde::de::Error::custom)
    }
}
pub(crate) fn omit_standalone(value: &Option<TransferProof>) -> bool {
    value.as_ref().is_none_or(|p| p.slot.is_some())
}

fn length(k: usize) -> Option<usize> {
    if (1..=16).contains(&k) {
        Some(2696 + 6413 * k)
    } else {
        None
    }
}

/// An ordered subset of inputs covered by one proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqBatchProof {
    /// Zero-based input indices in proving order.
    pub indices: Vec<usize>,
    /// Raw proof bytes (lowercase hexadecimal in JSON).
    #[serde(serialize_with = "serialize_hex", deserialize_with = "deserialize_hex")]
    pub proof: Vec<u8>,
}
fn serialize_hex<S: Serializer>(value: &[u8], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&hex::encode(value))
}
fn deserialize_hex<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    let s = String::deserialize(d)?;
    if s.len() > 2 * (2696 + 6413 * 16) || s.bytes().any(|c| c.is_ascii_uppercase()) {
        return Err(serde::de::Error::custom("invalid aggregate proof encoding"));
    }
    hex::decode(s).map_err(serde::de::Error::custom)
}

/// Resolve all indexed proofs into note-local references without exposing any issuance witness.
pub fn attach(
    inputs: &mut [super::Proof],
    batches: Option<Vec<PqBatchProof>>,
) -> Result<(), &'static str> {
    if batches.as_ref().is_some_and(Vec::is_empty) {
        return Err("empty pq_proofs");
    }
    for batch in batches.unwrap_or_default() {
        if length(batch.indices.len()) != Some(batch.proof.len()) {
            return Err("invalid batch size");
        }
        let bytes: std::sync::Arc<[u8]> = batch.proof.into();
        for (slot, index) in batch.indices.into_iter().enumerate() {
            let proof = inputs.get_mut(index).ok_or("batch index out of bounds")?;
            if proof.keyset_id.get_version() != crate::KeySetVersion::Version03
                || proof.c_pq.is_some()
            {
                return Err("overlapping or non-hybrid proof");
            }
            proof.c_pq = Some(TransferProof {
                bytes: std::sync::Arc::clone(&bytes),
                slot: Some(slot),
            });
        }
    }
    if inputs
        .iter()
        .any(|p| p.c_pq.is_some() != (p.keyset_id.get_version() == crate::KeySetVersion::Version03))
    {
        return Err("missing or unexpected PQ coverage");
    }
    Ok(())
}

/// Rebuild batch indices after combining tokens, retaining their original proving order.
pub fn batches(inputs: &[super::Proof]) -> Result<Vec<PqBatchProof>, &'static str> {
    use std::collections::HashMap;
    let mut groups = HashMap::<&[u8], Vec<(usize, usize)>>::new();
    for (index, p) in inputs.iter().enumerate() {
        if p.c_pq.is_some() != (p.keyset_id.get_version() == crate::KeySetVersion::Version03) {
            return Err("missing or unexpected PQ coverage");
        }
        if let Some(proof) = &p.c_pq {
            if let Some(slot) = proof.slot {
                groups.entry(proof.bytes()).or_default().push((slot, index));
            }
        }
    }
    let mut batches = Vec::new();
    for (proof, mut slots) in groups {
        slots.sort_unstable();
        if length(slots.len()) != Some(proof.len())
            || slots.iter().enumerate().any(|(i, (s, _))| i != *s)
        {
            return Err("incomplete aggregate");
        }
        batches.push(PqBatchProof {
            indices: slots.into_iter().map(|(_, i)| i).collect(),
            proof: proof.to_vec(),
        });
    }
    batches.sort_by_key(|b| b.indices[0]);
    Ok(batches)
}

macro_rules! proof_array {
    ($module:ident,$field:ident) => {
        pub(crate) mod $module {
            use super::*;
            pub(crate) fn serialize<S: Serializer>(
                values: &[super::super::Proof],
                s: S,
            ) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeMap;
                let batches = batches(values).map_err(serde::ser::Error::custom)?;
                let mut map = s.serialize_map(None)?;
                map.serialize_entry(stringify!($field), values)?;
                if !batches.is_empty() {
                    map.serialize_entry("pq_proofs", &batches)?;
                }
                map.end()
            }
            pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
                d: D,
            ) -> Result<Vec<super::super::Proof>, D::Error> {
                #[derive(Deserialize)]
                struct Raw {
                    $field: Vec<super::super::Proof>,
                    #[serde(default, deserialize_with = "super::present")]
                    pq_proofs: Option<Vec<PqBatchProof>>,
                }
                let mut raw = Raw::deserialize(d)?;
                attach(&mut raw.$field, raw.pq_proofs).map_err(serde::de::Error::custom)?;
                Ok(raw.$field)
            }
        }
    };
}
proof_array!(spend, inputs);
proof_array!(payment, proofs);

/// A present optional field must have a value, including when parsing JSON null.
pub(crate) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}
