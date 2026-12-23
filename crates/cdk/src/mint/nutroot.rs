//! The NUT-00 signing rule for v3 inputs, on the mint
//!
//! Every v3 proof input carries a nutroot witness satisfying its secret over
//! its input digest. Pre-v3 inputs keep the legacy NUT-10/11/14 rules.

use cdk_common::nut00::transaction::{Digest, Transaction, TransactionInput};
use cdk_common::nuts::nut02::KeySetVersion;
use cdk_common::nuts::nut10::nutroot::{
    verify_proof_input, NutrootWitness, MAX_V0_WITNESS_LEN, MAX_V1_WITNESS_LEN,
};
use cdk_common::nuts::{ProofId, Proofs};
use cdk_common::util::unix_time;
use cdk_common::work_pool::Admission;

use crate::{Error, Mint};

/// Most characters a key-path or version `0x00` v3 witness may have (NUT-10)
pub(crate) const MAX_V3_WITNESS_LEN: usize = MAX_V0_WITNESS_LEN;

/// Most characters a version `0x01` (SHRINCS) v3 witness may have (NUT-XX)
pub(crate) const MAX_V3_SHRINCS_WITNESS_LEN: usize = MAX_V1_WITNESS_LEN;

/// Check a serialized v3 witness against the version-appropriate length ceiling
///
/// Rejects anything above [`MAX_V3_SHRINCS_WITNESS_LEN`] before parsing.
/// Witnesses between [`MAX_V3_WITNESS_LEN`] and [`MAX_V3_SHRINCS_WITNESS_LEN`]
/// are accepted only when they parse as a version `0x01` (SHRINCS) leaf witness.
pub(crate) fn check_v3_witness_len(raw: &str) -> Result<(), Error> {
    if raw.len() > MAX_V3_SHRINCS_WITNESS_LEN {
        return Err(Error::ProofContentTooLarge {
            actual: raw.len(),
            max: MAX_V3_SHRINCS_WITNESS_LEN,
        });
    }
    if raw.len() > MAX_V3_WITNESS_LEN {
        let max = NutrootWitness::from_quote_signature(raw)
            .map(|w| w.max_witness_len())
            .unwrap_or(MAX_V3_WITNESS_LEN);
        if raw.len() > max {
            return Err(Error::ProofContentTooLarge {
                actual: raw.len(),
                max,
            });
        }
    }
    Ok(())
}

/// Whether any input is on a v3 keyset
pub(crate) fn has_v3_inputs(proofs: &Proofs) -> bool {
    proofs
        .iter()
        .any(|proof| proof.keyset_id.get_version() == KeySetVersion::Version02)
}

impl Mint {
    /// Verify every v3 proof input of `transaction`, built from `proofs` in
    /// order, and return each one's `(Y, input_digest)`
    ///
    /// Runs on the work pool. Callers verify before reserving anything, so a
    /// busy pool refuses with [`Error::Busy`] and the request can be retried.
    pub(crate) async fn verify_v3_proof_inputs(
        &self,
        transaction: Transaction,
        proofs: Proofs,
    ) -> Result<Vec<(ProofId, Digest)>, Error> {
        self.run_bounded(move || verify_v3_proof_inputs(&transaction, &proofs))
            .await?
    }

    /// Run a CPU-heavy check that precedes any state change on the work pool
    pub(crate) async fn run_bounded<T, F>(&self, job: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        #[cfg(test)]
        {
            if crate::test_helpers::mint::should_fail_for(crate::test_helpers::mint::WORK_POOL_BUSY)
            {
                return Err(Error::Busy);
            }
        }

        self.work_pool.run(Admission::Bounded, job).await
    }
}

/// Verify every v3 proof input of `transaction`, built from `proofs` in
/// order, and return each one's `(Y, input_digest)`
///
/// A v3 input with a DLEQ proof is malformed and rejected (NUT-00).
fn verify_v3_proof_inputs(
    transaction: &Transaction,
    proofs: &Proofs,
) -> Result<Vec<(ProofId, Digest)>, Error> {
    let now = unix_time();
    let mut digests = Vec::new();
    for (index, proof) in proofs.iter().enumerate() {
        if proof.keyset_id.get_version() != KeySetVersion::Version02 {
            continue;
        }
        if proof.dleq.is_some() {
            return Err(Error::NUT12(
                cdk_common::nuts::nut12::Error::UnexpectedDleqProof,
            ));
        }
        if let Some(witness) = proof.witness.as_ref().and_then(|w| w.as_nutroot()) {
            check_v3_witness_len(witness.as_str())?;
        }
        verify_proof_input(transaction, index, proof, now).map_err(|err| {
            tracing::debug!("v3 input {index} failed the signing rule: {err}");
            Error::SignatureMissingOrInvalid
        })?;
        let Some(TransactionInput::Proof { y, .. }) = transaction.inputs().get(index) else {
            return Err(Error::SignatureMissingOrInvalid);
        };
        digests.push((*y, transaction.input_digest(index)?));
    }
    Ok(digests)
}
