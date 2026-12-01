//! NUT-12: Offline ecash signature validation
//!
//! <https://github.com/cashubtc/nuts/blob/main/12.md>

use bitcoin::secp256k1::hashes::{hmac, sha256, Hash, HashEngine, HmacEngine};
use bitcoin::secp256k1::{self, Scalar};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::nut00::{BlindSignature, Proof};
use super::nut01::{BlindingFactor, DhkePoint, MintPublicKey, MintSecretKey, PublicKey, SecretKey};
use super::nut02::{Id, KeySetVersion};
use crate::dhke::{
    batch_verify_bls_blind_signatures, batch_verify_bls_messages, hash_e, hash_to_curve,
    verify_bls_blind_signature,
};
use crate::{Amount, SECP256K1};

/// NUT12 Error
#[derive(Debug, Error)]
pub enum Error {
    /// Missing DLEQ Proof
    #[error("No DLEQ proof provided")]
    MissingDleqProof,
    /// Incomplete DLEQ Proof
    #[error("Incomplete DLEQ proof")]
    IncompleteDleqProof,
    /// Invalid DLEQ Proof
    #[error("Invalid DLEQ proof")]
    InvalidDleqProof,
    /// Could not derive deterministic DLEQ nonce
    #[error("Could not derive deterministic DLEQ nonce")]
    CouldNotDeriveDleqNonce,
    /// DLEQ proof attached to a BLS (v3) signature
    #[error("DLEQ proofs are not allowed for BLS (v3) keysets")]
    UnexpectedDleqProof,
    /// DHKE error
    #[error(transparent)]
    DHKE(#[from] crate::dhke::Error),
    /// NUT01 Error
    #[error(transparent)]
    NUT01(#[from] crate::nuts::nut01::Error),
    /// SECP256k1 Error
    #[error(transparent)]
    Secp256k1(#[from] secp256k1::Error),
}

/// How a legacy (secp256k1) signature without a DLEQ proof is treated.
///
/// BLS (v3) signatures never carry DLEQ proofs: they are always verified with
/// pairings, and one that carries a DLEQ proof is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyDleq {
    /// Accept a legacy signature without a DLEQ proof, without verifying it.
    Optional,
    /// Reject a legacy signature without a DLEQ proof.
    Required,
}

/// Reject a DLEQ proof attached to a v3 signature.
///
/// NUT-12 applies only to secp256k1 keysets; receivers treat a v3 signature
/// or proof that carries a DLEQ proof as malformed.
fn ensure_dleq_allowed(keyset_id: Id, has_dleq: bool) -> Result<(), Error> {
    match (keyset_id.get_version(), has_dleq) {
        (KeySetVersion::Version02, true) => Err(Error::UnexpectedDleqProof),
        _ => Ok(()),
    }
}

/// Verify the mint's signatures on proofs using only its public keys.
///
/// Legacy proofs are checked with their DLEQ proofs according to
/// `legacy_dleq`. V3 proofs are checked together with one batched pairing
/// check.
pub fn verify_proof_signatures<'a, I>(proofs: I, legacy_dleq: LegacyDleq) -> Result<(), Error>
where
    I: IntoIterator<Item = (&'a Proof, MintPublicKey)>,
{
    let mut bls_mint_pubkeys = Vec::new();
    let mut bls_signatures = Vec::new();
    let mut bls_secrets: Vec<Vec<u8>> = Vec::new();

    for (proof, mint_pubkey) in proofs {
        match proof.keyset_id.get_version() {
            KeySetVersion::Version00 | KeySetVersion::Version01 => {
                match proof.verify_dleq(mint_pubkey) {
                    Err(Error::MissingDleqProof) if legacy_dleq == LegacyDleq::Optional => (),
                    result => result?,
                }
            }
            KeySetVersion::Version02 => {
                proof.ensure_dleq_allowed()?;
                bls_mint_pubkeys.push(mint_pubkey);
                bls_signatures.push(proof.c);
                bls_secrets.push(
                    proof
                        .secret
                        .hash_input(KeySetVersion::Version02)
                        .map_err(crate::dhke::Error::from)?
                        .into_owned(),
                );
            }
        }
    }

    Ok(batch_verify_bls_messages(
        &bls_mint_pubkeys,
        &bls_signatures,
        &bls_secrets.iter().map(Vec::as_slice).collect::<Vec<_>>(),
    )?)
}

/// Verify that the mint signed each blinded message, using only its public keys.
///
/// Each item is a signature, the mint public key for its amount, and the
/// blinded message it should sign. Legacy signatures are checked with their
/// DLEQ proofs according to `legacy_dleq`. V3 signatures are checked together
/// with one batched pairing check and must not carry a DLEQ proof.
pub fn verify_blind_signatures<'a, I>(signatures: I, legacy_dleq: LegacyDleq) -> Result<(), Error>
where
    I: IntoIterator<Item = (&'a BlindSignature, MintPublicKey, DhkePoint)>,
{
    let mut bls_mint_pubkeys = Vec::new();
    let mut bls_signatures = Vec::new();
    let mut bls_blinded_messages = Vec::new();

    for (signature, mint_pubkey, blinded_message) in signatures {
        match signature.keyset_id.get_version() {
            KeySetVersion::Version00 | KeySetVersion::Version01 => {
                signature.verify_signature(mint_pubkey, blinded_message, legacy_dleq)?;
            }
            KeySetVersion::Version02 => {
                signature.ensure_dleq_allowed()?;
                bls_mint_pubkeys.push(mint_pubkey);
                bls_signatures.push(signature.c);
                bls_blinded_messages.push(blinded_message);
            }
        }
    }

    Ok(batch_verify_bls_blind_signatures(
        &bls_mint_pubkeys,
        &bls_signatures,
        &bls_blinded_messages,
    )?)
}

/// Blinded Signature on Dleq
///
/// Defined in [NUT12](https://github.com/cashubtc/nuts/blob/main/12.md)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlindSignatureDleq {
    /// e
    pub e: SecretKey,
    /// s
    pub s: SecretKey,
}

/// Proof Dleq
///
/// Defined in [NUT12](https://github.com/cashubtc/nuts/blob/main/12.md)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofDleq {
    /// e
    pub e: SecretKey,
    /// s
    pub s: SecretKey,
    /// Blinding factor
    pub r: BlindingFactor,
}

impl ProofDleq {
    /// Create new [`ProofDleq`]
    pub fn new(e: SecretKey, s: SecretKey, r: BlindingFactor) -> Self {
        Self { e, s, r }
    }
}

/// Verify DLEQ
fn verify_dleq(
    blinded_message: PublicKey,   // B'
    blinded_signature: PublicKey, // C'
    e: &SecretKey,
    s: &SecretKey,
    mint_pubkey: PublicKey, // A
) -> Result<(), Error> {
    let e_bytes: [u8; 32] = e.to_secret_bytes();
    let e = e.as_scalar();

    // a = e*A
    let a: PublicKey = mint_pubkey.mul_tweak(&SECP256K1, &e)?;

    // R1 = s*G - a
    let a: PublicKey = a.negate(&SECP256K1);
    let r1: PublicKey = s.public_key().combine(&a)?; // s*G + (-a)

    // b = s*B'
    let s = s.as_scalar();
    let b: PublicKey = blinded_message.mul_tweak(&SECP256K1, &s)?;

    // c = e*C'
    let c: PublicKey = blinded_signature.mul_tweak(&SECP256K1, &e)?;

    // R2 = b - c
    let c: PublicKey = c.negate(&SECP256K1);
    let r2: PublicKey = b.combine(&c)?;

    // hash(R1,R2,A,C')
    let hash_e: [u8; 32] = hash_e([r1, r2, mint_pubkey, blinded_signature]);

    if e_bytes != hash_e {
        tracing::warn!("DLEQ on signature failed");
        tracing::debug!("e_bytes: {:?}, hash_e: {:?}", e_bytes, hash_e);
        return Err(Error::InvalidDleqProof);
    }

    Ok(())
}

fn derive_deterministic_nonce(
    blinded_signature: PublicKey,    // C'
    blinded_message: &PublicKey,     // B'
    mint_secret_key: &MintSecretKey, // a
) -> Result<SecretKey, Error> {
    let mint_secret_key = mint_secret_key.as_secp256k1()?;
    for counter in u8::MIN..=u8::MAX {
        let mut message = Vec::with_capacity(16 + (3 * 65) + 1);
        message.extend_from_slice(b"Cashu_DLEQ_R_v1");
        message.extend_from_slice(&mint_secret_key.public_key().to_uncompressed_bytes());
        message.extend_from_slice(&blinded_message.to_uncompressed_bytes());
        message.extend_from_slice(&blinded_signature.to_uncompressed_bytes());
        message.push(counter);

        let mut engine = HmacEngine::<sha256::Hash>::new(mint_secret_key.as_secret_bytes());
        engine.input(&message);
        let hmac_result = hmac::Hmac::<sha256::Hash>::from_engine(engine);
        let result_bytes = hmac_result.to_byte_array();

        match SecretKey::from_slice(&result_bytes) {
            Ok(nonce) => return Ok(nonce),
            Err(_) => continue,
        }
    }

    Err(Error::CouldNotDeriveDleqNonce)
}

fn calculate_dleq(
    blinded_signature: PublicKey,    // C'
    blinded_message: &PublicKey,     // B'
    mint_secret_key: &MintSecretKey, // a
) -> Result<BlindSignatureDleq, Error> {
    let r: SecretKey =
        derive_deterministic_nonce(blinded_signature, blinded_message, mint_secret_key)?;

    // R1 = r*G
    let r1 = r.public_key();

    // R2 = r*B'
    let r_scal: Scalar = r.as_scalar();
    let r2: PublicKey = blinded_message.mul_tweak(&SECP256K1, &r_scal)?;

    // e = hash(R1,R2,A,C')
    let e: [u8; 32] = hash_e([
        r1,
        r2,
        mint_secret_key.as_secp256k1()?.public_key(),
        blinded_signature,
    ]);
    let e_sk: SecretKey = SecretKey::from_slice(&e)?;

    // s1 = e*a
    let s1 = e_sk.mul_tweak(&mint_secret_key.as_secp256k1()?.as_scalar())?;

    // s = r + s1
    let s: SecretKey = r.add_tweak(&s1.to_scalar())?;

    Ok(BlindSignatureDleq { e: e_sk, s })
}

impl Proof {
    /// Verify proof Dleq
    pub fn verify_dleq(&self, mint_pubkey: MintPublicKey) -> Result<(), Error> {
        match &self.dleq {
            Some(dleq) => {
                let y = hash_to_curve(self.secret.as_bytes())?;

                let r = dleq.r.as_secp256k1()?.as_scalar();
                let mint_pubkey = mint_pubkey.as_secp256k1()?;
                let bs1: PublicKey = mint_pubkey.mul_tweak(&SECP256K1, &r)?;

                let blinded_signature: PublicKey = self.c.as_secp256k1()?.combine(&bs1)?;
                let blinded_message = y.combine(&dleq.r.secp_public_key()?)?;

                verify_dleq(
                    blinded_message,
                    blinded_signature,
                    &dleq.e,
                    &dleq.s,
                    mint_pubkey,
                )
            }
            None => Err(Error::MissingDleqProof),
        }
    }
}

impl Proof {
    /// Reject a DLEQ proof attached to a v3 proof.
    pub fn ensure_dleq_allowed(&self) -> Result<(), Error> {
        ensure_dleq_allowed(self.keyset_id, self.dleq.is_some())
    }

    /// Whether [`verify_proof_signatures`] checks this proof under `legacy_dleq`.
    ///
    /// V3 proofs are always checked. Legacy proofs are checked when they carry
    /// a DLEQ proof or when one is required.
    pub fn requires_signature_verification(&self, legacy_dleq: LegacyDleq) -> bool {
        match self.keyset_id.get_version() {
            KeySetVersion::Version00 | KeySetVersion::Version01 => {
                self.dleq.is_some() || legacy_dleq == LegacyDleq::Required
            }
            KeySetVersion::Version02 => true,
        }
    }

    /// Verify the mint's signature on this proof using only its public key.
    ///
    /// See [`verify_proof_signatures`].
    pub fn verify_signature(
        &self,
        mint_pubkey: MintPublicKey,
        legacy_dleq: LegacyDleq,
    ) -> Result<(), Error> {
        verify_proof_signatures([(self, mint_pubkey)], legacy_dleq)
    }
}

impl BlindSignature {
    /// New DLEQ
    #[inline]
    pub fn new(
        amount: Amount,
        blinded_signature: DhkePoint,
        keyset_id: Id,
        blinded_message: &DhkePoint,
        mint_secretkey: &MintSecretKey,
    ) -> Result<Self, Error> {
        let mut blind_signature = Self {
            amount,
            keyset_id,
            c: blinded_signature,
            dleq: None,
        };
        blind_signature.add_dleq_proof(blinded_message, mint_secretkey)?;
        Ok(blind_signature)
    }

    /// Reject a DLEQ proof attached to a v3 blind signature.
    pub fn ensure_dleq_allowed(&self) -> Result<(), Error> {
        ensure_dleq_allowed(self.keyset_id, self.dleq.is_some())
    }

    /// Verify that the mint signed `blinded_message`, using only its public key.
    ///
    /// Legacy signatures are checked with their DLEQ proof according to
    /// `legacy_dleq`. V3 signatures are checked with a pairing and must not
    /// carry a DLEQ proof.
    pub fn verify_signature(
        &self,
        mint_pubkey: MintPublicKey,
        blinded_message: DhkePoint,
        legacy_dleq: LegacyDleq,
    ) -> Result<(), Error> {
        match self.keyset_id.get_version() {
            KeySetVersion::Version00 | KeySetVersion::Version01 => {
                match self.verify_dleq(mint_pubkey, blinded_message) {
                    Err(Error::MissingDleqProof) if legacy_dleq == LegacyDleq::Optional => Ok(()),
                    result => result,
                }
            }
            KeySetVersion::Version02 => {
                self.ensure_dleq_allowed()?;
                Ok(verify_bls_blind_signature(
                    mint_pubkey,
                    self.c,
                    blinded_message,
                )?)
            }
        }
    }

    /// Verify dleq on proof
    #[inline]
    pub fn verify_dleq(
        &self,
        mint_pubkey: MintPublicKey,
        blinded_message: DhkePoint,
    ) -> Result<(), Error> {
        match &self.dleq {
            Some(dleq) => verify_dleq(
                blinded_message.as_secp256k1()?,
                self.c.as_secp256k1()?,
                &dleq.e,
                &dleq.s,
                mint_pubkey.as_secp256k1()?,
            ),
            None => Err(Error::MissingDleqProof),
        }
    }

    /// Attach the DLEQ proof required for this signature's keyset version.
    ///
    /// Legacy signatures get a DLEQ proof. V3 signatures never carry one, so
    /// any existing proof is removed.
    /*
    r = HMAC-SHA256(key=a, data="Cashu_DLEQ_R_v1" || A || B' || C' || ctr)
    R1 = r*G
    R2 = r*B'
    e = hash(R1,R2,A,C')
    s = (r + e*a) mod n
    */
    pub fn add_dleq_proof(
        &mut self,
        blinded_message: &DhkePoint,
        mint_secretkey: &MintSecretKey,
    ) -> Result<(), Error> {
        self.dleq = match self.keyset_id.get_version() {
            KeySetVersion::Version00 | KeySetVersion::Version01 => Some(calculate_dleq(
                self.c.as_secp256k1()?,
                &blinded_message.as_secp256k1()?,
                mint_secretkey,
            )?),
            KeySetVersion::Version02 => None,
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {

    use std::str::FromStr;

    use super::*;

    #[test]
    fn test_blind_signature_dleq() {
        let blinded_sig = r#"{"amount":8,"id":"00882760bfa2eb41","C_":"02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2","dleq":{"e":"9818e061ee51d5c8edc3342369a554998ff7b4381c8652d724cdf46429be73d9","s":"9818e061ee51d5c8edc3342369a554998ff7b4381c8652d724cdf46429be73da"}}"#;

        let blinded: BlindSignature = serde_json::from_str(blinded_sig).unwrap();

        let secret_key = MintSecretKey::from_hex(
            "0000000000000000000000000000000000000000000000000000000000000001",
        )
        .unwrap();

        let mint_key = secret_key.public_key();

        let blinded_secret = DhkePoint::from_hex_any_curve(
            "02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2",
        )
        .unwrap();

        blinded.verify_dleq(mint_key, blinded_secret).unwrap()
    }

    #[test]
    fn test_blind_signature_dleq_deterministic_nonce_vector() {
        let mint_secret_key = MintSecretKey::from_hex(
            "0000000000000000000000000000000000000000000000000000000000000002",
        )
        .expect("valid mint secret key");
        let blinded_message = DhkePoint::from_hex_any_curve(
            "02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2",
        )
        .expect("valid blinded message");
        let blinded_signature = DhkePoint::from_hex_any_curve(
            "0244eccfc7a348274458bb38044c7f3c389b3c2086c7ec18b5812d2877ab937787",
        )
        .expect("valid blinded signature");

        let blind_signature = BlindSignature::new(
            Amount::from(1),
            blinded_signature,
            Id::from_str("00882760bfa2eb41").expect("valid keyset id"),
            &blinded_message,
            &mint_secret_key,
        )
        .expect("deterministic DLEQ proof");
        let dleq = blind_signature.dleq.expect("DLEQ proof");

        assert_eq!(
            dleq.e.to_secret_hex(),
            "2a16ffee280aff3c429045607f9b8e0bf8b35910c44c1b20b9dfaf01b263d7b3"
        );
        assert_eq!(
            dleq.s.to_secret_hex(),
            "9df27731238334718d120d4f74611a7c668233f988e687ac3fb188f0a34a2dab"
        );
        assert!(verify_dleq(
            blinded_message.as_secp256k1().unwrap(),
            blinded_signature.as_secp256k1().unwrap(),
            &dleq.e,
            &dleq.s,
            mint_secret_key.public_key().as_secp256k1().unwrap(),
        )
        .is_ok());
    }

    #[test]
    fn test_proof_dleq() {
        let proof = r#"{"amount": 1,"id": "00882760bfa2eb41","secret": "daf4dd00a2b68a0858a80450f52c8a7d2ccf87d375e43e216e0c571f089f63e9","C": "024369d2d22a80ecf78f3937da9d5f30c1b9f74f0c32684d583cca0fa6a61cdcfc","dleq": {"e": "b31e58ac6527f34975ffab13e70a48b6d2b0d35abc4b03f0151f09ee1a9763d4","s": "8fbae004c59e754d71df67e392b6ae4e29293113ddc2ec86592a0431d16306d8","r": "a6d13fcd7a18442e6076f5e1e7c887ad5de40a019824bdfa9fe740d302e8d861"}}"#;

        let proof: Proof = serde_json::from_str(proof).unwrap();

        // A
        let a: MintPublicKey = MintPublicKey::from_str(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap();

        assert!(proof.verify_dleq(a).is_ok());
    }

    /// Tests that verify_dleq correctly rejects verification with a wrong mint key.
    ///
    /// This test is critical for security - if the verification function doesn't properly
    /// check the mint key, an attacker could forge proofs using any key.
    ///
    /// Mutant testing: Catches mutations that replace verify_dleq with Ok(()) or remove
    /// the verification logic.
    #[test]
    fn test_proof_dleq_wrong_mint_key() {
        let proof = r#"{"amount": 1,"id": "00882760bfa2eb41","secret": "daf4dd00a2b68a0858a80450f52c8a7d2ccf87d375e43e216e0c571f089f63e9","C": "024369d2d22a80ecf78f3937da9d5f30c1b9f74f0c32684d583cca0fa6a61cdcfc","dleq": {"e": "b31e58ac6527f34975ffab13e70a48b6d2b0d35abc4b03f0151f09ee1a9763d4","s": "8fbae004c59e754d71df67e392b6ae4e29293113ddc2ec86592a0431d16306d8","r": "a6d13fcd7a18442e6076f5e1e7c887ad5de40a019824bdfa9fe740d302e8d861"}}"#;

        let proof: Proof = serde_json::from_str(proof).unwrap();

        // Wrong mint key - different from the one used to create the proof
        let wrong_key: MintPublicKey = MintPublicKey::from_str(
            "02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
        )
        .unwrap();

        // Verification should fail with wrong key
        assert!(proof.verify_dleq(wrong_key).is_err());
    }

    /// Tests that verify_dleq correctly rejects proofs with missing DLEQ data.
    ///
    /// This test ensures that proofs without DLEQ data are rejected when DLEQ
    /// verification is required.
    ///
    /// Mutant testing: Catches mutations that replace verify_dleq with Ok(()) or
    /// remove the None check.
    #[test]
    fn test_proof_dleq_missing() {
        let proof = r#"{"amount": 1,"id": "00882760bfa2eb41","secret": "daf4dd00a2b68a0858a80450f52c8a7d2ccf87d375e43e216e0c571f089f63e9","C": "024369d2d22a80ecf78f3937da9d5f30c1b9f74f0c32684d583cca0fa6a61cdcfc"}"#;

        let proof: Proof = serde_json::from_str(proof).unwrap();

        let a: MintPublicKey = MintPublicKey::from_str(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap();

        // Verification should fail when DLEQ is missing
        let result = proof.verify_dleq(a);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::MissingDleqProof));
    }

    /// Tests that BlindSignature::verify_dleq correctly rejects verification with wrong mint key.
    ///
    /// This test ensures that blind signature DLEQ verification properly validates the mint key.
    ///
    /// Mutant testing: Catches mutations that replace BlindSignature::verify_dleq with Ok(())
    /// or remove the verification logic.
    #[test]
    fn test_blind_signature_dleq_wrong_key() {
        let blinded_sig = r#"{"amount":8,"id":"00882760bfa2eb41","C_":"02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2","dleq":{"e":"9818e061ee51d5c8edc3342369a554998ff7b4381c8652d724cdf46429be73d9","s":"9818e061ee51d5c8edc3342369a554998ff7b4381c8652d724cdf46429be73da"}}"#;

        let blinded: BlindSignature = serde_json::from_str(blinded_sig).unwrap();

        // Wrong secret key - different from the one used to create the signature
        let wrong_key = MintSecretKey::from_hex(
            "0000000000000000000000000000000000000000000000000000000000000002",
        )
        .unwrap();

        let blinded_secret = DhkePoint::from_hex_any_curve(
            "02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2",
        )
        .unwrap();

        // Verification should fail with wrong key
        assert!(blinded
            .verify_dleq(wrong_key.public_key(), blinded_secret)
            .is_err());
    }

    /// Tests that BlindSignature::verify_dleq correctly rejects verification with tampered DLEQ data.
    ///
    /// This test ensures that tampering with the 'e' or 's' values in the DLEQ proof
    /// causes verification to fail.
    ///
    /// Mutant testing: Catches mutations that replace verify_dleq with Ok(()) or
    /// weaken the cryptographic checks.
    #[test]
    fn test_blind_signature_dleq_tampered() {
        // Tampered DLEQ data - 'e' and 's' values have been modified to wrong (but valid) values
        let tampered_sig = r#"{"amount":8,"id":"00882760bfa2eb41","C_":"02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2","dleq":{"e":"0000000000000000000000000000000000000000000000000000000000000001","s":"0000000000000000000000000000000000000000000000000000000000000002"}}"#;

        let blinded: BlindSignature = serde_json::from_str(tampered_sig).unwrap();

        let secret_key = MintSecretKey::from_hex(
            "0000000000000000000000000000000000000000000000000000000000000001",
        )
        .unwrap();

        let blinded_secret = DhkePoint::from_hex_any_curve(
            "02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2",
        )
        .unwrap();

        // Verification should fail with tampered data
        assert!(blinded
            .verify_dleq(secret_key.public_key(), blinded_secret)
            .is_err());
    }

    /// Tests that BlindSignature::add_dleq_proof properly generates DLEQ data.
    ///
    /// This test ensures that add_dleq_proof actually adds the DLEQ proof and doesn't
    /// just return Ok(()) without doing anything.
    ///
    /// Mutant testing: Catches mutations that replace add_dleq_proof with Ok(())
    /// without actually adding the proof.
    #[test]
    fn test_add_dleq_proof() {
        use crate::nuts::nut02::Id;

        let secret_key = MintSecretKey::from_hex(
            "0000000000000000000000000000000000000000000000000000000000000001",
        )
        .unwrap();

        let blinded_message = DhkePoint::from_hex_any_curve(
            "02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2",
        )
        .unwrap();

        let blinded_signature = DhkePoint::from_hex_any_curve(
            "02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2",
        )
        .unwrap();

        let mut blind_sig = BlindSignature {
            amount: Amount::from(1),
            keyset_id: Id::from_str("00882760bfa2eb41").unwrap(),
            c: blinded_signature,
            dleq: None,
        };

        // Initially, DLEQ should be None
        assert!(blind_sig.dleq.is_none());

        // Add DLEQ proof
        blind_sig
            .add_dleq_proof(&blinded_message, &secret_key)
            .unwrap();

        // After adding, DLEQ should be Some
        assert!(blind_sig.dleq.is_some());

        // Verify the added DLEQ is valid
        assert!(blind_sig
            .verify_dleq(secret_key.public_key(), blinded_message)
            .is_ok());
    }

    #[test]
    fn test_v3_blind_signature_omits_dleq() {
        use crate::nuts::nut02::{Id, KeySetVersion};

        let keyset_id =
            Id::from_bytes(&[vec![KeySetVersion::Version02.to_byte()], vec![1; 32]].concat())
                .expect("valid v3 keyset id");
        let blinded_message =
            crate::nuts::nut01::BlsG1PublicKey::hash_to_curve(b"blinded message").into();
        let mint_secretkey = MintSecretKey::bls_from_slice(&[7u8; 32]).unwrap();
        let blinded_signature = crate::dhke::sign_message(&mint_secretkey, &blinded_message)
            .expect("sign blinded message");

        let blind_sig = BlindSignature::new(
            Amount::from(1),
            blinded_signature,
            keyset_id,
            &blinded_message,
            &mint_secretkey,
        )
        .expect("blind signature");

        assert!(blind_sig.dleq.is_none());
    }

    fn v3_keyset_id() -> Id {
        let mut bytes = [0u8; 33];
        bytes[0] = KeySetVersion::Version02.to_byte();
        Id::from_bytes(&bytes).expect("v3 id")
    }

    /// Sign a secret with `mint_key` through the full blind-sign-unblind flow,
    /// returning the blind signature, its blinded message and the final proof.
    ///
    /// Pre-v3 keysets sign `message` as the secret; v3 keysets sign a fresh
    /// point secret, as v3 secrets must be points.
    fn signed(
        mint_key: &MintSecretKey,
        keyset_id: Id,
        message: &str,
    ) -> (BlindSignature, DhkePoint, Proof) {
        use std::collections::BTreeMap;

        use crate::dhke::{blind_secret, construct_proofs, sign_message};
        use crate::nuts::Keys;
        use crate::secret::Secret;

        let secret = match keyset_id.get_version() {
            KeySetVersion::Version02 => Secret::generate_v3().0,
            _ => Secret::new(message),
        };
        let (blinded, r) = blind_secret(&secret, None, keyset_id.get_version()).expect("blind");
        let c_ = sign_message(mint_key, &blinded).expect("sign");
        let blind_signature =
            BlindSignature::new(Amount::ONE, c_, keyset_id, &blinded, mint_key).expect("sign");
        let keys = Keys::new(BTreeMap::from([(Amount::ONE, mint_key.public_key())]));
        let proof = construct_proofs(vec![blind_signature.clone()], vec![r], vec![secret], &keys)
            .expect("construct")
            .remove(0);
        (blind_signature, blinded, proof)
    }

    fn some_dleq() -> ProofDleq {
        ProofDleq::new(
            SecretKey::generate(),
            SecretKey::generate(),
            SecretKey::generate().into(),
        )
    }

    #[test]
    fn verify_blind_signatures_checks_legacy_and_batched_v3_signatures() {
        let legacy_key = MintSecretKey::generate();
        let bls_key = MintSecretKey::generate_bls().expect("randomness");
        let legacy_id = Id::from_str("009a1f293253e41e").unwrap();
        let (legacy, legacy_b, _) = signed(&legacy_key, legacy_id, "legacy");
        let (v3_a, v3_a_b, _) = signed(&bls_key, v3_keyset_id(), "v3 a");
        let (v3_b, v3_b_b, _) = signed(&bls_key, v3_keyset_id(), "v3 b");
        assert!(legacy.dleq.is_some());

        let keys = [
            legacy_key.public_key(),
            bls_key.public_key(),
            bls_key.public_key(),
        ];
        let blinded = [legacy_b, v3_a_b, v3_b_b];
        let check = |signatures: [&BlindSignature; 3], policy| {
            verify_blind_signatures(
                signatures
                    .into_iter()
                    .zip(keys)
                    .zip(blinded)
                    .map(|((signature, key), blinded)| (signature, key, blinded)),
                policy,
            )
        };
        for policy in [LegacyDleq::Optional, LegacyDleq::Required] {
            check([&legacy, &v3_a, &v3_b], policy).expect("valid mixed signatures");
        }
        verify_blind_signatures([], LegacyDleq::Required).expect("nothing to verify");

        // Swapping two v3 signatures keeps every point valid but breaks the batch.
        assert!(check([&legacy, &v3_b, &v3_a], LegacyDleq::Optional).is_err());

        // A legacy signature without its DLEQ proof follows the policy.
        let mut bare_legacy = legacy.clone();
        bare_legacy.dleq = None;
        check([&bare_legacy, &v3_a, &v3_b], LegacyDleq::Optional).expect("optional dleq");
        assert!(matches!(
            check([&bare_legacy, &v3_a, &v3_b], LegacyDleq::Required),
            Err(Error::MissingDleqProof)
        ));

        // A v3 signature carrying a DLEQ proof is malformed.
        let mut v3_with_dleq = v3_a.clone();
        v3_with_dleq.dleq = legacy.dleq.clone();
        assert!(matches!(
            check([&legacy, &v3_with_dleq, &v3_b], LegacyDleq::Optional),
            Err(Error::UnexpectedDleqProof)
        ));
    }

    #[test]
    fn verify_proof_signatures_checks_legacy_and_batched_v3_proofs() {
        let legacy_key = MintSecretKey::generate();
        let bls_key = MintSecretKey::generate_bls().expect("randomness");
        let legacy_id = Id::from_str("009a1f293253e41e").unwrap();
        let (_, _, legacy) = signed(&legacy_key, legacy_id, "legacy");
        let (_, _, v3_a) = signed(&bls_key, v3_keyset_id(), "v3 a");
        let (_, _, v3_b) = signed(&bls_key, v3_keyset_id(), "v3 b");
        assert!(legacy.dleq.is_some());

        let keys = [
            legacy_key.public_key(),
            bls_key.public_key(),
            bls_key.public_key(),
        ];
        for policy in [LegacyDleq::Optional, LegacyDleq::Required] {
            verify_proof_signatures([&legacy, &v3_a, &v3_b].into_iter().zip(keys), policy)
                .expect("valid mixed proofs");
        }

        // Swapping two v3 signatures keeps every point valid but breaks the batch.
        let (mut swapped_a, mut swapped_b) = (v3_a.clone(), v3_b.clone());
        core::mem::swap(&mut swapped_a.c, &mut swapped_b.c);
        assert!(verify_proof_signatures(
            [&legacy, &swapped_a, &swapped_b].into_iter().zip(keys),
            LegacyDleq::Optional
        )
        .is_err());

        // A v3 proof under the wrong mint key is rejected.
        let other_key = MintSecretKey::generate_bls()
            .expect("randomness")
            .public_key();
        assert!(v3_a
            .verify_signature(other_key, LegacyDleq::Optional)
            .is_err());
    }

    #[test]
    fn legacy_dleq_policy_controls_missing_legacy_dleq() {
        let key = MintSecretKey::generate();
        let (_, _, mut proof) = signed(&key, Id::from_str("009a1f293253e41e").unwrap(), "p");
        proof
            .verify_signature(key.public_key(), LegacyDleq::Required)
            .unwrap();

        proof.dleq = None;
        assert!(proof.requires_signature_verification(LegacyDleq::Required));
        assert!(!proof.requires_signature_verification(LegacyDleq::Optional));
        proof
            .verify_signature(key.public_key(), LegacyDleq::Optional)
            .unwrap();
        assert!(matches!(
            proof.verify_signature(key.public_key(), LegacyDleq::Required),
            Err(Error::MissingDleqProof)
        ));
    }

    #[test]
    fn v3_signatures_and_proofs_reject_dleq() {
        let key = MintSecretKey::generate_bls().expect("randomness");
        let (mut blind_signature, blinded, mut proof) = signed(&key, v3_keyset_id(), "v3");
        assert!(blind_signature.dleq.is_none());
        assert!(proof.dleq.is_none());
        for policy in [LegacyDleq::Optional, LegacyDleq::Required] {
            assert!(proof.requires_signature_verification(policy));
            blind_signature
                .verify_signature(key.public_key(), blinded, policy)
                .expect("valid v3 blind signature");
        }

        proof.dleq = Some(some_dleq());
        assert!(matches!(
            proof.verify_signature(key.public_key(), LegacyDleq::Optional),
            Err(Error::UnexpectedDleqProof)
        ));

        let dleq = some_dleq();
        blind_signature.dleq = Some(BlindSignatureDleq {
            e: dleq.e,
            s: dleq.s,
        });
        assert!(matches!(
            blind_signature.verify_signature(key.public_key(), blinded, LegacyDleq::Optional),
            Err(Error::UnexpectedDleqProof)
        ));

        // Attaching the version's DLEQ removes a stray one from a v3 signature.
        blind_signature.add_dleq_proof(&blinded, &key).unwrap();
        assert!(blind_signature.dleq.is_none());
    }

    #[test]
    fn blind_signature_verification_follows_legacy_dleq_policy() {
        let key = MintSecretKey::generate();
        let id = Id::from_str("009a1f293253e41e").unwrap();
        let (mut blind_signature, blinded, _) = signed(&key, id, "legacy");
        for policy in [LegacyDleq::Optional, LegacyDleq::Required] {
            blind_signature
                .verify_signature(key.public_key(), blinded, policy)
                .expect("valid DLEQ");
        }
        let wrong_key = MintSecretKey::generate().public_key();
        assert!(blind_signature
            .verify_signature(wrong_key, blinded, LegacyDleq::Optional)
            .is_err());

        blind_signature.dleq = None;
        blind_signature
            .verify_signature(key.public_key(), blinded, LegacyDleq::Optional)
            .unwrap();
        assert!(matches!(
            blind_signature.verify_signature(key.public_key(), blinded, LegacyDleq::Required),
            Err(Error::MissingDleqProof)
        ));
    }
}
