//! Ordered single-note and aggregate transfer proofs.
use vole_mole_cashu as pq;

use super::{Error, IssuedNote, Keyset, Note};

fn public<'a>(keyset: &'a Keyset, note: &Note) -> Result<pq::NotePublic<'a>, Error> {
    if note.id != keyset.id {
        return Err(Error::Keyset);
    }
    Ok(pq::NotePublic {
        key: &keyset.pq,
        keyset_id: *note.id.as_bytes(),
        amount: note.amount.to_u64(),
        secret: note.secret.to_bytes(),
    })
}

/// Create one randomized transfer proof over 1–16 wallet notes in the supplied order.
pub fn prove(notes: &[(&Keyset, &IssuedNote)]) -> Result<Vec<u8>, Error> {
    pq::proof_bytes(notes.len()).map_err(|_| Error::Structure)?;
    let witnesses = notes
        .iter()
        .map(|(ks, note)| {
            Ok(pq::NoteWitness {
                public: public(ks, &note.note)?,
                blinding: *note.r_pq,
                blind_signature: *note.signature,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(pq::prove(&witnesses)?)
}

/// Verify both signatures for each note covered by one standalone or aggregate proof.
pub fn verify(notes: &[(&Keyset, Note)], proof: &[u8]) -> Result<(), Error> {
    if pq::proof_bytes(notes.len()).ok() != Some(proof.len()) {
        return Err(Error::Structure);
    }
    let mut items = Vec::with_capacity(notes.len());
    for (keyset, note) in notes {
        keyset.verify_classical(note)?;
        items.push(public(keyset, note)?);
    }
    if !pq::verify(&items, proof)? {
        return Err(Error::PqSignature);
    }
    Ok(())
}

/// An aggregate in an indexed swap, melt or NUT-18 payment request.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PqBatchProof {
    /// Zero-based indices in proving order.
    pub indices: Vec<usize>,
    /// Decoded proof bytes, encoded as lowercase hex in JSON.
    #[serde(
        serialize_with = "super::wire::encode_proof",
        deserialize_with = "super::wire::decode_proof"
    )]
    pub proof: Vec<u8>,
}

/// Authentication data for an input at its position in a mixed transaction.
#[derive(Debug, Clone, Copy)]
pub enum Input<'a> {
    /// Input under a pre-V4 keyset. Its own protocol verifies the signature.
    Earlier,
    /// V4 input with a standalone proof, or covered by an indexed batch.
    Hybrid(&'a Keyset, Note, Option<&'a [u8]>),
}

/// Validate complete, disjoint coverage before any cryptographic work, then
/// verify both halves. Return the authenticating PQ proof digest at each V4
/// position for the Nutroot transaction transcript.
pub fn verify_inputs(
    inputs: &[Input<'_>],
    batches: Option<&[PqBatchProof]>,
) -> Result<Vec<Option<[u8; 32]>>, Error> {
    use bitcoin::hashes::{sha256, Hash};
    let mut digests = vec![None; inputs.len()];
    for (index, input) in inputs.iter().enumerate() {
        if let Input::Hybrid(_, _, Some(proof)) = input {
            if proof.len() != pq::proof_bytes(1)? {
                return Err(Error::Structure);
            }
            digests[index] = Some(sha256::Hash::hash(proof).to_byte_array());
        }
    }
    if let Some([]) = batches {
        return Err(Error::Structure);
    }
    let batches = batches.unwrap_or_default();
    for batch in batches {
        if pq::proof_bytes(batch.indices.len()).ok() != Some(batch.proof.len()) {
            return Err(Error::Structure);
        }
        let digest = sha256::Hash::hash(&batch.proof).to_byte_array();
        for &index in &batch.indices {
            if !matches!(inputs.get(index), Some(Input::Hybrid(_, _, None)))
                || digests[index].replace(digest).is_some()
            {
                return Err(Error::Structure);
            }
        }
    }
    if inputs
        .iter()
        .zip(&digests)
        .any(|(input, digest)| matches!(input, Input::Hybrid(..)) && digest.is_none())
    {
        return Err(Error::Structure);
    }
    for input in inputs {
        if let Input::Hybrid(keyset, note, Some(proof)) = input {
            verify(&[(*keyset, *note)], proof)?;
        }
    }
    for batch in batches {
        let notes = batch
            .indices
            .iter()
            .map(|&index| match inputs[index] {
                Input::Hybrid(keyset, note, None) => Ok((keyset, note)),
                _ => Err(Error::Structure),
            })
            .collect::<Result<Vec<_>, _>>()?;
        verify(&notes, &batch.proof)?;
    }
    Ok(digests)
}
