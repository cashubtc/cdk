//! Blind signature share verification, aggregation, restore, and check-state quorums.

use std::collections::BTreeMap;
use std::time::Instant;

use cdk_common::federation::{FederationError, MemberId};

use super::connector::FederatedMintConnector;
use super::quorum::{first_quorum, group_by_view};
use crate::nuts::nut01::{
    aggregate_blind_signature_shares, batch_verify_blind_signature_shares,
    verify_blind_signature_share, BlsBlindSignatureShare,
};
use crate::nuts::{
    BlindSignature, BlindedMessage, CheckStateRequest, CheckStateResponse, Id, MintResponse,
    RestoreResponse,
};
use crate::wallet::performance::record_wallet_performance_stage;
use crate::{Amount, Error};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShareAmountValidation {
    Exact,
    Change,
    Restore,
}

#[derive(Debug, Clone)]
pub(super) struct VerifiedMemberShares {
    metadata: Vec<(Amount, Id)>,
    shares: Vec<BlsBlindSignatureShare>,
}

/// A single request's verified shares. The borrowed connector fixes the configuration and
/// member roster; exact inputs and responses guard reuse when restore groups differ.
pub(super) struct RequestShareVerification<'a> {
    connector: &'a FederatedMintConnector,
    amount_validation: ShareAmountValidation,
    entries: BTreeMap<MemberId, VerifiedShareResponse>,
    #[cfg(test)]
    pub(super) shares_verified: usize,
}

struct VerifiedShareResponse {
    outputs: Vec<BlindedMessage>,
    response: MintResponse,
    result: Result<VerifiedMemberShares, String>,
}

impl<'a> RequestShareVerification<'a> {
    pub(super) fn new(
        connector: &'a FederatedMintConnector,
        amount_validation: ShareAmountValidation,
    ) -> Self {
        Self {
            connector,
            amount_validation,
            entries: BTreeMap::new(),
            #[cfg(test)]
            shares_verified: 0,
        }
    }

    fn verify(
        &mut self,
        outputs: &[BlindedMessage],
        member: MemberId,
        response: &MintResponse,
    ) -> Result<VerifiedMemberShares, String> {
        if let Some(cached) = self.entries.get(&member) {
            if cached.outputs == outputs && cached.response == *response {
                return cached.result.clone();
            }
        }
        #[cfg(test)]
        {
            self.shares_verified += response.signatures.len();
        }
        let result = self
            .connector
            .valid_member_share_set(outputs, member, response, self.amount_validation)
            .map_err(|error| error.to_string());
        self.entries.insert(
            member,
            VerifiedShareResponse {
                outputs: outputs.to_vec(),
                response: response.clone(),
                result: result.clone(),
            },
        );
        result
    }

    pub(super) fn aggregate(
        &mut self,
        outputs: &[BlindedMessage],
        member_responses: &[(MemberId, MintResponse)],
    ) -> Result<MintResponse, Error> {
        let amount_validation = self.amount_validation;
        match amount_validation {
            ShareAmountValidation::Exact => self
                .connector
                .public_config
                .validate_blinded_outputs(outputs)?,
            ShareAmountValidation::Change => self
                .connector
                .public_config
                .validate_blinded_change_outputs(outputs)?,
            ShareAmountValidation::Restore => self
                .connector
                .public_config
                .validate_blinded_restore_outputs(outputs)?,
        }

        let threshold = usize::from(
            self.connector
                .public_config
                .threshold_params
                .signature_threshold,
        );
        if member_responses.len() < threshold {
            return Err(Error::InvalidMintResponse(format!(
                "insufficient federation signature shares: required {}, received {}",
                threshold,
                member_responses.len()
            )));
        }

        let mut valid_shares = Vec::new();
        let mut invalid_members = Vec::new();
        for (member_id, response) in member_responses {
            match self.verify(outputs, *member_id, response) {
                Ok(verified) => valid_shares.push((*member_id, verified)),
                Err(err) => invalid_members.push(format!("member {} ignored: {}", member_id, err)),
            }
        }
        let share_sets = group_by_view(valid_shares, |(_, verified)| Ok(verified.metadata.clone()));

        let max_valid_group = share_sets
            .iter()
            .map(|(_, members)| members.len())
            .max()
            .unwrap_or(0);
        let (metadata, selected_members) = first_quorum(share_sets, threshold)
            .map(|(metadata, members)| {
                let members = members
                    .into_iter()
                    .take(threshold)
                    .map(|(member_id, verified)| (member_id, verified.shares))
                    .collect::<Vec<_>>();
                (metadata, members)
            })
            .ok_or_else(|| {
                let invalid = if invalid_members.is_empty() {
                    "none".to_string()
                } else {
                    invalid_members.join("; ")
                };
                Error::InvalidMintResponse(format!(
                    "insufficient valid federation signature shares: required {}, largest compatible set {}, invalid responses: {}",
                    threshold, max_valid_group, invalid
                ))
            })?;

        let aggregation_started_at = Instant::now();
        let aggregate_signatures = metadata
            .into_iter()
            .enumerate()
            .map(|(index, (amount, keyset_id))| {
                let shares = selected_members
                    .iter()
                    .map(|(_, shares)| shares[index])
                    .collect::<Vec<_>>();
                let aggregate_signature = aggregate_blind_signature_shares(threshold, &shares)?;
                Ok(BlindSignature {
                    amount,
                    keyset_id,
                    c: aggregate_signature.into(),
                    dleq: None,
                })
            })
            .collect::<Result<Vec<_>, Error>>();
        record_wallet_performance_stage(
            "share_aggregation",
            aggregation_started_at,
            outputs.len(),
            aggregate_signatures.is_ok(),
        );
        let aggregate_signatures = aggregate_signatures?;

        Ok(MintResponse {
            signatures: aggregate_signatures,
        })
    }
}

impl FederatedMintConnector {
    pub(super) fn valid_member_share_set(
        &self,
        outputs: &[BlindedMessage],
        member_id: MemberId,
        response: &MintResponse,
        amount_validation: ShareAmountValidation,
    ) -> Result<VerifiedMemberShares, Error> {
        // NUT-08 signs the prefix needed for actual change. Mint and restore
        // responses must still cover every corresponding output exactly.
        let valid_length = match amount_validation {
            ShareAmountValidation::Change => response.signatures.len() <= outputs.len(),
            ShareAmountValidation::Exact | ShareAmountValidation::Restore => {
                response.signatures.len() == outputs.len()
            }
        };
        if !valid_length {
            return Err(Error::InvalidMintResponse(format!(
                "member {} returned {} signature shares for {} outputs",
                member_id,
                response.signatures.len(),
                outputs.len()
            )));
        }

        let mut metadata = Vec::with_capacity(outputs.len());
        let mut shares = Vec::with_capacity(outputs.len());
        let mut blinded_messages = Vec::with_capacity(outputs.len());
        let mut public_shares = Vec::with_capacity(outputs.len());
        for (output, signature) in outputs.iter().zip(response.signatures.iter()) {
            validate_signature_metadata(signature, output, member_id, amount_validation)?;

            let mut signed_output = output.clone();
            signed_output.amount = signature.amount;
            signed_output.keyset_id = signature.keyset_id;
            let keyset = match amount_validation {
                ShareAmountValidation::Exact | ShareAmountValidation::Change => {
                    self.public_config.validate_blinded_output(&signed_output)?
                }
                ShareAmountValidation::Restore => self
                    .public_config
                    .validate_blinded_restore_output(&signed_output)?,
            };
            let public_share = keyset
                .public_shares
                .get(&member_id)
                .ok_or(FederationError::MissingPublicShares {
                    keyset_id: keyset.id,
                    member_id,
                })?
                .get(&signature.amount)
                .ok_or(FederationError::MissingPublicShareAmount {
                    keyset_id: keyset.id,
                    member_id,
                    amount: signature.amount,
                })?;
            let blinded_message = output.blinded_secret.as_bls_g1()?;
            let share =
                BlsBlindSignatureShare::new(member_id.to_bls_signer_id(), signature.c.as_bls_g1()?);

            metadata.push((signature.amount, signature.keyset_id));
            shares.push(share);
            blinded_messages.push(blinded_message);
            public_shares.push(*public_share);
        }

        let batch_started_at = Instant::now();
        let batch_verification =
            batch_verify_blind_signature_shares(&shares, &blinded_messages, &public_shares);
        record_wallet_performance_stage(
            "member_share_batch_verification",
            batch_started_at,
            shares.len(),
            batch_verification.as_ref().is_ok_and(|verified| *verified),
        );
        if !batch_verification? {
            let scalar_started_at = Instant::now();
            let scalar_verification = (|| {
                for (((share, blinded_message), public_share), (amount, keyset_id)) in shares
                    .iter()
                    .zip(&blinded_messages)
                    .zip(&public_shares)
                    .zip(&metadata)
                {
                    if !verify_blind_signature_share(share, blinded_message, public_share)? {
                        return Err(Error::InvalidMintResponse(format!(
                            "member {} returned an invalid signature share for keyset {} amount {}",
                            member_id, keyset_id, amount
                        )));
                    }
                }
                Ok(())
            })();
            record_wallet_performance_stage(
                "member_share_scalar_fallback",
                scalar_started_at,
                shares.len(),
                scalar_verification.is_ok(),
            );
            scalar_verification?;

            return Err(Error::InvalidMintResponse(format!(
                "member {} signature-share batch verification failed",
                member_id
            )));
        }

        Ok(VerifiedMemberShares { metadata, shares })
    }

    pub(super) fn aggregate_restore_response_with_verifier(
        &self,
        requested_outputs: &[BlindedMessage],
        member_responses: &[(MemberId, RestoreResponse)],
        verifier: &mut RequestShareVerification<'_>,
    ) -> Result<RestoreResponse, Error> {
        self.public_config
            .validate_blinded_restore_outputs(requested_outputs)?;
        let signature_threshold =
            usize::from(self.public_config.threshold_params.signature_threshold);
        let consensus_threshold =
            usize::from(self.public_config.threshold_params.consensus_threshold);

        let mut valid_responders: Vec<(MemberId, &RestoreResponse)> = Vec::new();
        let mut seen_members = std::collections::BTreeSet::new();
        for (member_id, response) in member_responses {
            if !seen_members.insert(*member_id) {
                continue;
            }
            if validate_restore_response(requested_outputs, response, *member_id).is_ok() {
                valid_responders.push((*member_id, response));
            }
        }

        if valid_responders.len() < signature_threshold {
            return Err(Error::InvalidMintResponse(format!(
                "insufficient valid federation restore responses: required {}, received {}",
                signature_threshold,
                valid_responders.len()
            )));
        }

        let mut restored_outputs = Vec::new();
        let mut restored_signatures = Vec::new();
        for requested_output in requested_outputs {
            let mut per_output_shares = Vec::new();
            for (member_id, response) in &valid_responders {
                if let Some((_, signature)) = response
                    .outputs
                    .iter()
                    .zip(response.signatures.iter())
                    .find(|(out, _)| out.blinded_secret == requested_output.blinded_secret)
                {
                    per_output_shares.push((
                        *member_id,
                        MintResponse {
                            signatures: vec![signature.clone()],
                        },
                    ));
                }
            }
            if per_output_shares.len() >= signature_threshold {
                if let Ok(aggregate) =
                    verifier.aggregate(std::slice::from_ref(requested_output), &per_output_shares)
                {
                    if let Some(signature) = aggregate.signatures.into_iter().next() {
                        restored_outputs.push(requested_output.clone());
                        restored_signatures.push(signature);
                    }
                }
            }
        }

        // Only stop early when every requested output has been cryptographically
        // restored OR consensus_threshold distinct members have answered (so an
        // empty/partial restore cannot be forged by a lagging/Byzantine minority).
        let all_restored =
            !requested_outputs.is_empty() && restored_outputs.len() == requested_outputs.len();
        if !all_restored && valid_responders.len() < consensus_threshold {
            return Err(Error::InvalidMintResponse(format!(
                "awaiting consensus threshold for partial/empty federation restore: required {}, received {}",
                consensus_threshold,
                valid_responders.len()
            )));
        }

        Ok(RestoreResponse {
            outputs: restored_outputs,
            signatures: restored_signatures,
        })
    }

    pub(super) fn aggregate_check_state_response(
        &self,
        request: &CheckStateRequest,
        member_responses: &[(MemberId, CheckStateResponse)],
    ) -> Result<CheckStateResponse, Error> {
        let signature_threshold =
            usize::from(self.public_config.threshold_params.signature_threshold);
        let consensus_threshold =
            usize::from(self.public_config.threshold_params.consensus_threshold);

        let mut valid_responses: Vec<&CheckStateResponse> = Vec::new();
        let mut seen_members = std::collections::BTreeSet::new();
        for (member_id, response) in member_responses {
            if !seen_members.insert(*member_id) {
                continue;
            }
            if validate_check_state_response(request, response, *member_id).is_ok() {
                valid_responses.push(response);
            }
        }

        if valid_responses.len() < consensus_threshold {
            return Err(Error::InvalidMintResponse(format!(
                "insufficient valid federation check-state responses: required {}, received {}",
                consensus_threshold,
                valid_responses.len()
            )));
        }

        let mut states = Vec::with_capacity(request.ys.len());
        for (idx, y) in request.ys.iter().enumerate() {
            let mut spent_witness: Option<&cdk_common::ProofState> = None;
            let mut spent_count = 0usize;
            let mut pending_witness: Option<&cdk_common::ProofState> = None;
            let mut pending_count = 0usize;
            let mut unspent_witness: Option<&cdk_common::ProofState> = None;
            let mut unspent_count = 0usize;

            for response in &valid_responses {
                if let Some(proof_state) = response.states.get(idx) {
                    if proof_state.y != *y {
                        continue;
                    }
                    match proof_state.state {
                        cdk_common::State::Spent => {
                            spent_count += 1;
                            if spent_witness.is_none()
                                || (spent_witness.is_some_and(|w| w.witness.is_none())
                                    && proof_state.witness.is_some())
                            {
                                spent_witness = Some(proof_state);
                            }
                        }
                        cdk_common::State::Pending => {
                            pending_count += 1;
                            if pending_witness.is_none() {
                                pending_witness = Some(proof_state);
                            }
                        }
                        cdk_common::State::Unspent
                        | cdk_common::State::Reserved
                        | cdk_common::State::PendingSpent => {
                            unspent_count += 1;
                            if unspent_witness.is_none() {
                                unspent_witness = Some(proof_state);
                            }
                        }
                    }
                }
            }

            // Monotonic spend precedence: Spent > Pending > Unspent.
            // Unspent requires consensus_threshold agreement so a stale/Byzantine
            // minority cannot falsely mark spent proofs Unspent.
            if spent_count >= signature_threshold {
                if let Some(ps) = spent_witness {
                    states.push(ps.clone());
                    continue;
                }
            }
            if pending_count >= signature_threshold {
                if let Some(ps) = pending_witness {
                    states.push(ps.clone());
                    continue;
                }
            }
            if unspent_count >= consensus_threshold {
                if let Some(ps) = unspent_witness {
                    states.push(ps.clone());
                    continue;
                }
            }
            return Err(Error::InvalidMintResponse(format!(
                "insufficient matching federation check-state quorum for proof index {idx}: required consensus_threshold={consensus_threshold}"
            )));
        }

        Ok(CheckStateResponse { states })
    }
}

pub(super) fn map_federation_validation_error(err: FederationError) -> Error {
    match err {
        FederationError::InactiveFederatedKeyset { .. } => Error::InactiveKeyset,
        err => Error::Federation(err),
    }
}

fn validate_signature_metadata(
    signature: &BlindSignature,
    output: &BlindedMessage,
    member_id: MemberId,
    amount_validation: ShareAmountValidation,
) -> Result<(), Error> {
    let amount_matches = match amount_validation {
        ShareAmountValidation::Exact => signature.amount == output.amount,
        ShareAmountValidation::Change | ShareAmountValidation::Restore => {
            output.amount == Amount::ZERO || signature.amount == output.amount
        }
    };
    if !amount_matches {
        return Err(Error::InvalidMintResponse(format!(
            "member {} signature amount ({}) does not match requested amount ({})",
            member_id, signature.amount, output.amount
        )));
    }
    if signature.keyset_id != output.keyset_id {
        return Err(Error::InvalidMintResponse(format!(
            "member {} signature keyset ({}) does not match requested keyset ({})",
            member_id, signature.keyset_id, output.keyset_id
        )));
    }
    if signature.dleq.is_some() {
        return Err(Error::InvalidMintResponse(format!(
            "member {} returned DLEQ data for a BLS federation share",
            member_id
        )));
    }

    Ok(())
}

fn validate_restore_response(
    requested_outputs: &[BlindedMessage],
    response: &RestoreResponse,
    member_id: MemberId,
) -> Result<(), Error> {
    if response.outputs.len() != response.signatures.len() {
        return Err(Error::InvalidMintResponse(format!(
            "member {} returned {} restore outputs for {} signatures",
            member_id,
            response.outputs.len(),
            response.signatures.len()
        )));
    }

    let positions = requested_outputs
        .iter()
        .enumerate()
        .map(|(index, output)| (output.blinded_secret, (index, output)))
        .collect::<BTreeMap<_, _>>();
    let mut last_position = None;

    for output in &response.outputs {
        let (position, requested_output) =
            positions.get(&output.blinded_secret).ok_or_else(|| {
                Error::InvalidMintResponse(format!(
                    "member {} returned restore output not present in request",
                    member_id
                ))
            })?;
        if output != *requested_output {
            return Err(Error::InvalidMintResponse(format!(
                "member {} returned mismatched restore output metadata",
                member_id
            )));
        }
        if last_position.is_some_and(|last| *position <= last) {
            return Err(Error::InvalidMintResponse(format!(
                "member {} returned restore outputs out of request order",
                member_id
            )));
        }
        last_position = Some(*position);
    }

    Ok(())
}

fn validate_check_state_response(
    request: &CheckStateRequest,
    response: &CheckStateResponse,
    member_id: MemberId,
) -> Result<(), Error> {
    if response.states.len() != request.ys.len() {
        return Err(Error::InvalidMintResponse(format!(
            "member {} returned {} proof states for {} requested proofs",
            member_id,
            response.states.len(),
            request.ys.len()
        )));
    }

    for (proof_state, y) in response.states.iter().zip(&request.ys) {
        if proof_state.y != *y {
            return Err(Error::InvalidMintResponse(format!(
                "member {} returned proof states out of request order",
                member_id
            )));
        }
    }

    Ok(())
}
