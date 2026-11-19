//! Spend info (NUT-00, v3 keysets)
//!
//! A token entry for a v3 proof carries the spend info its receiver needs:
//!
//! | JSON   | V4  | Content                                   |
//! | ------ | --- | ----------------------------------------- |
//! | `k`    | `k` | bearer private key, 32 bytes              |
//! | `E`    | `e` | ephemeral public key, 33 bytes (NUT-28)   |
//! | `K`    | `i` | internal public key, 33 bytes             |
//! | `tree` | `t` | serialized leaves, in slot order          |
//! | `u`    | `u` | NUMS offset, 32 bytes                     |
//!
//! JSON carries hex strings, V4 tokens CBOR byte strings. Unknown fields are
//! ignored but preserved when re-serializing in the same format; they are
//! dropped when converting between JSON and CBOR, which encode values
//! differently.

use std::fmt;

use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::nuts::nut01::{PublicKey, SecretKey};
use crate::nuts::nut10::nutroot::internal_key::nums_h;
use crate::nuts::nut10::nutroot::{
    self, merkle_root, nums_internal_key, tweak, tweaked_key, tweaked_secret_key,
};
use crate::nuts::nut10::nutroot::{Leaf, LeafBytes, ParsedLeaf, MAX_LEAVES};
use crate::nuts::nut28::slot_map::{derive_slot_key_for, derive_slot_keys};
use crate::util::hex;
use crate::SECP256K1;

/// Spend info error
#[derive(Debug, Error)]
pub enum Error {
    /// The spend info's shape is invalid
    #[error("Malformed spend info: {0}")]
    Malformed(&'static str),
    /// A field has the wrong length or is not a valid key
    #[error("Invalid spend info field `{0}`")]
    InvalidField(&'static str),
    /// The spend info does not rebuild the secret
    #[error("Spend info does not reconstruct the secret")]
    Mismatch,
    /// A disclosed `K` differs from the internal key derived from `k`
    #[error("Disclosed internal key differs from the derived one")]
    InternalKeyMismatch,
    /// `K - u*G` is not the NUMS point
    #[error("Internal key is not the NUMS offset of u")]
    NotNums,
    /// The proof is keyed to `E` and the wallet has no key to derive from it
    #[error("No receiver key to derive the internal key from E")]
    NoReceiverKey,
    /// The proof's secret is not a point
    #[error(transparent)]
    Secret(#[from] crate::secret::Error),
    /// A leaf or tree error
    #[error(transparent)]
    Nutroot(#[from] nutroot::Error),
    /// A slot derivation error
    #[error(transparent)]
    Nut28(#[from] crate::nuts::nut28::Error),
}

/// The spend info of a v3 proof
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SpendInfo {
    /// Bearer private key
    pub k: Option<SecretKey>,
    /// Ephemeral public key (receiver-keyed, NUT-28)
    pub e: Option<PublicKey>,
    /// Internal public key
    pub internal_key: Option<PublicKey>,
    /// Serialized leaves, in slot order
    pub tree: Option<Vec<LeafBytes>>,
    /// NUMS offset
    pub u: Option<SecretKey>,
    unknown: Unknown,
}

/// Unknown fields, kept in the format they arrived in
#[derive(Clone, Default)]
enum Unknown {
    #[default]
    None,
    Json(serde_json::Map<String, serde_json::Value>),
    Cbor(Vec<(ciborium::Value, ciborium::Value)>),
}

impl PartialEq for Unknown {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::None, Self::None) => true,
            (Self::Json(a), Self::Json(b)) => a == b,
            (Self::Cbor(a), Self::Cbor(b)) => a == b,
            _ => false,
        }
    }
}

// Unknown CBOR values are compared structurally; spend info never holds
// floats of its own, so equality is reflexive in practice.
impl Eq for Unknown {}

impl fmt::Debug for SpendInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpendInfo")
            .field("k", &self.k.as_ref().map(|_| "[REDACTED]"))
            .field("E", &self.e)
            .field("K", &self.internal_key)
            .field("tree", &self.tree)
            .field("u", &self.u.as_ref().map(|_| "[REDACTED]"))
            .finish_non_exhaustive()
    }
}

/// What check 1 reconstructed for a proof
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reconstruction {
    /// The internal key the secret is built from
    pub internal_key: PublicKey,
    /// How the internal key was conveyed
    pub source: KeySource,
    /// The secret key that spends by the key path, if the wallet holds it
    pub key_path_key: Option<SecretKey>,
    /// The disclosed leaves, parsed, in transmitted order
    pub leaves: Vec<Leaf>,
    /// Whether the internal key is a NUMS offset: no key path exists
    pub script_only: bool,
}

/// The route by which spend info conveys the internal key
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    /// `k*G` from a bearer `k`
    Bearer,
    /// Derived from `E` with the receiver's key (NUT-28 slot 0)
    ReceiverKeyed,
    /// `K` disclosed as is
    Disclosed,
    /// `H + u*G` from a NUMS offset `u`: script-only
    Nums,
}

impl SpendInfo {
    /// Bearer spend info: "here is the key"
    pub fn bearer(k: SecretKey) -> Self {
        Self {
            k: Some(k),
            ..Default::default()
        }
    }

    fn known_len(&self) -> usize {
        [
            self.k.is_some(),
            self.e.is_some(),
            self.internal_key.is_some(),
            self.u.is_some(),
            self.tree.is_some(),
        ]
        .into_iter()
        .filter(|present| *present)
        .count()
    }

    /// Whether any known NUT-00 spend-info fields (`k`, `E`, `K`, `u`, `tree`) are present
    ///
    /// Per NUT-00 receive check 1, when this is `false` (for example `{}` or
    /// unknown forward-compatibility fields only), there is nothing to
    /// reconstruct and callers should skip [`Self::reconstruct`] and let
    /// check 2 decide.
    pub fn has_known_fields(&self) -> bool {
        self.known_len() > 0
    }

    /// Whether unknown fields were received
    pub fn has_unknown_fields(&self) -> bool {
        !matches!(self.unknown, Unknown::None)
    }

    /// Check the shape rules
    ///
    /// `k` is exclusive with `E` and with `u`; `tree` holds at least one and
    /// at most 8 leaves; `u` needs a `tree` and `K`; a `tree` needs `k`, `E`
    /// or `K`.
    pub fn validate(&self) -> Result<(), Error> {
        if self.k.is_some() && self.e.is_some() {
            return Err(Error::Malformed("k and E are exclusive"));
        }
        if self.k.is_some() && self.u.is_some() {
            return Err(Error::Malformed("k and u are exclusive"));
        }
        if self.u.is_some() && self.internal_key.is_none() {
            return Err(Error::Malformed("u without K"));
        }
        match &self.tree {
            Some(tree) if tree.is_empty() => return Err(Error::Malformed("empty tree")),
            Some(tree) if tree.len() > MAX_LEAVES => {
                return Err(Error::Malformed("more than 8 leaves"))
            }
            Some(_) => {
                if self.k.is_none() && self.e.is_none() && self.internal_key.is_none() {
                    return Err(Error::Malformed("a tree needs k, E or K"));
                }
            }
            None => {
                if self.u.is_some() {
                    return Err(Error::Malformed("u without a tree"));
                }
            }
        }
        Ok(())
    }

    /// Receive check 1: rebuild `secret` from the spend info
    ///
    /// `receiver_key` is the wallet's static key, used when the proof is
    /// keyed to `E` or when the wallet holds the scalar of a disclosed `K`.
    /// Callers should check [`Self::has_known_fields`] first: per NUT-00, a
    /// spend info with no known fields (empty or unknown-only) has nothing to
    /// reconstruct and falls through to check 2. Rejects malformed spend info,
    /// leaves that do not parse as core leaves, and any mismatch with the
    /// secret. Points compare as full 33-byte encodings.
    pub fn reconstruct(
        &self,
        secret: &PublicKey,
        receiver_key: Option<&SecretKey>,
    ) -> Result<Reconstruction, Error> {
        self.validate()?;

        // The internal key, by NUT-10's precedence: bearer, NUMS,
        // receiver-keyed, disclosed. A NUMS internal key is H + u*G, and E
        // then serves slots 1.. only. `validate` has refused `u` beside a
        // bearer `k`, and `u` without the `K` it must reproduce.
        let (internal_key, source, internal_secret) = match (&self.u, &self.k, &self.e) {
            (Some(u), None, _) => {
                let nums = nums_internal_key(u)?;
                if self.internal_key.is_some_and(|k| k != nums) {
                    return Err(Error::NotNums);
                }
                (nums, KeySource::Nums, None)
            }
            (Some(_), Some(_), _) => return Err(Error::Malformed("bearer k with a NUMS u")),
            (None, Some(k), _) => {
                // On routes 1 and 2, a disclosed K that differs from the
                // internal key must reject.
                if self
                    .internal_key
                    .is_some_and(|disclosed| disclosed != k.public_key())
                {
                    return Err(Error::InternalKeyMismatch);
                }
                (k.public_key(), KeySource::Bearer, Some(k.clone()))
            }
            (None, None, Some(e)) => match self.internal_key {
                // Route 3 applies when `K` equals the key derived from `E` at
                // slot 0; otherwise fall through to route 4 (`K` disclosed,
                // `E` blinding leaf keys only).
                Some(disclosed) => {
                    if let Some(receiver_key) = receiver_key {
                        if let Some(derived) = derive_slot_key_for(receiver_key, e, 0, &disclosed)?
                        {
                            return self.reconstruct_from(
                                secret,
                                derived.public_key(),
                                KeySource::ReceiverKeyed,
                                Some(derived),
                            );
                        }
                    }
                    let internal_secret = receiver_key
                        .filter(|key| key.public_key() == disclosed)
                        .cloned();
                    (disclosed, KeySource::Disclosed, internal_secret)
                }
                // Standard derivation, then the negated one for a key the
                // sender lifted from x-only (NUT-28).
                None => {
                    let receiver_key = receiver_key.ok_or(Error::NoReceiverKey)?;
                    let mut last = Error::Mismatch;
                    for derived in derive_slot_keys(receiver_key, e, 0)? {
                        match self.reconstruct_from(
                            secret,
                            derived.public_key(),
                            KeySource::ReceiverKeyed,
                            Some(derived),
                        ) {
                            Ok(reconstruction) => return Ok(reconstruction),
                            Err(err) => last = err,
                        }
                    }
                    return Err(last);
                }
            },
            (None, None, None) => match self.internal_key {
                Some(disclosed) => {
                    let internal_secret = receiver_key
                        .filter(|key| key.public_key() == disclosed)
                        .cloned();
                    (disclosed, KeySource::Disclosed, internal_secret)
                }
                None => return Err(Error::Malformed("no internal key source")),
            },
        };
        self.reconstruct_from(secret, internal_key, source, internal_secret)
    }

    /// Receive check 1 for a wallet that holds no key path
    ///
    /// A wallet that is not the slot-0 receiver of a receiver-keyed proof
    /// takes the disclosed `K` as given, and `E` then serves its leaf keys
    /// only (NUT-28 slots `1..`). The commitment to `secret` is checked as in
    /// [`Self::reconstruct`], and the result never carries a key-path key.
    /// Any other shape reconstructs as it does there without a receiver key.
    pub fn reconstruct_without_key_path(
        &self,
        secret: &PublicKey,
    ) -> Result<Reconstruction, Error> {
        let mut reconstruction = self.reconstruct(secret, None)?;
        reconstruction.key_path_key = None;
        Ok(reconstruction)
    }

    /// Rebuild `secret` from an established internal key
    fn reconstruct_from(
        &self,
        secret: &PublicKey,
        internal_key: PublicKey,
        source: KeySource,
        internal_secret: Option<SecretKey>,
    ) -> Result<Reconstruction, Error> {
        let Some(tree) = &self.tree else {
            // A bare key, or the empty tweak. A `K` disclosed alone (the
            // aggregated form) is never the bare secret: only its empty
            // tweak is.
            if source != KeySource::Disclosed && internal_key == *secret {
                return Ok(Reconstruction {
                    internal_key,
                    source,
                    key_path_key: internal_secret,
                    leaves: vec![],
                    script_only: false,
                });
            }
            let t = tweak(&internal_key, None);
            if tweaked_key(&internal_key, &t)? != *secret {
                return Err(Error::Mismatch);
            }
            return Ok(Reconstruction {
                internal_key,
                source,
                key_path_key: internal_secret
                    .map(|k| tweaked_secret_key(&k, &t))
                    .transpose()?,
                leaves: vec![],
                script_only: false,
            });
        };

        let leaves = tree
            .iter()
            .map(|leaf| match leaf.parse()? {
                ParsedLeaf::Known(leaf) => Ok(leaf),
                ParsedLeaf::Unknown { version, leaf_type } => {
                    Err(nutroot::Error::UnknownLeaf { version, leaf_type }.into())
                }
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let root = merkle_root(tree)?;
        let t = tweak(&internal_key, Some(&root));
        if tweaked_key(&internal_key, &t)? != *secret {
            return Err(Error::Mismatch);
        }

        let script_only = match &self.u {
            Some(u) => {
                let neg_u_g = u.public_key().negate(&SECP256K1);
                if internal_key.combine(&neg_u_g).ok() != Some(nums_h()) {
                    return Err(Error::NotNums);
                }
                true
            }
            None => false,
        };

        Ok(Reconstruction {
            internal_key,
            source,
            key_path_key: match script_only {
                true => None,
                false => internal_secret
                    .map(|k| tweaked_secret_key(&k, &t))
                    .transpose()?,
            },
            leaves,
            script_only,
        })
    }
}

// --- JSON: hex strings ---

const JSON_K: &str = "k";
const JSON_E: &str = "E";
const JSON_INTERNAL_KEY: &str = "K";
const JSON_TREE: &str = "tree";
const JSON_U: &str = "u";

impl Serialize for SpendInfo {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let unknown = match &self.unknown {
            Unknown::Json(unknown) => unknown.len(),
            Unknown::Cbor(unknown) => {
                if !unknown.is_empty() {
                    tracing::debug!("Dropping unknown CBOR spend info fields when writing JSON");
                }
                0
            }
            Unknown::None => 0,
        };
        let mut map = serializer.serialize_map(Some(self.known_len() + unknown))?;
        if let Some(k) = &self.k {
            map.serialize_entry(JSON_K, &k.to_secret_hex())?;
        }
        if let Some(e) = &self.e {
            map.serialize_entry(JSON_E, &e.to_hex())?;
        }
        if let Some(internal_key) = &self.internal_key {
            map.serialize_entry(JSON_INTERNAL_KEY, &internal_key.to_hex())?;
        }
        if let Some(u) = &self.u {
            map.serialize_entry(JSON_U, &u.to_secret_hex())?;
        }
        if let Some(tree) = &self.tree {
            map.serialize_entry(JSON_TREE, tree)?;
        }
        if let Unknown::Json(unknown) = &self.unknown {
            for (key, value) in unknown {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

/// Reads a JSON object, refusing one that repeats a member name (NUT-00)
struct UniqueMembers;

impl<'de> serde::de::Visitor<'de> for UniqueMembers {
    type Value = serde_json::Map<String, serde_json::Value>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a spend info object")
    }

    fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        use serde::de::Error as _;

        let mut map = serde_json::Map::new();
        while let Some((name, value)) = access.next_entry::<String, serde_json::Value>()? {
            if map.insert(name, value).is_some() {
                return Err(A::Error::custom(Error::Malformed("repeated member")));
            }
        }
        Ok(map)
    }
}

impl<'de> Deserialize<'de> for SpendInfo {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error as _;

        let mut map = deserializer.deserialize_map(UniqueMembers)?;
        let mut take_hex = |key: &'static str| -> Result<Option<Vec<u8>>, D::Error> {
            match map.remove(key) {
                None => Ok(None),
                Some(serde_json::Value::String(s)) => hex::decode(s)
                    .map(Some)
                    .map_err(|_| D::Error::custom(Error::InvalidField(key))),
                Some(_) => Err(D::Error::custom(Error::InvalidField(key))),
            }
        };
        let k = take_hex(JSON_K)?;
        let e = take_hex(JSON_E)?;
        let internal_key = take_hex(JSON_INTERNAL_KEY)?;
        let u = take_hex(JSON_U)?;
        let tree = map
            .remove(JSON_TREE)
            .map(serde_json::from_value::<Vec<LeafBytes>>)
            .transpose()
            .map_err(D::Error::custom)?;
        let unknown = match map.is_empty() {
            true => Unknown::None,
            false => Unknown::Json(map),
        };
        Self::from_parts(k, e, internal_key, u, tree, unknown).map_err(D::Error::custom)
    }
}

impl SpendInfo {
    fn from_parts(
        k: Option<Vec<u8>>,
        e: Option<Vec<u8>>,
        internal_key: Option<Vec<u8>>,
        u: Option<Vec<u8>>,
        tree: Option<Vec<LeafBytes>>,
        unknown: Unknown,
    ) -> Result<Self, Error> {
        let scalar = |bytes: Option<Vec<u8>>, key| {
            bytes
                .map(|b| match b.len() {
                    32 => SecretKey::from_slice(&b).map_err(|_| Error::InvalidField(key)),
                    _ => Err(Error::InvalidField(key)),
                })
                .transpose()
        };
        let point = |bytes: Option<Vec<u8>>, key| {
            bytes
                .map(|b| match b.len() {
                    33 => PublicKey::from_slice(&b).map_err(|_| Error::InvalidField(key)),
                    _ => Err(Error::InvalidField(key)),
                })
                .transpose()
        };
        Ok(Self {
            k: scalar(k, "k")?,
            e: point(e, "E")?,
            internal_key: point(internal_key, "K")?,
            tree,
            u: scalar(u, "u")?,
            unknown,
        })
    }
}

// --- V4 tokens: CBOR byte strings ---

/// Spend info as the CBOR map `si` of a V4 token proof
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpendInfoV4(pub SpendInfo);

impl Serialize for SpendInfoV4 {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let info = &self.0;
        let unknown = match &info.unknown {
            Unknown::Cbor(unknown) => unknown.len(),
            Unknown::Json(unknown) => {
                if !unknown.is_empty() {
                    tracing::debug!("Dropping unknown JSON spend info fields when writing CBOR");
                }
                0
            }
            Unknown::None => 0,
        };
        let mut map = serializer.serialize_map(Some(info.known_len() + unknown))?;
        if let Some(k) = &info.k {
            map.serialize_entry("k", serde_bytes::Bytes::new(&k.to_secret_bytes()))?;
        }
        if let Some(e) = &info.e {
            map.serialize_entry("e", serde_bytes::Bytes::new(&e.to_bytes()))?;
        }
        if let Some(internal_key) = &info.internal_key {
            map.serialize_entry("i", serde_bytes::Bytes::new(&internal_key.to_bytes()))?;
        }
        if let Some(u) = &info.u {
            map.serialize_entry("u", serde_bytes::Bytes::new(&u.to_secret_bytes()))?;
        }
        if let Some(tree) = &info.tree {
            let leaves: Vec<&serde_bytes::Bytes> = tree
                .iter()
                .map(|leaf| serde_bytes::Bytes::new(leaf.as_bytes()))
                .collect();
            map.serialize_entry("t", &leaves)?;
        }
        if let Unknown::Cbor(unknown) = &info.unknown {
            for (key, value) in unknown {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

impl SpendInfo {
    /// Decode V4 CBOR spend info from an already-parsed CBOR value.
    pub(crate) fn from_v4_cbor_value(value: ciborium::Value) -> Result<Self, Error> {
        let ciborium::Value::Map(entries) = value else {
            return Err(Error::Malformed("spend info must be a map"));
        };
        let (mut k, mut e, mut internal_key, mut u, mut tree) = (None, None, None, None, None);
        let mut unknown = Vec::new();
        let bytes = |value: ciborium::Value, key: &'static str| match value {
            ciborium::Value::Bytes(bytes) => Ok(bytes),
            _ => Err(Error::InvalidField(key)),
        };
        // A map that repeats a key is malformed (NUT-00).
        let mut seen: Vec<ciborium::Value> = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            if seen.contains(&key) {
                return Err(Error::Malformed("repeated key"));
            }
            seen.push(key.clone());
            match key.as_text() {
                Some("k") => k = Some(bytes(value, "k")?),
                Some("e") => e = Some(bytes(value, "E")?),
                Some("i") => internal_key = Some(bytes(value, "K")?),
                Some("u") => u = Some(bytes(value, "u")?),
                Some("t") => {
                    let ciborium::Value::Array(leaves) = value else {
                        return Err(Error::InvalidField("tree"));
                    };
                    tree = Some(
                        leaves
                            .into_iter()
                            .map(|leaf| {
                                LeafBytes::from_bytes(bytes(leaf, "tree")?).map_err(Error::from)
                            })
                            .collect::<Result<Vec<_>, _>>()?,
                    );
                }
                _ => unknown.push((key, value)),
            }
        }
        let unknown = match unknown.is_empty() {
            true => Unknown::None,
            false => Unknown::Cbor(unknown),
        };
        Self::from_parts(k, e, internal_key, u, tree, unknown)
    }
}

impl<'de> Deserialize<'de> for SpendInfoV4 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        SpendInfo::from_v4_cbor_value(ciborium::Value::deserialize(deserializer)?)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

/// Serde helpers for `Option<SpendInfo>` as the V4 CBOR map `si`
pub mod serde_v4 {
    use super::*;

    /// Serialize as the V4 map
    pub fn serialize<S>(info: &Option<SpendInfo>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match info {
            Some(info) => serializer.serialize_some(&SpendInfoV4(info.clone())),
            None => serializer.serialize_none(),
        }
    }

    /// Deserialize from the V4 map
    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<SpendInfo>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Option::<SpendInfoV4>::deserialize(deserializer)?.map(|info| info.0))
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    const SECRET_K0: &str = "0240c186f3e19f6f8cd00db81c5266d5c74ddca48ff848efd0e3e125b2846f30d9";
    const K0: &str = "930c88ad9dc8531c147862d4ef9c0981200ff1f510c0a9e1c024db725a1d56c6";
    const E5: &str = "022f8bde4d1a07209355b4a7250a5c5128e88b84bddc619ab7cba8d569b240efe4";
    const AFTER_LEAF: &str = "00020200010104002102e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd1306000468a3be80";
    const WORKED_SECRET: &str =
        "02d310a4d661e3158e7d360617e739d6bacbf015431b24a43168db0ab99ef8f828";
    const WORKED_K: &str = "03a3e12cc077e5605f36441046f50c114fcc883b079a34028bed66732e3a419e51";

    fn key(n: u8) -> SecretKey {
        SecretKey::from_slice(&[[0u8; 31].as_slice(), &[n]].concat()).unwrap()
    }

    fn point(hex: &str) -> PublicKey {
        PublicKey::from_hex(hex).unwrap()
    }

    fn info(json: serde_json::Value) -> SpendInfo {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn json_round_trip_keeps_unknown_fields() {
        let json = serde_json::json!({"E": E5, "tree": [AFTER_LEAF], "x-future": {"a": 1}});
        let parsed = info(json.clone());
        assert!(parsed.has_unknown_fields());
        assert_eq!(serde_json::to_value(&parsed).unwrap(), json);
    }

    #[test]
    fn rejects_bad_field_encodings() {
        for json in [
            serde_json::json!({"k": "00"}),
            serde_json::json!({"k": 7}),
            serde_json::json!({"E": "02"}),
            serde_json::json!({"K": format!("04{}", &WORKED_K[2..])}),
            serde_json::json!({"u": "zz"}),
            serde_json::json!({"K": WORKED_K, "tree": ["00"]}),
        ] {
            assert!(
                serde_json::from_value::<SpendInfo>(json.clone()).is_err(),
                "{json}"
            );
        }
    }

    #[test]
    fn shape_rules() {
        let k = serde_json::json!(K0);
        for (json, ok) in [
            (serde_json::json!({"k": k, "E": E5}), false),
            (serde_json::json!({"k": k, "u": K0}), false),
            (serde_json::json!({"u": K0, "tree": [AFTER_LEAF]}), false),
            (
                serde_json::json!({"K": WORKED_K, "u": K0, "tree": [AFTER_LEAF]}),
                true,
            ),
            (serde_json::json!({"K": WORKED_K, "tree": []}), false),
            (serde_json::json!({"K": WORKED_K, "u": K0}), false),
            (serde_json::json!({"tree": [AFTER_LEAF]}), false),
            (
                serde_json::json!({"K": WORKED_K, "tree": [AFTER_LEAF]}),
                true,
            ),
            (serde_json::json!({"k": k}), true),
            (serde_json::json!({}), true),
        ] {
            assert_eq!(info(json.clone()).validate().is_ok(), ok, "{json}");
        }

        // Empty and unknown-only spend infos are valid and report no known fields
        // so callers skip check-1 reconstruction and let check 2 decide (NUT-00).
        let empty = info(serde_json::json!({}));
        assert!(!empty.has_known_fields());
        assert!(!empty.has_unknown_fields());
        assert!(empty.validate().is_ok());

        let unknown_only = info(serde_json::json!({"x-future": 1}));
        assert!(!unknown_only.has_known_fields());
        assert!(unknown_only.has_unknown_fields());
        assert!(unknown_only.validate().is_ok());

        assert!(info(serde_json::json!({"k": k})).has_known_fields());
    }

    /// A tree of more than `MAX_LEAVES` leaves is refused before any leaf is
    /// parsed or hashed.
    #[test]
    fn oversized_tree_is_refused() {
        let tree = |count: usize| {
            info(serde_json::json!({"K": WORKED_K, "tree": vec![AFTER_LEAF; count]}))
        };
        tree(MAX_LEAVES).validate().unwrap();
        // The leaves are never read: these do not parse.
        let mut oversized = tree(MAX_LEAVES + 1);
        oversized.tree = Some(vec![
            LeafBytes::from_bytes(vec![0xff; 8]).unwrap();
            MAX_LEAVES + 1
        ]);
        for spend_info in [tree(MAX_LEAVES + 1), oversized] {
            assert!(matches!(
                spend_info.validate(),
                Err(Error::Malformed("more than 8 leaves"))
            ));
            assert!(matches!(
                spend_info.reconstruct(&point(WORKED_SECRET), Some(&key(3))),
                Err(Error::Malformed("more than 8 leaves"))
            ));
            assert!(matches!(
                spend_info.reconstruct_without_key_path(&point(WORKED_SECRET)),
                Err(Error::Malformed("more than 8 leaves"))
            ));
        }
    }

    /// The bearer, receiver-keyed and disclosed shapes of tests/00
    #[test]
    fn check_1_vectors() {
        // Bearer: k*G is the secret.
        let r = info(serde_json::json!({"k": K0}))
            .reconstruct(&point(SECRET_K0), None)
            .unwrap();
        assert_eq!(r.source, KeySource::Bearer);
        assert_eq!(r.key_path_key.unwrap().public_key(), point(SECRET_K0));
        // The worked example's bearer contrast: k = 7.
        let r = info(serde_json::json!({"k": key(7).to_secret_hex()}))
            .reconstruct(
                &point("025cbdf0646e5db4eaa398f365f2ea7a0e3d419b7e0330e39ce92bddedcac4f9bc"),
                None,
            )
            .unwrap();
        assert_eq!(r.source, KeySource::Bearer);

        // Receiver-keyed, no conditions: the secret is slot 0 of key 3.
        let receiver = key(3);
        let r = info(serde_json::json!({"E": E5}))
            .reconstruct(&point(WORKED_K), Some(&receiver))
            .unwrap();
        assert_eq!(r.source, KeySource::ReceiverKeyed);
        assert_eq!(r.key_path_key.unwrap().public_key(), point(WORKED_K));
        // Another wallet cannot derive it.
        assert!(matches!(
            info(serde_json::json!({"E": E5})).reconstruct(&point(WORKED_K), Some(&key(4))),
            Err(Error::Mismatch)
        ));
        assert!(matches!(
            info(serde_json::json!({"E": E5})).reconstruct(&point(WORKED_K), None),
            Err(Error::NoReceiverKey)
        ));

        // Receiver-keyed with a tree: the worked example.
        let r = info(serde_json::json!({"E": E5, "tree": [AFTER_LEAF]}))
            .reconstruct(&point(WORKED_SECRET), Some(&receiver))
            .unwrap();
        assert_eq!(r.internal_key, point(WORKED_K));
        assert_eq!(
            r.key_path_key.unwrap().to_secret_hex(),
            "31b2e906239bae65b2d23718a037877b46a91b0b92f99fe8a899725f78d008e7"
        );
        assert_eq!(r.leaves.len(), 1);

        // Disclosed K with the tree: no key path for the holder.
        let r = info(serde_json::json!({"K": WORKED_K, "tree": [AFTER_LEAF]}))
            .reconstruct(&point(WORKED_SECRET), None)
            .unwrap();
        assert_eq!(r.source, KeySource::Disclosed);
        assert!(r.key_path_key.is_none());

        // A disclosed K that differs from the key derived from E falls through
        // to route 4 (disclosed K); it rejects if K does not commit to secret.
        assert!(matches!(
            info(serde_json::json!({"E": E5, "K": SECRET_K0, "tree": [AFTER_LEAF]}))
                .reconstruct(&point(WORKED_SECRET), Some(&receiver)),
            Err(Error::Mismatch)
        ));

        // Route 3->4 fallback: E + K + tree for a leaf party (not slot-0
        // receiver) or with no receiver key takes K as disclosed.
        let r = info(serde_json::json!({"E": E5, "K": WORKED_K, "tree": [AFTER_LEAF]}))
            .reconstruct(&point(WORKED_SECRET), Some(&key(9)))
            .unwrap();
        assert_eq!(r.internal_key, point(WORKED_K));
        assert_eq!(r.source, KeySource::Disclosed);
        assert!(r.key_path_key.is_none());
        assert_eq!(r.leaves.len(), 1);
        let r_none = info(serde_json::json!({"E": E5, "K": WORKED_K, "tree": [AFTER_LEAF]}))
            .reconstruct(&point(WORKED_SECRET), None)
            .unwrap();
        assert_eq!(r_none, r);

        // Check 2 (NUT-10): holding the scalar of a disclosed K yields the
        // tweaked key-path key (empty tweak, with a tree, or alongside E for
        // leaf slots only).
        let k3 = key(3);
        let aggregated =
            point("03b2bb251c006ae42d9c19f3157d02b3c347b1fb6512885225a8699a06d9233aee");
        let r = info(serde_json::json!({"K": k3.public_key().to_hex()}))
            .reconstruct(&aggregated, Some(&k3))
            .unwrap();
        assert_eq!(r.source, KeySource::Disclosed);
        assert_eq!(r.key_path_key.unwrap().public_key(), aggregated);

        let tree = vec![LeafBytes::from_str(AFTER_LEAF).unwrap()];
        let root = merkle_root(&tree).unwrap();
        let secret_k3 =
            tweaked_key(&k3.public_key(), &tweak(&k3.public_key(), Some(&root))).unwrap();
        for json in [
            serde_json::json!({"K": k3.public_key().to_hex(), "tree": [AFTER_LEAF]}),
            serde_json::json!({"E": E5, "K": k3.public_key().to_hex(), "tree": [AFTER_LEAF]}),
        ] {
            let r = info(json.clone())
                .reconstruct(&secret_k3, Some(&k3))
                .unwrap();
            assert_eq!(r.source, KeySource::Disclosed, "{json}");
            assert_eq!(r.internal_key, k3.public_key(), "{json}");
            assert_eq!(r.key_path_key.unwrap().public_key(), secret_k3, "{json}");
        }
    }

    /// A leaf signer is not the slot-0 receiver: it takes the disclosed K.
    #[test]
    fn check_1_without_key_path_takes_the_disclosed_key() {
        let leaf_signer = key(9);
        let spend_info = info(serde_json::json!({"E": E5, "K": WORKED_K, "tree": [AFTER_LEAF]}));
        let r = spend_info
            .reconstruct_without_key_path(&point(WORKED_SECRET))
            .unwrap();
        assert_eq!(r.internal_key, point(WORKED_K));
        assert_eq!(r.source, KeySource::Disclosed);
        assert!(r.key_path_key.is_none());
        assert_eq!(r.leaves.len(), 1);
        assert_eq!(
            spend_info
                .reconstruct(&point(WORKED_SECRET), Some(&leaf_signer))
                .unwrap(),
            r
        );

        // The disclosed K must still commit to the secret.
        assert!(matches!(
            info(serde_json::json!({"E": E5, "K": SECRET_K0, "tree": [AFTER_LEAF]}))
                .reconstruct_without_key_path(&point(WORKED_SECRET)),
            Err(Error::Mismatch)
        ));
        // Without a disclosed K there is nothing to take.
        assert!(matches!(
            info(serde_json::json!({"E": E5, "tree": [AFTER_LEAF]}))
                .reconstruct_without_key_path(&point(WORKED_SECRET)),
            Err(Error::NoReceiverKey)
        ));
        // A bearer k never yields a key-path key here.
        let bearer = SpendInfo::bearer(key(3));
        let r = bearer
            .reconstruct_without_key_path(&key(3).public_key())
            .unwrap();
        assert!(r.key_path_key.is_none());
    }

    /// tests/00 script-only shape: K = H + u*G
    #[test]
    fn check_1_script_only_vector() {
        let r = info(serde_json::json!({
            "K": "031ed5e2846820073c39cca136f69aa3509b88b8f7f0e9f30159dea1178fa725f5",
            "u": "c4b697b346799e55a80ba7a0b6f7670a7f62a985c97de685dc693e87dc6d137a",
            "tree": [AFTER_LEAF],
        }))
        .reconstruct(
            &point("035f02db4e3b429de04669e8fba1e786719de8336cedeff3048e944ebcfaf08e23"),
            None,
        )
        .unwrap();
        assert!(r.script_only);
        assert!(r.key_path_key.is_none());

        // A u that does not open K to H rejects.
        assert!(matches!(
            info(serde_json::json!({
                "K": "031ed5e2846820073c39cca136f69aa3509b88b8f7f0e9f30159dea1178fa725f5",
                "u": K0,
                "tree": [AFTER_LEAF],
            }))
            .reconstruct(
                &point("035f02db4e3b429de04669e8fba1e786719de8336cedeff3048e944ebcfaf08e23"),
                None,
            ),
            Err(Error::NotNums)
        ));
    }

    #[test]
    fn check_1_rejections() {
        // Empty tweak: the aggregated form.
        let k3 = key(3);
        let aggregated =
            point("03b2bb251c006ae42d9c19f3157d02b3c347b1fb6512885225a8699a06d9233aee");
        let r = SpendInfo::bearer(k3.clone())
            .reconstruct(&aggregated, None)
            .unwrap();
        assert_eq!(r.key_path_key.unwrap().public_key(), aggregated);

        // Parity flipped: the 33-byte encodings differ.
        let mut flipped = aggregated.to_bytes();
        flipped[0] = 0x02;
        assert!(matches!(
            SpendInfo::bearer(k3.clone())
                .reconstruct(&PublicKey::from_slice(&flipped).unwrap(), None),
            Err(Error::Mismatch)
        ));

        // An unknown leaf type rejects on receive.
        let unknown =
            "00ff0200010104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9";
        assert!(matches!(
            info(serde_json::json!({"K": WORKED_K, "tree": [unknown]}))
                .reconstruct(&point(WORKED_SECRET), None),
            Err(Error::Nutroot(nutroot::Error::UnknownLeaf { .. }))
        ));

        // A permuted tree is equivalent.
        let threshold =
            "00010200010104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9";
        let leaves = [
            LeafBytes::from_str(AFTER_LEAF).unwrap(),
            LeafBytes::from_str(threshold).unwrap(),
        ];
        let root = merkle_root(&leaves).unwrap();
        let k = point(WORKED_K);
        let secret = tweaked_key(&k, &tweak(&k, Some(&root))).unwrap();
        for tree in [[AFTER_LEAF, threshold], [threshold, AFTER_LEAF]] {
            info(serde_json::json!({"K": WORKED_K, "tree": tree}))
                .reconstruct(&secret, None)
                .unwrap();
        }
    }

    /// tests/18-tests.md NUMS request with `b`: the spend info carries E
    /// (it blinded the leaf key) beside K = H + u*G. Read literally, NUT-00
    /// would derive slot 0 from E and reject; the NUMS route accepts it,
    /// with or without the disclosed K.
    #[test]
    fn check_1_nums_with_ephemeral() {
        let secret = point("02fb23814e330739413a6e3982a21916002962002bc101ac105a28e0cf3bcb46d1");
        let blinded_leaf = "000202000101040021039ca57991c48db95252bff61e02c31cf9b1e9ec2ef27d9dee33db6f0324e6ca8106000468a3be80";
        let full = serde_json::json!({
            "E": E5,
            "K": "028edfebd6fdea3e1d89359af20868a2e76315b36cdb1a79de497a1757ca7bd407",
            "u": "0000000000000000000000000000000000000000000000000000000000000007",
            "tree": [blinded_leaf],
        });
        for receiver in [None, Some(key(3))] {
            let r = info(full.clone())
                .reconstruct(&secret, receiver.as_ref())
                .unwrap();
            assert_eq!(r.source, KeySource::Nums);
            assert!(r.script_only);
            assert!(r.key_path_key.is_none());
        }
        // `u` without the `K` it reproduces is malformed.
        let mut without_k = full.clone();
        without_k.as_object_mut().unwrap().remove("K");
        assert!(matches!(
            info(without_k).reconstruct(&secret, None),
            Err(Error::Malformed(_))
        ));

        // A disclosed K other than H + u*G rejects.
        let mut wrong_k = full;
        wrong_k["K"] = serde_json::json!(WORKED_K);
        assert!(matches!(
            info(wrong_k).reconstruct(&secret, None),
            Err(Error::NotNums)
        ));
    }

    /// A `K` disclosed alone is the aggregated form: its empty tweak is the
    /// secret, the bare `K` is not
    #[test]
    fn check_1_disclosed_k_alone_needs_the_empty_tweak() {
        let k3 = key(3).public_key();
        let aggregated =
            point("03b2bb251c006ae42d9c19f3157d02b3c347b1fb6512885225a8699a06d9233aee");
        let disclosed = info(serde_json::json!({"K": k3.to_hex()}));
        let r = disclosed.reconstruct(&aggregated, None).unwrap();
        assert_eq!(r.source, KeySource::Disclosed);
        assert!(r.key_path_key.is_none());
        assert!(matches!(
            disclosed.reconstruct(&k3, None),
            Err(Error::Mismatch)
        ));
        assert!(matches!(
            disclosed.reconstruct_without_key_path(&k3),
            Err(Error::Mismatch)
        ));
        // Beside `E`, a wallet that is not the receiver takes `K` as disclosed.
        let with_e = info(serde_json::json!({"E": E5, "K": k3.to_hex()}));
        with_e.reconstruct_without_key_path(&aggregated).unwrap();
        assert!(matches!(
            with_e.reconstruct_without_key_path(&k3),
            Err(Error::Mismatch)
        ));
    }

    /// tests/10-tests.md: spend infos receive-time verification rejects
    #[test]
    fn check_1_rejection_vectors() {
        const COMMIT_SECRET: &str =
            "028f86ae14b1a813b7093473faf7b1024979dd6da4db0790126daa2922331afce0";
        const COMMIT_K: &str = "028edfebd6fdea3e1d89359af20868a2e76315b36cdb1a79de497a1757ca7bd407";
        const U7: &str = "0000000000000000000000000000000000000000000000000000000000000007";
        let tree = serde_json::json!([
            "00010200010104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
            "000408002064451ff981aa92887b070762e97302df00a0ab97a853c323394b0a9cfaf46fae",
        ]);
        for (name, secret, spend_info) in [
            ("k_with_E", SECRET_K0, serde_json::json!({"k": K0, "E": E5})),
            ("k_with_u", SECRET_K0, serde_json::json!({"k": K0, "u": U7})),
            (
                "k_with_other_K",
                SECRET_K0,
                serde_json::json!({
                    "k": K0,
                    "K": "02f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
                }),
            ),
            (
                "empty_tree",
                COMMIT_SECRET,
                serde_json::json!({"K": COMMIT_K, "u": U7, "tree": []}),
            ),
            (
                "u_without_tree",
                COMMIT_SECRET,
                serde_json::json!({"K": COMMIT_K, "u": U7}),
            ),
            (
                "u_without_K",
                COMMIT_SECRET,
                serde_json::json!({"u": U7, "tree": tree}),
            ),
            (
                "tree_without_key",
                COMMIT_SECRET,
                serde_json::json!({"tree": tree}),
            ),
        ] {
            let spend_info = info(spend_info);
            let secret = point(secret);
            assert!(spend_info.reconstruct(&secret, None).is_err(), "{name}");
            assert!(
                spend_info.reconstruct(&secret, Some(&key(3))).is_err(),
                "{name}"
            );
            assert!(
                spend_info.reconstruct_without_key_path(&secret).is_err(),
                "{name}"
            );
        }
        // The commit leaf proof itself reconstructs.
        info(serde_json::json!({"K": COMMIT_K, "u": U7, "tree": tree}))
            .reconstruct(&point(COMMIT_SECRET), None)
            .unwrap();
    }

    #[test]
    fn check_1_bearer_k_disagreeing_with_k() {
        let ok = info(serde_json::json!({"k": K0, "K": SECRET_K0}));
        ok.reconstruct(&point(SECRET_K0), None).unwrap();
        let conflict = info(serde_json::json!({"k": K0, "K": WORKED_K}));
        assert!(matches!(
            conflict.reconstruct(&point(SECRET_K0), None),
            Err(Error::InternalKeyMismatch)
        ));
    }

    /// NUT-28 negated derivation on slot `0`: an odd-Y receiver key that
    /// the sender lifted from x-only still reconstructs, with or without a
    /// disclosed `K` and a tree
    #[test]
    fn check_1_receiver_keyed_odd_key_lifted_from_x_only() {
        use bitcoin::secp256k1::Parity;

        use crate::nuts::nut28::slot_map::blind_slot;

        let receiver = (1u8..)
            .map(key)
            .find(|k| k.x_only_public_key().1 == Parity::Odd)
            .unwrap();
        let mut lifted = receiver.public_key().to_bytes();
        lifted[0] = 0x02;
        let lifted = PublicKey::from_slice(&lifted).unwrap();
        let ephemeral = key(9);
        let e = ephemeral.public_key().to_hex();
        let k = blind_slot(&ephemeral, &lifted, 0).unwrap();

        // Bare: the secret is the slot 0 key.
        for json in [
            serde_json::json!({"E": e}),
            serde_json::json!({"E": e, "K": k.to_hex()}),
        ] {
            let r = info(json.clone()).reconstruct(&k, Some(&receiver)).unwrap();
            assert_eq!(r.source, KeySource::ReceiverKeyed, "{json}");
            assert_eq!(r.internal_key, k);
            assert_eq!(r.key_path_key.unwrap().public_key(), k);
        }

        // With a tree: the key path is the tweaked slot 0 key.
        let tree = vec![LeafBytes::from_str(AFTER_LEAF).unwrap()];
        let t = tweak(&k, Some(&merkle_root(&tree).unwrap()));
        let secret = tweaked_key(&k, &t).unwrap();
        for json in [
            serde_json::json!({"E": e, "tree": [AFTER_LEAF]}),
            serde_json::json!({"E": e, "K": k.to_hex(), "tree": [AFTER_LEAF]}),
        ] {
            let r = info(json.clone())
                .reconstruct(&secret, Some(&receiver))
                .unwrap();
            assert_eq!(r.internal_key, k, "{json}");
            assert_eq!(r.key_path_key.unwrap().public_key(), secret);
        }

        // Another wallet still cannot derive it, and a disclosed K that does
        // not match slot 0 falls through to route 4 (empty-tweaked K != k).
        assert!(matches!(
            info(serde_json::json!({"E": e})).reconstruct(&k, Some(&key(200))),
            Err(Error::Mismatch)
        ));
        assert!(matches!(
            info(serde_json::json!({"E": e, "K": WORKED_K})).reconstruct(&k, Some(&receiver)),
            Err(Error::Mismatch)
        ));
    }

    fn cbor(info: &SpendInfo) -> Vec<u8> {
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&SpendInfoV4(info.clone()), &mut bytes).unwrap();
        bytes
    }

    fn from_cbor(bytes: &[u8]) -> SpendInfo {
        ciborium::de::from_reader::<SpendInfoV4, _>(bytes)
            .unwrap()
            .0
    }

    /// NUT-00: unknown `si` fields survive re-serializing in the same
    /// format, CBOR to CBOR as JSON to JSON
    /// NUT-00: a JSON object or CBOR map that repeats a member is malformed
    #[test]
    fn repeated_members_are_rejected() {
        let k1 = key(1).to_secret_hex();
        let k2 = key(2).to_secret_hex();
        for json in [
            format!(r#"{{"k":"{k1}","k":"{k2}"}}"#),
            format!(r#"{{"k":"{k1}","k":"{k1}"}}"#),
            format!(r#"{{"k":"{k1}","memo":1,"memo":2}}"#),
        ] {
            assert!(serde_json::from_str::<SpendInfo>(&json).is_err(), "{json}");
        }
        serde_json::from_str::<SpendInfo>(&format!(r#"{{"k":"{k1}","memo":1}}"#)).unwrap();

        let text = |s: &str| ciborium::Value::Text(s.to_string());
        let scalar = |n: u8| ciborium::Value::Bytes(key(n).to_secret_bytes().to_vec());
        let decode = |entries: Vec<(ciborium::Value, ciborium::Value)>| {
            let mut bytes = Vec::new();
            ciborium::into_writer(&ciborium::Value::Map(entries), &mut bytes).unwrap();
            ciborium::from_reader::<SpendInfoV4, _>(bytes.as_slice())
        };
        assert!(decode(vec![(text("k"), scalar(1)), (text("k"), scalar(2))]).is_err());
        assert!(decode(vec![
            (text("k"), scalar(1)),
            (text("x"), scalar(1)),
            (text("x"), scalar(2)),
        ])
        .is_err());
        decode(vec![(text("k"), scalar(1)), (text("x"), scalar(1))]).unwrap();
    }

    #[test]
    fn cbor_round_trip_keeps_unknown_fields() {
        let value = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("e".into()),
                ciborium::Value::Bytes(hex::decode(E5).unwrap()),
            ),
            (
                ciborium::Value::Text("x-future".into()),
                ciborium::Value::Array(vec![ciborium::Value::Bytes(vec![1, 2, 3])]),
            ),
            (
                ciborium::Value::Integer(7.into()),
                ciborium::Value::Bool(true),
            ),
        ]);
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&value, &mut bytes).unwrap();
        let parsed = from_cbor(&bytes);
        assert!(parsed.has_unknown_fields());

        let again = cbor(&parsed);
        // Known fields come first, then unknown ones in received order: the
        // same map as the input.
        let reparsed: ciborium::Value = ciborium::de::from_reader(again.as_slice()).unwrap();
        assert_eq!(reparsed, value);
        assert_eq!(from_cbor(&again), parsed);
    }

    /// Changing format keeps every table field and drops only unknown ones,
    /// which have no mapping between JSON and CBOR
    #[test]
    fn format_change_keeps_known_fields_and_drops_unknown() {
        let json = serde_json::json!({"E": E5, "K": WORKED_K, "tree": [AFTER_LEAF], "x-future": 1});
        let parsed = info(json);
        let through_cbor = from_cbor(&cbor(&parsed));
        assert!(!through_cbor.has_unknown_fields());
        assert_eq!(
            serde_json::to_value(&through_cbor).unwrap(),
            serde_json::json!({"E": E5, "K": WORKED_K, "tree": [AFTER_LEAF]})
        );

        // A JSON proof re-serialized as JSON keeps the unknown field.
        let proof = serde_json::json!({
            "amount": 8,
            "id": "022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701",
            "secret": WORKED_SECRET,
            "C": "a33dd4de26ea950060ae5c45bdc408d72aaf51ba9f4ccdeee4a040df067ca87c799a406fec88c2a328b75b290e27f7b6",
            "spend_info": {"E": E5, "tree": [AFTER_LEAF], "x-future": {"a": [1, 2]}},
        });
        let parsed: crate::nuts::Proof = serde_json::from_value(proof.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&parsed).unwrap()["spend_info"],
            proof["spend_info"]
        );
    }
}
