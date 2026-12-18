use std::collections::{HashMap, HashSet};

use cdk_common::nuts::nut01;
use cdk_common::nuts::nut02::KeySetVersion;
use cdk_common::nuts::nut17::MAX_CUSTOM_KIND_LEN;
use cdk_common::{
    database, Amount, BlindedMessage, CurrencyUnit, DhkePoint, Id, PaymentMethod, ProofId, Proofs,
    ProofsMethods, Witness,
};
use tracing::instrument;

use super::nutroot::MAX_V3_WITNESS_LEN;
use super::{Error, Mint};

/// Maximum allowed length in bytes for proof secret or witness content
const MAX_PROOF_CONTENT_LEN: usize = 2048;

/// Maximum allowed length in bytes for request fields (description, request, extra)
pub(crate) const MAX_REQUEST_FIELD_LEN: usize = 1024;

// Both custom quote kind suffixes (`_mint_quote` and `_melt_quote`) are 11 bytes.
const CUSTOM_QUOTE_KIND_SUFFIX_LEN: usize = "_mint_quote".len();
pub(crate) const MAX_CUSTOM_PAYMENT_METHOD_LEN: usize =
    MAX_CUSTOM_KIND_LEN - CUSTOM_QUOTE_KIND_SUFFIX_LEN;

/// Check a proof witness against the bound for its keyset version
///
/// A v3 witness is measured as received, against [`MAX_V3_WITNESS_LEN`];
/// any other witness is measured serialized, against
/// [`MAX_PROOF_CONTENT_LEN`].
fn check_witness_len(keyset_id: Id, witness: &Witness) -> Result<(), Error> {
    let (witness_len, max) = match witness.as_nutroot() {
        Some(raw) if keyset_id.get_version() == KeySetVersion::Version02 => {
            (raw.as_str().len(), MAX_V3_WITNESS_LEN)
        }
        _ => (serde_json::to_string(witness)?.len(), MAX_PROOF_CONTENT_LEN),
    };
    if witness_len > max {
        tracing::warn!(
            "Proof witness exceeds max content length: {} > {}",
            witness_len,
            max
        );
        return Err(Error::ProofContentTooLarge {
            actual: witness_len,
            max,
        });
    }
    Ok(())
}

pub(crate) fn validate_custom_payment_method(method: &PaymentMethod) -> Result<(), Error> {
    match method {
        PaymentMethod::Custom(method) if method.len() > MAX_CUSTOM_PAYMENT_METHOD_LEN => {
            Err(Error::RequestFieldTooLarge {
                field: "method".to_string(),
                actual: method.len(),
                max: MAX_CUSTOM_PAYMENT_METHOD_LEN,
            })
        }
        _ => Ok(()),
    }
}

/// Verification result with typed amount
///
/// Input verifications also carry the Y (`hash_to_curve(secret)`) of each
/// input proof. The Ys can only be set from the proofs themselves, via
/// [`Mint::verify_inputs`] or [`Verification::new`], so they are always in
/// input order.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct Verification {
    /// Verified amount with unit
    pub amount: Amount<CurrencyUnit>,
    ys: Vec<ProofId>,
    pub(super) foreign: super::delegation::redemption::ForeignKeysets,
}

impl Verification {
    /// Create an input verification, computing each input's Y in input order
    pub fn new(amount: Amount<CurrencyUnit>, inputs: &Proofs) -> Result<Self, Error> {
        Ok(Self {
            amount,
            ys: inputs.ys()?,
            foreign: Default::default(),
        })
    }

    pub(super) fn fees(
        &self,
        mint: &Mint,
        proofs: &Proofs,
    ) -> Result<crate::fees::ProofsFeeBreakdown, Error> {
        use super::delegation::redemption::proof_fees;
        let (foreign, native): (Vec<_>, Proofs) = proofs
            .iter()
            .cloned()
            .partition(|proof| self.foreign.contains_key(&proof.keyset_id));
        proof_fees(
            mint,
            &native,
            foreign
                .iter()
                .map(|proof| (proof.keyset_id, self.foreign[&proof.keyset_id].fee_ppk())),
        )
    }

    /// Y values of the verified inputs, in input order. Empty for outputs.
    pub fn ys(&self) -> &[ProofId] {
        &self.ys
    }

    /// Build from Ys the caller has already computed from the inputs, in order
    pub(crate) fn from_parts(amount: Amount<CurrencyUnit>, ys: Vec<ProofId>) -> Self {
        Self {
            amount,
            ys,
            foreign: Default::default(),
        }
    }

    /// Split into the amount and the input Ys
    pub(crate) fn into_parts(self) -> (Amount<CurrencyUnit>, Vec<ProofId>) {
        (self.amount, self.ys)
    }
}

impl Mint {
    /// Verify that the inputs to the transaction are unique
    ///
    /// Takes the precomputed Y values of the inputs (see [`ProofsMethods::ys`]).
    /// Inputs are compared by their curve-specific `Y`, as spent state is. The
    /// same secret on a secp256k1 and a BLS12-381 keyset counts as two
    /// distinct inputs; see [`ProofId`].
    #[instrument(skip_all)]
    pub fn check_inputs_unique(ys: &[ProofId]) -> Result<(), Error> {
        if ys.iter().collect::<HashSet<_>>().len() != ys.len() {
            tracing::debug!("Transaction attempted with duplicate inputs");
            return Err(Error::DuplicateInputs);
        }

        Ok(())
    }

    /// Verify that the outputs to are unique
    #[instrument(skip_all)]
    pub fn check_outputs_unique(outputs: &[BlindedMessage]) -> Result<(), Error> {
        let output_count = outputs.len();

        if outputs
            .iter()
            .map(|o| &o.blinded_secret)
            .collect::<HashSet<&DhkePoint>>()
            .len()
            .ne(&output_count)
        {
            tracing::debug!("Transaction attempted with duplicate outputs");
            return Err(Error::DuplicateOutputs);
        }

        Ok(())
    }

    /// Map an error from storing a request's blinded messages
    ///
    /// Duplicates within one request are rejected by
    /// [`Mint::check_outputs_unique`] before the outputs are stored, so a
    /// duplicate reported by the database means an earlier request already
    /// used these outputs. Signed outputs are NUT-00 error 11003, outputs that
    /// request reserved but has not signed yet are 11004.
    pub(crate) fn map_add_blinded_messages_error(err: database::Error) -> Error {
        match err {
            database::Error::Duplicate => Error::BlindedMessageAlreadySigned,
            database::Error::BlindedMessagePending => Error::OutputsPending,
            err => err.into(),
        }
    }

    /// Whether every active, non-expired keyset for `unit` is v3 (`Version02`).
    pub(crate) fn unit_only_active_v3(&self, unit: &CurrencyUnit) -> bool {
        let keysets = self.keysets.load();
        let mut active_versions = keysets
            .iter()
            .filter(|keyset| keyset.active && !keyset.is_expired() && &keyset.unit == unit)
            .map(|keyset| keyset.id.get_version());
        active_versions.next() == Some(KeySetVersion::Version02)
            && active_versions.all(|version| version == KeySetVersion::Version02)
    }

    /// Verify output keyset
    ///
    /// Checks that the outputs are all of the same unit, the keyset is active,
    /// and each blinded message is on the curve its keyset version signs over.
    #[instrument(skip_all)]
    pub fn verify_outputs_keyset(&self, outputs: &[BlindedMessage]) -> Result<CurrencyUnit, Error> {
        self.verify_outputs_keyset_with_policy(outputs, false)
    }

    /// Verify output keysets, optionally allowing non-expired pre-v3 keysets
    /// when a unit has rotated to v3 so pre-rotation unlocked mint quotes keep
    /// a redemption path.
    pub(crate) fn verify_outputs_keyset_with_policy(
        &self,
        outputs: &[BlindedMessage],
        allow_inactive_pre_v3_when_v3_only: bool,
    ) -> Result<CurrencyUnit, Error> {
        let mut keyset_units = HashSet::new();

        let output_keyset_ids: HashSet<Id> = outputs.iter().map(|p| p.keyset_id).collect();

        for id in &output_keyset_ids {
            match self.get_keyset_info(id) {
                Some(keyset) => {
                    if !keyset.active {
                        let legacy_redemption = allow_inactive_pre_v3_when_v3_only
                            && keyset.id.get_version() != KeySetVersion::Version02
                            && self.unit_only_active_v3(&keyset.unit);
                        if !legacy_redemption {
                            tracing::debug!(
                                "Transaction attempted with inactive keyset in outputs: {}.",
                                id
                            );
                            return Err(Error::InactiveKeyset);
                        }
                    }
                    if keyset.is_expired() {
                        tracing::debug!(
                            "Transaction attempted with expired keyset in outputs: {}.",
                            id
                        );
                        return Err(Error::ExpiredKeyset);
                    }
                    keyset_units.insert(keyset.unit);
                }
                None => {
                    tracing::debug!(
                        "Transaction attempted with unknown keyset in outputs: {}.",
                        id
                    );
                    return Err(Error::UnknownKeySet);
                }
            }
        }

        // Only interpret the point kind after establishing that every referenced
        // keyset exists. This keeps unknown-keyset handling independent of point
        // validation and avoids doing version-selected crypto work prematurely.
        for output in outputs {
            if !output
                .blinded_secret
                .is_for_version(output.keyset_id.get_version())
            {
                tracing::debug!(
                    "Transaction attempted with an output on the wrong curve for keyset {}.",
                    output.keyset_id
                );
                return Err(Error::NUT01(nut01::Error::WrongKeyKind));
            }
        }

        // Check that all proofs are the same unit
        // in the future it maybe possible to support multiple units but unsupported for
        // now
        if keyset_units.len() != 1 {
            tracing::debug!(
                "Transaction attempted with multiple units in outputs: {:?}.",
                keyset_units
            );
            return Err(Error::MultipleUnits);
        }

        keyset_units.into_iter().next().ok_or(Error::Internal)
    }

    /// Verify input keyset
    ///
    /// Checks that the inputs are all of the same unit
    #[instrument(skip_all)]
    pub async fn verify_inputs_keyset(&self, inputs: &Proofs) -> Result<CurrencyUnit, Error> {
        let mut keyset_units = HashSet::new();

        let inputs_keyset_ids: HashSet<Id> = inputs.iter().map(|p| p.keyset_id).collect();

        for id in &inputs_keyset_ids {
            match self.get_keyset_info(id) {
                Some(keyset) => {
                    if keyset.is_expired() {
                        tracing::debug!(
                            "Transaction attempted with expired keyset in inputs: {}.",
                            id
                        );
                        return Err(Error::ExpiredKeyset);
                    }
                    keyset_units.insert(keyset.unit);
                }
                None => {
                    tracing::debug!(
                        "Transaction attempted with unknown keyset in inputs: {}.",
                        id
                    );
                    return Err(Error::UnknownKeySet);
                }
            }
        }

        // Check that all proofs are the same unit
        // in the future it maybe possible to support multiple units but unsupported for
        // now
        if keyset_units.len() != 1 {
            tracing::debug!(
                "Transaction attempted with multiple units in inputs: {:?}.",
                keyset_units
            );
            return Err(Error::MultipleUnits);
        }

        keyset_units.into_iter().next().ok_or(Error::Internal)
    }

    /// Verifies outputs
    ///
    /// Checks outputs are unique, of the same unit and not signed before.
    /// Returns an error if outputs are empty - callers should guard against
    /// empty outputs before calling this function.
    #[instrument(skip_all)]
    pub fn verify_outputs(&self, outputs: &[BlindedMessage]) -> Result<Verification, Error> {
        self.verify_outputs_with_policy(outputs, false)
    }

    pub(crate) fn verify_outputs_with_policy(
        &self,
        outputs: &[BlindedMessage],
        allow_inactive_pre_v3_when_v3_only: bool,
    ) -> Result<Verification, Error> {
        if outputs.is_empty() {
            tracing::debug!("verify_outputs called with empty outputs");
            return Err(Error::TransactionUnbalanced(0, 0, 0));
        }

        // Check max outputs limit
        let outputs_count = outputs.len();
        if outputs_count > self.max_outputs {
            tracing::warn!(
                "Mint request exceeds max outputs limit: {} > {}",
                outputs_count,
                self.max_outputs
            );
            return Err(Error::MaxOutputsExceeded {
                actual: outputs_count,
                max: self.max_outputs,
            });
        }

        Mint::check_outputs_unique(outputs)?;

        let unit =
            self.verify_outputs_keyset_with_policy(outputs, allow_inactive_pre_v3_when_v3_only)?;

        let amount = Amount::try_sum(outputs.iter().map(|o| o.amount))?.with_unit(unit);

        Ok(Verification::from_parts(amount, Vec::new()))
    }

    /// Verifies inputs
    ///
    /// Checks that inputs are unique and of the same unit.
    /// The returned [`Verification::ys`] holds each input's Y in input order.
    /// **NOTE: This does not check if inputs have been spent
    #[instrument(skip_all)]
    pub async fn verify_inputs(&self, inputs: &Proofs) -> Result<Verification, Error> {
        // Check max inputs limit
        let inputs_count = inputs.len();
        if inputs_count > self.max_inputs {
            tracing::warn!(
                "Melt request exceeds max inputs limit: {} > {}",
                inputs_count,
                self.max_inputs
            );
            return Err(Error::MaxInputsExceeded {
                actual: inputs_count,
                max: self.max_inputs,
            });
        }

        // Check proof content lengths (secret and witness) are within limits
        for proof in inputs {
            // NUT-00: a v3 proof carrying a DLEQ proof is malformed.
            proof.ensure_dleq_allowed()?;

            let secret_len = proof.secret.len();
            if secret_len > MAX_PROOF_CONTENT_LEN {
                tracing::warn!(
                    "Proof secret exceeds max content length: {} > {}",
                    secret_len,
                    MAX_PROOF_CONTENT_LEN
                );
                return Err(Error::ProofContentTooLarge {
                    actual: secret_len,
                    max: MAX_PROOF_CONTENT_LEN,
                });
            }

            if let Some(witness) = &proof.witness {
                check_witness_len(proof.keyset_id, witness)?;
            }
        }

        let mut foreign = HashMap::new();
        let mut unit = None;
        for id in inputs
            .iter()
            .map(|proof| proof.keyset_id)
            .collect::<HashSet<_>>()
        {
            let current = match self.get_keyset_info(&id) {
                Some(keyset) if !keyset.is_expired() => keyset.unit.clone(),
                Some(_) => return Err(Error::ExpiredKeyset),
                None if id.get_version() == KeySetVersion::Version02 => {
                    let (issuer, keyset) = self.delegated_keyset(id).await?;
                    let unit = keyset.unit.clone();
                    foreign.insert(id, (issuer, keyset));
                    unit
                }
                None => return Err(Error::UnknownKeySet),
            };
            if unit.as_ref().is_some_and(|unit| *unit != current) {
                return Err(Error::MultipleUnits);
            }
            unit = Some(current);
        }
        let unit = unit.ok_or(Error::MultipleUnits)?;

        if unit == CurrencyUnit::Auth {
            return Err(Error::UnsupportedUnit);
        }

        // Fast O(N) duplicate pre-check before touching the signatory work pool:
        // avoids curve hashing on Tokio workers while still rejecting obvious
        // duplicate secrets early.
        let mut seen_secrets = HashSet::with_capacity(inputs_count);
        for proof in inputs {
            let issuer = foreign.get(&proof.keyset_id).map(|(issuer, _)| issuer);
            if !seen_secrets.insert((
                issuer,
                proof.keyset_id.get_version() == KeySetVersion::Version02,
                &proof.secret,
            )) {
                tracing::debug!("Transaction attempted with duplicate inputs");
                return Err(Error::DuplicateInputs);
            }
        }

        let amount = inputs.total_amount()?.with_unit(unit);
        if !foreign.is_empty() {
            let (ys, foreign) = self.verify_recovery_inputs(inputs, foreign).await?;
            return Ok(Verification {
                amount,
                ys,
                foreign,
            });
        }

        // Compute Ys once inside the signatory's bounded work pool while
        // verifying signatures, keeping BLS hash_to_curve off Tokio workers
        // and gated by admission control.
        let ys = self.verify_proofs(inputs.clone()).await?;
        Mint::check_inputs_unique(&ys)?;

        Ok(Verification::from_parts(amount, ys))
    }

    /// Verify that inputs and outputs are valid and balanced
    #[instrument(skip_all)]
    pub async fn verify_transaction_balanced(
        &self,
        input_verification: Verification,
        output_verification: Verification,
        inputs: &Proofs,
    ) -> Result<(), Error> {
        self.verify_amounts_balanced(
            &input_verification.amount,
            &output_verification.amount,
            input_verification.fees(self, inputs)?,
        )?;
        Ok(())
    }

    pub(super) fn verify_amounts_balanced(
        &self,
        input_amount: &Amount<CurrencyUnit>,
        output_amount: &Amount<CurrencyUnit>,
        fee_breakdown: crate::fees::ProofsFeeBreakdown,
    ) -> Result<crate::fees::ProofsFeeBreakdown, Error> {
        // Units are now embedded in the typed amounts - check they match
        if output_amount.unit() != input_amount.unit() {
            tracing::debug!(
                "Output unit {:?} does not match input unit {:?}",
                output_amount.unit(),
                input_amount.unit()
            );
            return Err(Error::UnitMismatch);
        }

        // Check amounts are balanced (inputs = outputs + fee)
        let fee_typed = fee_breakdown.total.with_unit(input_amount.unit().clone());
        let expected_output = input_amount.checked_sub(&fee_typed)?;

        if output_amount != &expected_output {
            return Err(Error::TransactionUnbalanced(
                input_amount.value(),
                output_amount.value(),
                fee_breakdown.total.into(),
            ));
        }

        Ok(fee_breakdown)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cdk_common::nuts::nut01::BlsG1PublicKey;
    use cdk_common::nuts::nut02::KeySetVersion;
    use cdk_common::secret::Secret;
    use cdk_common::work_pool::Admission;
    use cdk_common::{Amount, BlindSignature, BlindedMessage, CurrencyUnit, Proof, ProofId};
    use cdk_signatory::db_signatory::DbSignatory;
    use cdk_signatory::signatory::{
        ReconstructDleqArguments, RotateKeyArguments, Signatory, SignatoryKeySet, SignatoryKeysets,
    };
    use tokio::sync::watch;

    use super::*;
    use crate::mint::MintBuilder;

    struct BusyVerifySignatory {
        inner: Arc<DbSignatory>,
    }

    #[async_trait::async_trait]
    impl Signatory for BusyVerifySignatory {
        fn name(&self) -> String {
            self.inner.name()
        }

        async fn blind_sign(
            &self,
            blinded_messages: Vec<BlindedMessage>,
            admission: Admission,
        ) -> Result<Vec<BlindSignature>, Error> {
            self.inner.blind_sign(blinded_messages, admission).await
        }

        async fn verify_proofs(&self, _proofs: Vec<Proof>) -> Result<Vec<ProofId>, Error> {
            Err(Error::Busy)
        }

        async fn keysets(&self) -> Result<SignatoryKeysets, Error> {
            self.inner.keysets().await
        }

        async fn subscribe_keysets(&self) -> Result<watch::Receiver<SignatoryKeysets>, Error> {
            self.inner.subscribe_keysets().await
        }

        async fn rotate_keyset(&self, args: RotateKeyArguments) -> Result<SignatoryKeySet, Error> {
            self.inner.rotate_keyset(args).await
        }

        async fn reconstruct_dleq(
            &self,
            args: Vec<ReconstructDleqArguments>,
        ) -> Result<Vec<BlindSignature>, Error> {
            self.inner.reconstruct_dleq(args).await
        }
    }

    #[tokio::test]
    async fn verify_inputs_hits_signatory_admission_before_hashing_v3_secrets() {
        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let signatory = Arc::new(
            DbSignatory::new(
                db.clone(),
                b"verify-inputs-busy-test-seed",
                Default::default(),
                Default::default(),
            )
            .await
            .unwrap(),
        );
        let v3_keyset = signatory
            .rotate_keyset(RotateKeyArguments {
                unit: CurrencyUnit::Sat,
                amounts: vec![1],
                input_fee_ppk: 0,
                keyset_id_type: KeySetVersion::Version02,
                final_expiry: None,
            })
            .await
            .unwrap();

        let mint = MintBuilder::new(db)
            .build_with_signatory(Arc::new(BusyVerifySignatory { inner: signatory }))
            .await
            .unwrap();

        // Using a secret that fails `proof.y()` (not a compressed point) proves
        // `verify_inputs` does not hash secrets before signatory admission:
        // hashing first would fail with `InvalidV3Secret` instead of `Busy`.
        let proof = Proof::new(
            Amount::from(1),
            v3_keyset.id,
            Secret::new("not-a-v3-point"),
            BlsG1PublicKey::hash_to_curve(b"sig"),
        );

        let err = mint
            .verify_inputs(&vec![proof.clone()])
            .await
            .expect_err("busy signatory must refuse before hashing");
        assert!(
            matches!(err, Error::Busy),
            "expected Error::Busy before hashing v3 secrets, got {err:?}"
        );

        // Obvious duplicates are still rejected cheaply before hitting the signatory.
        let dup_err = mint
            .verify_inputs(&vec![proof.clone(), proof])
            .await
            .expect_err("duplicate secrets must be rejected before signatory");
        assert!(
            matches!(dup_err, Error::DuplicateInputs),
            "expected Error::DuplicateInputs, got {dup_err:?}"
        );
    }
}
