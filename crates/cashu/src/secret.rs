//! Secret

use std::fmt;
use std::str::FromStr;

use bitcoin::secp256k1::rand::{self, RngCore};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::Zeroize;

use crate::util::hex;

/// The secret data that allows spending ecash
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([REDACTED])")
    }
}

/// Secret Errors
#[derive(Debug, Error)]
pub enum Error {
    /// Invalid Length
    #[error("Invalid secret length: `{0}`")]
    InvalidLength(u64),
    /// Hex Error
    #[error(transparent)]
    Hex(#[from] hex::Error),
    /// Serde Json error
    #[error(transparent)]
    SerdeJsonError(#[from] serde_json::Error),
}

impl Default for Secret {
    fn default() -> Self {
        Self::generate()
    }
}

impl Secret {
    /// Create new [`Secret`]
    #[inline]
    pub fn new<S>(secret: S) -> Self
    where
        S: Into<String>,
    {
        Self(secret.into())
    }

    /// Create secret value
    /// Generate a new random secret as the recommended 32 byte hex
    pub fn generate() -> Self {
        let mut rng = rand::thread_rng();

        let mut random_bytes = [0u8; 32];

        // Generate random bytes
        rng.fill_bytes(&mut random_bytes);
        // The secret string is hex encoded
        let secret = hex::encode(random_bytes);
        Self(secret)
    }

    /// Length of the secret string in bytes
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Check if the secret is empty
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// [`Secret`] as bytes
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    /// [`Secret`] to bytes
    #[inline]
    pub fn to_bytes(&self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }

    /// Fast pre-check for whether the secret could possibly be a NUT-10 secret.
    ///
    /// A NUT-10 secret is a JSON array and [`crate::nuts::nut10::Secret`] only
    /// deserializes from a sequence, so anything whose first non-whitespace
    /// character is not `[` cannot be a NUT-10 secret and can skip JSON
    /// parsing. Returning `true` does not guarantee validity (for example, a
    /// plain UTF-8 secret may also begin with `[`); callers must still perform
    /// a full parse.
    #[inline]
    pub fn looks_like_nut10(&self) -> bool {
        self.0.trim_start().starts_with('[')
    }

    /// Check if secret is P2PK secret
    pub fn is_p2pk(&self) -> bool {
        use crate::nuts::Kind;

        if !self.looks_like_nut10() {
            return false;
        }

        let secret: Result<crate::nuts::nut10::Secret, serde_json::Error> =
            serde_json::from_str(&self.0);

        if let Ok(secret) = secret {
            if secret.kind().eq(&Kind::P2PK) {
                return true;
            }
        }

        false
    }
}

impl FromStr for Secret {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.to_string()))
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<Secret> for Vec<u8> {
    fn from(value: Secret) -> Vec<u8> {
        value.to_bytes()
    }
}

impl From<&Secret> for Vec<u8> {
    fn from(value: &Secret) -> Vec<u8> {
        value.to_bytes()
    }
}

impl TryFrom<Secret> for crate::nuts::nut10::Secret {
    type Error = serde_json::Error;

    fn try_from(unchecked_secret: Secret) -> Result<crate::nuts::nut10::Secret, Self::Error> {
        serde_json::from_str(&unchecked_secret.0)
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl TryFrom<&Secret> for crate::nuts::nut10::Secret {
    type Error = Error;

    fn try_from(unchecked_secret: &Secret) -> Result<crate::nuts::nut10::Secret, Self::Error> {
        Ok(serde_json::from_str(&unchecked_secret.0)?)
    }
}

#[cfg(test)]
mod tests {
    use std::assert_eq;
    use std::str::FromStr;

    use super::*;

    #[test]
    fn test_secret_from_str() {
        let secret = Secret::generate();

        let secret_str = secret.to_string();

        assert_eq!(hex::decode(secret_str.clone()).unwrap().len(), 32);

        let secret_n = Secret::from_str(&secret_str).unwrap();

        assert_eq!(secret_n, secret)
    }

    #[test]
    fn test_is_p2pk_true() {
        // A valid P2PK secret in JSON format
        let p2pk_secret_str = r#"["P2PK",{"nonce":"5d11913ee0f92fefdc82a6764fd2457a","data":"026562efcfadc8e86d44da6a8adf80633d974302e62c850774db1fb36ff4cc7198"}]"#;
        let secret = Secret::from_str(p2pk_secret_str).unwrap();

        assert!(secret.is_p2pk());
    }

    #[test]
    fn test_is_p2pk_false() {
        // A random hex string (not a P2PK secret)
        let secret = Secret::generate();

        assert!(!secret.is_p2pk());

        // Also test with a plain string that's not valid JSON
        let plain_secret = Secret::from_str("not_a_p2pk_secret").unwrap();

        assert!(!plain_secret.is_p2pk());
    }

    #[test]
    fn test_secret_to_vec_u8() {
        let secret = Secret::from_str("test_secret_value").unwrap();

        // Test From<Secret> for Vec<u8>
        let bytes: Vec<u8> = secret.clone().into();
        assert_eq!(bytes, b"test_secret_value".to_vec());
        assert!(!bytes.is_empty());

        // Test From<&Secret> for Vec<u8>
        let bytes_ref: Vec<u8> = (&secret).into();
        assert_eq!(bytes_ref, b"test_secret_value".to_vec());
        assert!(!bytes_ref.is_empty());
    }

    #[test]
    fn test_looks_like_nut10() {
        // Leading whitespace before `[`
        let padded_p2pk = Secret::new(
            "  \t\n[\"P2PK\",{\"nonce\":\"5d11913ee0f92fefdc82a6764fd2457a\",\"data\":\"026562efcfadc8e86d44da6a8adf80633d974302e62c850774db1fb36ff4cc7198\"}]",
        );
        assert!(padded_p2pk.looks_like_nut10());
        assert!(padded_p2pk.is_p2pk());
        assert!(crate::nuts::nut10::Secret::try_from(&padded_p2pk).is_ok());

        // JSON object form `{...}` cannot deserialize as a NUT-10 sequence
        let json_object = Secret::new(r#"{"kind":"P2PK","data":"abc"}"#);
        assert!(!json_object.looks_like_nut10());
        assert!(!json_object.is_p2pk());
        assert!(crate::nuts::nut10::Secret::try_from(&json_object).is_err());

        let padded_object = Secret::new("  {}");
        assert!(!padded_object.looks_like_nut10());
        assert!(crate::nuts::nut10::Secret::try_from(&padded_object).is_err());

        // Plain UTF-8 secret starting with `[` passes the pre-check but fails full parsing
        let plain_bracket = Secret::new("[plain-secret-starting-with-bracket]");
        assert!(plain_bracket.looks_like_nut10());
        assert!(!plain_bracket.is_p2pk());
        assert!(crate::nuts::nut10::Secret::try_from(&plain_bracket).is_err());

        // Plain hex and empty secrets skip parsing
        assert!(!Secret::generate().looks_like_nut10());
        assert!(!Secret::new("").looks_like_nut10());
    }

    #[test]
    fn debug_redacts_secret_value() {
        let secret_value = "spendable-proof-secret";
        let secret = Secret::new(secret_value);

        let debug = format!("{secret:?}");

        assert_eq!(debug, "Secret([REDACTED])");
        assert!(!debug.contains(secret_value));
    }
}
