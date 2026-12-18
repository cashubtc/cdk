//! Verification and transactional admission of delegated proofs.

use std::collections::{BTreeMap, HashMap, HashSet};

use cdk_common::database::mint::{DynMintTransaction, Redemption, RedemptionInput};
use cdk_common::mint_url::MintUrl;
use cdk_common::nutxx::{
    DelegationCheckStateRequest, DelegationCheckStateResponse, DelegationProofState,
};
use cdk_common::{CurrencyUnit, Id, KeySet, ProofId, Proofs, State};
use uuid::Uuid;

use super::super::{firehose::proof_hash, Mint};
use crate::{fees, Error};

/// An issuer and its original recovered asset, with the value verified for admission.
#[derive(Debug)]
struct Authority {
    asset: String,
    capacity_msat: u64,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub(in crate::mint) struct ForeignKeyset {
    issuer: MintUrl,
    fee_ppk: u64,
}

pub(in crate::mint) type ForeignKeysets = BTreeMap<Id, ForeignKeyset>;

impl Mint {
    /// Read proof state within the issuer resolved by a full foreign keyset ID.
    pub async fn check_delegated_state(
        &self,
        request: DelegationCheckStateRequest,
    ) -> Result<DelegationCheckStateResponse, Error> {
        if request.ys.len() > self.max_inputs {
            return Err(Error::MaxInputsExceeded {
                actual: request.ys.len(),
                max: self.max_inputs,
            });
        }
        if self.get_keyset_info(&request.id).is_some() || request.ys.iter().any(|y| !y.is_v3()) {
            return Err(Error::DelegationKeyset);
        }
        let issuer = self
            .localstore
            .delegated_keyset_issuer(request.id)
            .await?
            .ok_or(Error::DelegationKeyset)?;
        let url = issuer.to_string();
        let hashes = request
            .ys
            .iter()
            .map(|y| proof_hash(&url, y))
            .collect::<Vec<_>>();
        let states = self.localstore.delegated_states(&issuer, &hashes).await?;
        if states.contains(&State::Unspent) {
            self.recovery_authority(&issuer).await?;
        }
        Ok(DelegationCheckStateResponse {
            states: request
                .ys
                .into_iter()
                .zip(states)
                .map(|(y, state)| DelegationProofState { y, state })
                .collect(),
        })
    }

    pub(in crate::mint) async fn verify_recovery_inputs(
        &self,
        inputs: &Proofs,
        keysets: HashMap<Id, (MintUrl, KeySet)>,
    ) -> Result<(Vec<ProofId>, ForeignKeysets), Error> {
        let mut local = Vec::new();
        let mut foreign = Vec::new();
        for (index, proof) in inputs.iter().enumerate() {
            match keysets.get(&proof.keyset_id) {
                Some((_, keyset)) => {
                    let key = keyset
                        .keys
                        .get(&proof.amount)
                        .copied()
                        .ok_or(cdk_common::dhke::Error::TokenNotVerified)?;
                    foreign.push((index, proof.clone(), key));
                }
                None => local.push((index, proof.clone())),
            }
        }
        let (indices, local): (Vec<_>, Proofs) = local.into_iter().unzip();
        let local = if local.is_empty() {
            Vec::new()
        } else {
            self.verify_proofs(local).await?
        };
        let mut verified = self
            .run_bounded(move || {
                cdk_common::nut12::verify_proof_signatures(
                    foreign.iter().map(|(_, proof, key)| (proof, *key)),
                    cdk_common::nut12::LegacyDleq::Optional,
                )
                .map_err(|_| cdk_common::dhke::Error::TokenNotVerified)?;
                foreign
                    .into_iter()
                    .map(|(index, proof, _)| Ok((index, proof.y()?)))
                    .collect::<Result<Vec<_>, Error>>()
            })
            .await??;
        verified.extend(indices.into_iter().zip(local));
        verified.sort_unstable_by_key(|(index, _)| *index);
        let mut seen = HashSet::new();
        let mut ys = Vec::with_capacity(verified.len());
        for (index, y) in verified {
            let issuer = keysets
                .get(&inputs[index].keyset_id)
                .map(|(issuer, _)| issuer);
            if !seen.insert((issuer, y)) {
                return Err(Error::DuplicateInputs);
            }
            ys.push(y);
        }
        let keysets = keysets
            .into_iter()
            .map(|(id, (issuer, keyset))| {
                (
                    id,
                    ForeignKeyset {
                        issuer,
                        fee_ppk: keyset.input_fee_ppk,
                    },
                )
            })
            .collect();
        Ok((ys, keysets))
    }

    pub(in crate::mint) async fn recovery_admission(
        &self,
        inputs: &Proofs,
        ys: &[ProofId],
        unit: &CurrencyUnit,
        foreign: &ForeignKeysets,
    ) -> Result<RecoveryAdmission, Error> {
        let mut grouped = BTreeMap::<MintUrl, Vec<RedemptionInput>>::new();
        let mut native = Proofs::new();
        let mut native_ys = Vec::new();
        for (proof, y) in inputs.iter().zip(ys) {
            if let Some(keyset) = foreign.get(&proof.keyset_id) {
                grouped
                    .entry(keyset.issuer.clone())
                    .or_default()
                    .push(RedemptionInput {
                        keyset_id: proof.keyset_id,
                        proof_hash: proof_hash(&keyset.issuer.to_string(), y),
                        amount_msat: proof
                            .amount
                            .with_unit(unit.clone())
                            .convert_to_ceil(&CurrencyUnit::Msat)?
                            .value(),
                        input_fee_ppk: keyset.fee_ppk,
                    });
            } else {
                native.push(proof.clone());
                native_ys.push(*y);
            }
        }

        let mut reservations = Vec::new();
        for (issuer, inputs) in grouped {
            let hashes = inputs
                .iter()
                .map(|input| input.proof_hash.clone())
                .collect::<Vec<_>>();
            let states = self.localstore.delegated_states(&issuer, &hashes).await?;
            if states.contains(&State::Spent) {
                return Err(Error::TokenAlreadySpent);
            }
            if states.contains(&State::Pending) {
                return Err(Error::TokenPending);
            }
            reservations.push((self.recovery_authority(&issuer).await?, issuer, inputs));
        }

        Ok(RecoveryAdmission {
            native,
            native_ys,
            reservations,
        })
    }

    async fn recovery_authority(&self, issuer: &MintUrl) -> Result<Authority, Error> {
        #[cfg(test)]
        if let Some((asset, capacity_msat)) = self
            .test_recovery_authority
            .read()
            .await
            .get(issuer)
            .cloned()
        {
            #[cfg(not(target_arch = "wasm32"))]
            if self.reserve_rpc.is_some()
                && !self
                    .reserve_claim(issuer)
                    .await?
                    .is_some_and(|claim| claim.confirmed)
            {
                return Err(Error::DelegationInactive);
            }
            let cursor = self.localstore.mirror_cursor(issuer).await?;
            if cursor.bootstrapped && !cursor.suspended {
                return Ok(Authority {
                    asset,
                    capacity_msat,
                });
            }
        }

        #[cfg(not(target_arch = "wasm32"))]
        let _claim = self
            .reserve_claim(issuer)
            .await?
            .filter(|claim| claim.confirmed)
            .ok_or(Error::DelegationInactive)?;
        #[cfg(target_arch = "wasm32")]
        let _ = issuer;
        // An observed feed head cannot establish the issuer's final boundary.
        // The protocol must define evidence for that boundary before admission.
        Err(Error::DelegationInactive)
    }

    pub(in crate::mint) async fn recheck_redemption(
        &self,
        unit: &CurrencyUnit,
        issuers: &[MintUrl],
    ) -> Result<(), Error> {
        #[cfg(not(target_arch = "wasm32"))]
        self.check_reserve_authority(unit).await?;
        #[cfg(target_arch = "wasm32")]
        let _ = unit;
        for issuer in issuers {
            self.recovery_authority(issuer).await?;
        }
        Ok(())
    }
}

pub(in crate::mint) struct RecoveryAdmission {
    pub native: Proofs,
    pub native_ys: Vec<ProofId>,
    reservations: Vec<(Authority, MintUrl, Vec<RedemptionInput>)>,
}

impl RecoveryAdmission {
    pub fn issuers(&self) -> Vec<MintUrl> {
        self.reservations
            .iter()
            .map(|(_, issuer, _)| issuer.clone())
            .collect()
    }

    pub async fn reserve(
        &self,
        tx: &mut DynMintTransaction,
        operation_id: &Uuid,
    ) -> Result<(), Error> {
        for (authority, issuer, inputs) in &self.reservations {
            tx.reserve_redemption(
                operation_id,
                issuer,
                &authority.asset,
                authority.capacity_msat,
                inputs,
            )
            .await?;
        }
        Ok(())
    }
}

pub(in crate::mint) fn proof_fees(
    mint: &Mint,
    native: &Proofs,
    foreign: impl Iterator<Item = (Id, u64)>,
) -> Result<fees::ProofsFeeBreakdown, Error> {
    use cdk_common::ProofsMethods;
    let mut counts = native.count_by_keyset();
    let mut rates = counts
        .keys()
        .map(|id| {
            Ok((
                *id,
                mint.get_keyset_info(id)
                    .ok_or(Error::UnknownKeySet)?
                    .input_fee_ppk,
            ))
        })
        .collect::<Result<HashMap<_, _>, Error>>()?;
    for (id, rate) in foreign {
        rates.insert(id, rate);
        *counts.entry(id).or_default() += 1;
    }
    fees::calculate_fee(&counts, &rates)
}

pub(in crate::mint) fn reserved_fees(
    mint: &Mint,
    native: &Proofs,
    foreign: &[Redemption],
) -> Result<fees::ProofsFeeBreakdown, Error> {
    proof_fees(
        mint,
        native,
        foreign.iter().flat_map(|entry| {
            entry
                .inputs
                .iter()
                .map(|input| (input.keyset_id, input.input_fee_ppk))
        }),
    )
}

impl ForeignKeyset {
    pub fn fee_ppk(&self) -> u64 {
        self.fee_ppk
    }
}

#[cfg(test)]
mod tests;
