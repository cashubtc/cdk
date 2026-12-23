//! Nutroot witnesses
//!
//! A witness is a serialized JSON object with no canonical encoding:
//!
//! ```json
//! {
//!   "signatures": ["<128-char hex BIP-340 signature>"],
//!   "leaf": "<serialized leaf, hex>",
//!   "control": { "K": "<33-byte hex>", "path": ["<32-byte hex>"] },
//!   "preimage": "<hex>"
//! }
//! ```
//!
//! A witness without `leaf` is a key-path witness.
//!
//! NUT-00 requires rejecting unrecognized or `null` witness members: a
//! verifier that ignored a field a newer NUT defines could accept a spend
//! that a newer verifier evaluates differently.

use std::fmt;
use std::str::FromStr;

use bitcoin::secp256k1::schnorr::Signature;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::leaf::{LeafBytes, LEAF_VERSION_0, LEAF_VERSION_1};
use super::tree::NodeHash;
use super::Error;
use crate::nuts::nut01::PublicKey;
use crate::util::hex;

/// Maximum serialized witness length for key-path and version `0x00` leaves (NUT-10)
pub const MAX_V0_WITNESS_LEN: usize = 4096;
/// Maximum serialized witness length for version `0x01` SHRINCS leaves (NUT-XX)
pub const MAX_V1_WITNESS_LEN: usize = 120_000;

/// A signature entry inside a [`NutrootWitness`], serialized as lowercase hex
///
/// Key-path and version `0x00` leaf witnesses carry 64-byte BIP-340
/// signatures; version `0x01` leaf witnesses carry variable-length SHRINCS
/// signatures.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct WitnessSignature(Vec<u8>);

impl WitnessSignature {
    /// Wrap raw signature bytes
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Raw signature bytes
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Parse as a 64-byte BIP-340 Schnorr signature
    pub fn as_schnorr(&self) -> Result<Signature, Error> {
        if self.0.len() != 64 {
            return Err(Error::MalformedWitness(
                "BIP-340 signature must be 64 bytes",
            ));
        }
        Ok(Signature::from_slice(&self.0)?)
    }
}

impl From<Signature> for WitnessSignature {
    fn from(sig: Signature) -> Self {
        Self(sig.serialize().to_vec())
    }
}

impl From<Vec<u8>> for WitnessSignature {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl fmt::Debug for WitnessSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WitnessSignature({} bytes)", self.0.len())
    }
}

impl fmt::Display for WitnessSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(&self.0))
    }
}

/// A nutroot witness
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct NutrootWitness {
    /// Signatures over the input digest (key path) or script digest (script path)
    #[serde(with = "signatures_hex")]
    pub signatures: Vec<WitnessSignature>,
    /// The revealed leaf (script path only)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<LeafBytes>,
    /// The internal key and merkle path (script path only)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<Control>,
    /// The hashlock preimage (hashlock leaves only)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_bytes_hex"
    )]
    pub preimage: Option<Vec<u8>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NutrootWitnessDe {
    signatures: Vec<String>,
    #[serde(default, deserialize_with = "present")]
    leaf: Option<LeafBytes>,
    #[serde(default, deserialize_with = "present")]
    control: Option<Control>,
    #[serde(default, with = "optional_bytes_hex")]
    preimage: Option<Vec<u8>>,
}

impl<'de> Deserialize<'de> for NutrootWitness {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = NutrootWitnessDe::deserialize(deserializer)?;
        let leaf_version = raw.leaf.as_ref().map(LeafBytes::version_byte);
        let signatures = raw
            .signatures
            .iter()
            .map(|s| match leaf_version {
                None | Some(LEAF_VERSION_0) => {
                    if s.len() != 128 {
                        return Err(serde::de::Error::custom(
                            "signature must be 128 hex characters",
                        ));
                    }
                    let bytes = hex::decode(s).map_err(serde::de::Error::custom)?;
                    let sig = Signature::from_slice(&bytes).map_err(serde::de::Error::custom)?;
                    Ok(WitnessSignature::from(sig))
                }
                Some(LEAF_VERSION_1) => {
                    if s.is_empty()
                        || s.len() % 2 != 0
                        || !s
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    {
                        return Err(serde::de::Error::custom(
                            "SHRINCS signature must be non-empty lowercase hex",
                        ));
                    }
                    let bytes = hex::decode(s).map_err(serde::de::Error::custom)?;
                    Ok(WitnessSignature::from_bytes(bytes))
                }
                Some(_) => {
                    let bytes = hex::decode(s).map_err(serde::de::Error::custom)?;
                    Ok(WitnessSignature::from_bytes(bytes))
                }
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            signatures,
            leaf: raw.leaf,
            control: raw.control,
            preimage: raw.preimage,
        })
    }
}

impl fmt::Debug for NutrootWitness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NutrootWitness")
            .field("signatures", &self.signatures)
            .field("leaf", &self.leaf)
            .field("control", &self.control)
            .field("preimage", &self.preimage.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Deserialize a member that is present: a `null` value is rejected, not
/// read as an absent member (NUT-00)
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// The control block of a script-path witness
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Control {
    /// The internal key
    #[serde(rename = "K")]
    pub internal_key: PublicKey,
    /// Sibling hashes from the leaf to the root
    #[serde(with = "path_hex")]
    pub path: Vec<NodeHash>,
}

impl NutrootWitness {
    /// A key-path witness carrying one signature
    pub fn key_path(signature: Signature) -> Self {
        Self {
            signatures: vec![WitnessSignature::from(signature)],
            leaf: None,
            control: None,
            preimage: None,
        }
    }

    /// Whether this is a key-path witness (no `leaf`)
    pub fn is_key_path(&self) -> bool {
        self.leaf.is_none()
    }

    /// Maximum allowed serialized witness length for this witness's path/leaf version
    pub fn max_witness_len(&self) -> usize {
        match self.leaf.as_ref().map(LeafBytes::version_byte) {
            Some(LEAF_VERSION_1) => MAX_V1_WITNESS_LEN,
            _ => MAX_V0_WITNESS_LEN,
        }
    }

    /// Parse a mint quote's `signature` field
    ///
    /// It holds a serialized witness, or a key-path witness as the bare
    /// 128-character hex signature (NUT-00).
    pub fn from_quote_signature(signature: &str) -> Result<Self, Error> {
        if signature.len() == 128 && signature.bytes().all(|b| b.is_ascii_hexdigit()) {
            let bytes = hex::decode(signature)
                .map_err(|_| Error::MalformedWitness("invalid signature hex"))?;
            return Ok(Self::key_path(Signature::from_slice(&bytes)?));
        }
        Self::from_str(signature)
    }
}

/// A nutroot witness as received: its serialized JSON, checked to parse
///
/// Witnesses have no canonical encoding, so the mint keeps and echoes the
/// exact string it was sent (NUT-07).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RawNutrootWitness(String);

impl RawNutrootWitness {
    /// Wrap a serialized witness, rejecting one that does not parse
    pub fn new(raw: String) -> Result<Self, Error> {
        NutrootWitness::from_str(&raw)?;
        Ok(Self(raw))
    }

    /// The serialized witness
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Parse the witness
    pub fn parse(&self) -> Result<NutrootWitness, Error> {
        NutrootWitness::from_str(&self.0)
    }
}

impl From<&NutrootWitness> for RawNutrootWitness {
    fn from(witness: &NutrootWitness) -> Self {
        Self(witness.to_string())
    }
}

impl From<NutrootWitness> for RawNutrootWitness {
    fn from(witness: NutrootWitness) -> Self {
        Self::from(&witness)
    }
}

impl fmt::Debug for RawNutrootWitness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RawNutrootWitness([REDACTED])")
    }
}

impl fmt::Display for RawNutrootWitness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for RawNutrootWitness {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for RawNutrootWitness {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::new(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl FromStr for NutrootWitness {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(serde_json::from_str(s)?)
    }
}

impl fmt::Display for NutrootWitness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let json = serde_json::to_string(self).map_err(|_| fmt::Error)?;
        f.write_str(&json)
    }
}

mod signatures_hex {
    use super::*;

    pub(super) fn serialize<S>(
        signatures: &[WitnessSignature],
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(signatures.iter().map(|s| hex::encode(s.as_bytes())))
    }
}

mod path_hex {
    use super::*;

    pub(super) fn serialize<S>(path: &[NodeHash], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(path.iter().map(hex::encode))
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Vec<NodeHash>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Vec::<String>::deserialize(deserializer)?
            .iter()
            .map(|s| {
                if s.len() != 64 {
                    return Err(serde::de::Error::custom(
                        "path hash must be 64 hex characters",
                    ));
                }
                let bytes = hex::decode(s).map_err(serde::de::Error::custom)?;
                NodeHash::try_from(bytes.as_slice())
                    .map_err(|_| serde::de::Error::custom("path hash must be 32 bytes"))
            })
            .collect()
    }
}

mod optional_bytes_hex {
    use super::*;

    pub(super) fn serialize<S>(bytes: &Option<Vec<u8>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match bytes {
            Some(bytes) => serializer.serialize_str(&hex::encode(bytes)),
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Option<Vec<u8>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        // The member is present: `null` is rejected, not read as absent.
        let preimage = String::deserialize(deserializer)?;
        hex::decode(preimage)
            .map(Some)
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIG: &str = "619e0726595b5adff06cc3e6ea1c409f10f7b064cf8888f0eed0efbac854eabf4632642930bdc7c4d7d983379301a4f263991dbd19d96e5ebcfab9e8583bd510";

    #[test]
    fn key_path_round_trip() {
        let json = format!(r#"{{"signatures":["{SIG}"]}}"#);
        let witness = NutrootWitness::from_str(&json).unwrap();
        assert!(witness.is_key_path());
        assert_eq!(witness.to_string(), json);
    }

    #[test]
    fn script_path_round_trip() {
        let json = r#"{"signatures":["8e78d060669184b2aad25d26dc7b332c3c75c4f669d3cfcb39c203e84ebaa8db61e8b28e161b2009b524c3bd8f554aaa498e7bf583b2870948b2c17bbca0dc7e"],"leaf":"00020200010104002102e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd1306000468a3be80","control":{"K":"03a3e12cc077e5605f36441046f50c114fcc883b079a34028bed66732e3a419e51","path":[]}}"#;
        let witness = NutrootWitness::from_str(json).unwrap();
        assert!(!witness.is_key_path());
        assert_eq!(witness.to_string(), json);
    }

    /// tests/00-tests.md: an unrecognized member or a `null` one is rejected
    #[test]
    fn unknown_and_null_members_are_rejected() {
        const VECTOR_SIG: &str = "3c2ce5dc36aea01a9b9f44287ef12e67a7fb0e0113720c3a000b5942835426e6635b09c087dbd30bde77ddf03b43b87858b3d2bf29d4b3ca7895f73e4839d3c2";
        NutrootWitness::from_str(&format!(r#"{{"signatures":["{VECTOR_SIG}"]}}"#)).unwrap();
        for json in [
            format!(r#"{{"signatures":["{VECTOR_SIG}"],"memo":"x"}}"#),
            format!(r#"{{"signatures":["{VECTOR_SIG}"],"leaf":null}}"#),
            format!(r#"{{"signatures":["{VECTOR_SIG}"],"control":null}}"#),
            format!(r#"{{"signatures":["{VECTOR_SIG}"],"preimage":null}}"#),
            r#"{"signatures":null}"#.to_string(),
        ] {
            assert!(NutrootWitness::from_str(&json).is_err(), "{json}");
            assert!(
                NutrootWitness::from_quote_signature(&json).is_err(),
                "{json}"
            );
        }
    }

    #[test]
    fn quote_signature_forms() {
        let bare = NutrootWitness::from_quote_signature(SIG).unwrap();
        let object =
            NutrootWitness::from_quote_signature(&format!(r#"{{"signatures":["{SIG}"]}}"#))
                .unwrap();
        assert_eq!(bare, object);
        assert!(NutrootWitness::from_quote_signature(&SIG[..126]).is_err());
    }

    #[test]
    fn malformed_witnesses() {
        for json in [
            // signature not 64 bytes
            format!(r#"{{"signatures":["{}"]}}"#, &SIG[..126]),
            format!(r#"{{"signatures":["{SIG}00"]}}"#),
            // missing signatures
            r#"{"leaf":"0001"}"#.to_string(),
            // path hash not 32 bytes
            format!(
                r#"{{"signatures":["{SIG}"],"leaf":"0001","control":{{"K":"03a3e12cc077e5605f36441046f50c114fcc883b079a34028bed66732e3a419e51","path":["00"]}}}}"#
            ),
            // control without K
            format!(r#"{{"signatures":["{SIG}"],"leaf":"0001","control":{{"path":[]}}}}"#),
            // preimage not hex
            format!(r#"{{"signatures":["{SIG}"],"preimage":"zz"}}"#),
        ] {
            assert!(NutrootWitness::from_str(&json).is_err(), "accepted {json}");
        }
    }

    #[test]
    fn unknown_fields_are_rejected() {
        for json in [
            format!(r#"{{"signatures":["{SIG}"],"template":"00"}}"#),
            format!(
                r#"{{"signatures":["{SIG}"],"leaf":"0001","control":{{"K":"03a3e12cc077e5605f36441046f50c114fcc883b079a34028bed66732e3a419e51","path":[],"extra":1}}}}"#
            ),
        ] {
            assert!(NutrootWitness::from_str(&json).is_err(), "accepted {json}");
            assert!(NutrootWitness::from_quote_signature(&json).is_err());
        }
    }

    #[test]
    fn debug_redacts_preimage() {
        let secret_preimage = "deadbeefcafebabe0123456789abcdef";
        let json = format!(r#"{{"signatures":["{SIG}"],"preimage":"{secret_preimage}"}}"#);
        let witness = NutrootWitness::from_str(&json).unwrap();
        let raw = RawNutrootWitness::new(json).unwrap();

        let debug_parsed = format!("{witness:?}");
        let debug_raw = format!("{raw:?}");

        assert!(!debug_parsed.contains(secret_preimage));
        assert!(!debug_parsed.contains("222, 173"));
        assert!(debug_parsed.contains("[REDACTED]"));
        assert!(!debug_raw.contains(secret_preimage));
        assert!(debug_raw.contains("[REDACTED]"));
    }
}
