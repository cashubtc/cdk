use core::fmt;
use core::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};

use super::{Error, PublicKey};

/// A mint public key.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MintPublicKey {
    /// Secp256k1 mint key used by v1 and v2 keysets.
    Secp256k1(PublicKey),
}

impl MintPublicKey {
    /// Parse a mint key from its compressed encoding.
    pub fn from_slice(bytes: &[u8]) -> Result<Self, Error> {
        match bytes.len() {
            33 => Ok(Self::Secp256k1(PublicKey::from_slice(bytes)?)),
            found => Err(Error::InvalidPublicKeySize {
                expected: 33,
                found,
            }),
        }
    }

    /// Parse a mint key from hex.
    pub fn from_hex<S>(hex: S) -> Result<Self, Error>
    where
        S: AsRef<str>,
    {
        let bytes = crate::util::hex::decode(hex.as_ref())?;
        Self::from_slice(&bytes)
    }

    /// Return the compressed encoding.
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::Secp256k1(key) => key.to_bytes().to_vec(),
        }
    }

    /// Return the key as hex.
    pub fn to_hex(&self) -> String {
        match self {
            Self::Secp256k1(key) => crate::util::hex::encode(key.to_bytes()),
        }
    }

    /// Return the secp256k1 key.
    pub fn as_secp256k1(&self) -> Result<PublicKey, Error> {
        match self {
            Self::Secp256k1(key) => Ok(*key),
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
}
