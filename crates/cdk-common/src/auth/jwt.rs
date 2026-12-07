//! Minimal `ring`-backed JWT and JWKS verification for OIDC Clear Auth Tokens.

use std::collections::HashMap;

use bitcoin::base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bitcoin::base64::Engine as _;
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
use serde::de;
use serde::{Deserialize, Deserializer};
use thiserror::Error;

/// Default clock-skew leeway in seconds when validating `exp` claims.
pub(crate) const DEFAULT_LEEWAY_SECS: u64 = 60;

/// Errors returned during JWT parsing and verification.
#[derive(Debug, Error)]
pub enum JwtError {
    /// Malformed JWT structure (expected three dot-separated segments).
    #[error("Invalid JWT format")]
    InvalidToken,
    /// Invalid unpadded base64url encoding.
    #[error("Invalid base64url encoding: {0}")]
    Base64(#[from] bitcoin::base64::DecodeError),
    /// Invalid JSON in JWT header or claims.
    #[error("Invalid JWT JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// Unsupported or disallowed signing algorithm.
    #[error("Unsupported signing algorithm")]
    UnsupportedAlgorithm,
    /// Unsupported critical (`crit`) header parameter (RFC 7515 section 4.1.11).
    #[error("Unsupported critical JWT header parameter")]
    UnsupportedCriticalHeader,
    /// Invalid or mismatched JWK parameters.
    #[error("Invalid JWK: {0}")]
    InvalidKey(&'static str),
    /// Signature verification failed.
    #[error("Invalid JWT signature")]
    InvalidSignature,
    /// Token has expired or is missing a valid `exp` claim.
    #[error("JWT has expired")]
    ExpiredSignature,
    /// Token `iss` claim is missing or does not match the expected issuer.
    #[error("Invalid JWT issuer")]
    InvalidIssuer,
}

/// Supported asymmetric JWS algorithms (RFC 7518).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Algorithm {
    /// RSASSA-PKCS1-v1_5 using SHA-256.
    Rs256,
    /// RSASSA-PKCS1-v1_5 using SHA-384.
    Rs384,
    /// RSASSA-PKCS1-v1_5 using SHA-512.
    Rs512,
    /// RSASSA-PSS using SHA-256 and MGF1 with SHA-256.
    Ps256,
    /// RSASSA-PSS using SHA-384 and MGF1 with SHA-384.
    Ps384,
    /// RSASSA-PSS using SHA-512 and MGF1 with SHA-512.
    Ps512,
    /// ECDSA using P-256 and SHA-256.
    Es256,
    /// ECDSA using P-384 and SHA-384.
    Es384,
}

impl Algorithm {
    /// Parse a JWS `alg` header string against the strict asymmetric allowlist.
    pub fn parse(alg: &str) -> Result<Self, JwtError> {
        match alg {
            "RS256" => Ok(Self::Rs256),
            "RS384" => Ok(Self::Rs384),
            "RS512" => Ok(Self::Rs512),
            "PS256" => Ok(Self::Ps256),
            "PS384" => Ok(Self::Ps384),
            "PS512" => Ok(Self::Ps512),
            "ES256" => Ok(Self::Es256),
            "ES384" => Ok(Self::Es384),
            _ => Err(JwtError::UnsupportedAlgorithm),
        }
    }

    /// Return the RFC 7518 string name of this algorithm.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Rs256 => "RS256",
            Self::Rs384 => "RS384",
            Self::Rs512 => "RS512",
            Self::Ps256 => "PS256",
            Self::Ps384 => "PS384",
            Self::Ps512 => "PS512",
            Self::Es256 => "ES256",
            Self::Es384 => "ES384",
        }
    }
}

/// JSON Web Key Set (RFC 7517).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct JwkSet {
    /// Keys in the set.
    pub keys: Vec<Jwk>,
}

impl JwkSet {
    /// Find the first key matching `kid`.
    pub fn find(&self, kid: &str) -> Option<&Jwk> {
        self.keys.iter().find(|jwk| jwk.kid.as_deref() == Some(kid))
    }
}

/// Key-type-specific parameters of a JSON Web Key (RFC 7518).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JwkAlgorithm {
    /// RSA public key parameters (`kty = "RSA"`).
    Rsa {
        /// Base64url-encoded modulus (`n`).
        n: String,
        /// Base64url-encoded public exponent (`e`).
        e: String,
    },
    /// Elliptic curve public key parameters (`kty = "EC"`).
    Ec {
        /// Curve name (`crv`), e.g. `"P-256"` or `"P-384"`.
        crv: String,
        /// Base64url-encoded x coordinate (`x`).
        x: String,
        /// Base64url-encoded y coordinate (`y`).
        y: String,
    },
    /// Any other key type (e.g., `OKP`, `oct`) that is not supported for verification.
    Unsupported,
}

/// JSON Web Key (RFC 7517).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Jwk {
    /// Key ID (`kid`).
    pub kid: Option<String>,
    /// Intended algorithm (`alg`), if specified by the provider.
    pub alg: Option<String>,
    /// Public key use (`use`), e.g. `"sig"` or `"enc"`.
    pub key_use: Option<String>,
    /// Key operations (`key_ops`), e.g. `["verify"]`.
    pub key_ops: Option<Vec<String>>,
    /// Key-type-specific parameters.
    pub algorithm: JwkAlgorithm,
}

#[derive(Deserialize)]
struct RawJwk {
    kty: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default)]
    alg: Option<String>,
    #[serde(default, rename = "use")]
    key_use: Option<String>,
    #[serde(default)]
    key_ops: Option<Vec<String>>,
    #[serde(default)]
    n: Option<String>,
    #[serde(default)]
    e: Option<String>,
    #[serde(default)]
    crv: Option<String>,
    #[serde(default)]
    x: Option<String>,
    #[serde(default)]
    y: Option<String>,
}

impl<'de> Deserialize<'de> for Jwk {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawJwk::deserialize(deserializer)?;

        let algorithm = match raw.kty.as_str() {
            "RSA" => {
                let n = raw.n.ok_or_else(|| de::Error::missing_field("n"))?;
                let e = raw.e.ok_or_else(|| de::Error::missing_field("e"))?;
                JwkAlgorithm::Rsa { n, e }
            }
            "EC" => {
                let crv = raw.crv.ok_or_else(|| de::Error::missing_field("crv"))?;
                let x = raw.x.ok_or_else(|| de::Error::missing_field("x"))?;
                let y = raw.y.ok_or_else(|| de::Error::missing_field("y"))?;
                JwkAlgorithm::Ec { crv, x, y }
            }
            _ => JwkAlgorithm::Unsupported,
        };

        Ok(Self {
            kid: raw.kid,
            alg: raw.alg,
            key_use: raw.key_use,
            key_ops: raw.key_ops,
            algorithm,
        })
    }
}

/// Decoded JWT header fields relevant to OIDC verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JwtHeader {
    pub(crate) alg: Algorithm,
    pub(crate) kid: Option<String>,
}

/// Split JWT segments before cryptographic verification.
pub(crate) struct SplitJwt<'a> {
    pub(crate) header: JwtHeader,
    signing_input: &'a str,
    payload_b64: &'a str,
    signature_b64: &'a str,
}

impl<'a> SplitJwt<'a> {
    /// Parse a compact JWS string into its validated header and raw segments.
    pub(crate) fn parse(token: &'a str) -> Result<Self, JwtError> {
        let mut parts = token.split('.');
        let header_b64 = parts.next().ok_or(JwtError::InvalidToken)?;
        let payload_b64 = parts.next().ok_or(JwtError::InvalidToken)?;
        let signature_b64 = parts.next().ok_or(JwtError::InvalidToken)?;
        if parts.next().is_some()
            || header_b64.is_empty()
            || payload_b64.is_empty()
            || signature_b64.is_empty()
        {
            return Err(JwtError::InvalidToken);
        }

        let header_bytes = URL_SAFE_NO_PAD.decode(header_b64)?;
        let header_map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&header_bytes)?;
        if header_map.contains_key("crit") {
            return Err(JwtError::UnsupportedCriticalHeader);
        }
        let alg_str = header_map
            .get("alg")
            .and_then(serde_json::Value::as_str)
            .ok_or(JwtError::InvalidToken)?;
        let alg = Algorithm::parse(alg_str)?;
        let kid = match header_map.get("kid") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(JwtError::InvalidToken),
        };

        let signing_input_len = header_b64.len() + 1 + payload_b64.len();
        let signing_input = &token[..signing_input_len];

        Ok(Self {
            header: JwtHeader { alg, kid },
            signing_input,
            payload_b64,
            signature_b64,
        })
    }

    /// Verify the signature against `jwk` and validate `exp` and `iss` claims using current time.
    pub(crate) fn verify(
        &self,
        jwk: &Jwk,
        expected_issuer: &str,
    ) -> Result<HashMap<String, serde_json::Value>, JwtError> {
        let now_secs = web_time::SystemTime::now()
            .duration_since(web_time::UNIX_EPOCH)
            .map_err(|_| JwtError::ExpiredSignature)?
            .as_secs();

        self.verify_at(jwk, expected_issuer, now_secs)
    }

    /// Verify the signature against `jwk` and validate `exp` and `iss` claims at `now_secs`.
    pub(crate) fn verify_at(
        &self,
        jwk: &Jwk,
        expected_issuer: &str,
        now_secs: u64,
    ) -> Result<HashMap<String, serde_json::Value>, JwtError> {
        if let Some(key_use) = &jwk.key_use {
            if key_use != "sig" {
                return Err(JwtError::InvalidKey("JWK use is not sig"));
            }
        }

        if let Some(key_ops) = &jwk.key_ops {
            if !key_ops.iter().any(|op| op == "verify") {
                return Err(JwtError::InvalidKey("JWK key_ops does not permit verify"));
            }
        }

        if let Some(jwk_alg) = &jwk.alg {
            if jwk_alg != self.header.alg.as_str() {
                return Err(JwtError::InvalidKey("JWK alg does not match header alg"));
            }
        }

        let signature_bytes = URL_SAFE_NO_PAD.decode(self.signature_b64)?;
        verify_signature(
            self.header.alg,
            jwk,
            self.signing_input.as_bytes(),
            &signature_bytes,
        )?;

        let payload_bytes = URL_SAFE_NO_PAD.decode(self.payload_b64)?;
        let claims: HashMap<String, serde_json::Value> = serde_json::from_slice(&payload_bytes)?;

        let exp = extract_exp(&claims)?;
        if now_secs > exp.saturating_add(DEFAULT_LEEWAY_SECS) {
            return Err(JwtError::ExpiredSignature);
        }

        match claims.get("iss").and_then(serde_json::Value::as_str) {
            Some(iss) if iss == expected_issuer => {}
            _ => return Err(JwtError::InvalidIssuer),
        }

        Ok(claims)
    }
}

/// Parse and verify a compact JWS token against `jwk` at `now_secs` (Unix timestamp).
///
/// Validates header structure, algorithm allowlist, `crit` rejection, JWK
/// metadata (`use`, `key_ops`, `alg`), cryptographic signature, `exp` (with
/// default 60-second leeway), and `iss`.
pub fn verify_jwt_at(
    token: &str,
    jwk: &Jwk,
    expected_issuer: &str,
    now_secs: u64,
) -> Result<HashMap<String, serde_json::Value>, JwtError> {
    let parsed = SplitJwt::parse(token)?;
    parsed.verify_at(jwk, expected_issuer, now_secs)
}

fn verify_signature(alg: Algorithm, jwk: &Jwk, message: &[u8], sig: &[u8]) -> Result<(), JwtError> {
    match (alg, &jwk.algorithm) {
        (
            Algorithm::Rs256
            | Algorithm::Rs384
            | Algorithm::Rs512
            | Algorithm::Ps256
            | Algorithm::Ps384
            | Algorithm::Ps512,
            JwkAlgorithm::Rsa { n, e },
        ) => {
            let n_bytes = URL_SAFE_NO_PAD.decode(n)?;
            let e_bytes = URL_SAFE_NO_PAD.decode(e)?;
            if n_bytes.is_empty() || e_bytes.is_empty() {
                return Err(JwtError::InvalidKey("empty RSA component"));
            }

            let rsa_alg: &'static signature::RsaParameters = match alg {
                Algorithm::Rs256 => &signature::RSA_PKCS1_2048_8192_SHA256,
                Algorithm::Rs384 => &signature::RSA_PKCS1_2048_8192_SHA384,
                Algorithm::Rs512 => &signature::RSA_PKCS1_2048_8192_SHA512,
                Algorithm::Ps256 => &signature::RSA_PSS_2048_8192_SHA256,
                Algorithm::Ps384 => &signature::RSA_PSS_2048_8192_SHA384,
                Algorithm::Ps512 => &signature::RSA_PSS_2048_8192_SHA512,
                Algorithm::Es256 | Algorithm::Es384 => unreachable!(),
            };

            let public_key = RsaPublicKeyComponents {
                n: n_bytes.as_slice(),
                e: e_bytes.as_slice(),
            };

            public_key
                .verify(rsa_alg, message, sig)
                .map_err(|_| JwtError::InvalidSignature)
        }
        (Algorithm::Es256, JwkAlgorithm::Ec { crv, x, y }) if crv == "P-256" => {
            verify_ecdsa(x, y, 32, &signature::ECDSA_P256_SHA256_FIXED, message, sig)
        }
        (Algorithm::Es384, JwkAlgorithm::Ec { crv, x, y }) if crv == "P-384" => {
            verify_ecdsa(x, y, 48, &signature::ECDSA_P384_SHA384_FIXED, message, sig)
        }
        _ => Err(JwtError::UnsupportedAlgorithm),
    }
}

fn verify_ecdsa(
    x_b64: &str,
    y_b64: &str,
    coord_len: usize,
    alg: &'static signature::EcdsaVerificationAlgorithm,
    message: &[u8],
    sig: &[u8],
) -> Result<(), JwtError> {
    let x = URL_SAFE_NO_PAD.decode(x_b64)?;
    let y = URL_SAFE_NO_PAD.decode(y_b64)?;

    if x.len() != coord_len || y.len() != coord_len {
        return Err(JwtError::InvalidKey("invalid EC coordinate length"));
    }

    let mut public_key = Vec::with_capacity(1 + coord_len * 2);
    public_key.push(0x04);
    public_key.extend_from_slice(&x);
    public_key.extend_from_slice(&y);

    UnparsedPublicKey::new(alg, &public_key)
        .verify(message, sig)
        .map_err(|_| JwtError::InvalidSignature)
}

fn extract_exp(claims: &HashMap<String, serde_json::Value>) -> Result<u64, JwtError> {
    let value = claims.get("exp").ok_or(JwtError::ExpiredSignature)?;
    if let Some(v) = value.as_u64() {
        Ok(v)
    } else if let Some(v) = value.as_i64() {
        u64::try_from(v).map_err(|_| JwtError::ExpiredSignature)
    } else if let Some(v) = value.as_f64() {
        if v.is_finite() && v >= 0.0 && v <= u64::MAX as f64 {
            Ok(v as u64)
        } else {
            Err(JwtError::ExpiredSignature)
        }
    } else {
        Err(JwtError::ExpiredSignature)
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
    use ring::rand::SystemRandom;
    use ring::signature::{
        self, EcdsaKeyPair, KeyPair, RsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING,
        ECDSA_P384_SHA384_FIXED_SIGNING,
    };
    use serde_json::json;

    use super::*;

    /// Disposable 2048-bit RSA private key (PKCS#1 DER, base64-encoded) for unit tests only.
    const TEST_RSA_2048_DER_B64: &str = concat!(
        "MIIEowIBAAKCAQEAl4grzpkl/K29jFHSJxlwHy70MtAo9nchDzEojhYT5mNj6X/h",
        "MsuBHHkiOhg25BfFT9ZKatsjoCWkudiHEzvv/gmAIap6MUODKQ+SC8YNTTAcROmM",
        "cIJFUYncXPymPp2tgjY28Zt+3TvfA0jwJjopp8h6DNOsfw0S+A9fN1bUR205JHR4",
        "ULl+TbOgEozV0gbIisJ/X6yGdtYKBHVRT0KdFPLtazxsvt0D1jhDN3fDP0YkniT/",
        "Z5AGl0XkzuTqMI4c68TMdQKNpVnwPcrou9iwEhmsX1SzdlkW0cbRKgyQnSO+0Ad3",
        "JGPnxyM/QiiNMfdyA9dA/zDGZRJEfP+T4isvAwIDAQABAoIBABM/YDUfXeRhGz0K",
        "HZQK1qOXXrxflXxs+F2KJHkb085FXKkJrcy6bb10o4TWk45YeJ8h/JTjHfzXGzvi",
        "BZJLYDoX8dcU5O2CAlSCXk4xi3n8/PJB6i1WVsC7Lqr/CozUkXgDM+pvkmc+lh7A",
        "MoTgiW7+94XOk1AWFI0+wpzwYglqY4uPwe2qfZWJeQt5ygmbrzlm185VxagGv9SD",
        "WEBO39PMzRINXPFs7Pej47Ipn9yv79tCIVIvwaBA8EeFgjsC4ep+r0+/mHeS8KUb",
        "vp2RFZ0BXs9FHS4kspq/eSNG4b9h/cuC7FSXxst9Du1p9+D865rSsTjtekG4iD8v",
        "7bena10CgYEA1keHt8XkSxEsf+IoQAd+N8YA1qGZf4zSae7rf1kY/gk+L/T3M8U+",
        "Ooaf+n5Y548pa4K6Qoxr1afwk4qmPzZ3HzCapr4eulqR+uyuB8jrIqDs3gO3gwRC",
        "pHmyXRCjxhMGSIIJTbCYN8f+IasQATYX9O6hdln1zM6ewwyOzEZmRBcCgYEAtQkT",
        "hB2l8Oron9RLQowJj/tTLI7Z72ETY/RplVQAEgJKsZiTtA2wu9rJF+66U8B6kDM8",
        "ONNMDWJ0IWqxKtxo+tQp1JNjkKVhj44VToLITjo0i8ogNlOtV49qs+NIvwenvFf3",
        "H9tl2ozTo6BTKuomemZfWjHi+IFYlSz2xY+WQ/UCgYBM3Wnk1Vr4RpfU4/aWSVnQ",
        "ffmNBHkAlS5hi6/0hax+bChfoZsPeiDBc8ttWudfYS51f3Z7Ks3/3XdiJalPIaWH",
        "jbLcP3TcWmLlRQOEjWEzkdCGL4UjvWJ+h50g3zgwdGCbn/HgaYmg8N/LigZ6uMHN",
        "PdCzmL+gkTnIM/gBdPt4TwKBgQCcMC50R5gJWMJGUsRzr5n4bN7/jGeeTWSLUi1d",
        "tlExOGT1ACw+pakbCdGBImgDJgcYLfwBEtuEmLKUuhYMYoj4Dt/gFSFLhEO9tNnR",
        "GKh0RWdcS5CrDlp5NrTaancyyQoARuxgwcsIWYOmogXe+pEj/Pq7OFsYB5BDc72c",
        "CRudmQKBgAmLv+wXpE9OkfbzN3qnKoONT0slmssrwY1Ox7O3/7VjJiMbU9ZyE2EM",
        "tB7U2MGb5e/2tWJ3c1bBU9cdQPBeZ2zN/fFxxn/OAlBwejyF+9ad++GMTPkbTPdx",
        "AZMCDLvKcGnRHvd+1SkB0v7lNmANP8FKNBxTN59nYJoIqStZzPDm"
    );

    const ISSUER: &str = "https://issuer.example.com";
    const NOW: u64 = 1_700_000_000;

    /// Parse `(n, e)` from a DER-encoded PKCS#1 `RSAPublicKey` (`SEQUENCE { INTEGER n, INTEGER e }`).
    fn parse_pkcs1_rsa_public_key(der: &[u8]) -> (&[u8], &[u8]) {
        fn read_len(bytes: &[u8]) -> (usize, &[u8]) {
            let first = bytes[0] as usize;
            if first & 0x80 == 0 {
                (first, &bytes[1..])
            } else {
                let count = first & 0x7f;
                let mut len = 0usize;
                for &b in &bytes[1..1 + count] {
                    len = (len << 8) | (b as usize);
                }
                (len, &bytes[1 + count..])
            }
        }
        fn read_uint(bytes: &[u8]) -> (&[u8], &[u8]) {
            assert_eq!(bytes[0], 0x02, "expected ASN.1 INTEGER");
            let (len, rest) = read_len(&bytes[1..]);
            let val = &rest[..len];
            let trimmed = val.strip_prefix(&[0x00]).unwrap_or(val);
            (trimmed, &rest[len..])
        }

        assert_eq!(der[0], 0x30, "expected ASN.1 SEQUENCE");
        let (seq_len, rest) = read_len(&der[1..]);
        let seq = &rest[..seq_len];
        let (n, rest) = read_uint(seq);
        let (e, rest) = read_uint(rest);
        assert!(rest.is_empty());
        (n, e)
    }

    fn test_rsa_keypair() -> (RsaKeyPair, Jwk) {
        let der = STANDARD
            .decode(TEST_RSA_2048_DER_B64)
            .expect("valid base64 test key");
        let kp = RsaKeyPair::from_der(&der).expect("valid RSA test key");
        let (n_bytes, e_bytes) = parse_pkcs1_rsa_public_key(kp.public().as_ref());
        let n = URL_SAFE_NO_PAD.encode(n_bytes);
        let e = URL_SAFE_NO_PAD.encode(e_bytes);
        let jwk = Jwk {
            kid: Some("rsa-1".to_string()),
            alg: None,
            key_use: Some("sig".to_string()),
            key_ops: None,
            algorithm: JwkAlgorithm::Rsa { n, e },
        };
        (kp, jwk)
    }

    fn sign_rsa(
        kp: &RsaKeyPair,
        alg_name: &str,
        padding: &'static dyn signature::RsaEncoding,
        claims: &serde_json::Value,
    ) -> String {
        let header = json!({ "alg": alg_name, "kid": "rsa-1", "typ": "JWT" });
        let header_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap());
        let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
        let signing_input = format!("{header_b64}.{payload_b64}");

        let rng = SystemRandom::new();
        let mut sig = vec![0u8; kp.public().modulus_len()];
        kp.sign(padding, &rng, signing_input.as_bytes(), &mut sig)
            .expect("RSA signing should succeed");
        let sig_b64 = URL_SAFE_NO_PAD.encode(&sig);
        format!("{signing_input}.{sig_b64}")
    }

    fn test_ec_keypair(
        signing_alg: &'static signature::EcdsaSigningAlgorithm,
        crv: &str,
        coord_len: usize,
        kid: &str,
    ) -> (EcdsaKeyPair, Jwk) {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(signing_alg, &rng).expect("EC keygen");
        let kp = EcdsaKeyPair::from_pkcs8(signing_alg, pkcs8.as_ref(), &rng).expect("EC parse");
        let pub_bytes = kp.public_key().as_ref();
        assert_eq!(pub_bytes[0], 0x04);
        assert_eq!(pub_bytes.len(), 1 + coord_len * 2);
        let x = URL_SAFE_NO_PAD.encode(&pub_bytes[1..1 + coord_len]);
        let y = URL_SAFE_NO_PAD.encode(&pub_bytes[1 + coord_len..]);
        let jwk = Jwk {
            kid: Some(kid.to_string()),
            alg: None,
            key_use: Some("sig".to_string()),
            key_ops: None,
            algorithm: JwkAlgorithm::Ec {
                crv: crv.to_string(),
                x,
                y,
            },
        };
        (kp, jwk)
    }

    fn sign_ec(kp: &EcdsaKeyPair, alg_name: &str, kid: &str, claims: &serde_json::Value) -> String {
        let header = json!({ "alg": alg_name, "kid": kid, "typ": "JWT" });
        let header_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap());
        let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
        let signing_input = format!("{header_b64}.{payload_b64}");

        let rng = SystemRandom::new();
        let sig = kp
            .sign(&rng, signing_input.as_bytes())
            .expect("EC signing should succeed");
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
        format!("{signing_input}.{sig_b64}")
    }

    fn valid_claims() -> serde_json::Value {
        json!({
            "iss": ISSUER,
            "sub": "user-123",
            "exp": NOW + 300,
        })
    }

    #[test]
    fn verifies_all_supported_rsa_algorithms() {
        let (kp, jwk) = test_rsa_keypair();
        let cases: [(&str, &'static dyn signature::RsaEncoding); 6] = [
            ("RS256", &signature::RSA_PKCS1_SHA256),
            ("RS384", &signature::RSA_PKCS1_SHA384),
            ("RS512", &signature::RSA_PKCS1_SHA512),
            ("PS256", &signature::RSA_PSS_SHA256),
            ("PS384", &signature::RSA_PSS_SHA384),
            ("PS512", &signature::RSA_PSS_SHA512),
        ];

        for (alg, padding) in cases {
            let token = sign_rsa(&kp, alg, padding, &valid_claims());
            let parsed = SplitJwt::parse(&token).expect("header should parse");
            let claims = parsed
                .verify_at(&jwk, ISSUER, NOW)
                .unwrap_or_else(|e| panic!("{alg} should verify: {e}"));
            assert_eq!(claims.get("sub").and_then(|v| v.as_str()), Some("user-123"));
        }
    }

    #[test]
    fn verifies_es256_and_es384() {
        let (kp256, jwk256) =
            test_ec_keypair(&ECDSA_P256_SHA256_FIXED_SIGNING, "P-256", 32, "ec256");
        let token256 = sign_ec(&kp256, "ES256", "ec256", &valid_claims());
        let claims256 = SplitJwt::parse(&token256)
            .expect("ES256 header")
            .verify_at(&jwk256, ISSUER, NOW)
            .expect("ES256 should verify");
        assert_eq!(
            claims256.get("sub").and_then(|v| v.as_str()),
            Some("user-123")
        );

        let (kp384, jwk384) =
            test_ec_keypair(&ECDSA_P384_SHA384_FIXED_SIGNING, "P-384", 48, "ec384");
        let token384 = sign_ec(&kp384, "ES384", "ec384", &valid_claims());
        let claims384 = SplitJwt::parse(&token384)
            .expect("ES384 header")
            .verify_at(&jwk384, ISSUER, NOW)
            .expect("ES384 should verify");
        assert_eq!(
            claims384.get("sub").and_then(|v| v.as_str()),
            Some("user-123")
        );
    }

    #[test]
    fn rejects_disallowed_algorithms() {
        for alg in ["none", "None", "HS256", "HS384", "HS512", "EdDSA", "ES512"] {
            let header = URL_SAFE_NO_PAD.encode(format!(r#"{{"alg":"{alg}","kid":"k1"}}"#));
            let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&valid_claims()).unwrap());
            let sig = URL_SAFE_NO_PAD.encode(b"fakesig");
            let token = format!("{header}.{payload}.{sig}");
            assert!(
                matches!(SplitJwt::parse(&token), Err(JwtError::UnsupportedAlgorithm)),
                "algorithm {alg} must be rejected"
            );
        }

        // Empty signature with alg: none
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","kid":"k1"}"#);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&valid_claims()).unwrap());
        let token = format!("{header}.{payload}.");
        assert!(matches!(
            SplitJwt::parse(&token),
            Err(JwtError::InvalidToken)
        ));
    }

    #[test]
    fn rejects_key_type_curve_and_alg_mismatches() {
        let (rsa_kp, mut rsa_jwk) = test_rsa_keypair();
        let (ec256_kp, ec256_jwk) =
            test_ec_keypair(&ECDSA_P256_SHA256_FIXED_SIGNING, "P-256", 32, "ec256");
        let (ec384_kp, ec384_jwk) =
            test_ec_keypair(&ECDSA_P384_SHA384_FIXED_SIGNING, "P-384", 48, "ec384");

        // RS256 token verified against EC key
        let rsa_token = sign_rsa(
            &rsa_kp,
            "RS256",
            &signature::RSA_PKCS1_SHA256,
            &valid_claims(),
        );
        assert!(matches!(
            SplitJwt::parse(&rsa_token)
                .unwrap()
                .verify_at(&ec256_jwk, ISSUER, NOW),
            Err(JwtError::UnsupportedAlgorithm)
        ));

        // ES256 token verified against RSA key
        let es256_token = sign_ec(&ec256_kp, "ES256", "ec256", &valid_claims());
        assert!(matches!(
            SplitJwt::parse(&es256_token)
                .unwrap()
                .verify_at(&rsa_jwk, ISSUER, NOW),
            Err(JwtError::UnsupportedAlgorithm)
        ));

        // ES256 token verified against P-384 key
        assert!(matches!(
            SplitJwt::parse(&es256_token)
                .unwrap()
                .verify_at(&ec384_jwk, ISSUER, NOW),
            Err(JwtError::UnsupportedAlgorithm)
        ));

        // ES384 token verified against P-256 key
        let es384_token = sign_ec(&ec384_kp, "ES384", "ec384", &valid_claims());
        assert!(matches!(
            SplitJwt::parse(&es384_token)
                .unwrap()
                .verify_at(&ec256_jwk, ISSUER, NOW),
            Err(JwtError::UnsupportedAlgorithm)
        ));

        // JWK specifies alg = RS384, token header has alg = RS256
        rsa_jwk.alg = Some("RS384".to_string());
        assert!(matches!(
            SplitJwt::parse(&rsa_token)
                .unwrap()
                .verify_at(&rsa_jwk, ISSUER, NOW),
            Err(JwtError::InvalidKey(_))
        ));

        // JWK use = enc instead of sig
        rsa_jwk.alg = Some("RS256".to_string());
        rsa_jwk.key_use = Some("enc".to_string());
        assert!(matches!(
            SplitJwt::parse(&rsa_token)
                .unwrap()
                .verify_at(&rsa_jwk, ISSUER, NOW),
            Err(JwtError::InvalidKey(_))
        ));
    }

    #[test]
    fn rejects_tampered_tokens_and_padded_base64() {
        let (kp, jwk) = test_rsa_keypair();
        let token = sign_rsa(&kp, "RS256", &signature::RSA_PKCS1_SHA256, &valid_claims());
        let parts: Vec<&str> = token.split('.').collect();

        // Tampered payload
        let evil_payload = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&json!({ "iss": ISSUER, "sub": "admin", "exp": NOW + 300 }))
                .unwrap(),
        );
        let tampered = format!("{}.{}.{}", parts[0], evil_payload, parts[2]);
        assert!(matches!(
            SplitJwt::parse(&tampered)
                .unwrap()
                .verify_at(&jwk, ISSUER, NOW),
            Err(JwtError::InvalidSignature)
        ));

        // Tampered signature
        let mut sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        sig_bytes[0] ^= 0xff;
        let bad_sig = format!(
            "{}.{}.{}",
            parts[0],
            parts[1],
            URL_SAFE_NO_PAD.encode(&sig_bytes)
        );
        assert!(matches!(
            SplitJwt::parse(&bad_sig)
                .unwrap()
                .verify_at(&jwk, ISSUER, NOW),
            Err(JwtError::InvalidSignature)
        ));

        // Padded base64url in header
        let padded_header = URL_SAFE.encode(r#"{"alg":"RS256","kid":"rsa-1"}"#);
        assert!(padded_header.ends_with('='));
        let padded_token = format!("{}.{}.{}", padded_header, parts[1], parts[2]);
        assert!(matches!(
            SplitJwt::parse(&padded_token),
            Err(JwtError::Base64(_))
        ));

        // Malformed segment counts
        assert!(matches!(
            SplitJwt::parse("a.b"),
            Err(JwtError::InvalidToken)
        ));
        assert!(matches!(
            SplitJwt::parse("a.b.c.d"),
            Err(JwtError::InvalidToken)
        ));
    }

    #[test]
    fn validates_exp_leeway_and_issuer() {
        let (kp, jwk) = test_rsa_keypair();

        // Expired within 60s leeway -> accepted
        let within_leeway = sign_rsa(
            &kp,
            "RS256",
            &signature::RSA_PKCS1_SHA256,
            &json!({ "iss": ISSUER, "exp": NOW - DEFAULT_LEEWAY_SECS }),
        );
        assert!(SplitJwt::parse(&within_leeway)
            .unwrap()
            .verify_at(&jwk, ISSUER, NOW)
            .is_ok());

        // Expired past 60s leeway -> rejected
        let past_leeway = sign_rsa(
            &kp,
            "RS256",
            &signature::RSA_PKCS1_SHA256,
            &json!({ "iss": ISSUER, "exp": NOW - DEFAULT_LEEWAY_SECS - 1 }),
        );
        assert!(matches!(
            SplitJwt::parse(&past_leeway)
                .unwrap()
                .verify_at(&jwk, ISSUER, NOW),
            Err(JwtError::ExpiredSignature)
        ));

        // Missing exp -> rejected
        let missing_exp = sign_rsa(
            &kp,
            "RS256",
            &signature::RSA_PKCS1_SHA256,
            &json!({ "iss": ISSUER }),
        );
        assert!(matches!(
            SplitJwt::parse(&missing_exp)
                .unwrap()
                .verify_at(&jwk, ISSUER, NOW),
            Err(JwtError::ExpiredSignature)
        ));

        // Wrong issuer -> rejected
        let wrong_iss = sign_rsa(
            &kp,
            "RS256",
            &signature::RSA_PKCS1_SHA256,
            &json!({ "iss": "https://other.example.com", "exp": NOW + 300 }),
        );
        assert!(matches!(
            SplitJwt::parse(&wrong_iss)
                .unwrap()
                .verify_at(&jwk, ISSUER, NOW),
            Err(JwtError::InvalidIssuer)
        ));
    }

    #[test]
    fn jwks_deserializes_with_unknown_key_types() {
        let jwks_json = json!({
            "keys": [
                {
                    "kty": "OKP",
                    "crv": "Ed25519",
                    "kid": "okp-1",
                    "x": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"
                },
                {
                    "kty": "oct",
                    "kid": "sym-1",
                    "k": "AyM1SysPpbyDfgZld3umj1qzKObwVMkoqQ-EstJQLr_T-1qS0gZH75aKtMN3Yj0iPS4hcgUuTwjAzZr1Z9CAow"
                },
                {
                    "kty": "RSA",
                    "kid": "rsa-1",
                    "use": "sig",
                    "alg": "RS256",
                    "n": "AQAB",
                    "e": "AQAB"
                }
            ]
        });

        let jwks: JwkSet = serde_json::from_value(jwks_json).expect("JWKS should deserialize");
        assert_eq!(jwks.keys.len(), 3);
        assert!(matches!(
            jwks.find("okp-1").unwrap().algorithm,
            JwkAlgorithm::Unsupported
        ));
        assert!(matches!(
            jwks.find("sym-1").unwrap().algorithm,
            JwkAlgorithm::Unsupported
        ));
        assert!(matches!(
            jwks.find("rsa-1").unwrap().algorithm,
            JwkAlgorithm::Rsa { .. }
        ));
    }

    #[test]
    fn rejects_unsupported_crit_headers() {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&valid_claims()).unwrap());
        let sig = URL_SAFE_NO_PAD.encode(b"fakesig");

        for header_json in [
            json!({ "alg": "RS256", "kid": "rsa-1", "crit": ["b64"], "b64": false }),
            json!({ "alg": "RS256", "kid": "rsa-1", "crit": ["exp"] }),
            json!({ "alg": "RS256", "kid": "rsa-1", "crit": [] }),
            json!({ "alg": "RS256", "kid": "rsa-1", "crit": null }),
        ] {
            let header = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header_json).unwrap());
            let token = format!("{header}.{payload}.{sig}");
            assert!(
                matches!(
                    SplitJwt::parse(&token),
                    Err(JwtError::UnsupportedCriticalHeader)
                ),
                "header with crit must be rejected: {header_json}"
            );
        }
    }

    #[test]
    fn honors_jwk_key_ops() {
        let (kp, mut jwk) = test_rsa_keypair();
        let token = sign_rsa(&kp, "RS256", &signature::RSA_PKCS1_SHA256, &valid_claims());
        let parsed = SplitJwt::parse(&token).unwrap();

        // key_ops including "verify" -> accepted
        jwk.key_ops = Some(vec!["sign".to_string(), "verify".to_string()]);
        assert!(parsed.verify_at(&jwk, ISSUER, NOW).is_ok());

        // key_ops without "verify" -> rejected
        for disallowed in [
            vec!["encrypt".to_string()],
            vec!["sign".to_string()],
            vec![],
        ] {
            jwk.key_ops = Some(disallowed);
            assert!(matches!(
                parsed.verify_at(&jwk, ISSUER, NOW),
                Err(JwtError::InvalidKey(_))
            ));
        }

        // Deserializes key_ops from JWKS JSON
        let jwk_from_json: Jwk = serde_json::from_value(json!({
            "kty": "RSA",
            "kid": "rsa-1",
            "key_ops": ["verify"],
            "n": "AQAB",
            "e": "AQAB"
        }))
        .expect("JWK with key_ops should deserialize");
        assert_eq!(jwk_from_json.key_ops, Some(vec!["verify".to_string()]));
    }

    #[test]
    fn rejects_non_object_json_headers() {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&valid_claims()).unwrap());
        let sig = URL_SAFE_NO_PAD.encode(b"fakesig");

        for header_json in [
            json!(["RS256", "rsa-1"]),
            json!(["RS256", "rsa-1", false]),
            json!("RS256"),
            json!(null),
        ] {
            let header = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header_json).unwrap());
            let token = format!("{header}.{payload}.{sig}");
            assert!(
                matches!(SplitJwt::parse(&token), Err(JwtError::Json(_))),
                "non-object header must be rejected: {header_json}"
            );
        }
    }
}
