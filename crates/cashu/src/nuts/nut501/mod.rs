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

/// Expanded PQ public key shared across the denominations of a V4 keyset.
pub(crate) struct PublicMaterial {
    encoded: String,
    hash: sha256::Hash,
    key: pq::PublicKey,
}

impl PublicMaterial {
    fn from_bytes(raw: &[u8]) -> Result<Self, Error> {
        Ok(Self {
            key: pq::PublicKey::from_bytes(raw)?,
            hash: sha256::Hash::hash(raw),
            encoded: URL_SAFE_NO_PAD.encode(raw),
        })
    }
    pub(crate) fn decode(suite: &str, encoded: &str) -> Result<Self, Error> {
        if suite != CIPHER_SUITE {
            return Err(Error::UnsupportedSuite);
        }
        if encoded.len() > pq::PUBLIC_KEY_BYTES.div_ceil(3) * 4 {
            return Err(Error::Keyset);
        }
        let encoding = if encoded.ends_with('=') {
            URL_SAFE
        } else {
            URL_SAFE_NO_PAD
        };
        let bytes = encoding.decode(encoded).map_err(|_| Error::Keyset)?;
        Self::from_bytes(&bytes)
    }
}

impl fmt::Debug for PublicMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublicMaterial")
            .field("hash", &self.hash)
            .finish_non_exhaustive()
    }
}
impl PartialEq for PublicMaterial {
    fn eq(&self, other: &Self) -> bool {
        self.encoded == other.encoded
    }
}
impl Eq for PublicMaterial {}

pub(crate) struct MintMaterial {
    pub(crate) public: std::sync::Arc<PublicMaterial>,
    secret: pq::SecretKey,
}

impl MintMaterial {
    pub(crate) fn from_seed(seed: &[u8; 32]) -> Result<Self, Error> {
        let secret = pq::SecretKey::from_seed(seed)?;
        let public = std::sync::Arc::new(PublicMaterial::from_bytes(&secret.public_key_bytes()?)?);
        Ok(Self { public, secret })
    }
}

impl fmt::Debug for MintMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MintMaterial")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}
impl PartialEq for MintMaterial {
    fn eq(&self, other: &Self) -> bool {
        self.public == other.public
    }
}
impl Eq for MintMaterial {}

impl Keys {
    /// The advertised PQ key and its authenticated digest, if present.
    pub fn hybrid_public_key(&self) -> Option<(&str, sha256::Hash)> {
        self.1.as_ref().map(|p| (p.encoded.as_str(), p.hash))
    }

    /// Attach the key advertised by NUT-01. Verify its ID with NUT-02 before use.
    pub fn with_hybrid_key(mut self, suite: &str, encoded: &str) -> Result<Self, Error> {
        self.1 = Some(std::sync::Arc::new(PublicMaterial::decode(suite, encoded)?));
        Ok(self)
    }
}
/// An authenticated keyset. Its expanded public key can be shared among verifiers.
pub struct Keyset {
    id: KeysetId,
    keys: Keys,
    pq: std::sync::Arc<PublicMaterial>,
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
        if pk.len() != pq::PUBLIC_KEY_BYTES {
            return Err(Error::Keyset);
        }
        Self::id_for_hash(keys, unit, fee, sha256::Hash::hash(pk))
    }

    pub(crate) fn id_for_hash(
        keys: &Keys,
        unit: &CurrencyUnit,
        fee: u64,
        hash: sha256::Hash,
    ) -> Result<KeysetId, Error> {
        if keys.is_empty() || keys.contains_key(&Amount::ZERO) {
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
        append_frame(&mut preimage, hash.as_byte_array());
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
        let keys = keys.with_hybrid_key(suite, encoded_key)?;
        Self::from_keys(id, keys, unit, fee, expected_hash)
    }

    /// Authenticate a cached set of keys against its V4 identifier.
    pub fn from_keys(
        id: KeysetId,
        keys: Keys,
        unit: &CurrencyUnit,
        fee: u64,
        expected_hash: Option<sha256::Hash>,
    ) -> Result<Self, Error> {
        let pq = keys.1.clone().ok_or(Error::Keyset)?;
        if Self::id_for_hash(&keys, unit, fee, pq.hash)? != id
            || expected_hash.is_some_and(|h| h != pq.hash)
        {
            return Err(Error::Keyset);
        }
        Ok(Self { id, keys, pq })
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

/// Private independent PQ blinding factor, erased on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct PqBlinding(zeroize::Zeroizing<[u8; 32]>);
impl From<[u8; 32]> for PqBlinding {
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes.into())
    }
}
impl fmt::Debug for PqBlinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PqBlinding(..)")
    }
}
impl PqBlinding {
    pub(crate) fn bytes(&self) -> &[u8; 32] {
        &self.0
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
        if !keyset.pq.key.verify_issuance(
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

impl super::nut01::MintKeys {
    /// Sign both commitments for a V4 output with this keyset's private keys.
    pub fn sign_hybrid(
        &self,
        output: &super::nut00::BlindedMessage,
    ) -> Result<super::nut00::BlindSignature, Error> {
        let pq = self.1.as_ref().ok_or(Error::Keyset)?;
        let key = self
            .get(&output.amount)
            .ok_or(Error::Keyset)?
            .secret_key
            .as_bls()?;
        let id = KeysetId::from_bytes(&output.keyset_id.to_bytes())?;
        let b_pq = output.b_pq.as_ref().ok_or(Error::Structure)?.0;
        let signed = sign_output(
            &wire::BlindedMessage {
                amount: output.amount,
                id,
                b: output.blinded_secret.as_bls()?,
                b_pq,
            },
            output.amount,
            key,
            &pq.secret,
        )?;
        Ok(super::nut00::BlindSignature {
            issued_commitment: output.b_pq.clone(),
            amount: output.amount,
            keyset_id: output.keyset_id,
            c: signed.c.into(),
            dleq: None,
            c_pq: Some(super::nut00::pq::Bytes(signed.c_pq)),
        })
    }
}

impl Keys {
    /// Verify both signatures returned for a blinded output at its final denomination.
    pub fn verify_hybrid_promise(
        &self,
        sig: &super::BlindSignature,
        output: &super::BlindedMessage,
    ) -> Result<(), Error> {
        if sig.keyset_id != output.keyset_id
            || sig.dleq.is_some()
            || (output.amount != Amount::ZERO && output.amount != sig.amount)
        {
            return Err(Error::Structure);
        }
        let keyset = self.hybrid_keyset(sig.keyset_id)?;
        let key = self.amount_key(sig.amount).ok_or(Error::Keyset)?;
        crate::dhke::batch_verify_bls_blind_signatures(&[key], &[sig.c], &[output.blinded_secret])
            .map_err(|_| Error::ClassicalSignature)?;
        if !keyset.pq.key.verify_issuance(
            keyset.id.as_bytes(),
            sig.amount.to_u64(),
            &output.b_pq.as_ref().ok_or(Error::Structure)?.0,
            &sig.c_pq.as_ref().ok_or(Error::Structure)?.0,
        )? {
            return Err(Error::PqSignature);
        }
        Ok(())
    }

    /// Verify an individual transfer with this authenticated set of mint keys.
    pub fn verify_hybrid_transfer(&self, proof: &super::nut00::Proof) -> Result<(), Error> {
        if proof.keyset_id.get_version() != KeySetVersion::Version03 {
            return Err(Error::Keyset);
        }
        batch::verify_transfer_inputs(std::slice::from_ref(proof), |_| Some(self.clone()))
    }

    fn hybrid_keyset(&self, id: super::nut02::Id) -> Result<Keyset, Error> {
        Ok(Keyset {
            id: KeysetId::from_bytes(&id.to_bytes())?,
            keys: self.clone(),
            pq: self.1.clone().ok_or(Error::Keyset)?,
        })
    }

    fn open_hybrid_promise(
        &self,
        sig: &super::nut00::BlindSignature,
        r: &super::nut01::BlindingFactor,
        secret: &crate::secret::Secret,
    ) -> Result<(Keyset, IssuedNote), Error> {
        let super::nut01::BlindingFactor::Hybrid(r, r_pq) = r else {
            return Err(Error::Structure);
        };
        let ks = self.hybrid_keyset(sig.keyset_id)?;
        let pending = PendingOutput::new(
            ks.id,
            sig.amount,
            secret.v3_point().map_err(|_| Error::Structure)?,
            r.clone(),
            *r_pq.bytes(),
        )?;
        let note = pending.finalize(
            &ks,
            &wire::BlindSignature {
                id: ks.id,
                amount: sig.amount,
                c: sig.c.as_bls()?,
                c_pq: sig.c_pq.as_ref().ok_or(Error::Structure)?.0,
            },
        )?;
        Ok((ks, note))
    }

    /// Prove a selected, ordered set of outputs while the wallet still holds
    /// their blinding factors and blind signatures.
    pub fn prove_hybrid_outputs<'a>(
        &self,
        outputs: impl IntoIterator<
            Item = (
                &'a super::BlindSignature,
                &'a super::BlindingFactor,
                &'a crate::secret::Secret,
            ),
        >,
    ) -> Result<Vec<u8>, Error> {
        let notes = outputs
            .into_iter()
            .map(|(sig, r, secret)| self.open_hybrid_promise(sig, r, secret))
            .collect::<Result<Vec<_>, _>>()?;
        batch::prove(&notes.iter().map(|(k, n)| (k, n)).collect::<Vec<_>>())
    }

    pub(crate) fn finish_hybrid(
        &self,
        sig: &super::nut00::BlindSignature,
        r: &super::nut01::BlindingFactor,
        secret: &crate::secret::Secret,
    ) -> Result<super::nut00::pq::TransferProof, Error> {
        let (ks, note) = self.open_hybrid_promise(sig, r, secret)?;
        let proof = batch::prove(&[(&ks, &note)])?;
        super::nut00::pq::TransferProof::standalone(proof).map_err(|_| Error::Structure)
    }
}
/// Use an expanded keyset-level UOV secret across mint issuance calls.
pub use vole_mole_cashu::SecretKey as PqSecretKey;

#[cfg(test)]
mod tests;
