//! NUT-02: Keysets and keyset ID
//!
//! <https://github.com/cashubtc/nuts/blob/main/02.md>

use core::fmt;
use core::str::FromStr;
use std::array::TryFromSliceError;
#[cfg(feature = "mint")]
use std::collections::BTreeMap;

#[cfg(feature = "mint")]
use bitcoin::bip32::{ChildNumber, DerivationPath, Xpriv};
use bitcoin::hashes::sha256::Hash as Sha256;
use bitcoin::hashes::Hash;
#[cfg(feature = "mint")]
use bitcoin::key::Secp256k1;
#[cfg(feature = "mint")]
use bitcoin::secp256k1;
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use super::nut01::{Keys, MintPublicKey};
#[cfg(feature = "mint")]
use super::nut01::{MintKeyPair, MintKeys, MintSecretKey};
use crate::nuts::nut00::CurrencyUnit;
use crate::util::serde_helpers::deserialize_vec_skip_invalid;
use crate::util::{hex, unix_time};
use crate::{ensure_cdk, Amount};

/// NUT02 Error
#[derive(Debug, Error)]
pub enum Error {
    /// Hex Error
    #[error(transparent)]
    HexError(#[from] hex::Error),
    /// Keyset length error
    #[error("NUT02: ID length invalid, expected 8 bytes (short/v1) or 33 bytes (v2/v3)")]
    Length,
    /// Unknown version
    #[error("NUT02: Unknown Version")]
    UnknownVersion,
    /// Keyset id does not match
    #[error("Keyset id incorrect")]
    IncorrectKeysetId,
    /// Short keyset id does not match any of the provided IDv2s
    #[error("Short keyset id does not match any of the provided IDv2s")]
    UnknownShortKeysetId,
    /// Short keyset id matches multiple distinct full IDs
    #[error("Short keyset id is ambiguous")]
    AmbiguousShortKeysetId,
    /// Short keyset id is ill-formed
    #[error("Short keyset id is ill-formed")]
    MalformedShortKeysetId,
    /// Unit is not valid for a V3 keyset
    #[error("Keyset unit must match [a-z0-9_-]+: {unit}")]
    InvalidUnit {
        /// Invalid unit string
        unit: String,
    },
    /// A custom unit used a name reserved for a built-in unit
    #[error("Custom keyset unit duplicates the built-in unit {unit}")]
    BuiltInUnitAlias {
        /// Reserved unit name
        unit: String,
    },
    /// Public key curve does not match the keyset version
    #[error("Public key curve does not match keyset version {version}")]
    InvalidPublicKeyVersion {
        /// Keyset version requiring a different public key curve
        version: KeySetVersion,
    },
    /// Slice Error
    #[error(transparent)]
    Slice(#[from] TryFromSliceError),
}

/// Keyset version
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeySetVersion {
    /// Version 00
    Version00,
    /// Version 01
    Version01,
    /// Version 02
    Version02,
    /// Version 03 (NUT-501 hybrid).
    Version03,
}

impl KeySetVersion {
    /// Whether proof secrets, witnesses and transaction transcripts follow Nutroot.
    pub fn uses_nutroot(self) -> bool {
        matches!(self, Self::Version02 | Self::Version03)
    }

    /// Validate the unit string required by this keyset version.
    ///
    /// V3 units must match `[a-z0-9_-]+`. V1 and V2 units retain their
    /// historical behavior so existing keysets remain loadable.
    pub fn validate_unit(&self, unit: &CurrencyUnit) -> Result<(), Error> {
        if let (Self::Version02 | Self::Version03, CurrencyUnit::Custom(name)) = (self, unit) {
            self.validate_unit_str(name)?;
            if !matches!(name.parse(), Ok(CurrencyUnit::Custom(_))) {
                return Err(Error::BuiltInUnitAlias {
                    unit: name.to_string(),
                });
            }
        }
        Ok(())
    }

    /// Validate the original wire spelling before parsing normalizes the unit.
    pub fn validate_unit_str(&self, unit: &str) -> Result<(), Error> {
        if matches!(self, Self::Version00 | Self::Version01) {
            return Ok(());
        }
        if unit.is_empty()
            || !unit.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
            })
        {
            return Err(Error::InvalidUnit {
                unit: unit.to_owned(),
            });
        }
        Ok(())
    }

    /// Parse the unit at a keyset boundary, where its version is known.
    fn parse_unit(self, unit: String) -> Result<CurrencyUnit, Error> {
        self.validate_unit_str(&unit)?;
        unit.parse().map_err(|_| Error::InvalidUnit { unit })
    }

    /// Validate that a mint public key uses the curve required by this keyset version.
    pub fn validate_public_key(self, key: &MintPublicKey) -> Result<(), Error> {
        let valid = match self {
            Self::Version00 | Self::Version01 => matches!(key, MintPublicKey::Secp256k1(_)),
            Self::Version02 | Self::Version03 => matches!(key, MintPublicKey::Bls(_)),
        };
        ensure_cdk!(valid, Error::InvalidPublicKeyVersion { version: self });
        Ok(())
    }

    /// [`KeySetVersion`] to byte
    pub fn to_byte(&self) -> u8 {
        match self {
            Self::Version00 => 0,
            Self::Version01 => 1,
            Self::Version02 => 2,
            Self::Version03 => 3,
        }
    }

    /// [`KeySetVersion`] from byte
    pub fn from_byte(byte: &u8) -> Result<Self, Error> {
        match byte {
            0 => Ok(Self::Version00),
            1 => Ok(Self::Version01),
            2 => Ok(Self::Version02),
            3 if cfg!(feature = "nut501") => Ok(Self::Version03),
            _ => Err(Error::UnknownVersion),
        }
    }

    /// [`KeySetVersion`] from proto value
    pub fn from_proto_i32(value: i32) -> Result<Self, Error> {
        match value {
            1 => Ok(Self::Version00),
            2 => Ok(Self::Version01),
            3 => Ok(Self::Version02),
            4 if cfg!(feature = "nut501") => Ok(Self::Version03),
            _ => Err(Error::UnknownVersion),
        }
    }

    /// [`KeySetVersion`] to proto value
    pub fn to_proto_i32(&self) -> i32 {
        match self {
            Self::Version00 => 1,
            Self::Version01 => 2,
            Self::Version02 => 3,
            Self::Version03 => 4,
        }
    }
}

impl fmt::Display for KeySetVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeySetVersion::Version00 => f.write_str("00"),
            KeySetVersion::Version01 => f.write_str("01"),
            KeySetVersion::Version02 => f.write_str("02"),
            KeySetVersion::Version03 => f.write_str("03"),
        }
    }
}

/// Keyset ID bytes
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IdBytes {
    /// Bytes for v1
    V1([u8; 7]),
    /// Bytes for v2
    V2([u8; 32]),
}

impl IdBytes {
    /// Borrow [`IdBytes`] as a byte slice
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            IdBytes::V1(bytes) => bytes.as_slice(),
            IdBytes::V2(bytes) => bytes.as_slice(),
        }
    }

    /// Convert [`IdBytes`] to [`Vec<u8>`]
    pub fn to_vec(&self) -> Vec<u8> {
        self.as_slice().to_vec()
    }
}

/// A keyset ID is an identifier for a specific keyset. It can be derived by
/// anyone who knows the set of public keys of a mint. The keyset ID **CAN**
/// be stored in a Cashu token such that the token can be used to identify
/// which mint or keyset it was generated from.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct Id {
    version: KeySetVersion,
    id: IdBytes,
}

pub(crate) fn append_frame(target: &mut Vec<u8>, bytes: &[u8]) {
    target.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    target.extend_from_slice(bytes);
}

pub(crate) fn framed_keyset_preimage(
    map: &Keys,
    unit: &CurrencyUnit,
    input_fee_ppk: u64,
) -> Vec<u8> {
    fn minimal_be(value: u64) -> Vec<u8> {
        let bytes = value.to_be_bytes();
        bytes[(value.leading_zeros() / 8) as usize..].to_vec()
    }

    let mut keys = Vec::new();
    // Keys is a BTreeMap ordered by amount.
    for (amount, key) in map.iter() {
        append_frame(&mut keys, &minimal_be(amount.to_u64()));
        append_frame(&mut keys, &key.to_bytes());
    }
    let mut preimage = Vec::new();
    append_frame(&mut preimage, &keys);
    append_frame(&mut preimage, unit.to_string().as_bytes());
    append_frame(&mut preimage, &minimal_be(input_fee_ppk));

    preimage
}

impl Id {
    const STRLEN_V1: usize = 14;
    const BYTELEN_V1: usize = 7;
    const STRLEN_V2: usize = 64;
    const BYTELEN_V2: usize = 32;

    /// [`Id`] to bytes
    pub fn to_bytes(&self) -> Vec<u8> {
        let payload = self.id.as_slice();
        let mut out = Vec::with_capacity(1 + payload.len());
        out.push(self.version.to_byte());
        out.extend_from_slice(payload);
        out
    }

    /// [`Id`] from bytes
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.is_empty() {
            return Err(Error::Length);
        }

        let version = KeySetVersion::from_byte(&bytes[0])?;
        let id = match version {
            KeySetVersion::Version00 => IdBytes::V1(bytes[1..].try_into()?),
            KeySetVersion::Version01 | KeySetVersion::Version02 | KeySetVersion::Version03 => {
                IdBytes::V2(bytes[1..].try_into()?)
            }
        };
        Ok(Self { version, id })
    }

    /// Get the version of the keyset
    pub fn get_version(&self) -> KeySetVersion {
        self.version
    }

    /// *** V2 KEYSET ***
    /// create [`Id`] v2 from keys, unit and (optionally) expiry
    /// 1 - sort public keys by their amount in ascending order
    /// 2 - concatenate all public keys to one byte array
    /// 3 - concatenate the lowercase unit string to the byte array (e.g. "unit:sat")
    /// 4 - If a final expiration is specified, convert it into a radix-10 string and concatenate it (e.g "final_expiry:1896187313")
    /// 5 - HASH_SHA256 the concatenated byte array and take the first 31 bytes
    /// 6 - prefix it with a keyset ID version byte
    ///
    /// # Panics
    ///
    /// This function will not panic under normal circumstances as the hash output
    /// is always valid hex and the correct length.
    pub fn v2_from_data(
        map: &Keys,
        unit: &CurrencyUnit,
        input_fee_ppk: u64,
        expiry: Option<u64>,
    ) -> Self {
        Self::v2_from_data_inner(map, unit, input_fee_ppk, expiry, false)
    }

    fn v2_from_data_inner(
        map: &Keys,
        unit: &CurrencyUnit,
        input_fee_ppk: u64,
        expiry: Option<u64>,
        include_zero_expiry: bool,
    ) -> Self {
        let mut keys: Vec<(&Amount, &MintPublicKey)> = map.iter().collect();
        keys.sort_by_key(|(amt, _v)| *amt);

        let keys_string = keys
            .iter()
            .map(|(amt, pubkey)| format!("{}:{}", amt, hex::encode(pubkey.to_bytes())))
            .collect::<Vec<String>>()
            .join(",");

        let mut data = keys_string;
        data.push_str(&format!("|unit:{}", unit));

        if input_fee_ppk > 0 {
            data.push_str(&format!("|input_fee_ppk:{}", input_fee_ppk));
        }

        if let Some(expiry) = expiry {
            if expiry > 0 || include_zero_expiry {
                data.push_str(&format!("|final_expiry:{}", expiry));
            }
        }

        let hash = Sha256::hash(data.as_bytes());
        let hex_of_hash = hex::encode(hash.to_byte_array());

        Self {
            version: KeySetVersion::Version01,
            id: IdBytes::V2(
                hex::decode(&hex_of_hash[0..Self::STRLEN_V2])
                    .expect("Keys hash could not be hex decoded")
                    .try_into()
                    .expect("Invalid length of hex id"),
            ),
        }
    }

    /// Create a v3 keyset ID from length-prefixed binary public data.
    ///
    /// Amounts and fees use minimal big-endian encoding; public keys are
    /// compressed G2 bytes. Unlike v2, v3 IDs do not commit the final expiry,
    /// so it is not an input. This computes the hash of the supplied metadata.
    /// Use [`KeySet::verify_id`] to validate a received keyset.
    pub fn v3_from_data(map: &Keys, unit: &CurrencyUnit, input_fee_ppk: u64) -> Self {
        let preimage = framed_keyset_preimage(map, unit, input_fee_ppk);
        Self {
            version: KeySetVersion::Version02,
            id: IdBytes::V2(Sha256::hash(&preimage).to_byte_array()),
        }
    }

    /// Compute the keyset ID that `version` derives from a keyset's public
    /// data.
    fn from_data(
        version: KeySetVersion,
        keys: &Keys,
        unit: &CurrencyUnit,
        input_fee_ppk: u64,
        final_expiry: Option<u64>,
    ) -> Result<Self, Error> {
        Ok(match version {
            KeySetVersion::Version00 => Self::v1_from_keys(keys),
            KeySetVersion::Version01 => Self::v2_from_data(keys, unit, input_fee_ppk, final_expiry),
            // v3 IDs do not commit the final expiry.
            KeySetVersion::Version02 => Self::v3_from_data(keys, unit, input_fee_ppk),
            KeySetVersion::Version03 => {
                #[cfg(feature = "nut501")]
                {
                    let (_, hash) = keys.hybrid_public_key().ok_or(Error::IncorrectKeysetId)?;
                    let id = super::nut501::Keyset::id_for_hash(keys, unit, input_fee_ppk, hash)
                        .map_err(|_| Error::IncorrectKeysetId)?;
                    return Self::from_bytes(id.as_bytes());
                }
                #[cfg(not(feature = "nut501"))]
                return Err(Error::UnknownVersion);
            }
        })
    }

    /// *** V1 VERSION ***
    /// As per NUT-02:
    ///   1. sort public keys by their amount in ascending order
    ///   2. concatenate all public keys to one string
    ///   3. HASH_SHA256 the concatenated public keys
    ///   4. take the first 14 characters of the hex-encoded hash
    ///   5. prefix it with a keyset ID version byte
    ///
    /// # Panics
    ///
    /// This function will not panic under normal circumstances as the hash output
    /// is always valid hex and the correct length.
    pub fn v1_from_keys(map: &Keys) -> Self {
        let mut keys: Vec<(&Amount, &MintPublicKey)> = map.iter().collect();
        keys.sort_by_key(|(amt, _v)| *amt);

        let pubkeys_concat: Vec<u8> = keys
            .iter()
            .map(|(_, pubkey)| pubkey.to_bytes())
            .collect::<Vec<Vec<u8>>>()
            .concat();

        let hash = Sha256::hash(&pubkeys_concat);
        let hex_of_hash = hex::encode(hash.to_byte_array());

        Self {
            version: KeySetVersion::Version00,
            id: IdBytes::V1(
                hex::decode(&hex_of_hash[0..Self::STRLEN_V1])
                    .expect("Keys hash could not be hex decoded")
                    .try_into()
                    .expect("Invalid length of hex id"),
            ),
        }
    }

    /// Selects the correct IDv2 from a list of keysets and the given short-id
    /// or returns the short-id in the case of v1.
    pub fn from_short_keyset_id(
        short_id: &ShortKeysetId,
        keysets_info: &[KeySetInfo],
    ) -> Result<Self, Error> {
        // Check prefix length
        if short_id.prefix.len() < Self::BYTELEN_V1 || short_id.prefix.len() > Self::BYTELEN_V2 {
            return Err(Error::MalformedShortKeysetId);
        }

        match short_id.version {
            KeySetVersion::Version00 => {
                let mut idbytes: [u8; Self::BYTELEN_V1] = [0u8; Self::BYTELEN_V1];
                idbytes.copy_from_slice(&short_id.prefix[..Self::BYTELEN_V1]);
                Ok(Self {
                    version: short_id.version,
                    id: IdBytes::V1(idbytes),
                })
            }
            KeySetVersion::Version01 | KeySetVersion::Version02 | KeySetVersion::Version03 => {
                let mut resolved = None;
                for keyset_info in keysets_info {
                    if keyset_info.id.version == short_id.version
                        && keyset_info.id.id.to_vec().starts_with(&short_id.prefix)
                    {
                        if resolved.is_some_and(|id| id != keyset_info.id) {
                            return Err(Error::AmbiguousShortKeysetId);
                        }
                        resolved = Some(keyset_info.id);
                    }
                }
                resolved.ok_or(Error::UnknownShortKeysetId)
            }
        }
    }
}

// Used to generate a compressed unique identifier as part of the NUT13 spec
// This is a one-way function
impl From<Id> for u32 {
    fn from(value: Id) -> Self {
        let id_bytes = value.to_bytes();
        let mut hex_bytes: [u8; 8] = [0; 8];
        hex_bytes.copy_from_slice(&id_bytes[..8]);

        let int = u64::from_be_bytes(hex_bytes);

        (int % (2_u64.pow(31) - 1)) as u32
    }
}

fn fmt_id(id: &Id, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let payload = id.id.as_slice();
    let mut buf = [0u8; 2 + Id::STRLEN_V2];
    let len = 2 + payload.len() * 2;
    hex::encode_to_slice([id.version.to_byte()], &mut buf[..2]).map_err(|_| fmt::Error)?;
    hex::encode_to_slice(payload, &mut buf[2..len]).map_err(|_| fmt::Error)?;
    let s = core::str::from_utf8(&buf[..len]).map_err(|_| fmt::Error)?;
    f.write_str(s)
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_id(self, f)
    }
}

impl fmt::Debug for Id {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt_id(self, f)
    }
}

impl TryFrom<String> for Id {
    type Error = Error;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::from_str(&s)
    }
}

impl FromStr for Id {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Check that string is ASCII (required for hex) to avoid panics on byte slicing
        // with multi-byte UTF-8 characters
        ensure_cdk!(
            s.is_ascii(),
            Error::HexError(hex::Error::InvalidHexCharacter {
                c: s.chars().find(|c| !c.is_ascii()).unwrap_or('\0'),
                index: s.chars().position(|c| !c.is_ascii()).unwrap_or(0),
            })
        );

        ensure_cdk!(
            s.len() == Self::STRLEN_V1 + 2 || s.len() == Self::STRLEN_V2 + 2,
            Error::Length
        );

        let mut ver_byte = [0u8; 1];
        hex::decode_to_slice(&s[..2], &mut ver_byte)?;
        let version: KeySetVersion = KeySetVersion::from_byte(&ver_byte[0])?;
        let id = match version {
            KeySetVersion::Version00 => {
                ensure_cdk!(s.len() == Self::STRLEN_V1 + 2, Error::Length);
                let mut bytes = [0u8; Self::BYTELEN_V1];
                hex::decode_to_slice(&s[2..], &mut bytes)?;
                IdBytes::V1(bytes)
            }
            KeySetVersion::Version01 | KeySetVersion::Version02 | KeySetVersion::Version03 => {
                ensure_cdk!(s.len() == Self::STRLEN_V2 + 2, Error::Length);
                let mut bytes = [0u8; Self::BYTELEN_V2];
                hex::decode_to_slice(&s[2..], &mut bytes)?;
                IdBytes::V2(bytes)
            }
        };

        Ok(Self { version, id })
    }
}

impl From<Id> for String {
    fn from(value: Id) -> Self {
        value.to_string()
    }
}

/// Improper prefix of the keyset ID. In case of v1, this is the whole ID.
/// In case of v2, this is the 8-byte prefix
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct ShortKeysetId {
    /// The version of the short keyset
    version: KeySetVersion,
    /// The improper prefix of the keyset ID bytes
    prefix: Vec<u8>,
}

impl ShortKeysetId {
    /// Get the version of the keyset.
    pub fn get_version(&self) -> KeySetVersion {
        self.version
    }

    /// [`ShortKeysetId`] to bytes
    pub fn to_bytes(&self) -> Vec<u8> {
        [vec![self.version.to_byte()], self.prefix.clone()].concat()
    }

    /// [`ShortKeysetId`] from bytes
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.is_empty() {
            return Err(Error::Length);
        }

        let version = KeySetVersion::from_byte(&bytes[0])?;
        let prefix = bytes[1..].to_vec();
        Ok(Self { version, prefix })
    }
}

impl From<Id> for ShortKeysetId {
    fn from(id: Id) -> Self {
        let version = id.version;
        let prefix: Vec<u8> = match id.version {
            KeySetVersion::Version00 => match id.id {
                IdBytes::V1(idbytes) => Vec::from(&idbytes),
                _ => panic!("Unexpected IdBytes length"),
            },
            KeySetVersion::Version01 | KeySetVersion::Version02 | KeySetVersion::Version03 => {
                match id.id {
                    IdBytes::V2(idbytes) => Vec::from(&idbytes[..7]),
                    _ => panic!("Unexpected IdBytes length"),
                }
            }
        };

        Self { version, prefix }
    }
}

impl fmt::Display for ShortKeysetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex_id = hex::encode(&self.prefix);
        f.write_str(&format!("{}{}", self.version, hex_id))
    }
}

impl fmt::Debug for ShortKeysetId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let hex_id = hex::encode(&self.prefix);
        f.write_str(&format!("{}{}", self.version, hex_id))
    }
}

impl TryFrom<String> for ShortKeysetId {
    type Error = Error;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        // Check that string is ASCII (required for hex) to avoid panics on byte slicing
        // with multi-byte UTF-8 characters
        ensure_cdk!(
            s.is_ascii(),
            Error::HexError(hex::Error::InvalidHexCharacter {
                c: s.chars().find(|c| !c.is_ascii()).unwrap_or('\0'),
                index: s.chars().position(|c| !c.is_ascii()).unwrap_or(0),
            })
        );

        let bytes = hex::decode(s)?;

        Self::from_bytes(&bytes)
    }
}

impl FromStr for ShortKeysetId {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_from(s.to_string())
    }
}

impl From<ShortKeysetId> for String {
    fn from(value: ShortKeysetId) -> Self {
        value.to_string()
    }
}

/// Mint Keysets [NUT-02]
/// Ids of mints keyset ids
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeysetResponse {
    /// set of public key ids that the mint generates
    #[serde(deserialize_with = "deserialize_vec_skip_invalid")]
    pub keysets: Vec<KeySetInfo>,
}

/// Keyset
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySet {
    /// Keyset [`Id`]
    pub id: Id,
    /// Keyset [`CurrencyUnit`]
    pub unit: CurrencyUnit,
    /// Keyset state - indicates whether the mint will sign new outputs with this keyset
    pub active: Option<bool>,
    /// Keyset [`Keys`]
    pub keys: Keys,
    /// Input Fee PPK
    pub input_fee_ppk: u64,
    /// Expiry
    pub final_expiry: Option<u64>,
}

/// Whether a keyset's `final_expiry` has passed at `now`.
///
/// A missing expiry and a zero one mean the same thing, no final expiry, since
/// zero is what Nutshell announces for a keyset that never expires and the value
/// NUT-02 leaves out of the keyset ID. The comparison is strict, so a keyset
/// whose expiry is exactly `now` is still usable, and `now` is a parameter
/// rather than a clock read so that boundary is testable.
pub fn expiry_has_passed(final_expiry: Option<u64>, now: u64) -> bool {
    matches!(final_expiry, Some(expiry) if expiry != 0 && expiry < now)
}

impl Serialize for KeySet {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(None)?;
        map.serialize_entry("id", &self.id)?;
        map.serialize_entry("unit", &self.unit)?;
        if let Some(active) = self.active {
            map.serialize_entry("active", &active)?;
        }
        map.serialize_entry("keys", &self.keys)?;
        map.serialize_entry("input_fee_ppk", &self.input_fee_ppk)?;
        if let Some(expiry) = self.final_expiry {
            map.serialize_entry("final_expiry", &expiry)?;
        }
        #[cfg(feature = "nut501")]
        if let Some((encoded, _)) = self.keys.hybrid_public_key() {
            map.serialize_entry("cipher_suite", super::nut501::CIPHER_SUITE)?;
            map.serialize_entry("pq_key", encoded)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for KeySet {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename = "KeySet")]
        struct EncodedKeySet {
            id: Id,
            unit: String,
            active: Option<bool>,
            keys: Keys,
            #[cfg(feature = "nut501")]
            #[serde(default)]
            cipher_suite: Option<String>,
            #[cfg(feature = "nut501")]
            pq_key: Option<String>,
            #[serde(
                deserialize_with = "deserialize_input_fee_ppk",
                default = "default_input_fee_ppk"
            )]
            input_fee_ppk: u64,
            final_expiry: Option<u64>,
        }

        let encoded = EncodedKeySet::deserialize(deserializer)?;
        let version = encoded.id.get_version();
        for key in encoded.keys.values() {
            version
                .validate_public_key(key)
                .map_err(serde::de::Error::custom)?;
        }
        #[cfg(feature = "nut501")]
        let keys = match (version, encoded.cipher_suite, encoded.pq_key) {
            (KeySetVersion::Version03, Some(suite), Some(key)) => encoded
                .keys
                .with_hybrid_key(&suite, &key)
                .map_err(serde::de::Error::custom)?,
            (KeySetVersion::Version03, _, _) => {
                return Err(serde::de::Error::custom("missing hybrid public key"))
            }
            (_, None, None) => encoded.keys,
            _ => return Err(serde::de::Error::custom("unexpected hybrid public key")),
        };
        #[cfg(not(feature = "nut501"))]
        let keys = encoded.keys;
        Ok(Self {
            id: encoded.id,
            unit: version
                .parse_unit(encoded.unit)
                .map_err(serde::de::Error::custom)?,
            active: encoded.active,
            keys,
            input_fee_ppk: encoded.input_fee_ppk,
            final_expiry: encoded.final_expiry,
        })
    }
}
impl KeySet {
    /// Returns true if `final_expiry` is set, non-zero and strictly in the past.
    ///
    /// The mint refuses an expired keyset on both inputs and outputs, so the
    /// wallet must not spend from it or request outputs on it.
    pub fn is_expired(&self) -> bool {
        expiry_has_passed(self.final_expiry, unix_time())
    }

    /// Verify that a keyset's ID, unit, keys, and metadata are canonically consistent.
    pub fn verify_parts(
        id: Id,
        unit: &CurrencyUnit,
        keys: &Keys,
        input_fee_ppk: u64,
        final_expiry: Option<u64>,
    ) -> Result<(), Error> {
        id.version.validate_unit(unit)?;
        for key in keys.values() {
            id.version.validate_public_key(key)?;
        }
        let keys_id = Id::from_data(id.version, keys, unit, input_fee_ppk, final_expiry)?;

        ensure_cdk!(keys_id == id, Error::IncorrectKeysetId);
        Ok(())
    }
    /// Verify the keyset ID canonically matches its keys and metadata.
    pub fn verify_id(&self) -> Result<(), Error> {
        Self::verify_parts(
            self.id,
            &self.unit,
            &self.keys,
            self.input_fee_ppk,
            self.final_expiry,
        )
    }

    /// Verify a historical keyset during migration from Nutshell.
    ///
    /// Accepts canonical IDs and the legacy Nutshell v2 calculation that hashes
    /// an explicit zero expiry, including when migration normalized it to None.
    /// This compatibility check is intended only for historical mint imports.
    #[cfg(feature = "mint")]
    pub fn verify_id_for_legacy_nutshell_migration(&self) -> Result<(), Error> {
        if self.verify_id().is_ok() {
            return Ok(());
        }
        let legacy_zero_expiry_id = match (self.id.version, self.final_expiry) {
            (KeySetVersion::Version01, None | Some(0)) => Some(Id::v2_from_data_inner(
                &self.keys,
                &self.unit,
                self.input_fee_ppk,
                Some(0),
                true,
            )),
            _ => None,
        };
        ensure_cdk!(
            legacy_zero_expiry_id == Some(self.id),
            Error::IncorrectKeysetId
        );
        Ok(())
    }
}

/// NUT-02 commitment to the public key served by NUT-01.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HybridCommitment {
    /// Cipher suite committed to by the keyset ID.
    pub cipher_suite: String,
    /// SHA-256 of the decoded PQ public key.
    pub pq_key_hash: Sha256,
}

/// KeySetInfo
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize)]
pub struct KeySetInfo {
    /// Keyset [`Id`]
    pub id: Id,
    /// Keyset [`CurrencyUnit`]
    pub unit: CurrencyUnit,
    /// Keyset state
    /// Mint will only sign from an active keyset
    pub active: bool,
    /// Input Fee PPK
    pub input_fee_ppk: u64,
    /// Expiry of the keyset
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_expiry: Option<u64>,
    /// Discovery metadata for V4 keysets.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub hybrid: Option<HybridCommitment>,
}

impl KeySetInfo {
    /// Returns true if `final_expiry` is set, non-zero and strictly in the past.
    ///
    /// The mint refuses an expired keyset on both inputs and outputs, so the
    /// wallet must not spend from it or request outputs on it.
    pub fn is_expired(&self) -> bool {
        expiry_has_passed(self.final_expiry, unix_time())
    }
}

impl<'de> Deserialize<'de> for KeySetInfo {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename = "KeySetInfo")]
        struct EncodedKeySetInfo {
            id: Id,
            unit: String,
            active: bool,
            #[serde(
                deserialize_with = "deserialize_input_fee_ppk",
                default = "default_input_fee_ppk"
            )]
            input_fee_ppk: u64,
            final_expiry: Option<u64>,
            #[serde(default)]
            cipher_suite: Option<String>,
            #[serde(default)]
            pq_key_hash: Option<Sha256>,
        }

        let encoded = EncodedKeySetInfo::deserialize(deserializer)?;
        let hybrid = match (
            encoded.id.get_version(),
            encoded.cipher_suite,
            encoded.pq_key_hash,
        ) {
            (KeySetVersion::Version03, Some(cipher_suite), Some(pq_key_hash)) => {
                #[cfg(feature = "nut501")]
                if cipher_suite != super::nut501::CIPHER_SUITE {
                    return Err(serde::de::Error::custom("unsupported hybrid cipher suite"));
                }
                Some(HybridCommitment {
                    cipher_suite,
                    pq_key_hash,
                })
            }
            (KeySetVersion::Version03, _, _) => {
                return Err(serde::de::Error::custom("missing hybrid keyset commitment"))
            }
            (_, None, None) => None,
            _ => {
                return Err(serde::de::Error::custom(
                    "unexpected hybrid keyset commitment",
                ))
            }
        };
        Ok(Self {
            hybrid,
            id: encoded.id,
            unit: encoded
                .id
                .get_version()
                .parse_unit(encoded.unit)
                .map_err(serde::de::Error::custom)?,
            active: encoded.active,
            input_fee_ppk: encoded.input_fee_ppk,
            final_expiry: encoded.final_expiry,
        })
    }
}
/// List of [KeySetInfo]
pub type KeySetInfos = Vec<KeySetInfo>;

/// Utility methods for [KeySetInfos]
pub trait KeySetInfosMethods {
    /// Filter for active keysets
    fn active(&self) -> impl Iterator<Item = &KeySetInfo> + '_;

    /// Filter keysets for specific unit
    fn unit(&self, unit: CurrencyUnit) -> impl Iterator<Item = &KeySetInfo> + '_;
}

impl KeySetInfosMethods for KeySetInfos {
    fn active(&self) -> impl Iterator<Item = &KeySetInfo> + '_ {
        self.iter().filter(|k| k.active)
    }

    fn unit(&self, unit: CurrencyUnit) -> impl Iterator<Item = &KeySetInfo> + '_ {
        self.iter().filter(move |k| k.unit == unit)
    }
}

fn deserialize_input_fee_ppk<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    // This will either give us a u64 or null (which becomes None)
    let opt = Option::<u64>::deserialize(deserializer)?;
    Ok(opt.unwrap_or_else(default_input_fee_ppk))
}

fn default_input_fee_ppk() -> u64 {
    0
}

#[cfg(feature = "mint")]
/// Mint keyset.
///
/// This type intentionally does not implement [`Serialize`] because it contains
/// mint signing keys.
///
/// ```compile_fail
/// fn assert_serialize<T: serde::Serialize>() {}
/// assert_serialize::<cashu::nuts::nut02::MintKeySet>();
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintKeySet {
    /// Keyset [`Id`]
    pub id: Id,
    /// Keyset [`CurrencyUnit`]
    pub unit: CurrencyUnit,
    /// Keyset [`MintKeys`]
    pub keys: MintKeys,
    /// Input Fee PPK
    pub input_fee_ppk: u64,
    /// Expiry [`Option<u64>`]
    pub final_expiry: Option<u64>,
}

#[cfg(feature = "mint")]
impl<'de> Deserialize<'de> for MintKeySet {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename = "MintKeySet")]
        struct EncodedMintKeySet {
            id: Id,
            unit: String,
            keys: MintKeys,
            #[serde(default)]
            input_fee_ppk: u64,
            final_expiry: Option<u64>,
        }

        let encoded = EncodedMintKeySet::deserialize(deserializer)?;
        let version = encoded.id.get_version();
        for pair in encoded.keys.values() {
            version
                .validate_public_key(&pair.public_key)
                .map_err(serde::de::Error::custom)?;
        }
        Ok(Self {
            id: encoded.id,
            unit: version
                .parse_unit(encoded.unit)
                .map_err(serde::de::Error::custom)?,
            keys: encoded.keys,
            input_fee_ppk: encoded.input_fee_ppk,
            final_expiry: encoded.final_expiry,
        })
    }
}

#[cfg(feature = "mint")]
impl MintKeySet {
    /// Generate new [`MintKeySet`]
    ///
    /// # Panics
    ///
    /// This function will panic if the RNG fails or if key derivation fails,
    /// which should not happen under normal circumstances.
    pub fn generate<C: secp256k1::Signing>(
        secp: &Secp256k1<C>,
        xpriv: Xpriv,
        unit: CurrencyUnit,
        amounts: &[u64],
        input_fee_ppk: u64,
        final_expiry: Option<u64>,
        version: KeySetVersion,
    ) -> Result<Self, Error> {
        version.validate_unit(&unit)?;
        let mut map = BTreeMap::new();
        for (i, amount) in amounts.iter().enumerate() {
            let mint_key_pair = match version {
                KeySetVersion::Version00 | KeySetVersion::Version01 => {
                    let secret_key = xpriv
                        .derive_priv(
                            secp,
                            &[ChildNumber::from_hardened_idx(i as u32)
                                .expect("order is valid index")],
                        )
                        .expect("RNG busted")
                        .private_key;
                    let public_key = secret_key.public_key(secp);
                    MintKeyPair {
                        secret_key: secret_key.into(),
                        public_key: public_key.into(),
                    }
                }
                KeySetVersion::Version02 | KeySetVersion::Version03 => {
                    let mut attempt = 0;
                    loop {
                        let mut secret_bytes = xpriv
                            .derive_priv(
                                secp,
                                &[
                                    ChildNumber::from_hardened_idx(i as u32)
                                        .expect("order is valid index"),
                                    ChildNumber::from_hardened_idx(attempt)
                                        .expect("attempt is valid index"),
                                ],
                            )
                            .expect("RNG busted")
                            .private_key
                            .secret_bytes();

                        // Rejects zero and anything at or above the scalar field order.
                        let secret_key = MintSecretKey::bls_from_slice(&secret_bytes);
                        zeroize::Zeroize::zeroize(&mut secret_bytes);

                        match secret_key {
                            Ok(secret_key) => break MintKeyPair::from_secret_key(secret_key),
                            Err(_) => {
                                attempt = attempt.checked_add(1).expect("attempt space exhausted");
                            }
                        }
                    }
                }
            };
            map.insert(amount.into(), mint_key_pair);
        }

        let keys = MintKeys::new(map);
        #[cfg(feature = "nut501")]
        let keys = if version == KeySetVersion::Version03 {
            // A rotation supplies a unique keyset xpriv. Bind the PQ seed to the full
            // public keyset preimage as well, including the unit, amounts and fee.
            use bitcoin::hashes::{hmac, sha256, HashEngine};
            let mut kdf = hmac::HmacEngine::<sha256::Hash>::new(&xpriv.private_key.secret_bytes());
            kdf.input(b"Cashu_NUT501_UOV_KeysetSeed_v1");
            kdf.input(&framed_keyset_preimage(
                &keys.clone().into(),
                &unit,
                input_fee_ppk,
            ));
            let seed = zeroize::Zeroizing::new(hmac::Hmac::from_engine(kdf).to_byte_array());
            let mut keys = keys;
            keys.1 = Some(std::sync::Arc::new(
                super::nut501::MintMaterial::from_seed(&seed)
                    .map_err(|_| Error::IncorrectKeysetId)?,
            ));
            keys
        } else {
            keys
        };
        let id = Id::from_data(
            version,
            &keys.clone().into(),
            &unit,
            input_fee_ppk,
            final_expiry,
        )?;
        Ok(Self {
            id,
            unit,
            keys,
            input_fee_ppk,
            final_expiry,
        })
    }

    /// Generate new [`MintKeySet`] from seed
    ///
    /// # Panics
    ///
    /// This function will panic if the RNG fails or if key derivation fails,
    /// which should not happen under normal circumstances.
    #[allow(clippy::too_many_arguments)]
    pub fn generate_from_seed<C: secp256k1::Signing>(
        secp: &Secp256k1<C>,
        seed: &[u8],
        amounts: &[u64],
        currency_unit: CurrencyUnit,
        derivation_path: DerivationPath,
        input_fee_ppk: u64,
        final_expiry: Option<u64>,
        version: KeySetVersion,
    ) -> Result<Self, Error> {
        let xpriv = Xpriv::new_master(bitcoin::Network::Bitcoin, seed).expect("RNG busted");
        Self::generate(
            secp,
            xpriv
                .derive_priv(secp, &derivation_path)
                .expect("RNG busted"),
            currency_unit,
            amounts,
            input_fee_ppk,
            final_expiry,
            version,
        )
    }

    /// Generate new [`MintKeySet`] from xpriv
    ///
    /// # Panics
    ///
    /// This function will panic if the RNG fails or if key derivation fails,
    /// which should not happen under normal circumstances.
    #[allow(clippy::too_many_arguments)]
    pub fn generate_from_xpriv<C: secp256k1::Signing>(
        secp: &Secp256k1<C>,
        xpriv: Xpriv,
        amounts: &[u64],
        currency_unit: CurrencyUnit,
        derivation_path: DerivationPath,
        input_fee_ppk: u64,
        final_expiry: Option<u64>,
        version: KeySetVersion,
    ) -> Result<Self, Error> {
        Self::generate(
            secp,
            xpriv
                .derive_priv(secp, &derivation_path)
                .expect("RNG busted"),
            currency_unit,
            amounts,
            input_fee_ppk,
            final_expiry,
            version,
        )
    }
}

#[cfg(feature = "mint")]
impl TryFrom<MintKeySet> for Id {
    type Error = Error;
    fn try_from(keyset: MintKeySet) -> Result<Self, Error> {
        Self::from_data(
            keyset.id.version,
            &keyset.keys.into(),
            &keyset.unit,
            keyset.input_fee_ppk,
            keyset.final_expiry,
        )
    }
}

#[cfg(feature = "mint")]
impl From<&MintKeys> for Id {
    fn from(map: &MintKeys) -> Self {
        let keys: super::Keys = map.clone().into();

        Id::v1_from_keys(&keys)
    }
}

#[cfg(test)]
mod test {
    use std::collections::BTreeMap;
    use std::str::FromStr;

    use bitcoin::secp256k1::rand::{self, RngCore};

    use super::{
        expiry_has_passed, KeySet, KeySetInfo, KeySetVersion, Keys, KeysetResponse, ShortKeysetId,
    };
    use crate::nuts::nut02::{Error, Id};
    use crate::nuts::KeysResponse;
    use crate::util::{hex, unix_time};
    use crate::CurrencyUnit;

    const SHORT_KEYSET_ID: &str = "00456a94ab4e1c46";
    const SHORT_KEYSET: &str = r#"
        {
            "1":"03a40f20667ed53513075dc51e715ff2046cad64eb68960632269ba7f0210e38bc",
            "2":"03fd4ce5a16b65576145949e6f99f445f8249fee17c606b688b504a849cdc452de",
            "4":"02648eccfa4c026960966276fa5a4cae46ce0fd432211a4f449bf84f13aa5f8303",
            "8":"02fdfd6796bfeac490cbee12f778f867f0a2c68f6508d17c649759ea0dc3547528"
        }
    "#;

    const KEYSET_ID: &str = "000f01df73ea149a";
    const KEYSET: &str = r#"
        {
            "1":"03ba786a2c0745f8c30e490288acd7a72dd53d65afd292ddefa326a4a3fa14c566",
            "2":"03361cd8bd1329fea797a6add1cf1990ffcf2270ceb9fc81eeee0e8e9c1bd0cdf5",
            "4":"036e378bcf78738ddf68859293c69778035740e41138ab183c94f8fee7572214c7",
            "8":"03909d73beaf28edfb283dbeb8da321afd40651e8902fcf5454ecc7d69788626c0",
            "16":"028a36f0e6638ea7466665fe174d958212723019ec08f9ce6898d897f88e68aa5d",
            "32":"03a97a40e146adee2687ac60c2ba2586a90f970de92a9d0e6cae5a4b9965f54612",
            "64":"03ce86f0c197aab181ddba0cfc5c5576e11dfd5164d9f3d4a3fc3ffbbf2e069664",
            "128":"0284f2c06d938a6f78794814c687560a0aabab19fe5e6f30ede38e113b132a3cb9",
            "256":"03b99f475b68e5b4c0ba809cdecaae64eade2d9787aa123206f91cd61f76c01459",
            "512":"03d4db82ea19a44d35274de51f78af0a710925fe7d9e03620b84e3e9976e3ac2eb",
            "1024":"031fbd4ba801870871d46cf62228a1b748905ebc07d3b210daf48de229e683f2dc",
            "2048":"0276cedb9a3b160db6a158ad4e468d2437f021293204b3cd4bf6247970d8aff54b",
            "4096":"02fc6b89b403ee9eb8a7ed457cd3973638080d6e04ca8af7307c965c166b555ea2",
            "8192":"0320265583e916d3a305f0d2687fcf2cd4e3cd03a16ea8261fda309c3ec5721e21",
            "16384":"036e41de58fdff3cb1d8d713f48c63bc61fa3b3e1631495a444d178363c0d2ed50",
            "32768":"0365438f613f19696264300b069d1dad93f0c60a37536b72a8ab7c7366a5ee6c04",
            "65536":"02408426cfb6fc86341bac79624ba8708a4376b2d92debdf4134813f866eb57a8d",
            "131072":"031063e9f11c94dc778c473e968966eac0e70b7145213fbaff5f7a007e71c65f41",
            "262144":"02f2a3e808f9cd168ec71b7f328258d0c1dda250659c1aced14c7f5cf05aab4328",
            "524288":"038ac10de9f1ff9395903bb73077e94dbf91e9ef98fd77d9a2debc5f74c575bc86",
            "1048576":"0203eaee4db749b0fc7c49870d082024b2c31d889f9bc3b32473d4f1dfa3625788",
            "2097152":"033cdb9d36e1e82ae652b7b6a08e0204569ec7ff9ebf85d80a02786dc7fe00b04c",
            "4194304":"02c8b73f4e3a470ae05e5f2fe39984d41e9f6ae7be9f3b09c9ac31292e403ac512",
            "8388608":"025bbe0cfce8a1f4fbd7f3a0d4a09cb6badd73ef61829dc827aa8a98c270bc25b0",
            "16777216":"037eec3d1651a30a90182d9287a5c51386fe35d4a96839cf7969c6e2a03db1fc21",
            "33554432":"03280576b81a04e6abd7197f305506476f5751356b7643988495ca5c3e14e5c262",
            "67108864":"03268bfb05be1dbb33ab6e7e00e438373ca2c9b9abc018fdb452d0e1a0935e10d3",
            "134217728":"02573b68784ceba9617bbcc7c9487836d296aa7c628c3199173a841e7a19798020",
            "268435456":"0234076b6e70f7fbf755d2227ecc8d8169d662518ee3a1401f729e2a12ccb2b276",
            "536870912":"03015bd88961e2a466a2163bd4248d1d2b42c7c58a157e594785e7eb34d880efc9",
            "1073741824":"02c9b076d08f9020ebee49ac8ba2610b404d4e553a4f800150ceb539e9421aaeee",
            "2147483648":"034d592f4c366afddc919a509600af81b489a03caf4f7517c2b3f4f2b558f9a41a",
            "4294967296":"037c09ecb66da082981e4cbdb1ac65c0eb631fc75d85bed13efb2c6364148879b5",
            "8589934592":"02b4ebb0dda3b9ad83b39e2e31024b777cc0ac205a96b9a6cfab3edea2912ed1b3",
            "17179869184":"026cc4dacdced45e63f6e4f62edbc5779ccd802e7fabb82d5123db879b636176e9",
            "34359738368":"02b2cee01b7d8e90180254459b8f09bbea9aad34c3a2fd98c85517ecfc9805af75",
            "68719476736":"037a0c0d564540fc574b8bfa0253cca987b75466e44b295ed59f6f8bd41aace754",
            "137438953472":"021df6585cae9b9ca431318a713fd73dbb76b3ef5667957e8633bca8aaa7214fb6",
            "274877906944":"02b8f53dde126f8c85fa5bb6061c0be5aca90984ce9b902966941caf963648d53a",
            "549755813888":"029cc8af2840d59f1d8761779b2496623c82c64be8e15f9ab577c657c6dd453785",
            "1099511627776":"03e446fdb84fad492ff3a25fc1046fb9a93a5b262ebcd0151caa442ea28959a38a",
            "2199023255552":"02d6b25bd4ab599dd0818c55f75702fde603c93f259222001246569018842d3258",
            "4398046511104":"03397b522bb4e156ec3952d3f048e5a986c20a00718e5e52cd5718466bf494156a",
            "8796093022208":"02d1fb9e78262b5d7d74028073075b80bb5ab281edcfc3191061962c1346340f1e",
            "17592186044416":"030d3f2ad7a4ca115712ff7f140434f802b19a4c9b2dd1c76f3e8e80c05c6a9310",
            "35184372088832":"03e325b691f292e1dfb151c3fb7cad440b225795583c32e24e10635a80e4221c06",
            "70368744177664":"03bee8f64d88de3dee21d61f89efa32933da51152ddbd67466bef815e9f93f8fd1",
            "140737488355328":"0327244c9019a4892e1f04ba3bf95fe43b327479e2d57c25979446cc508cd379ed",
            "281474976710656":"02fb58522cd662f2f8b042f8161caae6e45de98283f74d4e99f19b0ea85e08a56d",
            "562949953421312":"02adde4b466a9d7e59386b6a701a39717c53f30c4810613c1b55e6b6da43b7bc9a",
            "1125899906842624":"038eeda11f78ce05c774f30e393cda075192b890d68590813ff46362548528dca9",
            "2251799813685248":"02ec13e0058b196db80f7079d329333b330dc30c000dbdd7397cbbc5a37a664c4f",
            "4503599627370496":"02d2d162db63675bd04f7d56df04508840f41e2ad87312a3c93041b494efe80a73",
            "9007199254740992":"0356969d6aef2bb40121dbd07c68b6102339f4ea8e674a9008bb69506795998f49",
            "18014398509481984":"02f4e667567ebb9f4e6e180a4113bb071c48855f657766bb5e9c776a880335d1d6",
            "36028797018963968":"0385b4fe35e41703d7a657d957c67bb536629de57b7e6ee6fe2130728ef0fc90b0",
            "72057594037927936":"02b2bc1968a6fddbcc78fb9903940524824b5f5bed329c6ad48a19b56068c144fd",
            "144115188075855872":"02e0dbb24f1d288a693e8a49bc14264d1276be16972131520cf9e055ae92fba19a",
            "288230376151711744":"03efe75c106f931a525dc2d653ebedddc413a2c7d8cb9da410893ae7d2fa7d19cc",
            "576460752303423488":"02c7ec2bd9508a7fc03f73c7565dc600b30fd86f3d305f8f139c45c404a52d958a",
            "1152921504606846976":"035a6679c6b25e68ff4e29d1c7ef87f21e0a8fc574f6a08c1aa45ff352c1d59f06",
            "2305843009213693952":"033cdc225962c052d485f7cfbf55a5b2367d200fe1fe4373a347deb4cc99e9a099",
            "4611686018427387904":"024a4b806cf413d14b294719090a9da36ba75209c7657135ad09bc65328fba9e6f",
            "9223372036854775808":"0377a6fe114e291a8d8e991627c38001c8305b23b9e98b1c7b1893f5cd0dda6cad"
        }
    "#;

    const BLS_V3_KEYSET_VECTOR_1_KEYS: &str = BLS_V3_KEYSET_VECTOR_2_KEYS;
    const BLS_V3_KEYSET_VECTOR_1_ID: &str =
        "022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701";
    const BLS_V3_KEYSET_VECTOR_4_KEYS: &str = r#"{
  "1": "8d0273f6bf31ed37c3b8d68083ec3d8e20b5f2cc170fa24b9b5be35b34ed013f9a921f1cad1644d4bdb14674247234c8049cd1dbb2d2c3581e54c088135fef36505a6823d61b859437bfc79b617030dc8b40e32bad1fa85b9c0f368af6d38d3c"
}"#;
    const BLS_V3_KEYSET_VECTOR_4_ID: &str =
        "0245806e75095be59688cdbedb9493988f011dd767ed52f4add9bc845bdebb6574";
    const BLS_V3_KEYSET_VECTOR_2_KEYS: &str = r#"{
  "1": "8d0273f6bf31ed37c3b8d68083ec3d8e20b5f2cc170fa24b9b5be35b34ed013f9a921f1cad1644d4bdb14674247234c8049cd1dbb2d2c3581e54c088135fef36505a6823d61b859437bfc79b617030dc8b40e32bad1fa85b9c0f368af6d38d3c",
  "2": "8bf78a97086750eb166986ed8e428ca1d23ae3bbf8b2ee67451d7dd84445311e8bc8ab558b0bc008199f577195fc39b7152110e866f1a6e8c5348f6e005dbd93de671b7d0fbfa04d6614bcdd27a3cb2a70f0deacb3608ba95226268481a0be7c",
  "4": "8c60dae92451206390e30b5daa7151d63624dee496753c87dd54eadc92dc9602081fae02a1a53bac97e984a571923a5d0a29e38da2d42fd4712052800c7c8dd6e94fd9f506e946068aaac799d60b94c2d7515769ffdd32ea95d3910330ec47de",
  "8": "a55dafcdf339360f74e3fd32296d062d5e36db3c2570e13a889b38502c0ff71864b19e324bc9c661c29b07c9cc378b5919c1656979648d7c3ef4bd6501fcc96490a34e47fe25afc8b14d60f1c3772138acaf8a0a5e4f940f57206eba74fdc973"
}"#;
    const BLS_V3_KEYSET_VECTOR_2_ID: &str =
        "027f0dcd008156363a8418b88f38ddd5155a38c46a3f27c15c7eb40ec5f04cb4b3";
    const BLS_V3_KEYSET_VECTOR_3_KEYS: &str = r#"{
  "1": "8d0273f6bf31ed37c3b8d68083ec3d8e20b5f2cc170fa24b9b5be35b34ed013f9a921f1cad1644d4bdb14674247234c8049cd1dbb2d2c3581e54c088135fef36505a6823d61b859437bfc79b617030dc8b40e32bad1fa85b9c0f368af6d38d3c",
  "2": "8bf78a97086750eb166986ed8e428ca1d23ae3bbf8b2ee67451d7dd84445311e8bc8ab558b0bc008199f577195fc39b7152110e866f1a6e8c5348f6e005dbd93de671b7d0fbfa04d6614bcdd27a3cb2a70f0deacb3608ba95226268481a0be7c",
  "4": "8c60dae92451206390e30b5daa7151d63624dee496753c87dd54eadc92dc9602081fae02a1a53bac97e984a571923a5d0a29e38da2d42fd4712052800c7c8dd6e94fd9f506e946068aaac799d60b94c2d7515769ffdd32ea95d3910330ec47de",
  "8": "a55dafcdf339360f74e3fd32296d062d5e36db3c2570e13a889b38502c0ff71864b19e324bc9c661c29b07c9cc378b5919c1656979648d7c3ef4bd6501fcc96490a34e47fe25afc8b14d60f1c3772138acaf8a0a5e4f940f57206eba74fdc973",
  "16": "85d1b90a8e1324cc9ee410bf8aaebbb3a498ecd60231f5bedd4475c6d554adbd1e0a6d8e0a4a67d800d4c0051d9c3aa40ac6a7418e671b2c59446f739db6debd10ecb6ab7683dd580c18f5d1237bf6c6421795b7d1ce7f5377f14bd3880dcf94"
}"#;
    const BLS_V3_KEYSET_VECTOR_3_ID: &str =
        "02702cd6e26896f475e65f8445ed5c461f3749810a3540908db2d0dd44c6122cf7";

    #[test]
    fn test_deserialization_and_id_generation() {
        let _id = Id::from_str("009a1f293253e41e").unwrap();

        let keys: Keys = serde_json::from_str(SHORT_KEYSET).unwrap();

        let id: Id = Id::v1_from_keys(&keys);

        assert_eq!(id, Id::from_str(SHORT_KEYSET_ID).unwrap());

        let keys: Keys = serde_json::from_str(KEYSET).unwrap();

        let id: Id = Id::v1_from_keys(&keys);

        assert_eq!(id, Id::from_str(KEYSET_ID).unwrap());
    }

    #[test]
    fn test_v2_deserialization_and_id_generation() {
        let unit: CurrencyUnit = CurrencyUnit::from_str("sat").unwrap();
        let expiry: u64 = 2059210353; // +10 years from now
        let input_fee_ppk = 100;

        let keys: Keys = serde_json::from_str(SHORT_KEYSET).unwrap();
        let id_from_str =
            Id::from_str("015ba18a8adcd02e715a58358eb618da4a4b3791151a4bee5e968bb88406ccf76a")
                .unwrap();
        let id = Id::v2_from_data(&keys, &unit, input_fee_ppk, Some(expiry));
        assert_eq!(id, id_from_str);

        let keys: Keys = serde_json::from_str(KEYSET).unwrap();
        let id_from_str =
            Id::from_str("01ab6aa4ff30390da34986d84be5274b48ad7a74265d791095bfc39f4098d9764f")
                .unwrap();
        let id = Id::v2_from_data(&keys, &unit, 0, Some(expiry));
        assert_eq!(id, id_from_str);

        let id = Id::v2_from_data(&keys, &unit, 0, None);
        let id_from_str =
            Id::from_str("012fbb01a4e200c76df911eeba3b8fe1831202914b24664f4bccbd25852a6708f8")
                .unwrap();
        assert_eq!(id, id_from_str);
    }

    // https://github.com/cashubtc/nuts/blob/cb1190af47ea42d7e28e0b3575d4e0da5bb1808d/tests/02-tests.md#version-3
    #[test]
    fn test_v3_deserialization_and_id_generation() {
        for (json, expected, unit, fee) in [
            (
                BLS_V3_KEYSET_VECTOR_1_KEYS,
                BLS_V3_KEYSET_VECTOR_1_ID,
                CurrencyUnit::Sat,
                0,
            ),
            (
                BLS_V3_KEYSET_VECTOR_2_KEYS,
                BLS_V3_KEYSET_VECTOR_2_ID,
                CurrencyUnit::Sat,
                100,
            ),
            (
                BLS_V3_KEYSET_VECTOR_3_KEYS,
                BLS_V3_KEYSET_VECTOR_3_ID,
                CurrencyUnit::Sat,
                0,
            ),
            (
                BLS_V3_KEYSET_VECTOR_4_KEYS,
                BLS_V3_KEYSET_VECTOR_4_ID,
                CurrencyUnit::Auth,
                0,
            ),
        ] {
            let keys: Keys = serde_json::from_str(json).unwrap();
            let expected = Id::from_str(expected).unwrap();
            let id = Id::v3_from_data(&keys, &unit, fee);
            assert_eq!(id, expected);
            // The final expiry is not committed, so any expiry verifies.
            for expiry in [None, Some(0), Some(2_000_000_000)] {
                super::KeySet {
                    id,
                    unit: unit.clone(),
                    active: Some(true),
                    keys: keys.clone(),
                    input_fee_ppk: fee,
                    final_expiry: expiry,
                }
                .verify_id()
                .unwrap();
            }
        }
    }

    #[test]
    fn test_keyset_unit_rules_are_version_specific() {
        for unit in [
            "",
            "usd cents",
            "usd:cent",
            "éuro",
            "usd/cent",
            "USD",
            " x ",
        ] {
            let unit = CurrencyUnit::Custom(unit.into());
            assert!(matches!(
                KeySetVersion::Version02.validate_unit(&unit),
                Err(Error::InvalidUnit { .. })
            ));
            // Legacy versions keep accepting units existing keysets may use.
            KeySetVersion::Version00.validate_unit(&unit).unwrap();
            KeySetVersion::Version01.validate_unit(&unit).unwrap();
        }
        assert!(matches!(
            KeySetVersion::Version02.validate_unit(&CurrencyUnit::custom("sat")),
            Err(Error::BuiltInUnitAlias { .. })
        ));
        for unit in [CurrencyUnit::Sat, CurrencyUnit::custom("usd-cent_2")] {
            KeySetVersion::Version02.validate_unit(&unit).unwrap();
        }
    }

    #[test]
    fn keyset_wire_unit_is_checked_before_normalization() {
        let bls_keys: serde_json::Value =
            serde_json::from_str(BLS_V3_KEYSET_VECTOR_1_KEYS).unwrap();
        let legacy_keys: serde_json::Value = serde_json::from_str(SHORT_KEYSET).unwrap();
        for raw in ["SAT", " sat ", "usd/cent", ""] {
            let mut object = serde_json::json!({
                "unit": raw,
                "id": BLS_V3_KEYSET_VECTOR_1_ID,
                "active": true,
                "keys": bls_keys
            });
            assert!(serde_json::from_value::<super::KeySetInfo>(object.clone()).is_err());
            assert!(serde_json::from_value::<super::KeySet>(object.clone()).is_err());
            #[cfg(feature = "mint")]
            {
                let private = serde_json::json!({
                    "unit": raw, "id": BLS_V3_KEYSET_VECTOR_1_ID, "keys": {}
                });
                assert!(serde_json::from_value::<super::MintKeySet>(private).is_err());
            }

            object["id"] = serde_json::json!("0000000000000000");
            object["keys"] = legacy_keys.clone();
            let info: super::KeySetInfo = serde_json::from_value(object.clone()).unwrap();
            let keyset: super::KeySet = serde_json::from_value(object).unwrap();
            assert_eq!(info.unit, raw.parse::<CurrencyUnit>().unwrap());
            assert_eq!(info.unit, keyset.unit);
        }
        let valid: super::KeySetInfo = serde_json::from_value(serde_json::json!({
            "unit": "usd-cent_2", "id": BLS_V3_KEYSET_VECTOR_1_ID, "active": true,
            "input_fee_ppk": null
        }))
        .unwrap();
        assert_eq!(valid.unit, CurrencyUnit::custom("usd-cent_2"));
        assert_eq!(valid.input_fee_ppk, 0);
    }

    #[cfg(feature = "mint")]
    #[test]
    fn mint_keyset_import_requires_keys_on_the_advertised_curve() {
        use crate::nuts::nut01::MintSecretKey;
        let legacy = MintSecretKey::generate();
        let bls = MintSecretKey::generate_bls().unwrap();
        for (id, valid, invalid) in [
            ("009a1f293253e41e", &legacy, &bls),
            (BLS_V3_KEYSET_VECTOR_1_ID, &bls, &legacy),
        ] {
            let encoded = |key: &MintSecretKey| {
                serde_json::json!({
                    "id": id, "unit": "sat",
                    "keys": { "1": { "public_key": key.public_key(), "secret_key": key } }
                })
            };
            assert!(serde_json::from_value::<super::MintKeySet>(encoded(valid)).is_ok());
            let error = serde_json::from_value::<super::MintKeySet>(encoded(invalid)).unwrap_err();
            assert!(error.to_string().contains("Public key curve"));
        }
    }

    #[test]
    fn keyset_deserialize_requires_keys_on_the_advertised_curve() {
        let legacy: Keys = serde_json::from_str(SHORT_KEYSET).unwrap();
        let bls: Keys = serde_json::from_str(BLS_V3_KEYSET_VECTOR_1_KEYS).unwrap();

        for (id, valid, invalid) in [
            ("009a1f293253e41e", &legacy, &bls),
            (BLS_V3_KEYSET_VECTOR_1_ID, &bls, &legacy),
        ] {
            let encoded = |keys: &Keys| {
                serde_json::json!({
                    "id": id,
                    "unit": "sat",
                    "keys": keys,
                })
            };
            assert!(serde_json::from_value::<super::KeySet>(encoded(valid)).is_ok());
            let error = serde_json::from_value::<super::KeySet>(encoded(invalid)).unwrap_err();
            assert!(error.to_string().contains("Public key curve"));
        }
    }

    #[cfg(feature = "mint")]
    #[test]
    fn mint_keyset_generation_validates_v3_units() {
        use bitcoin::bip32::DerivationPath;

        use crate::SECP256K1;

        let generate = |version| {
            super::MintKeySet::generate_from_seed(
                &SECP256K1,
                &[1; 32],
                &[1],
                CurrencyUnit::custom("usd/cent"),
                DerivationPath::master(),
                0,
                None,
                version,
            )
        };
        assert!(matches!(
            generate(KeySetVersion::Version02),
            Err(Error::InvalidUnit { .. })
        ));
        assert!(generate(KeySetVersion::Version01).is_ok());
    }

    #[test]
    fn test_keyset_verification_rejects_invalid_unit_and_curve() {
        let unit = CurrencyUnit::custom("usd cents");
        for version in [KeySetVersion::Version01, KeySetVersion::Version02] {
            let keys: Keys = serde_json::from_str(match version {
                KeySetVersion::Version01 => SHORT_KEYSET,
                _ => BLS_V3_KEYSET_VECTOR_1_KEYS,
            })
            .unwrap();
            let id = match version {
                KeySetVersion::Version01 => Id::v2_from_data(&keys, &unit, 0, None),
                _ => Id::v3_from_data(&keys, &unit, 0),
            };
            let keyset = super::KeySet {
                id,
                unit: unit.clone(),
                active: Some(true),
                keys,
                input_fee_ppk: 0,
                final_expiry: None,
            };
            match version {
                // Existing V2 keysets with legacy units stay verifiable.
                KeySetVersion::Version01 => keyset.verify_id().unwrap(),
                _ => assert!(matches!(keyset.verify_id(), Err(Error::InvalidUnit { .. }))),
            }
        }
        let keys: Keys = serde_json::from_str(SHORT_KEYSET).unwrap();
        let keyset = super::KeySet {
            id: Id::v3_from_data(&keys, &CurrencyUnit::Sat, 0),
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        assert!(matches!(
            keyset.verify_id(),
            Err(Error::InvalidPublicKeyVersion { .. })
        ));
    }

    #[test]
    fn test_v3_id_encodes_multibyte_amount_and_fee() {
        let keys: Keys = serde_json::from_str(BLS_V3_KEYSET_VECTOR_1_KEYS).unwrap();
        let key = keys.amount_key(crate::Amount::from(1)).unwrap();
        let keys = Keys::new([(crate::Amount::from(256), key)].into_iter().collect());
        assert_eq!(
            Id::v3_from_data(&keys, &CurrencyUnit::Sat, 256).to_string(),
            "02943fd6ddb5c3c07916b545c4bc4ceb6d3dba67b356e9fa12204581ee8c26205b",
        );
    }

    #[cfg(feature = "mint")]
    #[test]
    fn test_v3_mint_key_derivation_uses_rejection_sampled_bip32_child_bytes() {
        use bitcoin::bip32::{ChildNumber, DerivationPath, Xpriv};

        use crate::nuts::nut01::MintSecretKey;
        use crate::SECP256K1;

        let seed = [1u8; 64];
        let derivation_path = DerivationPath::from_str("m/0'/0'/0'").unwrap();
        let keyset = super::MintKeySet::generate_from_seed(
            &SECP256K1,
            &seed,
            &[1],
            CurrencyUnit::Sat,
            derivation_path.clone(),
            0,
            None,
            KeySetVersion::Version02,
        )
        .unwrap();

        let xpriv = Xpriv::new_master(bitcoin::Network::Bitcoin, &seed)
            .unwrap()
            .derive_priv(&SECP256K1, &derivation_path)
            .unwrap();

        let mut attempt = 0;
        let expected_secret_key = loop {
            let child = xpriv
                .derive_priv(
                    &SECP256K1,
                    &[
                        ChildNumber::from_hardened_idx(0).unwrap(),
                        ChildNumber::from_hardened_idx(attempt).unwrap(),
                    ],
                )
                .unwrap()
                .private_key;
            let secret_bytes = child.secret_bytes();

            if secret_bytes.iter().all(|byte| *byte == 0) {
                attempt += 1;
                continue;
            }

            match MintSecretKey::bls_from_slice(&secret_bytes) {
                Ok(secret_key) => break secret_key,
                Err(_) => attempt += 1,
            }
        };

        let key_pair = keyset.keys.get(&1.into()).unwrap();
        assert_eq!(key_pair.secret_key, expected_secret_key);
    }

    #[test]
    fn test_deserialization_keyset_info() {
        let h = r#"{"id":"009a1f293253e41e","unit":"sat","active":true}"#;

        let _keyset_response: KeySetInfo = serde_json::from_str(h).unwrap();

        let h = r#"{"id":"009a1f293253e41e","unit":"sat","active":true, "input_fee_ppk":null}"#;

        let _keyset_response: KeySetInfo = serde_json::from_str(h).unwrap();
    }

    #[test]
    fn test_deserialization_of_keyset_response() {
        let h = r#"{"keysets":[{"id":"009a1f293253e41e","unit":"sat","active":true, "input_fee_ppk": 100},{"id":"eGnEWtdJ0PIM","unit":"sat","active":true},{"id":"003dfdf4e5e35487","unit":"sat","active":true},{"id":"0066ad1a4b6fc57c","unit":"sat","active":true},{"id":"00f7ca24d44c3e5e","unit":"sat","active":true},{"id":"001fcea2931f2d85","unit":"sat","active":true},{"id":"00d095959d940edb","unit":"sat","active":true},{"id":"000d7f730d657125","unit":"sat","active":true},{"id":"0007208d861d7295","unit":"sat","active":true},{"id":"00bfdf8889b719dd","unit":"sat","active":true},{"id":"00ca9b17da045f21","unit":"sat","active":true}]}"#;

        let keyset_response: KeysetResponse = serde_json::from_str(h).unwrap();
        assert_eq!(keyset_response.keysets.len(), 10);
        assert_eq!(
            keyset_response.keysets[1].id,
            Id::from_str("003dfdf4e5e35487").unwrap()
        );
    }

    #[test]
    fn test_keyset_response_skips_invalid_cbor_entry() {
        let valid: KeySetInfo =
            serde_json::from_str(r#"{"id":"009a1f293253e41e","unit":"sat","active":true}"#)
                .unwrap();
        let positional = (
            valid.id,
            &valid.unit,
            valid.active,
            valid.input_fee_ppk,
            valid.final_expiry,
        );
        let mut cbor = Vec::new();
        ciborium::into_writer(
            &BTreeMap::from([("keysets", (u128::MAX, &valid, positional))]),
            &mut cbor,
        )
        .unwrap();

        let response: KeysetResponse = ciborium::from_reader(cbor.as_slice()).unwrap();
        assert_eq!(response.keysets, vec![valid.clone(), valid]);
    }

    #[test]
    fn test_keys_response_skips_duplicate_denominations() {
        let key = "02194603ffa36356f4a56b7df9371fc3192472351453ec7398b8da8117e7c3e104";
        let json = format!(
            r#"{{"keysets":[
                {{"id":"009a1f293253e41e","unit":"sat","keys":{{"1":"{key}","1":"{key}"}}}},
                {{"id":"003dfdf4e5e35487","unit":"sat","keys":{{"1":"{key}"}}}}
            ]}}"#
        );
        let response: KeysResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(response.keysets.len(), 1);
        assert_eq!(
            response.keysets[0].id,
            Id::from_str("003dfdf4e5e35487").unwrap()
        );
    }

    #[test]
    fn test_to_int() {
        let id = Id::from_str("009a1f293253e41e").unwrap();

        let id_int = u32::from(id);
        assert_eq!(864559728, id_int)
    }

    #[test]
    fn test_v2_to_int() {
        let id = Id::from_str("01adc013fa9d85171586660abab27579888611659d357bc86bc09cb26eee8bc035")
            .unwrap();

        let id_int = u32::from(id);
        assert_eq!(2113471806, id_int);
    }

    #[test]
    fn test_id_from_invalid_byte_length() {
        let three_bytes = [0x01, 0x02, 0x03];
        let result = Id::from_bytes(&three_bytes);
        assert!(result.is_err(), "Expected an invalid byte length error");
    }

    #[test]
    fn test_id_from_empty_bytes() {
        let result = Id::from_bytes(&[]);
        assert!(
            matches!(result, Err(Error::Length)),
            "Expected an Error::Length error but got {:?}",
            result
        );
    }

    #[test]
    fn test_keyset_bytes() {
        let id = Id::from_str("009a1f293253e41e").unwrap();

        let id_bytes = id.to_bytes();

        assert_eq!(id_bytes.len(), 8);

        let id_from_bytes = Id::from_bytes(&id_bytes).unwrap();

        assert_eq!(id_from_bytes, id);
    }

    #[test]
    fn test_keyset_version_proto_mapping() {
        assert_eq!(
            KeySetVersion::from_proto_i32(1).unwrap(),
            KeySetVersion::Version00
        );
        assert_eq!(
            KeySetVersion::from_proto_i32(2).unwrap(),
            KeySetVersion::Version01
        );
        assert!(matches!(
            KeySetVersion::from_proto_i32(0),
            Err(Error::UnknownVersion)
        ));

        assert_eq!(KeySetVersion::Version00.to_proto_i32(), 1);
        assert_eq!(KeySetVersion::Version01.to_proto_i32(), 2);
    }

    #[test]
    fn test_deserialization_keys_response() {
        let keys = r#"{"keysets":[{"id":"I2yN+iRYfkzT","unit":"sat","keys":{"1":"03ba786a2c0745f8c30e490288acd7a72dd53d65afd292ddefa326a4a3fa14c566","2":"03361cd8bd1329fea797a6add1cf1990ffcf2270ceb9fc81eeee0e8e9c1bd0cdf5","4":"036e378bcf78738ddf68859293c69778035740e41138ab183c94f8fee7572214c7","8":"03909d73beaf28edfb283dbeb8da321afd40651e8902fcf5454ecc7d69788626c0","16":"028a36f0e6638ea7466665fe174d958212723019ec08f9ce6898d897f88e68aa5d","32":"03a97a40e146adee2687ac60c2ba2586a90f970de92a9d0e6cae5a4b9965f54612","64":"03ce86f0c197aab181ddba0cfc5c5576e11dfd5164d9f3d4a3fc3ffbbf2e069664","128":"0284f2c06d938a6f78794814c687560a0aabab19fe5e6f30ede38e113b132a3cb9","256":"03b99f475b68e5b4c0ba809cdecaae64eade2d9787aa123206f91cd61f76c01459","512":"03d4db82ea19a44d35274de51f78af0a710925fe7d9e03620b84e3e9976e3ac2eb","1024":"031fbd4ba801870871d46cf62228a1b748905ebc07d3b210daf48de229e683f2dc","2048":"0276cedb9a3b160db6a158ad4e468d2437f021293204b3cd4bf6247970d8aff54b","4096":"02fc6b89b403ee9eb8a7ed457cd3973638080d6e04ca8af7307c965c166b555ea2","8192":"0320265583e916d3a305f0d2687fcf2cd4e3cd03a16ea8261fda309c3ec5721e21","16384":"036e41de58fdff3cb1d8d713f48c63bc61fa3b3e1631495a444d178363c0d2ed50","32768":"0365438f613f19696264300b069d1dad93f0c60a37536b72a8ab7c7366a5ee6c04","65536":"02408426cfb6fc86341bac79624ba8708a4376b2d92debdf4134813f866eb57a8d","131072":"031063e9f11c94dc778c473e968966eac0e70b7145213fbaff5f7a007e71c65f41","262144":"02f2a3e808f9cd168ec71b7f328258d0c1dda250659c1aced14c7f5cf05aab4328","524288":"038ac10de9f1ff9395903bb73077e94dbf91e9ef98fd77d9a2debc5f74c575bc86","1048576":"0203eaee4db749b0fc7c49870d082024b2c31d889f9bc3b32473d4f1dfa3625788","2097152":"033cdb9d36e1e82ae652b7b6a08e0204569ec7ff9ebf85d80a02786dc7fe00b04c","4194304":"02c8b73f4e3a470ae05e5f2fe39984d41e9f6ae7be9f3b09c9ac31292e403ac512","8388608":"025bbe0cfce8a1f4fbd7f3a0d4a09cb6badd73ef61829dc827aa8a98c270bc25b0","16777216":"037eec3d1651a30a90182d9287a5c51386fe35d4a96839cf7969c6e2a03db1fc21","33554432":"03280576b81a04e6abd7197f305506476f5751356b7643988495ca5c3e14e5c262","67108864":"03268bfb05be1dbb33ab6e7e00e438373ca2c9b9abc018fdb452d0e1a0935e10d3","134217728":"02573b68784ceba9617bbcc7c9487836d296aa7c628c3199173a841e7a19798020","268435456":"0234076b6e70f7fbf755d2227ecc8d8169d662518ee3a1401f729e2a12ccb2b276","536870912":"03015bd88961e2a466a2163bd4248d1d2b42c7c58a157e594785e7eb34d880efc9","1073741824":"02c9b076d08f9020ebee49ac8ba2610b404d4e553a4f800150ceb539e9421aaeee","2147483648":"034d592f4c366afddc919a509600af81b489a03caf4f7517c2b3f4f2b558f9a41a","4294967296":"037c09ecb66da082981e4cbdb1ac65c0eb631fc75d85bed13efb2c6364148879b5","8589934592":"02b4ebb0dda3b9ad83b39e2e31024b777cc0ac205a96b9a6cfab3edea2912ed1b3","17179869184":"026cc4dacdced45e63f6e4f62edbc5779ccd802e7fabb82d5123db879b636176e9","34359738368":"02b2cee01b7d8e90180254459b8f09bbea9aad34c3a2fd98c85517ecfc9805af75","68719476736":"037a0c0d564540fc574b8bfa0253cca987b75466e44b295ed59f6f8bd41aace754","137438953472":"021df6585cae9b9ca431318a713fd73dbb76b3ef5667957e8633bca8aaa7214fb6","274877906944":"02b8f53dde126f8c85fa5bb6061c0be5aca90984ce9b902966941caf963648d53a","549755813888":"029cc8af2840d59f1d8761779b2496623c82c64be8e15f9ab577c657c6dd453785","1099511627776":"03e446fdb84fad492ff3a25fc1046fb9a93a5b262ebcd0151caa442ea28959a38a","2199023255552":"02d6b25bd4ab599dd0818c55f75702fde603c93f259222001246569018842d3258","4398046511104":"03397b522bb4e156ec3952d3f048e5a986c20a00718e5e52cd5718466bf494156a","8796093022208":"02d1fb9e78262b5d7d74028073075b80bb5ab281edcfc3191061962c1346340f1e","17592186044416":"030d3f2ad7a4ca115712ff7f140434f802b19a4c9b2dd1c76f3e8e80c05c6a9310","35184372088832":"03e325b691f292e1dfb151c3fb7cad440b225795583c32e24e10635a80e4221c06","70368744177664":"03bee8f64d88de3dee21d61f89efa32933da51152ddbd67466bef815e9f93f8fd1","140737488355328":"0327244c9019a4892e1f04ba3bf95fe43b327479e2d57c25979446cc508cd379ed","281474976710656":"02fb58522cd662f2f8b042f8161caae6e45de98283f74d4e99f19b0ea85e08a56d","562949953421312":"02adde4b466a9d7e59386b6a701a39717c53f30c4810613c1b55e6b6da43b7bc9a","1125899906842624":"038eeda11f78ce05c774f30e393cda075192b890d68590813ff46362548528dca9","2251799813685248":"02ec13e0058b196db80f7079d329333b330dc30c000dbdd7397cbbc5a37a664c4f","4503599627370496":"02d2d162db63675bd04f7d56df04508840f41e2ad87312a3c93041b494efe80a73","9007199254740992":"0356969d6aef2bb40121dbd07c68b6102339f4ea8e674a9008bb69506795998f49","18014398509481984":"02f4e667567ebb9f4e6e180a4113bb071c48855f657766bb5e9c776a880335d1d6","36028797018963968":"0385b4fe35e41703d7a657d957c67bb536629de57b7e6ee6fe2130728ef0fc90b0","72057594037927936":"02b2bc1968a6fddbcc78fb9903940524824b5f5bed329c6ad48a19b56068c144fd","144115188075855872":"02e0dbb24f1d288a693e8a49bc14264d1276be16972131520cf9e055ae92fba19a","288230376151711744":"03efe75c106f931a525dc2d653ebedddc413a2c7d8cb9da410893ae7d2fa7d19cc","576460752303423488":"02c7ec2bd9508a7fc03f73c7565dc600b30fd86f3d305f8f139c45c404a52d958a","1152921504606846976":"035a6679c6b25e68ff4e29d1c7ef87f21e0a8fc574f6a08c1aa45ff352c1d59f06","2305843009213693952":"033cdc225962c052d485f7cfbf55a5b2367d200fe1fe4373a347deb4cc99e9a099","4611686018427387904":"024a4b806cf413d14b294719090a9da36ba75209c7657135ad09bc65328fba9e6f","9223372036854775808":"0377a6fe114e291a8d8e991627c38001c8305b23b9e98b1c7b1893f5cd0dda6cad"}},{"id":"00759e3f8b06b36f","unit":"sat","keys":{"1":"038a935c51c76c780ff9731cfbe9ab477f38346775809fa4c514340feabbec4b3a","2":"038288b12ebf2db3645e5d58835bd100398b6b19dfef338c698b55c05d0d41fb0a","4":"02fc8201cf4ea29abac0495d1304064f0e698762b8c0db145c1737b38a9d61c7e2","8":"02274243e03ca19f969acc7072812405b38adc672d1d753e65c63746b3f31cc6eb","16":"025f07cb2493351e7d5202f05eaf3934d5c9d17e73385e9de5bfab802f7d8caf92","32":"03afce0a897c858d7c88c1454d492eac43011e3396dda5b778ba1fcab381c748b1","64":"037b2178f42507f0c95e09d9b435a127df4b3e23ccd20af8075817d3abe90947ad","128":"02ebce8457b48407d4d248dba5a31b3eabf08a6285d09d08e40681c4adaf77bd40","256":"03c89713d27d6f8e328597b43dd87623efdcb251a484932f9e095ebfb6dbf4bdf2","512":"02df10f3ebba69916d03ab1754488770498f2e5466224d6df6d12811a13e46776c","1024":"02f5d9cba0502c21c6b39938a09dcb0390f124a2fd65e45dfeccd153cc1864273d","2048":"039de1dad91761b194e7674fb6ba212241aaf7f49dcb578a8fe093196ad1b20d1c","4096":"03cc694ba22e455f1c22b2cee4a40ecdd4f3bb4da0745411adb456158372d3efbb","8192":"029d66c24450fc315e046010df6870d61daa90c5c486c5ec4d7d3b99c5c2bce923","16384":"0387d063821010c7bd5cf79441870182f70cd432d13d3fc255e7b6ffd82c9d3c5a","32768":"021a94c6c03f7de8feb25b8a8b8d1f1c6f56af4bc533eb97c9e8b89c76b616ff11","65536":"038989c6ed91a7c577953115b465ee400a270a64e95eda8f7ee9d6bf30b8fe4908","131072":"03c3d3cd2523f004ee479a170b0ec5c74c060edb8356fc1b0a9ed8087cf6345172","262144":"02e54a7546f1a9194f30baa593a13d4e2949eb866593445d89675d7d394ef6320b","524288":"034e91037b3f1d3258d1e871dede80e98ef83e307c2e5ff589f38bd046f97546f8","1048576":"03306d42752a1adcfa394af2a690961ac9b80b1ac0f5fdc0890f66f8dc7d25ac6e","2097152":"03ec114332fe798c3e36675566c4748fda7d881000a01864ec48486512d7901e76","4194304":"02095e3e443d98ca3dfabcebc2f9154f3656b889783f7edb8290cfb01f497e63cf","8388608":"03c90f31525a4f9ab6562ec3edbf2bafc6662256ea6ce82ab19a45d2aee80b2f15","16777216":"03c0ae897a45724465c713c1379671ac5ff0a81c32e5f2dd27ea7e5530c7af484c","33554432":"034bcf793b70ba511e9c84cd07fc0c73c061e912bc02df4cac7871d048bad653b6","67108864":"021c6826c23a181d14962f43121943569a54f9d5af556eb839aee42d3f62debee6","134217728":"030e1bc651b6496922978d6cd3ed923cbf12b4332c496f841f506f5abf9d186d35","268435456":"03e3219e50cf389a75794f82ab4f880f5ffe9ca227b992c3e93cb4bb659d8e3353","536870912":"03879ad42536c410511ac6956b9da2d0da59ce7fbb6068bd9b25dd7cccddcc8096","1073741824":"03c4d3755a17904c0cfa7d7a21cc5b4e85fca8ac85369fcb12a6e2177525117dee","2147483648":"02e7a5d5cd3ea24f05f741dddad3dc8c5e24db60eb9bf9ad888b1c5dfbd792665e","4294967296":"03c783d24d8c9e51207eb3d6199bf48d6eb81a4b34103b422724be15501ff921bd","8589934592":"03200234495725455f4c4e6b6cb7b7936eb7cd1d1c9bb73d2ce032bae7d728b3ca","17179869184":"02eafa50ac67de2c206d1a67245b72ec20fac081c2a550294cc0a711246ed65a41","34359738368":"024c153c2a56de05860006aff9dc35ec9cafd7ac68708442a3a326c858b0c1a146","68719476736":"035a890c2d5c8bf259b98ac67d0d813b87778bcb0c0ea1ee9717ac804b0be3f563","137438953472":"025184ca832f08b105fdb471e2caf14025a1daa6f44ce90b4c7703878ccb6b26e8","274877906944":"039d19a41abdd49949c60672430018c63f27c5a28991f9fbb760499daccc63146c","549755813888":"03a138ac626dd3e6753459903aa128a13c052ed0058f2ead707c203bd4a7565237","1099511627776":"0298c8ef2eab728613103481167102efaf2d4b7a303cb94b9393da37a034a95c53","2199023255552":"02d88f8fc93cd2edf303fdebfecb70e59b5373cb8f746a1d075a9c86bc9382ac07","4398046511104":"02afd89ee23eee7d5fe6687fee898f64e9b01913ec71b5c596762b215e040c701f","8796093022208":"02196b461f3c804259e597c50e514920427aab4beaef0c666185fb2ff4399813db","17592186044416":"037b33746a6fd7a71d4cf17c85d13a64b98620614c0028d4995163f1b8484ee337","35184372088832":"036cce0a1878bbc63b3108c379ef4e6529fbf20ed675d80d91ca3ccc55fde4bdbd","70368744177664":"039c81dccb319ba70597cdf9db33b459164a1515c27366c8f667b01d988874e554","140737488355328":"036b2dd85a3c44c4458f0b246ce19a1524a191f1716834cfb452c6e1f946172c19","281474976710656":"022c84722c31a2b3d8cfd9b6a9e6199515fd97d6a9c390fc3d82f123bfc501ad04","562949953421312":"0355e2be85ee599b8fa7e6e68a9954573d032e89aa9e65c2e1231991664c200bf3","1125899906842624":"024b10818cd27f3eec6c9daf82b9dfa53928ab0711b711070bd39892ac10dee765","2251799813685248":"02a6d726432bb18c3145eba4fc0b587bf64f3be8617c0070dda33944474b3f8740","4503599627370496":"0248304be3cbaf31ec320bc636bb936c5984caf773df950fc44c6237ec09c557a1","9007199254740992":"03a3c0e9da7ece7d7b132c53662c0389bd87db801dff5ac9edd9f46699cb1dc065","18014398509481984":"03b6c4c874e2392072e17fbfd181afbd40d6766a8ca4cf932264ba98d98de1328c","36028797018963968":"0370dca4416ec6e30ff02f8e9db7804348b42e3f5c22099dfc896fa1b2ccbe7a69","72057594037927936":"0226250140aedb79de91cb4cc7350884bde229063f34ee0849081bb391a37c273e","144115188075855872":"02baef3a94d241aee9d6057c7a7ee7424f8a0bcb910daf6c49ddcabf70ffbc77d8","288230376151711744":"030f95a12369f1867ce0dbf2a6322c27d70c61b743064d76cfc81dd43f1a052ae6","576460752303423488":"021bc89118ab6eb1fbebe0fa6cc76da8236a7991163475a73a22d8efd016a45800","1152921504606846976":"03b0c1e658d7ca12830a0b590ea5a4d6db51084ae80b6d8abf27ad2d762209acd1","2305843009213693952":"0266926ce658a0bdae934071f22e09dbb6ecaff2a4dc4b1f8e23626570d993b48e","4611686018427387904":"03ac17f10f9bb745ebd8ee9cdca1b6981f5a356147d431196c21c6d4869402bde0","9223372036854775808":"037ab5b88c8ce34c4a3970be5c6f75b8a7a5493a12ef56a1c9ba9ff5f90de46fcc"}},{"id":"000f01df73ea149a","unit":"sat","keys":{"1":"03ba786a2c0745f8c30e490288acd7a72dd53d65afd292ddefa326a4a3fa14c566","2":"03361cd8bd1329fea797a6add1cf1990ffcf2270ceb9fc81eeee0e8e9c1bd0cdf5","4":"036e378bcf78738ddf68859293c69778035740e41138ab183c94f8fee7572214c7","8":"03909d73beaf28edfb283dbeb8da321afd40651e8902fcf5454ecc7d69788626c0","16":"028a36f0e6638ea7466665fe174d958212723019ec08f9ce6898d897f88e68aa5d","32":"03a97a40e146adee2687ac60c2ba2586a90f970de92a9d0e6cae5a4b9965f54612","64":"03ce86f0c197aab181ddba0cfc5c5576e11dfd5164d9f3d4a3fc3ffbbf2e069664","128":"0284f2c06d938a6f78794814c687560a0aabab19fe5e6f30ede38e113b132a3cb9","256":"03b99f475b68e5b4c0ba809cdecaae64eade2d9787aa123206f91cd61f76c01459","512":"03d4db82ea19a44d35274de51f78af0a710925fe7d9e03620b84e3e9976e3ac2eb","1024":"031fbd4ba801870871d46cf62228a1b748905ebc07d3b210daf48de229e683f2dc","2048":"0276cedb9a3b160db6a158ad4e468d2437f021293204b3cd4bf6247970d8aff54b","4096":"02fc6b89b403ee9eb8a7ed457cd3973638080d6e04ca8af7307c965c166b555ea2","8192":"0320265583e916d3a305f0d2687fcf2cd4e3cd03a16ea8261fda309c3ec5721e21","16384":"036e41de58fdff3cb1d8d713f48c63bc61fa3b3e1631495a444d178363c0d2ed50","32768":"0365438f613f19696264300b069d1dad93f0c60a37536b72a8ab7c7366a5ee6c04","65536":"02408426cfb6fc86341bac79624ba8708a4376b2d92debdf4134813f866eb57a8d","131072":"031063e9f11c94dc778c473e968966eac0e70b7145213fbaff5f7a007e71c65f41","262144":"02f2a3e808f9cd168ec71b7f328258d0c1dda250659c1aced14c7f5cf05aab4328","524288":"038ac10de9f1ff9395903bb73077e94dbf91e9ef98fd77d9a2debc5f74c575bc86","1048576":"0203eaee4db749b0fc7c49870d082024b2c31d889f9bc3b32473d4f1dfa3625788","2097152":"033cdb9d36e1e82ae652b7b6a08e0204569ec7ff9ebf85d80a02786dc7fe00b04c","4194304":"02c8b73f4e3a470ae05e5f2fe39984d41e9f6ae7be9f3b09c9ac31292e403ac512","8388608":"025bbe0cfce8a1f4fbd7f3a0d4a09cb6badd73ef61829dc827aa8a98c270bc25b0","16777216":"037eec3d1651a30a90182d9287a5c51386fe35d4a96839cf7969c6e2a03db1fc21","33554432":"03280576b81a04e6abd7197f305506476f5751356b7643988495ca5c3e14e5c262","67108864":"03268bfb05be1dbb33ab6e7e00e438373ca2c9b9abc018fdb452d0e1a0935e10d3","134217728":"02573b68784ceba9617bbcc7c9487836d296aa7c628c3199173a841e7a19798020","268435456":"0234076b6e70f7fbf755d2227ecc8d8169d662518ee3a1401f729e2a12ccb2b276","536870912":"03015bd88961e2a466a2163bd4248d1d2b42c7c58a157e594785e7eb34d880efc9","1073741824":"02c9b076d08f9020ebee49ac8ba2610b404d4e553a4f800150ceb539e9421aaeee","2147483648":"034d592f4c366afddc919a509600af81b489a03caf4f7517c2b3f4f2b558f9a41a","4294967296":"037c09ecb66da082981e4cbdb1ac65c0eb631fc75d85bed13efb2c6364148879b5","8589934592":"02b4ebb0dda3b9ad83b39e2e31024b777cc0ac205a96b9a6cfab3edea2912ed1b3","17179869184":"026cc4dacdced45e63f6e4f62edbc5779ccd802e7fabb82d5123db879b636176e9","34359738368":"02b2cee01b7d8e90180254459b8f09bbea9aad34c3a2fd98c85517ecfc9805af75","68719476736":"037a0c0d564540fc574b8bfa0253cca987b75466e44b295ed59f6f8bd41aace754","137438953472":"021df6585cae9b9ca431318a713fd73dbb76b3ef5667957e8633bca8aaa7214fb6","274877906944":"02b8f53dde126f8c85fa5bb6061c0be5aca90984ce9b902966941caf963648d53a","549755813888":"029cc8af2840d59f1d8761779b2496623c82c64be8e15f9ab577c657c6dd453785","1099511627776":"03e446fdb84fad492ff3a25fc1046fb9a93a5b262ebcd0151caa442ea28959a38a","2199023255552":"02d6b25bd4ab599dd0818c55f75702fde603c93f259222001246569018842d3258","4398046511104":"03397b522bb4e156ec3952d3f048e5a986c20a00718e5e52cd5718466bf494156a","8796093022208":"02d1fb9e78262b5d7d74028073075b80bb5ab281edcfc3191061962c1346340f1e","17592186044416":"030d3f2ad7a4ca115712ff7f140434f802b19a4c9b2dd1c76f3e8e80c05c6a9310","35184372088832":"03e325b691f292e1dfb151c3fb7cad440b225795583c32e24e10635a80e4221c06","70368744177664":"03bee8f64d88de3dee21d61f89efa32933da51152ddbd67466bef815e9f93f8fd1","140737488355328":"0327244c9019a4892e1f04ba3bf95fe43b327479e2d57c25979446cc508cd379ed","281474976710656":"02fb58522cd662f2f8b042f8161caae6e45de98283f74d4e99f19b0ea85e08a56d","562949953421312":"02adde4b466a9d7e59386b6a701a39717c53f30c4810613c1b55e6b6da43b7bc9a","1125899906842624":"038eeda11f78ce05c774f30e393cda075192b890d68590813ff46362548528dca9","2251799813685248":"02ec13e0058b196db80f7079d329333b330dc30c000dbdd7397cbbc5a37a664c4f","4503599627370496":"02d2d162db63675bd04f7d56df04508840f41e2ad87312a3c93041b494efe80a73","9007199254740992":"0356969d6aef2bb40121dbd07c68b6102339f4ea8e674a9008bb69506795998f49","18014398509481984":"02f4e667567ebb9f4e6e180a4113bb071c48855f657766bb5e9c776a880335d1d6","36028797018963968":"0385b4fe35e41703d7a657d957c67bb536629de57b7e6ee6fe2130728ef0fc90b0","72057594037927936":"02b2bc1968a6fddbcc78fb9903940524824b5f5bed329c6ad48a19b56068c144fd","144115188075855872":"02e0dbb24f1d288a693e8a49bc14264d1276be16972131520cf9e055ae92fba19a","288230376151711744":"03efe75c106f931a525dc2d653ebedddc413a2c7d8cb9da410893ae7d2fa7d19cc","576460752303423488":"02c7ec2bd9508a7fc03f73c7565dc600b30fd86f3d305f8f139c45c404a52d958a","1152921504606846976":"035a6679c6b25e68ff4e29d1c7ef87f21e0a8fc574f6a08c1aa45ff352c1d59f06","2305843009213693952":"033cdc225962c052d485f7cfbf55a5b2367d200fe1fe4373a347deb4cc99e9a099","4611686018427387904":"024a4b806cf413d14b294719090a9da36ba75209c7657135ad09bc65328fba9e6f","9223372036854775808":"0377a6fe114e291a8d8e991627c38001c8305b23b9e98b1c7b1893f5cd0dda6cad"}},{"id":"yjzQhxghPdrr","unit":"sat","keys":{"1":"038a935c51c76c780ff9731cfbe9ab477f38346775809fa4c514340feabbec4b3a","2":"038288b12ebf2db3645e5d58835bd100398b6b19dfef338c698b55c05d0d41fb0a","4":"02fc8201cf4ea29abac0495d1304064f0e698762b8c0db145c1737b38a9d61c7e2","8":"02274243e03ca19f969acc7072812405b38adc672d1d753e65c63746b3f31cc6eb","16":"025f07cb2493351e7d5202f05eaf3934d5c9d17e73385e9de5bfab802f7d8caf92","32":"03afce0a897c858d7c88c1454d492eac43011e3396dda5b778ba1fcab381c748b1","64":"037b2178f42507f0c95e09d9b435a127df4b3e23ccd20af8075817d3abe90947ad","128":"02ebce8457b48407d4d248dba5a31b3eabf08a6285d09d08e40681c4adaf77bd40","256":"03c89713d27d6f8e328597b43dd87623efdcb251a484932f9e095ebfb6dbf4bdf2","512":"02df10f3ebba69916d03ab1754488770498f2e5466224d6df6d12811a13e46776c","1024":"02f5d9cba0502c21c6b39938a09dcb0390f124a2fd65e45dfeccd153cc1864273d","2048":"039de1dad91761b194e7674fb6ba212241aaf7f49dcb578a8fe093196ad1b20d1c","4096":"03cc694ba22e455f1c22b2cee4a40ecdd4f3bb4da0745411adb456158372d3efbb","8192":"029d66c24450fc315e046010df6870d61daa90c5c486c5ec4d7d3b99c5c2bce923","16384":"0387d063821010c7bd5cf79441870182f70cd432d13d3fc255e7b6ffd82c9d3c5a","32768":"021a94c6c03f7de8feb25b8a8b8d1f1c6f56af4bc533eb97c9e8b89c76b616ff11","65536":"038989c6ed91a7c577953115b465ee400a270a64e95eda8f7ee9d6bf30b8fe4908","131072":"03c3d3cd2523f004ee479a170b0ec5c74c060edb8356fc1b0a9ed8087cf6345172","262144":"02e54a7546f1a9194f30baa593a13d4e2949eb866593445d89675d7d394ef6320b","524288":"034e91037b3f1d3258d1e871dede80e98ef83e307c2e5ff589f38bd046f97546f8","1048576":"03306d42752a1adcfa394af2a690961ac9b80b1ac0f5fdc0890f66f8dc7d25ac6e","2097152":"03ec114332fe798c3e36675566c4748fda7d881000a01864ec48486512d7901e76","4194304":"02095e3e443d98ca3dfabcebc2f9154f3656b889783f7edb8290cfb01f497e63cf","8388608":"03c90f31525a4f9ab6562ec3edbf2bafc6662256ea6ce82ab19a45d2aee80b2f15","16777216":"03c0ae897a45724465c713c1379671ac5ff0a81c32e5f2dd27ea7e5530c7af484c","33554432":"034bcf793b70ba511e9c84cd07fc0c73c061e912bc02df4cac7871d048bad653b6","67108864":"021c6826c23a181d14962f43121943569a54f9d5af556eb839aee42d3f62debee6","134217728":"030e1bc651b6496922978d6cd3ed923cbf12b4332c496f841f506f5abf9d186d35","268435456":"03e3219e50cf389a75794f82ab4f880f5ffe9ca227b992c3e93cb4bb659d8e3353","536870912":"03879ad42536c410511ac6956b9da2d0da59ce7fbb6068bd9b25dd7cccddcc8096","1073741824":"03c4d3755a17904c0cfa7d7a21cc5b4e85fca8ac85369fcb12a6e2177525117dee","2147483648":"02e7a5d5cd3ea24f05f741dddad3dc8c5e24db60eb9bf9ad888b1c5dfbd792665e","4294967296":"03c783d24d8c9e51207eb3d6199bf48d6eb81a4b34103b422724be15501ff921bd","8589934592":"03200234495725455f4c4e6b6cb7b7936eb7cd1d1c9bb73d2ce032bae7d728b3ca","17179869184":"02eafa50ac67de2c206d1a67245b72ec20fac081c2a550294cc0a711246ed65a41","34359738368":"024c153c2a56de05860006aff9dc35ec9cafd7ac68708442a3a326c858b0c1a146","68719476736":"035a890c2d5c8bf259b98ac67d0d813b87778bcb0c0ea1ee9717ac804b0be3f563","137438953472":"025184ca832f08b105fdb471e2caf14025a1daa6f44ce90b4c7703878ccb6b26e8","274877906944":"039d19a41abdd49949c60672430018c63f27c5a28991f9fbb760499daccc63146c","549755813888":"03a138ac626dd3e6753459903aa128a13c052ed0058f2ead707c203bd4a7565237","1099511627776":"0298c8ef2eab728613103481167102efaf2d4b7a303cb94b9393da37a034a95c53","2199023255552":"02d88f8fc93cd2edf303fdebfecb70e59b5373cb8f746a1d075a9c86bc9382ac07","4398046511104":"02afd89ee23eee7d5fe6687fee898f64e9b01913ec71b5c596762b215e040c701f","8796093022208":"02196b461f3c804259e597c50e514920427aab4beaef0c666185fb2ff4399813db","17592186044416":"037b33746a6fd7a71d4cf17c85d13a64b98620614c0028d4995163f1b8484ee337","35184372088832":"036cce0a1878bbc63b3108c379ef4e6529fbf20ed675d80d91ca3ccc55fde4bdbd","70368744177664":"039c81dccb319ba70597cdf9db33b459164a1515c27366c8f667b01d988874e554","140737488355328":"036b2dd85a3c44c4458f0b246ce19a1524a191f1716834cfb452c6e1f946172c19","281474976710656":"022c84722c31a2b3d8cfd9b6a9e6199515fd97d6a9c390fc3d82f123bfc501ad04","562949953421312":"0355e2be85ee599b8fa7e6e68a9954573d032e89aa9e65c2e1231991664c200bf3","1125899906842624":"024b10818cd27f3eec6c9daf82b9dfa53928ab0711b711070bd39892ac10dee765","2251799813685248":"02a6d726432bb18c3145eba4fc0b587bf64f3be8617c0070dda33944474b3f8740","4503599627370496":"0248304be3cbaf31ec320bc636bb936c5984caf773df950fc44c6237ec09c557a1","9007199254740992":"03a3c0e9da7ece7d7b132c53662c0389bd87db801dff5ac9edd9f46699cb1dc065","18014398509481984":"03b6c4c874e2392072e17fbfd181afbd40d6766a8ca4cf932264ba98d98de1328c","36028797018963968":"0370dca4416ec6e30ff02f8e9db7804348b42e3f5c22099dfc896fa1b2ccbe7a69","72057594037927936":"0226250140aedb79de91cb4cc7350884bde229063f34ee0849081bb391a37c273e","144115188075855872":"02baef3a94d241aee9d6057c7a7ee7424f8a0bcb910daf6c49ddcabf70ffbc77d8","288230376151711744":"030f95a12369f1867ce0dbf2a6322c27d70c61b743064d76cfc81dd43f1a052ae6","576460752303423488":"021bc89118ab6eb1fbebe0fa6cc76da8236a7991163475a73a22d8efd016a45800","1152921504606846976":"03b0c1e658d7ca12830a0b590ea5a4d6db51084ae80b6d8abf27ad2d762209acd1","2305843009213693952":"0266926ce658a0bdae934071f22e09dbb6ecaff2a4dc4b1f8e23626570d993b48e","4611686018427387904":"03ac17f10f9bb745ebd8ee9cdca1b6981f5a356147d431196c21c6d4869402bde0","9223372036854775808":"037ab5b88c8ce34c4a3970be5c6f75b8a7a5493a12ef56a1c9ba9ff5f90de46fcc"}}]}"#;

        let keys_response: KeysResponse = serde_json::from_str(keys).unwrap();

        assert_eq!(keys_response.keysets.len(), 2);
    }

    fn generate_random_id(version: KeySetVersion) -> Id {
        match version {
            KeySetVersion::Version00 => {
                let mut rand_bytes = vec![0u8; 8];
                rand::thread_rng().fill_bytes(&mut rand_bytes[1..]);
                Id::from_bytes(&rand_bytes).unwrap_or_else(|e| {
                    panic!("Failed to create Id from {}: {e}", hex::encode(rand_bytes))
                })
            }
            KeySetVersion::Version01 | KeySetVersion::Version02 | KeySetVersion::Version03 => {
                let mut rand_bytes = vec![version.to_byte(); 33];
                rand::thread_rng().fill_bytes(&mut rand_bytes[1..]);
                Id::from_bytes(&rand_bytes).unwrap_or_else(|e| {
                    panic!("Failed to create Id from {}: {e}", hex::encode(rand_bytes))
                })
            }
        }
    }

    #[test]
    fn test_id_serialization() {
        let id = generate_random_id(KeySetVersion::Version00);
        let id_str = id.to_string();

        assert!(id_str.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(16, id_str.len());
        assert_eq!(id_str.to_lowercase(), id_str);
    }

    #[test]
    fn test_id_v2_serialization() {
        let id = generate_random_id(KeySetVersion::Version01);
        let id_str = id.to_string();

        assert!(id_str.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(66, id_str.len());
        assert_eq!(id_str.to_lowercase(), id_str);
    }

    #[test]
    fn test_id_deserialization() {
        let id_from_short_str = Id::from_str("00123");
        assert!(matches!(id_from_short_str, Err(Error::Length)));

        let id_from_non_hex_str = Id::from_str(&SHORT_KEYSET_ID.replace('a', "x"));
        assert!(matches!(id_from_non_hex_str, Err(Error::HexError(_))));

        let id_invalid_version = Id::from_str(&SHORT_KEYSET_ID.replace("00", "99"));
        assert!(matches!(id_invalid_version, Err(Error::UnknownVersion)));

        let id_from_uppercase = Id::from_str(&SHORT_KEYSET_ID.to_uppercase());
        assert!(id_from_uppercase.is_ok());

        // NUT-02: a v3 keyset has version byte 02 exactly; later bytes are
        // not v3 and MUST NOT be used.
        let v3 = "022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701";
        assert_eq!(
            Id::from_str(v3).unwrap().get_version(),
            KeySetVersion::Version02
        );
        assert_eq!(
            Id::from_str(&format!("03{}", &v3[2..])).is_ok(),
            cfg!(feature = "nut501")
        );
        for version in ["04", "ff"] {
            let id = format!("{version}{}", &v3[2..]);
            assert!(matches!(Id::from_str(&id), Err(Error::UnknownVersion)));
            assert!(matches!(
                ShortKeysetId::from_str(&id[..16]),
                Err(Error::UnknownVersion)
            ));
        }
    }

    #[test]
    fn test_short_keyset_id_from_id() {
        let idv1 = Id::from_str("009a1f293253e41e").unwrap();
        let idv2 =
            Id::from_str("01adc013fa9d85171586660abab27579888611659d357bc86bc09cb26eee8bc035")
                .unwrap();

        let short_id_1: ShortKeysetId = idv1.into();
        let short_id_2: ShortKeysetId = idv2.into();

        assert!(short_id_1.to_string() == "009a1f293253e41e");
        assert!(short_id_2.to_string() == "01adc013fa9d8517");
    }

    #[test]
    fn test_id_with_non_ascii_chars() {
        // Test that non-ASCII characters in ID strings don't cause panics
        // but instead return proper errors. This was found by fuzzing.
        // The character 'ǝ' is a 2-byte UTF-8 sequence that could cause
        // panics when slicing by byte index.
        let id_with_non_ascii = Id::from_str("0ǝfa73302d12ff{");
        assert!(matches!(id_with_non_ascii, Err(Error::HexError(_))));

        // Also test ShortKeysetId
        let short_id_with_non_ascii = ShortKeysetId::from_str("0ǝfa73302d12ff");
        assert!(matches!(short_id_with_non_ascii, Err(Error::HexError(_))));
    }

    #[test]
    fn test_v2_from_data_expiry_zero_is_same_as_none() {
        let unit: CurrencyUnit = CurrencyUnit::from_str("sat").unwrap();
        let keys: Keys = serde_json::from_str(SHORT_KEYSET).unwrap();

        let id_with_none = Id::v2_from_data(&keys, &unit, 0, None);
        let id_with_zero = Id::v2_from_data(&keys, &unit, 0, Some(0));
        assert_eq!(
            id_with_none, id_with_zero,
            "expiry=Some(0) should be treated the same as expiry=None"
        );
    }

    #[test]
    fn test_v2_from_data_input_fee_zero_is_same_as_no_fee_component() {
        let unit: CurrencyUnit = CurrencyUnit::from_str("sat").unwrap();
        let keys: Keys = serde_json::from_str(SHORT_KEYSET).unwrap();

        let id_without_fee = Id::v2_from_data(&keys, &unit, 0, Some(2059210353));
        let id_with_same_inputs = Id::v2_from_data(&keys, &unit, 0, Some(2059210353));

        assert_eq!(id_without_fee, id_with_same_inputs);
    }

    #[test]
    fn test_short_keyset_resolution_requires_a_unique_full_id() {
        for version in [1, 2] {
            let mut bytes = [0x11; 33];
            bytes[0] = version;
            let first = Id::from_bytes(&bytes).unwrap();
            bytes[32] = 0x22;
            let second = Id::from_bytes(&bytes).unwrap();
            let keyset = |id| KeySetInfo {
                hybrid: None,
                id,
                unit: CurrencyUnit::Sat,
                active: true,
                input_fee_ppk: 0,
                final_expiry: None,
            };
            let short = ShortKeysetId::from(first);
            for ids in [[first, second], [second, first]] {
                let keysets = ids.map(keyset);
                assert!(matches!(
                    Id::from_short_keyset_id(&short, &keysets),
                    Err(Error::AmbiguousShortKeysetId),
                ));
                let full = ShortKeysetId::from_bytes(&first.to_bytes()).unwrap();
                assert_eq!(Id::from_short_keyset_id(&full, &keysets).unwrap(), first);
            }
            // Repeated metadata for one full ID does not create ambiguity.
            assert_eq!(
                Id::from_short_keyset_id(&short, &[keyset(first), keyset(first)],).unwrap(),
                first
            );
        }
    }

    #[test]
    fn test_from_short_keyset_id_prefix_too_short() {
        let v1_info = KeySetInfo {
            hybrid: None,
            id: Id::from_str("00009a1f293253e4").unwrap(),
            unit: CurrencyUnit::Sat,
            active: true,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        let keysets = vec![v1_info];

        let short_id = ShortKeysetId::from_bytes(&[0x00, 0x01, 0x02, 0x03]).unwrap();
        let res = Id::from_short_keyset_id(&short_id, &keysets);
        assert!(
            matches!(res, Err(Error::MalformedShortKeysetId)),
            "Expected MalformedShortKeysetId for prefix < 7 bytes, got {:?}",
            res
        );
    }

    #[test]
    fn test_from_short_keyset_id_prefix_too_long() {
        let v2_id =
            Id::from_str("01adc013fa9d85171586660abab27579888611659d357bc86bc09cb26eee8bc035")
                .unwrap();
        let v2_info = KeySetInfo {
            hybrid: None,
            id: v2_id,
            unit: CurrencyUnit::Sat,
            active: true,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        let keysets = vec![v2_info];

        let mut bytes = vec![0x01u8];
        bytes.extend_from_slice(&[0xAA; 33]);
        let short_id = ShortKeysetId::from_bytes(&bytes).unwrap();
        let res = Id::from_short_keyset_id(&short_id, &keysets);
        assert!(
            matches!(res, Err(Error::MalformedShortKeysetId)),
            "Expected MalformedShortKeysetId for prefix > 32 bytes, got {:?}",
            res
        );
    }

    #[test]
    fn test_from_short_keyset_id_panic_regression() {
        // v1 id - 7 bytes + 1 byte version prefix = 16 hex chars
        let v1_id = Id::from_str("00009a1f293253e4").unwrap();
        let v1_info = KeySetInfo {
            hybrid: None,
            id: v1_id,
            unit: CurrencyUnit::Sat,
            active: true,
            input_fee_ppk: 0,
            final_expiry: None,
        };

        // v2 id - 32 bytes
        let v2_id =
            Id::from_str("01adc013fa9d85171586660abab27579888611659d357bc86bc09cb26eee8bc035")
                .unwrap();
        let v2_info = KeySetInfo {
            hybrid: None,
            id: v2_id,
            unit: CurrencyUnit::Sat,
            active: true,
            input_fee_ppk: 0,
            final_expiry: None,
        };

        let keysets = vec![v1_info, v2_info];

        // This is a v2 short id with 8 bytes prefix
        // Before the fix, this would panic when checking against v1_info
        let short_id = ShortKeysetId::from_str("01000000003b00000e").unwrap();

        let res = Id::from_short_keyset_id(&short_id, &keysets);
        assert!(res.is_err());
    }

    #[test]
    fn test_from_short_keyset_id_accepts_boundary_prefix_lengths() {
        let v1_id = Id::from_str("00009a1f293253e4").unwrap();
        let v2_id =
            Id::from_str("01adc013fa9d85171586660abab27579888611659d357bc86bc09cb26eee8bc035")
                .unwrap();

        let keysets = vec![
            KeySetInfo {
                hybrid: None,
                id: v1_id,
                unit: CurrencyUnit::Sat,
                active: true,
                input_fee_ppk: 0,
                final_expiry: None,
            },
            KeySetInfo {
                hybrid: None,
                id: v2_id,
                unit: CurrencyUnit::Sat,
                active: true,
                input_fee_ppk: 0,
                final_expiry: None,
            },
        ];

        let short_v1 = ShortKeysetId::from_bytes(&v1_id.to_bytes()).unwrap();
        let short_v2 = ShortKeysetId::from(v2_id);

        assert_eq!(
            Id::from_short_keyset_id(&short_v1, &keysets).unwrap(),
            v1_id
        );
        assert_eq!(
            Id::from_short_keyset_id(&short_v2, &keysets).unwrap(),
            v2_id
        );
    }

    #[test]
    fn test_from_short_keyset_id_returns_unknown_when_v2_prefix_does_not_match() {
        let v2_id =
            Id::from_str("01adc013fa9d85171586660abab27579888611659d357bc86bc09cb26eee8bc035")
                .unwrap();
        let keysets = vec![KeySetInfo {
            hybrid: None,
            id: v2_id,
            unit: CurrencyUnit::Sat,
            active: true,
            input_fee_ppk: 0,
            final_expiry: None,
        }];

        let short_id = ShortKeysetId::from_str("01ffffffffffffff").unwrap();
        let res = Id::from_short_keyset_id(&short_id, &keysets);

        assert!(matches!(res, Err(Error::UnknownShortKeysetId)));
    }

    #[test]
    fn test_from_short_keyset_id_accepts_exact_32_byte_v2_prefix() {
        // Boundary test: a short id whose prefix is exactly 32 bytes (BYTELEN_V2)
        // must be accepted and match the full v2 id (which is itself 32 bytes).
        let v2_id =
            Id::from_str("01adc013fa9d85171586660abab27579888611659d357bc86bc09cb26eee8bc035")
                .unwrap();
        let keysets = vec![KeySetInfo {
            hybrid: None,
            id: v2_id,
            unit: CurrencyUnit::Sat,
            active: true,
            input_fee_ppk: 0,
            final_expiry: None,
        }];

        // Build a ShortKeysetId whose prefix equals the full 32-byte id.
        // The byte representation is: [version_byte, 32-byte id...], total 33 bytes.
        let short_id = ShortKeysetId::from_bytes(&v2_id.to_bytes()).unwrap();
        assert_eq!(short_id.prefix.len(), 32);

        let res = Id::from_short_keyset_id(&short_id, &keysets).unwrap();
        assert_eq!(res, v2_id);
    }

    #[test]
    fn test_id_debug_format_equals_display() {
        // Ensure Debug impl is not a no-op. Mutants that replace the body with
        // Ok(Default::default()) would produce an empty string.
        let id_v1 = Id::from_str(SHORT_KEYSET_ID).unwrap();
        assert_eq!(format!("{:?}", id_v1), id_v1.to_string());
        assert!(!format!("{:?}", id_v1).is_empty());

        let id_v2 =
            Id::from_str("01adc013fa9d85171586660abab27579888611659d357bc86bc09cb26eee8bc035")
                .unwrap();
        assert_eq!(format!("{:?}", id_v2), id_v2.to_string());
        assert!(!format!("{:?}", id_v2).is_empty());
    }

    #[test]
    fn test_short_keyset_id_debug_format_equals_display() {
        // Mutants replacing the body with Ok(Default::default()) would produce "".
        let short_v1 = ShortKeysetId::from_str(SHORT_KEYSET_ID).unwrap();
        assert_eq!(format!("{:?}", short_v1), short_v1.to_string());
        assert!(!format!("{:?}", short_v1).is_empty());

        let v2_id =
            Id::from_str("01adc013fa9d85171586660abab27579888611659d357bc86bc09cb26eee8bc035")
                .unwrap();
        let short_v2: ShortKeysetId = v2_id.into();
        assert_eq!(format!("{:?}", short_v2), short_v2.to_string());
        assert!(!format!("{:?}", short_v2).is_empty());
    }

    #[test]
    fn test_keyset_verify_id_valid_returns_ok() {
        use super::KeySet;

        // v1 keyset
        let keys: Keys = serde_json::from_str(SHORT_KEYSET).unwrap();
        let id = Id::v1_from_keys(&keys);
        let keyset = KeySet {
            id,
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys: keys.clone(),
            input_fee_ppk: 0,
            final_expiry: None,
        };
        assert!(keyset.verify_id().is_ok(), "valid v1 keyset should verify");

        // v2 keyset
        let unit = CurrencyUnit::Sat;
        let input_fee_ppk = 100u64;
        let expiry = Some(2059210353u64);
        let id_v2 = Id::v2_from_data(&keys, &unit, input_fee_ppk, expiry);
        let keyset_v2 = KeySet {
            id: id_v2,
            unit,
            active: Some(true),
            keys,
            input_fee_ppk,
            final_expiry: expiry,
        };
        assert!(
            keyset_v2.verify_id().is_ok(),
            "valid v2 keyset should verify"
        );
    }

    #[test]
    fn test_keyset_verify_id_rejects_legacy_zero_expiry() {
        use super::KeySet;

        let keys: Keys = serde_json::from_str(SHORT_KEYSET).expect("public keys");
        let canonical = Id::v2_from_data(&keys, &CurrencyUnit::Sat, 100, None);
        let legacy = Id::v2_from_data_inner(&keys, &CurrencyUnit::Sat, 100, Some(0), true);
        assert_ne!(canonical, legacy);
        assert_eq!(
            canonical,
            Id::v2_from_data(&keys, &CurrencyUnit::Sat, 100, Some(0))
        );
        let mut keyset = KeySet {
            id: legacy,
            unit: CurrencyUnit::Sat,
            active: Some(false),
            keys,
            input_fee_ppk: 100,
            final_expiry: None,
        };
        for expiry in [None, Some(0)] {
            keyset.final_expiry = expiry;
            assert!(matches!(keyset.verify_id(), Err(Error::IncorrectKeysetId)));
            keyset.id = canonical;
            keyset.verify_id().expect("canonical ID verifies");
            keyset.id = legacy;
        }
    }

    #[cfg(feature = "mint")]
    #[test]
    fn test_historical_migration_verifies_legacy_zero_expiry() {
        use super::KeySet;

        let keys: Keys = serde_json::from_str(SHORT_KEYSET).expect("public keys");
        let unit = CurrencyUnit::Sat;
        let canonical = Id::v2_from_data(&keys, &unit, 100, None);
        let legacy = Id::v2_from_data_inner(&keys, &unit, 100, Some(0), true);
        assert_eq!(canonical, Id::v2_from_data(&keys, &unit, 100, Some(0)));
        assert_ne!(canonical, legacy);
        let mut keyset = KeySet {
            id: legacy,
            unit,
            active: Some(false),
            keys,
            input_fee_ppk: 100,
            final_expiry: None,
        };
        for expiry in [None, Some(0)] {
            keyset.final_expiry = expiry;
            keyset
                .verify_id_for_legacy_nutshell_migration()
                .expect("legacy zero-expiry ID verifies");
            keyset.id = canonical;
            keyset
                .verify_id_for_legacy_nutshell_migration()
                .expect("canonical ID still verifies");
            keyset.id = legacy;
        }
        for invalid in [
            KeySet {
                final_expiry: Some(1),
                ..keyset.clone()
            },
            KeySet {
                input_fee_ppk: 101,
                ..keyset.clone()
            },
            KeySet {
                unit: CurrencyUnit::Msat,
                ..keyset.clone()
            },
            KeySet {
                keys: serde_json::from_str(KEYSET).expect("different public keys"),
                ..keyset
            },
        ] {
            assert!(matches!(
                invalid.verify_id_for_legacy_nutshell_migration(),
                Err(Error::IncorrectKeysetId)
            ));
        }
    }

    #[test]
    fn test_keyset_verify_id_mismatch_returns_error() {
        use super::KeySet;

        // Use SHORT_KEYSET's keys but mislabel it with KEYSET_ID (from a different keyset).
        let keys: Keys = serde_json::from_str(SHORT_KEYSET).unwrap();
        let wrong_id = Id::from_str(KEYSET_ID).unwrap();

        let keyset = KeySet {
            id: wrong_id,
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys,
            input_fee_ppk: 0,
            final_expiry: None,
        };

        let res = keyset.verify_id();
        assert!(
            matches!(res, Err(Error::IncorrectKeysetId)),
            "expected IncorrectKeysetId, got {:?}",
            res
        );
    }

    fn keyset_info_with_expiry(final_expiry: Option<u64>) -> KeySetInfo {
        KeySetInfo {
            id: Id::from_str("009a1f293253e41e").unwrap(),
            unit: CurrencyUnit::Sat,
            active: true,
            input_fee_ppk: 0,
            final_expiry,
            hybrid: None,
        }
    }

    #[test]
    fn expiry_boundary_is_strict() {
        let now = 1_900_000_000;
        assert!(!expiry_has_passed(Some(now + 1), now));
        assert!(!expiry_has_passed(Some(now), now));
        assert!(expiry_has_passed(Some(now - 1), now));
    }

    #[test]
    fn a_zero_expiry_never_passes() {
        assert!(!expiry_has_passed(Some(0), 1_900_000_000));
        assert!(!expiry_has_passed(None, 1_900_000_000));
        assert!(!keyset_info_with_expiry(Some(0)).is_expired());
    }

    #[test]
    fn test_keyset_info_is_expired() {
        assert!(!keyset_info_with_expiry(None).is_expired());
        assert!(!keyset_info_with_expiry(Some(unix_time() + 1_000_000)).is_expired());
        assert!(keyset_info_with_expiry(Some(unix_time() - 1)).is_expired());
    }

    #[test]
    fn test_keyset_is_expired() {
        let keys: Keys = serde_json::from_str(SHORT_KEYSET).unwrap();
        let mut keyset = KeySet {
            id: Id::from_str("009a1f293253e41e").unwrap(),
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        assert!(!keyset.is_expired());

        keyset.final_expiry = Some(0);
        assert!(!keyset.is_expired());

        keyset.final_expiry = Some(unix_time() + 1_000_000);
        assert!(!keyset.is_expired());

        keyset.final_expiry = Some(unix_time() - 1);
        assert!(keyset.is_expired());
    }

    #[test]
    fn test_keyset_infos_active_filter() {
        use super::KeySetInfosMethods;

        let id_a = Id::from_str("009a1f293253e41e").unwrap();
        let id_b = Id::from_str("00456a94ab4e1c46").unwrap();
        let id_c = Id::from_str("000f01df73ea149a").unwrap();

        let infos: Vec<KeySetInfo> = vec![
            KeySetInfo {
                hybrid: None,
                id: id_a,
                unit: CurrencyUnit::Sat,
                active: true,
                input_fee_ppk: 0,
                final_expiry: None,
            },
            KeySetInfo {
                hybrid: None,
                id: id_b,
                unit: CurrencyUnit::Sat,
                active: false,
                input_fee_ppk: 0,
                final_expiry: None,
            },
            KeySetInfo {
                hybrid: None,
                id: id_c,
                unit: CurrencyUnit::Usd,
                active: true,
                input_fee_ppk: 0,
                final_expiry: None,
            },
        ];

        let active_ids: Vec<Id> = infos.active().map(|k| k.id).collect();
        assert_eq!(active_ids.len(), 2, "expected two active keysets");
        assert!(active_ids.contains(&id_a));
        assert!(active_ids.contains(&id_c));
        assert!(!active_ids.contains(&id_b));
    }

    #[test]
    fn test_keyset_infos_unit_filter() {
        use super::KeySetInfosMethods;

        let id_a = Id::from_str("009a1f293253e41e").unwrap();
        let id_b = Id::from_str("00456a94ab4e1c46").unwrap();
        let id_c = Id::from_str("000f01df73ea149a").unwrap();

        let infos: Vec<KeySetInfo> = vec![
            KeySetInfo {
                hybrid: None,
                id: id_a,
                unit: CurrencyUnit::Sat,
                active: true,
                input_fee_ppk: 0,
                final_expiry: None,
            },
            KeySetInfo {
                hybrid: None,
                id: id_b,
                unit: CurrencyUnit::Usd,
                active: true,
                input_fee_ppk: 0,
                final_expiry: None,
            },
            KeySetInfo {
                hybrid: None,
                id: id_c,
                unit: CurrencyUnit::Sat,
                active: false,
                input_fee_ppk: 0,
                final_expiry: None,
            },
        ];

        let sat_ids: Vec<Id> = infos.unit(CurrencyUnit::Sat).map(|k| k.id).collect();
        assert_eq!(sat_ids.len(), 2, "expected two Sat keysets");
        assert!(sat_ids.contains(&id_a));
        assert!(sat_ids.contains(&id_c));
        assert!(
            !sat_ids.contains(&id_b),
            "Usd keyset should not appear in Sat filter"
        );

        // A unit that does not match any entry must return an empty iterator.
        let none_ids: Vec<Id> = infos.unit(CurrencyUnit::Eur).map(|k| k.id).collect();
        assert!(none_ids.is_empty());
    }

    #[test]
    fn test_keyset_with_null_input_fee_ppk() {
        // NUT-01 allows `"input_fee_ppk": null`, meaning no fee.
        let keys: Keys = serde_json::from_str(SHORT_KEYSET).unwrap();
        let id = Id::v2_from_data(&keys, &CurrencyUnit::Sat, 0, None);
        let keys_json = serde_json::to_string(&keys).unwrap();
        let keyset_json = format!(
            r#"{{"id":"{id}","unit":"sat","active":true,"keys":{keys_json},"input_fee_ppk":null}}"#
        );

        let keyset: KeySet = serde_json::from_str(&keyset_json).unwrap();
        assert_eq!(keyset.input_fee_ppk, 0);
        assert!(keyset.verify_id().is_ok());

        // The keys response skips keysets it cannot parse, so the keyset must
        // not be dropped from it either.
        let response: KeysResponse =
            serde_json::from_str(&format!(r#"{{"keysets":[{keyset_json}]}}"#)).unwrap();
        assert_eq!(response.keysets, vec![keyset]);
    }

    #[test]
    fn test_default_input_fee_ppk_is_zero() {
        // KeySetInfo missing the input_fee_ppk field must default to 0.
        let json = r#"{"id":"009a1f293253e41e","unit":"sat","active":true}"#;
        let info: KeySetInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.input_fee_ppk, 0);

        // Explicit null should also default to 0 via the custom deserializer.
        let json_null =
            r#"{"id":"009a1f293253e41e","unit":"sat","active":true,"input_fee_ppk":null}"#;
        let info_null: KeySetInfo = serde_json::from_str(json_null).unwrap();
        assert_eq!(info_null.input_fee_ppk, 0);
    }
}
