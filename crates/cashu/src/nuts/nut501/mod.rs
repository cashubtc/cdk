//! NUT-501 hybrid BLS12-381 and post-quantum blind signatures.
//!
//! A keyset commits to one PQ public key and a BLS public key per denomination.
//! Wallets retain the private issuance witness until they construct a transfer proof.

use core::fmt;

use bitcoin::base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use bitcoin::base64::Engine;
use bitcoin::hashes::{sha256, Hash};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use vole_mole_cashu as pq;

use super::nut01::{BlsG1PublicKey, BlsSecretKey};
use super::nut02::{append_frame, framed_keyset_preimage};
use crate::dhke::batch_verify_bls_messages;
use crate::util::hex;
use crate::{Amount, CurrencyUnit, KeySetVersion, Keys, PublicKey};

pub mod batch;
pub mod wire;

/// Mandatory NUT-501 cipher suite identifier.
pub const CIPHER_SUITE: &str = "HYBRID_BLS12_381_POMFRIT_UOV_128S";

/// Errors checking the two signatures or the data to which they are bound.
#[derive(Debug, Error)]
pub enum Error {
    /// Unknown hybrid suite (12004).
    #[error("unsupported hybrid cipher suite")]
    UnsupportedSuite,
    /// The keyset identifier, denomination or key material is inconsistent.
    #[error("invalid hybrid keyset")]
    Keyset,
    /// Invalid input encoding, proof size or coverage (10003).
    #[error("malformed hybrid proof or message")]
    Structure,
    /// The classical signature failed (10001).
    #[error("invalid BLS signature")]
    ClassicalSignature,
    /// The post-quantum signature failed (10002).
    #[error("invalid post-quantum signature")]
    PqSignature,
    /// Native backend error.
    #[error(transparent)]
    Backend(#[from] pq::Error),
    /// Invalid curve point or scalar.
    #[error(transparent)]
    Curve(#[from] super::nut01::Error),
}

/// A full 33-byte V4 keyset identifier. The leading byte is always 0x03.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeysetId([u8; 33]);

impl KeysetId {
    /// Parse the full binary ID used in commitments, recovery and CBOR.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let bytes: [u8; 33] = bytes.try_into().map_err(|_| Error::Keyset)?;
        if bytes[0] != 3 {
            return Err(Error::Keyset);
        }
        Ok(Self(bytes))
    }

    /// Full binary ID, including the version byte.
    pub fn as_bytes(&self) -> &[u8; 33] {
        &self.0
    }
}

impl Serialize for KeysetId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(self.0))
    }
}

impl<'de> Deserialize<'de> for KeysetId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::from_bytes(&wire::decode_fixed::<33, _>(d)?).map_err(serde::de::Error::custom)
    }
}

/// An authenticated keyset. Its expanded public key can be shared among verifiers.
pub struct Keyset {
    id: KeysetId,
    keys: Keys,
    pq: pq::PublicKey,
}

impl fmt::Debug for Keyset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Keyset")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Keyset {
    /// Compute the NUT-02 identifier from the full raw PQ key and BLS keys.
    pub fn derive_id(
        keys: &Keys,
        unit: &CurrencyUnit,
        fee: u64,
        pk: &[u8],
    ) -> Result<KeysetId, Error> {
        if pk.len() != pq::PUBLIC_KEY_BYTES || keys.is_empty() {
            return Err(Error::Keyset);
        }
        KeySetVersion::Version02
            .validate_unit(unit)
            .map_err(|_| Error::Keyset)?;
        for key in keys.values() {
            key.as_bls()?;
        }
        let mut preimage = framed_keyset_preimage(keys, unit, fee);
        append_frame(&mut preimage, CIPHER_SUITE.as_bytes());
        append_frame(&mut preimage, sha256::Hash::hash(pk).as_byte_array());
        let mut id = [3; 33];
        id[1..].copy_from_slice(sha256::Hash::hash(&preimage).as_byte_array());
        Ok(KeysetId(id))
    }

    /// Load a NUT-01 keyset, checking the suite, any NUT-02 cached hash and the ID.
    pub fn load(
        id: KeysetId,
        keys: Keys,
        unit: &CurrencyUnit,
        fee: u64,
        suite: &str,
        encoded_key: &str,
        expected_hash: Option<sha256::Hash>,
    ) -> Result<Self, Error> {
        if suite != CIPHER_SUITE {
            return Err(Error::UnsupportedSuite);
        }
        if encoded_key.len() > pq::PUBLIC_KEY_BYTES.div_ceil(3) * 4 {
            return Err(Error::Keyset);
        }
        let encoding = if encoded_key.ends_with('=') {
            URL_SAFE
        } else {
            URL_SAFE_NO_PAD
        };
        let pk = encoding.decode(encoded_key).map_err(|_| Error::Keyset)?;
        if Self::derive_id(&keys, unit, fee, &pk)? != id
            || expected_hash.is_some_and(|h| h != sha256::Hash::hash(&pk))
        {
            return Err(Error::Keyset);
        }
        Ok(Self {
            id,
            keys,
            pq: pq::PublicKey::from_bytes(&pk)?,
        })
    }

    /// The authenticated full identifier.
    pub fn id(&self) -> KeysetId {
        self.id
    }

    fn verify_classical(&self, note: &Note) -> Result<(), Error> {
        if note.id != self.id {
            return Err(Error::Keyset);
        }
        let pk = self.keys.amount_key(note.amount).ok_or(Error::Keyset)?;
        batch_verify_bls_messages(&[pk], &[note.c.into()], &[&note.secret.to_bytes()])
            .map_err(|_| Error::ClassicalSignature)
    }
}

/// A wallet output and its private blinding factors. Only the output is sent to the mint.
pub struct PendingOutput {
    output: wire::BlindedMessage,
    secret: PublicKey,
    r: BlsSecretKey,
    r_pq: zeroize::Zeroizing<[u8; 32]>,
}

impl fmt::Debug for PendingOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingOutput").finish_non_exhaustive()
    }
}

impl PendingOutput {
    /// Blind the same compressed Nutroot point under both schemes. Supply a fresh
    /// independent r_pq for each output, including zero-valued NUT-08 blanks.
    pub fn new(
        id: KeysetId,
        amount: Amount,
        secret: PublicKey,
        r: BlsSecretKey,
        r_pq: [u8; 32],
    ) -> Result<Self, Error> {
        let x = secret.to_bytes();
        let output = wire::BlindedMessage {
            id,
            amount,
            b: BlsG1PublicKey::hash_to_curve(&x).mul(&r),
            b_pq: pq::blind(&x, &r_pq)?,
        };
        Ok(Self {
            output,
            secret,
            r,
            r_pq: r_pq.into(),
        })
    }

    /// The two commitments to include in a mint, swap or change request.
    pub fn output(&self) -> &wire::BlindedMessage {
        &self.output
    }

    /// Verify both halves against the mint-approved amount before retaining a coin.
    pub fn finalize(
        self,
        keyset: &Keyset,
        promise: &wire::BlindSignature,
    ) -> Result<IssuedNote, Error> {
        if self.output.id != keyset.id
            || promise.id != keyset.id
            || (self.output.amount != Amount::ZERO && self.output.amount != promise.amount)
        {
            return Err(Error::Keyset);
        }
        let note = Note {
            id: keyset.id,
            amount: promise.amount,
            secret: self.secret,
            c: promise.c.mul(&self.r.invert()?),
        };
        keyset.verify_classical(&note)?;
        if !keyset.pq.verify_issuance(
            keyset.id.as_bytes(),
            note.amount.to_u64(),
            &self.output.b_pq,
            &promise.c_pq,
        )? {
            return Err(Error::PqSignature);
        }
        Ok(IssuedNote {
            note,
            r_pq: self.r_pq,
            signature: promise.c_pq.into(),
        })
    }
}

/// Sign the two commitments for an authorized denomination. For a NUT-08 blank,
/// the caller supplies the actual change denomination. Issuance must be recorded
/// by the mint transaction before the promise is returned to the wallet.
pub fn sign_output(
    output: &wire::BlindedMessage,
    amount: Amount,
    bls_key: &BlsSecretKey,
    pq_key: &pq::SecretKey,
) -> Result<wire::BlindSignature, Error> {
    if amount == Amount::ZERO || (output.amount != Amount::ZERO && output.amount != amount) {
        return Err(Error::Structure);
    }
    Ok(wire::BlindSignature {
        id: output.id,
        amount,
        c: output.b.mul(bls_key),
        c_pq: pq_key.sign(output.id.as_bytes(), amount.to_u64(), &output.b_pq)?,
    })
}

/// Public inputs shared by the BLS and PQ verifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Note {
    /// Full keyset ID.
    pub id: KeysetId,
    /// Signed denomination.
    pub amount: Amount,
    /// Compressed Nutroot secret.
    pub secret: PublicKey,
    /// Unblinded classical signature.
    pub c: BlsG1PublicKey,
}

impl Note {
    /// Proof state identifier shared by both halves of the hybrid coin.
    pub fn y(&self) -> super::nut01::ProofId {
        BlsG1PublicKey::hash_to_curve(&self.secret.to_bytes()).into()
    }
}

/// Verified wallet coin with its private issuance witness.
pub struct IssuedNote {
    note: Note,
    r_pq: zeroize::Zeroizing<[u8; 32]>,
    signature: zeroize::Zeroizing<[u8; 119]>,
}

impl fmt::Debug for IssuedNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedNote").finish_non_exhaustive()
    }
}

impl IssuedNote {
    /// Public inputs usable in a transfer.
    pub fn note(&self) -> Note {
        self.note
    }
}

/// Use an expanded keyset-level UOV secret across mint issuance calls.
pub use vole_mole_cashu::SecretKey as PqSecretKey;

#[cfg(test)]
mod tests;
