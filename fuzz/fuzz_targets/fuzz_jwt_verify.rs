#![no_main]

//! Fuzz `cdk-common` JWT and JWKS parsing and `ring`-backed verification.
//!
//! Exercises three paths:
//! 1. Raw-bytes fuzzing of `JwkSet` JSON deserialization and arbitrary token
//!    strings against deserialized keys.
//! 2. Structured fuzzing with valid unpadded base64url framing so inputs reach
//!    past `.` splitting and base64url decoding into header validation (`crit`,
//!    `alg`, JSON object check), JWK metadata checks (`use`, `key_ops`, `alg`,
//!    `kty`, `crv`), and `ring` RSA/ECDSA verification.
//! 3. Validly-signed ES256 tokens carrying fuzz-controlled payloads so inputs
//!    consistently pass cryptographic verification and reach post-signature
//!    claims parsing, `exp` extraction/leeway checks, and `iss` validation.

use std::sync::OnceLock;

use cdk_common::auth::jwt::{verify_jwt_at, Jwk, JwkAlgorithm, JwkSet};
use cdk_common::bitcoin::base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cdk_common::bitcoin::base64::Engine as _;
use libfuzzer_sys::arbitrary::{Arbitrary, Unstructured};
use libfuzzer_sys::fuzz_target;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

const KNOWN_ALGS: &[&str] = &[
    "RS256", "RS384", "RS512", "PS256", "PS384", "PS512", "ES256", "ES384", "none", "HS256",
    "EdDSA",
];

fn es256_signing_fixture() -> &'static (EcdsaKeyPair, Jwk, SystemRandom) {
    static FIXTURE: OnceLock<(EcdsaKeyPair, Jwk, SystemRandom)> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .expect("P-256 key generation");
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .expect("P-256 key parsing");
        let pub_bytes = kp.public_key().as_ref();
        let jwk = Jwk {
            kid: Some("fuzz-es256".to_string()),
            alg: Some("ES256".to_string()),
            key_use: Some("sig".to_string()),
            key_ops: Some(vec!["verify".to_string()]),
            algorithm: JwkAlgorithm::Ec {
                crv: "P-256".to_string(),
                x: URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]),
                y: URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]),
            },
        };
        (kp, jwk, rng)
    })
}

#[derive(Debug, Arbitrary)]
enum FuzzJwkKind {
    Rsa { n: Vec<u8>, e: Vec<u8> },
    EcP256 { x: Vec<u8>, y: Vec<u8> },
    EcP384 { x: Vec<u8>, y: Vec<u8> },
    EcOther { crv: String, x: Vec<u8>, y: Vec<u8> },
    Unsupported,
}

#[derive(Debug, Arbitrary)]
struct FuzzJwk {
    kid: Option<String>,
    alg_choice: Option<u8>,
    key_use: Option<String>,
    key_ops: Option<Vec<String>>,
    kind: FuzzJwkKind,
}

impl FuzzJwk {
    fn into_jwk(self) -> Jwk {
        let alg = self
            .alg_choice
            .map(|idx| KNOWN_ALGS[(idx as usize) % KNOWN_ALGS.len()].to_string());
        let algorithm = match self.kind {
            FuzzJwkKind::Rsa { n, e } => JwkAlgorithm::Rsa {
                n: URL_SAFE_NO_PAD.encode(n),
                e: URL_SAFE_NO_PAD.encode(e),
            },
            FuzzJwkKind::EcP256 { x, y } => JwkAlgorithm::Ec {
                crv: "P-256".to_string(),
                x: URL_SAFE_NO_PAD.encode(x),
                y: URL_SAFE_NO_PAD.encode(y),
            },
            FuzzJwkKind::EcP384 { x, y } => JwkAlgorithm::Ec {
                crv: "P-384".to_string(),
                x: URL_SAFE_NO_PAD.encode(x),
                y: URL_SAFE_NO_PAD.encode(y),
            },
            FuzzJwkKind::EcOther { crv, x, y } => JwkAlgorithm::Ec {
                crv,
                x: URL_SAFE_NO_PAD.encode(x),
                y: URL_SAFE_NO_PAD.encode(y),
            },
            FuzzJwkKind::Unsupported => JwkAlgorithm::Unsupported,
        };
        Jwk {
            kid: self.kid,
            alg,
            key_use: self.key_use,
            key_ops: self.key_ops,
            algorithm,
        }
    }
}

#[derive(Debug)]
struct Input {
    raw_jwks: Vec<u8>,
    raw_token: String,
    raw_kid: String,
    issuer: String,
    now_secs: u64,
    jwk: FuzzJwk,
    structured_header: bool,
    header_alg_choice: u8,
    header_has_crit: bool,
    header_raw: Vec<u8>,
    payload_raw: Vec<u8>,
    sig_raw: Vec<u8>,
    signed_claims_case: bool,
}

impl<'a> Arbitrary<'a> for Input {
    fn arbitrary(u: &mut Unstructured<'a>) -> libfuzzer_sys::arbitrary::Result<Self> {
        Ok(Self {
            raw_jwks: u.arbitrary()?,
            raw_token: u.arbitrary()?,
            raw_kid: u.arbitrary()?,
            issuer: u.arbitrary()?,
            now_secs: u.arbitrary()?,
            jwk: u.arbitrary()?,
            structured_header: u.arbitrary()?,
            header_alg_choice: u.arbitrary()?,
            header_has_crit: u.arbitrary()?,
            header_raw: u.arbitrary()?,
            payload_raw: u.arbitrary()?,
            sig_raw: u.arbitrary()?,
            signed_claims_case: u.arbitrary()?,
        })
    }
}

fuzz_target!(|input: Input| {
    // 1. Raw JWKS deserialization + arbitrary token verification.
    if let Ok(jwks) = serde_json::from_slice::<JwkSet>(&input.raw_jwks) {
        if let Some(found) = jwks.find(&input.raw_kid) {
            let _ = verify_jwt_at(&input.raw_token, found, &input.issuer, input.now_secs);
        }
        for key in jwks.keys.iter().take(4) {
            let _ = verify_jwt_at(&input.raw_token, key, &input.issuer, input.now_secs);
        }
    }

    // 2. Validly-signed ES256 token with fuzz-controlled payload bytes to
    //    exercise post-signature claims parsing, `exp` extraction/leeway, and
    //    `iss` validation.
    if input.signed_claims_case {
        let (kp, jwk, rng) = es256_signing_fixture();
        let header_b64 = URL_SAFE_NO_PAD.encode(r#"{"alg":"ES256","kid":"fuzz-es256"}"#);
        let payload_b64 = URL_SAFE_NO_PAD.encode(&input.payload_raw);
        let signing_input = format!("{header_b64}.{payload_b64}");
        let sig = kp
            .sign(rng, signing_input.as_bytes())
            .expect("ES256 signing");
        let token = format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()));

        if let Ok(claims) = verify_jwt_at(&token, jwk, &input.issuer, input.now_secs) {
            assert_eq!(
                claims.get("iss").and_then(|v| v.as_str()),
                Some(input.issuer.as_str()),
                "verified token must match expected issuer"
            );
            assert!(
                claims.contains_key("exp"),
                "verified token must contain an exp claim"
            );
        }
    }

    // 3. Structured base64url-framed JWT + structured JWK.
    let jwk = input.jwk.into_jwk();
    let header_bytes = if input.structured_header {
        let alg = KNOWN_ALGS[(input.header_alg_choice as usize) % KNOWN_ALGS.len()];
        let mut obj = serde_json::Map::new();
        obj.insert(
            "alg".to_string(),
            serde_json::Value::String(alg.to_string()),
        );
        if let Some(kid) = &jwk.kid {
            obj.insert("kid".to_string(), serde_json::Value::String(kid.clone()));
        }
        if input.header_has_crit {
            obj.insert(
                "crit".to_string(),
                serde_json::Value::Array(vec![serde_json::Value::String("b64".to_string())]),
            );
        }
        serde_json::to_vec(&obj).expect("header map serialization cannot fail")
    } else {
        input.header_raw
    };

    let token = format!(
        "{}.{}.{}",
        URL_SAFE_NO_PAD.encode(&header_bytes),
        URL_SAFE_NO_PAD.encode(&input.payload_raw),
        URL_SAFE_NO_PAD.encode(&input.sig_raw),
    );

    let res = verify_jwt_at(&token, &jwk, &input.issuer, input.now_secs);
    if res.is_ok() {
        assert!(
            !(input.structured_header && input.header_has_crit),
            "token with crit header must never verify"
        );
        if let Some(key_use) = &jwk.key_use {
            assert_eq!(key_use, "sig", "non-sig JWK must never verify");
        }
        if let Some(key_ops) = &jwk.key_ops {
            assert!(
                key_ops.iter().any(|op| op == "verify"),
                "JWK without verify in key_ops must never verify"
            );
        }
    }
});
