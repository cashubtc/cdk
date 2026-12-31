use core::fmt;
use core::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};

use super::{bls, BlsG2PublicKey, Error, PublicKey};
use crate::nuts::nut02::KeySetVersion;

/// A mint public key.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MintPublicKey {
    /// Secp256k1 mint key used by v1 and v2 keysets.
    Secp256k1(PublicKey),
    /// BLS12-381 G2 mint key used by v3 keysets.
    Bls(BlsG2PublicKey),
}

impl MintPublicKey {
    /// Parse a mint key from its compressed encoding.
    pub fn from_slice(bytes: &[u8]) -> Result<Self, Error> {
        match bytes.len() {
            33 => Ok(Self::Secp256k1(PublicKey::from_slice(bytes)?)),
            96 => Ok(Self::Bls(BlsG2PublicKey::from_bytes(bytes)?)),
            found => Err(Error::InvalidPublicKeySize {
                expected: 33,
                found,
            }),
        }
    }

    /// Parse a mint key, requiring the curve selected by a keyset version.
    pub fn from_slice_for_version(bytes: &[u8], version: KeySetVersion) -> Result<Self, Error> {
        match version {
            KeySetVersion::Version00 | KeySetVersion::Version01 => {
                if bytes.len() != 33 {
                    return Err(Error::InvalidPublicKeySize {
                        expected: 33,
                        found: bytes.len(),
                    });
                }
                Ok(Self::Secp256k1(PublicKey::from_slice(bytes)?))
            }
            KeySetVersion::Version02 | KeySetVersion::Version03 => {
                if bytes.len() != 96 {
                    return Err(Error::InvalidPublicKeySize {
                        expected: 96,
                        found: bytes.len(),
                    });
                }
                Ok(Self::Bls(BlsG2PublicKey::from_bytes(bytes)?))
            }
        }
    }

    /// Parse a mint key from hex.
    ///
    /// A BLS12-381 G2 key (192 hex characters) must be lowercase (NUT-00).
    pub fn from_hex<S>(hex: S) -> Result<Self, Error>
    where
        S: AsRef<str>,
    {
        let hex = hex.as_ref();
        let bytes = match hex.len() {
            192 => bls::decode_point_hex(hex)?,
            _ => crate::util::hex::decode(hex)?,
        };
        Self::from_slice(&bytes)
    }

    /// Return the compressed encoding.
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::Secp256k1(key) => key.to_bytes().to_vec(),
            Self::Bls(key) => key.to_bytes().to_vec(),
        }
    }

    /// Return the key as hex.
    pub fn to_hex(&self) -> String {
        match self {
            Self::Secp256k1(key) => crate::util::hex::encode(key.to_bytes()),
            Self::Bls(key) => crate::util::hex::encode(key.to_bytes()),
        }
    }

    /// Return the secp256k1 key.
    pub fn as_secp256k1(&self) -> Result<PublicKey, Error> {
        match self {
            Self::Secp256k1(key) => Ok(*key),
            Self::Bls(_) => Err(Error::WrongKeyKind),
        }
    }

    /// Return the BLS12-381 G2 key.
    pub fn as_bls(&self) -> Result<BlsG2PublicKey, Error> {
        match self {
            Self::Bls(key) => Ok(*key),
            Self::Secp256k1(_) => Err(Error::WrongKeyKind),
        }
    }
}

impl From<PublicKey> for MintPublicKey {
    fn from(key: PublicKey) -> Self {
        Self::Secp256k1(key)
    }
}

impl From<bitcoin::secp256k1::PublicKey> for MintPublicKey {
    fn from(key: bitcoin::secp256k1::PublicKey) -> Self {
        Self::Secp256k1(key.into())
    }
}

impl From<BlsG2PublicKey> for MintPublicKey {
    fn from(key: BlsG2PublicKey) -> Self {
        Self::Bls(key)
    }
}

impl fmt::Debug for MintPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MintPublicKey({})", self.to_hex())
    }
}

impl fmt::Display for MintPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for MintPublicKey {
    type Err = Error;

    fn from_str(hex: &str) -> Result<Self, Self::Err> {
        Self::from_hex(hex)
    }
}

impl Serialize for MintPublicKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for MintPublicKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let key = String::deserialize(deserializer)?;
        Self::from_hex(key).map_err(serde::de::Error::custom)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_slice_rejects_uncompressed_secp256k1_keys() {
        let key = crate::nuts::SecretKey::generate().public_key();
        let compressed = key.to_bytes();
        let uncompressed = key.to_uncompressed_bytes();

        assert_eq!(
            MintPublicKey::from_slice(&compressed).unwrap(),
            MintPublicKey::from(key)
        );
        assert!(matches!(
            MintPublicKey::from_slice(&uncompressed),
            Err(Error::InvalidPublicKeySize {
                expected: 33,
                found: 65
            })
        ));
    }

    #[test]
    fn version_selects_curve_before_point_decoding() {
        let legacy_sized = [0xff; 33];
        let bls_sized = [0xff; 96];

        for version in [KeySetVersion::Version00, KeySetVersion::Version01] {
            assert!(matches!(
                MintPublicKey::from_slice_for_version(&bls_sized, version),
                Err(Error::InvalidPublicKeySize {
                    expected: 33,
                    found: 96
                })
            ));
        }

        assert!(matches!(
            MintPublicKey::from_slice_for_version(&legacy_sized, KeySetVersion::Version02),
            Err(Error::InvalidPublicKeySize {
                expected: 96,
                found: 33
            })
        ));
    }

    #[test]
    fn from_slice_for_version_rejects_uncompressed_secp256k1_keys() {
        let key = crate::nuts::SecretKey::generate().public_key();
        let compressed = key.to_bytes();
        let uncompressed = key.to_uncompressed_bytes();
        let bls_key = crate::nuts::MintSecretKey::generate_bls()
            .unwrap()
            .public_key();

        for version in [KeySetVersion::Version00, KeySetVersion::Version01] {
            assert_eq!(
                MintPublicKey::from_slice_for_version(&compressed, version).unwrap(),
                MintPublicKey::from(key)
            );
            assert!(matches!(
                MintPublicKey::from_slice_for_version(&uncompressed, version),
                Err(Error::InvalidPublicKeySize {
                    expected: 33,
                    found: 65
                })
            ));
        }

        assert_eq!(
            MintPublicKey::from_slice_for_version(&bls_key.to_bytes(), KeySetVersion::Version02)
                .unwrap(),
            bls_key
        );
    }
}
