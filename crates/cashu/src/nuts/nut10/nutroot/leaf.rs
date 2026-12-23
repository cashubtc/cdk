//! Condition leaves
//!
//! ```text
//! leaf = leaf_version (1 byte) || leaf_type (1 byte) || field TLVs
//! ```
//!
//! The field TLVs are a NUT-00 field stream, and the exact byte string is
//! the leaf everywhere: in spend info, in a witness, and as the hash
//! preimage. [`LeafBytes`] keeps those bytes; [`Leaf`] is the parsed form of
//! a version `0x00` core leaf.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::shrincs::{ShrincsPublicKey, SHRINCS_PUBKEY_LEN};
use super::tree::leaf_hash;
use super::Error;
use crate::nuts::nut00::tlv::{decode_uint, encode_uint, read_field_stream, write_record};
use crate::nuts::nut01::PublicKey;
use crate::util::hex;

/// Leaf version `0x00`: secp256k1 / BIP-340 keys (NUT-10)
pub const LEAF_VERSION_0: u8 = 0x00;
/// Leaf version `0x01`: SHRINCS keys (NUT-XX)
pub const LEAF_VERSION_1: u8 = 0x01;
/// Largest leaf body (the bytes after `leaf_version`)
pub const MAX_LEAF_BODY_LEN: usize = 512;
/// Largest `time` a leaf can carry, `2^53 - 1`
pub const MAX_LEAF_TIME: u64 = (1 << 53) - 1;

const FIELD_N: u8 = 0x02;
const FIELD_KEYS: u8 = 0x04;
const FIELD_TIME: u8 = 0x06;
const FIELD_HASH: u8 = 0x08;

/// Known nutroot condition leaf versions
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LeafVersion {
    /// Version `0x00`: secp256k1 / BIP-340 leaves (NUT-10)
    V0 = LEAF_VERSION_0,
    /// Version `0x01`: SHRINCS leaves (NUT-XX)
    V1 = LEAF_VERSION_1,
}

/// Core leaf types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LeafType {
    /// Signatures by `n` distinct listed keys
    Threshold = 0x01,
    /// Locktime reached, plus `n` signatures
    After = 0x02,
    /// Preimage of `hash`, plus `n` signatures
    Hashlock = 0x03,
    /// Binds the tree to 32 bytes of outside context; never spendable
    Commit = 0x04,
}

impl LeafType {
    /// Every core leaf type of version `0x00`
    pub const CORE: [Self; 4] = [Self::Threshold, Self::After, Self::Hashlock, Self::Commit];

    /// Every leaf type of version `0x01` (SHRINCS; every v0 leaf type that carries `keys`)
    pub const SHRINCS: [Self; 3] = [Self::Threshold, Self::After, Self::Hashlock];

    fn from_byte(byte: u8) -> Option<Self> {
        Self::CORE.into_iter().find(|t| *t as u8 == byte)
    }

    /// `0x00 || leaf_type` as lowercase hex, as NUT-06 lists it
    pub fn signal(&self) -> String {
        self.signal_for(LeafVersion::V0)
    }

    /// `leaf_version || leaf_type` as lowercase hex, as NUT-06 lists it
    pub fn signal_for(&self, version: LeafVersion) -> String {
        hex::encode([version as u8, *self as u8])
    }
}

/// A parsed known condition leaf (version `0x00` or `0x01`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Leaf {
    /// Version `0x00` `threshold`: `n` of secp256k1 `keys`
    Threshold {
        /// Signature threshold
        n: u8,
        /// Listed keys
        keys: Vec<PublicKey>,
    },
    /// Version `0x00` `after`: clock at or past `time`, plus `n` of secp256k1 `keys`
    After {
        /// Signature threshold
        n: u8,
        /// Listed keys
        keys: Vec<PublicKey>,
        /// Unix seconds
        time: u64,
    },
    /// Version `0x00` `hashlock`: preimage of `hash`, plus `n` of secp256k1 `keys`
    Hashlock {
        /// Signature threshold
        n: u8,
        /// Listed keys
        keys: Vec<PublicKey>,
        /// SHA-256 digest
        hash: [u8; 32],
    },
    /// Version `0x00` `commit`: 32 bytes of outside context
    Commit {
        /// Committed digest
        hash: [u8; 32],
    },
    /// Version `0x01` `threshold`: `n` of SHRINCS `keys` (NUT-XX)
    ShrincsThreshold {
        /// Signature threshold
        n: u8,
        /// Listed 48-byte SHRINCS public keys
        keys: Vec<ShrincsPublicKey>,
    },
    /// Version `0x01` `after`: clock at or past `time`, plus `n` of SHRINCS `keys` (NUT-XX)
    ShrincsAfter {
        /// Signature threshold
        n: u8,
        /// Listed 48-byte SHRINCS public keys
        keys: Vec<ShrincsPublicKey>,
        /// Unix seconds
        time: u64,
    },
    /// Version `0x01` `hashlock`: preimage of `hash`, plus `n` of SHRINCS `keys` (NUT-XX)
    ShrincsHashlock {
        /// Signature threshold
        n: u8,
        /// Listed 48-byte SHRINCS public keys
        keys: Vec<ShrincsPublicKey>,
        /// SHA-256 digest
        hash: [u8; 32],
    },
}

/// The outcome of parsing well-formed leaf bytes
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedLeaf {
    /// A version `0x00` core leaf
    Known(Leaf),
    /// A leaf of an unknown version or type. A tree containing it still
    /// commits; a mint treats it as unsatisfiable, a wallet receiving it
    /// rejects it.
    Unknown {
        /// Leaf version
        version: u8,
        /// Leaf type
        leaf_type: u8,
    },
}

impl Leaf {
    /// The leaf version
    pub fn version(&self) -> LeafVersion {
        match self {
            Self::Threshold { .. }
            | Self::After { .. }
            | Self::Hashlock { .. }
            | Self::Commit { .. } => LeafVersion::V0,
            Self::ShrincsThreshold { .. }
            | Self::ShrincsAfter { .. }
            | Self::ShrincsHashlock { .. } => LeafVersion::V1,
        }
    }

    /// The leaf type
    pub fn leaf_type(&self) -> LeafType {
        match self {
            Self::Threshold { .. } | Self::ShrincsThreshold { .. } => LeafType::Threshold,
            Self::After { .. } | Self::ShrincsAfter { .. } => LeafType::After,
            Self::Hashlock { .. } | Self::ShrincsHashlock { .. } => LeafType::Hashlock,
            Self::Commit { .. } => LeafType::Commit,
        }
    }

    /// `leaf_version || leaf_type` as lowercase hex, as NUT-06 lists it
    pub fn signal(&self) -> String {
        self.leaf_type().signal_for(self.version())
    }

    /// Listed version `0x00` secp256k1 keys (empty for `commit` and version `0x01` leaves)
    pub fn keys(&self) -> &[PublicKey] {
        match self {
            Self::Threshold { keys, .. }
            | Self::After { keys, .. }
            | Self::Hashlock { keys, .. } => keys,
            Self::Commit { .. }
            | Self::ShrincsThreshold { .. }
            | Self::ShrincsAfter { .. }
            | Self::ShrincsHashlock { .. } => &[],
        }
    }

    /// Listed version `0x01` SHRINCS keys (empty for version `0x00` leaves)
    pub fn shrincs_keys(&self) -> &[ShrincsPublicKey] {
        match self {
            Self::ShrincsThreshold { keys, .. }
            | Self::ShrincsAfter { keys, .. }
            | Self::ShrincsHashlock { keys, .. } => keys,
            Self::Threshold { .. }
            | Self::After { .. }
            | Self::Hashlock { .. }
            | Self::Commit { .. } => &[],
        }
    }

    /// Number of listed keys in this leaf (0 for `commit`)
    pub fn key_count(&self) -> usize {
        match self.version() {
            LeafVersion::V0 => self.keys().len(),
            LeafVersion::V1 => self.shrincs_keys().len(),
        }
    }

    /// Signature threshold (none for `commit`)
    pub fn threshold(&self) -> Option<u8> {
        match self {
            Self::Threshold { n, .. }
            | Self::After { n, .. }
            | Self::Hashlock { n, .. }
            | Self::ShrincsThreshold { n, .. }
            | Self::ShrincsAfter { n, .. }
            | Self::ShrincsHashlock { n, .. } => Some(*n),
            Self::Commit { .. } => None,
        }
    }

    /// Validate and serialize the leaf
    pub fn to_leaf_bytes(&self) -> Result<LeafBytes, Error> {
        self.validate()?;
        let mut fields = Vec::new();
        if let Some(n) = self.threshold() {
            write_record(&mut fields, FIELD_N, &[n])?;
            let keys: Vec<u8> = match self.version() {
                LeafVersion::V0 => self.keys().iter().flat_map(PublicKey::to_bytes).collect(),
                LeafVersion::V1 => self
                    .shrincs_keys()
                    .iter()
                    .flat_map(ShrincsPublicKey::to_bytes)
                    .collect(),
            };
            write_record(&mut fields, FIELD_KEYS, &keys)?;
        }
        match self {
            Self::After { time, .. } | Self::ShrincsAfter { time, .. } => {
                write_record(&mut fields, FIELD_TIME, &encode_uint(*time))?
            }
            Self::Hashlock { hash, .. }
            | Self::ShrincsHashlock { hash, .. }
            | Self::Commit { hash } => write_record(&mut fields, FIELD_HASH, hash)?,
            Self::Threshold { .. } | Self::ShrincsThreshold { .. } => (),
        }
        let mut bytes = vec![self.version() as u8, self.leaf_type() as u8];
        bytes.extend_from_slice(&fields);
        let leaf = LeafBytes(bytes);
        leaf.check_len()?;
        Ok(leaf)
    }

    fn validate(&self) -> Result<(), Error> {
        if let Some(n) = self.threshold() {
            match self.version() {
                LeafVersion::V0 => validate_keys(self.keys())?,
                LeafVersion::V1 => validate_shrincs_keys(self.shrincs_keys())?,
            }
            if n == 0 || usize::from(n) > self.key_count() {
                return Err(Error::MalformedLeaf("n must be in [1, number of keys]"));
            }
        }
        if let Self::After { time, .. } | Self::ShrincsAfter { time, .. } = self {
            if *time > MAX_LEAF_TIME {
                return Err(Error::MalformedLeaf("time exceeds 2^53 - 1"));
            }
        }
        Ok(())
    }
}

fn validate_keys(keys: &[PublicKey]) -> Result<(), Error> {
    if keys.is_empty() {
        return Err(Error::MalformedLeaf("keys must list at least one key"));
    }
    let mut xs = HashSet::new();
    for key in keys {
        if !xs.insert(key.x_only_public_key().serialize()) {
            return Err(Error::MalformedLeaf("two keys share an x-coordinate"));
        }
    }
    Ok(())
}

fn validate_shrincs_keys(keys: &[ShrincsPublicKey]) -> Result<(), Error> {
    if keys.is_empty() {
        return Err(Error::MalformedLeaf("keys must list at least one key"));
    }
    let mut seen = HashSet::new();
    for key in keys {
        if !seen.insert(*key) {
            return Err(Error::MalformedLeaf("duplicate SHRINCS key"));
        }
    }
    Ok(())
}

/// The exact bytes of a serialized leaf
///
/// Serializes as lowercase hex. Construction only checks the length bounds:
/// call [`LeafBytes::parse`] to validate the contents.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LeafBytes(Vec<u8>);

impl LeafBytes {
    /// Wrap leaf bytes, checking only that they hold a version and type and
    /// that the body is at most 512 bytes
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, Error> {
        let leaf = Self(bytes);
        leaf.check_len()?;
        Ok(leaf)
    }

    fn check_len(&self) -> Result<(), Error> {
        if self.0.len() < 2 {
            return Err(Error::MalformedLeaf("missing leaf version or type"));
        }
        let body = self.0.len() - 1;
        if body > MAX_LEAF_BODY_LEN {
            return Err(Error::LeafTooLong(body));
        }
        Ok(())
    }

    /// The serialized bytes
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The leaf version byte (`self.as_bytes()[0]`)
    pub fn version_byte(&self) -> u8 {
        self.0[0]
    }

    /// `tagged_hash("Cashu_NutrootLeaf", leaf)`
    pub fn hash(&self) -> [u8; 32] {
        leaf_hash(&self.0)
    }

    /// Parse the leaf, failing closed on malformed fields
    ///
    /// An unknown version or type is not an error here: it parses to
    /// [`ParsedLeaf::Unknown`] so that a tree containing it still commits.
    /// Callers that evaluate or accept a leaf reject it.
    pub fn parse(&self) -> Result<ParsedLeaf, Error> {
        self.check_len()?;
        let (version_byte, leaf_type_byte, fields) = (self.0[0], self.0[1], &self.0[2..]);
        let (version, leaf_type) = match (version_byte, LeafType::from_byte(leaf_type_byte)) {
            (LEAF_VERSION_0, Some(leaf_type)) => (LeafVersion::V0, leaf_type),
            (LEAF_VERSION_1, Some(leaf_type)) if leaf_type != LeafType::Commit => {
                (LeafVersion::V1, leaf_type)
            }
            _ => {
                return Ok(ParsedLeaf::Unknown {
                    version: version_byte,
                    leaf_type: leaf_type_byte,
                })
            }
        };

        let mut n = None;
        let mut v0_keys = None;
        let mut v1_keys = None;
        let mut time = None;
        let mut hash = None;
        for record in read_field_stream(fields)? {
            match record.record_type {
                FIELD_N => {
                    let [value] = record.value else {
                        return Err(Error::MalformedLeaf("n must be 1 byte"));
                    };
                    n = Some(*value);
                }
                FIELD_KEYS => match version {
                    LeafVersion::V0 => {
                        if record.value.is_empty() || record.value.len() % 33 != 0 {
                            return Err(Error::MalformedLeaf("keys must be 33-byte points"));
                        }
                        v0_keys = Some(
                            record
                                .value
                                .chunks(33)
                                .map(|key| {
                                    PublicKey::from_slice(key)
                                        .map_err(|_| Error::MalformedLeaf("invalid key"))
                                })
                                .collect::<Result<Vec<_>, _>>()?,
                        );
                    }
                    LeafVersion::V1 => {
                        if record.value.is_empty() || record.value.len() % SHRINCS_PUBKEY_LEN != 0 {
                            return Err(Error::MalformedLeaf("keys must be 48-byte SHRINCS keys"));
                        }
                        v1_keys = Some(
                            record
                                .value
                                .chunks(SHRINCS_PUBKEY_LEN)
                                .map(ShrincsPublicKey::from_slice)
                                .collect::<Result<Vec<_>, _>>()?,
                        );
                    }
                },
                FIELD_TIME => time = Some(decode_uint(record.value)?),
                FIELD_HASH => {
                    hash = Some(
                        <[u8; 32]>::try_from(record.value)
                            .map_err(|_| Error::MalformedLeaf("hash must be 32 bytes"))?,
                    );
                }
                _ => return Err(Error::MalformedLeaf("unknown field")),
            }
        }

        let leaf = match (version, leaf_type, n, v0_keys, v1_keys, time, hash) {
            (LeafVersion::V0, LeafType::Threshold, Some(n), Some(keys), None, None, None) => {
                Leaf::Threshold { n, keys }
            }
            (LeafVersion::V0, LeafType::After, Some(n), Some(keys), None, Some(time), None) => {
                Leaf::After { n, keys, time }
            }
            (LeafVersion::V0, LeafType::Hashlock, Some(n), Some(keys), None, None, Some(hash)) => {
                Leaf::Hashlock { n, keys, hash }
            }
            (LeafVersion::V0, LeafType::Commit, None, None, None, None, Some(hash)) => {
                Leaf::Commit { hash }
            }
            (LeafVersion::V1, LeafType::Threshold, Some(n), None, Some(keys), None, None) => {
                Leaf::ShrincsThreshold { n, keys }
            }
            (LeafVersion::V1, LeafType::After, Some(n), None, Some(keys), Some(time), None) => {
                Leaf::ShrincsAfter { n, keys, time }
            }
            (LeafVersion::V1, LeafType::Hashlock, Some(n), None, Some(keys), None, Some(hash)) => {
                Leaf::ShrincsHashlock { n, keys, hash }
            }
            _ => return Err(Error::MalformedLeaf("fields do not match the leaf type")),
        };
        leaf.validate()?;
        Ok(ParsedLeaf::Known(leaf))
    }

    /// Parse a known core leaf (including unspendable [`Leaf::Commit`] leaves)
    pub fn parse_known(&self) -> Result<Leaf, Error> {
        match self.parse()? {
            ParsedLeaf::Known(leaf) => Ok(leaf),
            ParsedLeaf::Unknown { version, leaf_type } => {
                Err(Error::UnknownLeaf { version, leaf_type })
            }
        }
    }
}

impl fmt::Debug for LeafBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LeafBytes({})", hex::encode(&self.0))
    }
}

impl fmt::Display for LeafBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(&self.0))
    }
}

impl FromStr for LeafBytes {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_bytes(hex::decode(s).map_err(|_| Error::MalformedLeaf("invalid hex"))?)
    }
}

impl TryFrom<Leaf> for LeafBytes {
    type Error = Error;

    fn try_from(leaf: Leaf) -> Result<Self, Self::Error> {
        leaf.to_leaf_bytes()
    }
}

impl Serialize for LeafBytes {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for LeafBytes {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::from_str(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY3: &str = "02f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9";
    const KEY4: &str = "02e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd13";

    fn key(hex: &str) -> PublicKey {
        PublicKey::from_hex(hex).unwrap()
    }

    fn round_trip(leaf: Leaf, expected: &str) {
        let bytes = leaf.to_leaf_bytes().unwrap();
        assert_eq!(bytes.to_string(), expected);
        assert_eq!(
            LeafBytes::from_str(expected).unwrap().parse().unwrap(),
            ParsedLeaf::Known(leaf)
        );
    }

    /// tests/10-tests.md "Serialized leaves"
    #[test]
    fn serialized_leaf_vectors() {
        let hash = [0xa1; 32];
        round_trip(
            Leaf::Threshold {
                n: 1,
                keys: vec![key(KEY3)],
            },
            "00010200010104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
        );
        round_trip(
            Leaf::Threshold {
                n: 2,
                keys: vec![key(KEY3), key(KEY4)],
            },
            "00010200010204004202f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f902e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd13",
        );
        round_trip(
            Leaf::Hashlock {
                n: 1,
                keys: vec![key(KEY3)],
                hash,
            },
            "00030200010104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9080020a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1",
        );
        round_trip(
            Leaf::After {
                n: 1,
                keys: vec![key(KEY4)],
                time: 1_755_561_600,
            },
            "00020200010104002102e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd1306000468a3be80",
        );
        round_trip(
            Leaf::Commit {
                hash: hex::decode(
                    "64451ff981aa92887b070762e97302df00a0ab97a853c323394b0a9cfaf46fae",
                )
                .unwrap()
                .try_into()
                .unwrap(),
            },
            "000408002064451ff981aa92887b070762e97302df00a0ab97a853c323394b0a9cfaf46fae",
        );
    }

    /// tests/10-tests.md "Rejection vectors"
    #[test]
    fn rejection_vectors() {
        let unknown_field = LeafBytes::from_str("00010200010104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9090004deadbeef").unwrap();
        assert!(matches!(
            unknown_field.parse(),
            Err(Error::MalformedLeaf("unknown field"))
        ));

        let unknown_type = LeafBytes::from_str(
            "00ff0200010104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
        )
        .unwrap();
        assert_eq!(
            unknown_type.parse().unwrap(),
            ParsedLeaf::Unknown {
                version: 0,
                leaf_type: 0xff
            }
        );
        assert!(matches!(
            unknown_type.parse_known(),
            Err(Error::UnknownLeaf {
                version: 0,
                leaf_type: 0xff
            })
        ));

        let commit_with_n = LeafBytes::from_str(
            "00040200010108002064451ff981aa92887b070762e97302df00a0ab97a853c323394b0a9cfaf46fae",
        )
        .unwrap();
        assert!(matches!(
            commit_with_n.parse(),
            Err(Error::MalformedLeaf(_))
        ));

        for (name, hex) in [
            (
                "threshold_missing_n",
                "000104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
            ),
            (
                "after_missing_time",
                "00020200010104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
            ),
            (
                "hashlock_missing_hash",
                "00030200010104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
            ),
            (
                "threshold_n_zero",
                "00010200010004002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
            ),
            (
                "threshold_same_x_keys",
                "00010200010204004202f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f903f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
            ),
        ] {
            let leaf = LeafBytes::from_str(hex).unwrap();
            assert!(
                matches!(leaf.parse(), Err(Error::MalformedLeaf(_))),
                "accepted {name}"
            );
        }
    }

    #[test]
    fn malformed_leaves() {
        let k3 = &KEY3;
        let cases = [
            // n = 0
            format!("000102000100040021{k3}"),
            // n > keys
            format!("000102000102040021{k3}"),
            // n of two bytes
            format!("00010200020001040021{k3}"),
            // missing keys
            "0001020001 01".replace(' ', ""),
            // keys not a multiple of 33
            format!("000102000101040022{k3}00"),
            // invalid key (x = 5 is not on the curve)
            format!("000102000101040021020{}", "0".repeat(62) + "5"),
            // duplicate x-coordinate (02 and 03 of the same x)
            format!("000102000101040042{k3}03{}", &k3[2..]),
            // fields out of order
            format!("000104002102{}020001 01", &k3[2..]).replace(' ', ""),
            // after without time
            format!("000202000101040021{k3}"),
            // non-minimal time
            format!("000202000101040021{k3}0600020001"),
            // time above 2^53 - 1
            format!("000202000101040021{k3}06000720000000000000"),
            // threshold with hash
            format!("000102000101040021{k3}080020{}", "a1".repeat(32)),
            // hashlock hash of 31 bytes
            format!("000302000101040021{k3}08001f{}", "a1".repeat(31)),
            // truncated record
            format!("000102000101040021{}", &k3[..64]),
        ];
        for case in cases {
            let leaf = LeafBytes::from_str(&case).unwrap();
            assert!(leaf.parse().is_err(), "accepted {case}");
        }
        assert!(LeafBytes::from_str("00").is_err());
        assert!(LeafBytes::from_str("").is_err());
    }

    #[test]
    fn body_limit() {
        let mut bytes = vec![0x00, 0xfe];
        bytes.extend(vec![0u8; 511]);
        assert!(LeafBytes::from_bytes(bytes.clone()).is_ok());
        bytes.push(0);
        assert!(matches!(
            LeafBytes::from_bytes(bytes),
            Err(Error::LeafTooLong(513))
        ));
    }

    #[test]
    fn building_validates() {
        assert!(Leaf::Threshold {
            n: 2,
            keys: vec![key(KEY3)]
        }
        .to_leaf_bytes()
        .is_err());
        assert!(Leaf::Threshold { n: 1, keys: vec![] }
            .to_leaf_bytes()
            .is_err());
        assert!(Leaf::After {
            n: 1,
            keys: vec![key(KEY3)],
            time: MAX_LEAF_TIME + 1
        }
        .to_leaf_bytes()
        .is_err());
        // 16 keys: 2 + 3 + 3 + 16 * 33 = 536 bytes, over the body limit
        let keys: Vec<PublicKey> = (1u8..=16)
            .map(|i| {
                crate::nuts::nut01::SecretKey::from_slice(&[[0u8; 31].as_slice(), &[i]].concat())
                    .unwrap()
                    .public_key()
            })
            .collect();
        assert!(matches!(
            Leaf::Threshold { n: 1, keys }.to_leaf_bytes(),
            Err(Error::LeafTooLong(_))
        ));
    }

    #[test]
    fn signals() {
        let signals: Vec<String> = LeafType::CORE.iter().map(LeafType::signal).collect();
        assert_eq!(signals, vec!["0001", "0002", "0003", "0004"]);
        let v1_signals: Vec<String> = LeafType::SHRINCS
            .iter()
            .map(|t| t.signal_for(LeafVersion::V1))
            .collect();
        assert_eq!(v1_signals, vec!["0101", "0102", "0103"]);
    }

    #[test]
    fn shrincs_v1_leaves_round_trip_and_validate() {
        let pk1 = ShrincsPublicKey::from_bytes([0x11; 48]);
        let pk2 = ShrincsPublicKey::from_bytes([0x22; 48]);

        let threshold = Leaf::ShrincsThreshold {
            n: 2,
            keys: vec![pk1, pk2],
        };
        assert_eq!(threshold.version(), LeafVersion::V1);
        assert_eq!(threshold.signal(), "0101");
        assert!(threshold.keys().is_empty());
        assert_eq!(threshold.shrincs_keys(), &[pk1, pk2]);
        let bytes = threshold.to_leaf_bytes().unwrap();
        assert_eq!(bytes.version_byte(), LEAF_VERSION_1);
        assert_eq!(bytes.parse().unwrap(), ParsedLeaf::Known(threshold));

        let after = Leaf::ShrincsAfter {
            n: 1,
            keys: vec![pk1],
            time: 1_755_561_600,
        };
        assert_eq!(after.signal(), "0102");
        assert_eq!(
            after.to_leaf_bytes().unwrap().parse().unwrap(),
            ParsedLeaf::Known(after)
        );

        let hashlock = Leaf::ShrincsHashlock {
            n: 1,
            keys: vec![pk2],
            hash: [0xaa; 32],
        };
        assert_eq!(hashlock.signal(), "0103");
        assert_eq!(
            hashlock.to_leaf_bytes().unwrap().parse().unwrap(),
            ParsedLeaf::Known(hashlock)
        );

        // `commit` (0x04) is not defined for leaf version 0x01
        let v1_commit =
            LeafBytes::from_bytes([&[0x01, 0x04, 0x08, 0x00, 0x20], [0u8; 32].as_slice()].concat())
                .unwrap();
        assert_eq!(
            v1_commit.parse().unwrap(),
            ParsedLeaf::Unknown {
                version: 0x01,
                leaf_type: 0x04,
            }
        );

        // Duplicate SHRINCS key must be rejected
        assert!(Leaf::ShrincsThreshold {
            n: 1,
            keys: vec![pk1, pk1],
        }
        .to_leaf_bytes()
        .is_err());

        // 11 SHRINCS keys: 1 + 3 + 3 + 11 * 48 = 535 bytes > 512 body limit
        let too_many: Vec<ShrincsPublicKey> = (1u8..=11)
            .map(|i| ShrincsPublicKey::from_bytes([i; 48]))
            .collect();
        assert!(matches!(
            Leaf::ShrincsThreshold {
                n: 1,
                keys: too_many,
            }
            .to_leaf_bytes(),
            Err(Error::LeafTooLong(_))
        ));
    }
}
