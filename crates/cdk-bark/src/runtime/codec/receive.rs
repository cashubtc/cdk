//! Incoming Lightning-receive transition builders and binary evidence codecs.

use bark::ark::ProtocolEncoding;
use bark::federation::{
    FederationLightningReceiveClaimPlan, FederationLightningReceiveHtlcEvidence,
    FederationLightningReceivePlan, FederationWallet,
};
use cdk_common::federation::{FederationJournalEntry, FederationOperationId, MemberId};
use cdk_federation_bark::{
    federation_bark_receive_htlc_package_hash, FederationBarkActionPlan,
    FederationBarkActionTransition, FederationBarkArtifactKind, FederationBarkDigest,
    FederationBarkOperation, FederationBarkReceiveIntent, FederationBarkSemanticPhase,
    FederationBarkVtxoId, FederationBarkVtxoState, FederationBarkVtxoTransition,
    FEDERATION_BARK_OPERATION_VERSION,
};

use super::{append_bounded_bytes, bark_artifact, bark_digest, receive_external_id};
use crate::runtime::{AcceptedCustodyAttempt, FederatedBarkReceiveClaimResult};
use crate::Error;

pub(in crate::runtime) fn receive_claim_outputs(
    transition: &FederationBarkActionTransition,
    claim: &FederationLightningReceiveClaimPlan,
) -> Result<Vec<bark::ark::vtxo::Vtxo<bark::ark::vtxo::Full>>, Error> {
    let mut outputs = transition
        .vtxo_transitions
        .iter()
        .filter(|mutation| {
            mutation.previous_state.is_none()
                && mutation.new_state == FederationBarkVtxoState::Spendable
        })
        .map(|mutation| {
            if mutation.locator.index != claim.destination.locator.index {
                return Err(Error::receive_claim_invalid(
                    "claim output locator does not match plan destination",
                ));
            }
            let mut artifacts = transition.artifacts.iter().filter(|artifact| {
                artifact.kind == FederationBarkArtifactKind::Vtxo
                    && artifact.hash == mutation.artifact_hash
            });
            let artifact = artifacts.next().ok_or(Error::receive_claim_invalid(
                "missing VTXO artifact for claim output",
            ))?;
            if artifacts.next().is_some() {
                return Err(Error::receive_claim_invalid(
                    "duplicate VTXO artifact for claim output",
                ));
            }
            let vtxo = bark::ark::vtxo::Vtxo::<bark::ark::vtxo::Full>::deserialize(&artifact.bytes)
                .map_err(|_| Error::receive_claim_invalid("invalid claim output VTXO encoding"))?;
            if vtxo.serialize() != artifact.bytes
                || vtxo.id().to_bytes() != mutation.vtxo_id.to_bytes()
                || vtxo.amount().to_sat() != u64::from(mutation.amount)
            {
                return Err(Error::receive_claim_invalid(
                    "claim output VTXO does not match transition metadata",
                ));
            }
            Ok(vtxo)
        })
        .collect::<Result<Vec<_>, Error>>()?;
    outputs.sort_by_key(bark::ark::vtxo::Vtxo::id);
    if outputs.is_empty() || outputs.windows(2).any(|pair| pair[0].id() == pair[1].id()) {
        return Err(Error::receive_claim_invalid(
            "claim outputs are empty or contain duplicate VTXO IDs",
        ));
    }
    Ok(outputs)
}

pub(in crate::runtime) fn receive_htlc_evidence_from_transition(
    wallet: &FederationWallet,
    plan: &FederationLightningReceivePlan,
    intent: &FederationBarkReceiveIntent,
    transition: &FederationBarkActionTransition,
) -> Result<FederationLightningReceiveHtlcEvidence, Error> {
    let mut vtxos = transition
        .vtxo_transitions
        .iter()
        .map(|mutation| {
            if mutation.previous_state.is_some()
                || mutation.new_state != FederationBarkVtxoState::Observed
                || mutation.locator != intent.destination
            {
                return Err(Error::receive_claim_invalid(
                    "HTLC transition mutation has invalid state or locator",
                ));
            }
            let mut artifacts = transition.artifacts.iter().filter(|artifact| {
                artifact.kind == FederationBarkArtifactKind::Vtxo
                    && artifact.hash == mutation.artifact_hash
            });
            let artifact = artifacts.next().ok_or(Error::receive_claim_invalid(
                "missing VTXO artifact for HTLC transition",
            ))?;
            if artifacts.next().is_some() || artifact.hash != bark_digest(&artifact.bytes)? {
                return Err(Error::receive_claim_invalid(
                    "duplicate or mismatched HTLC VTXO artifact hash",
                ));
            }
            let vtxo = bark::ark::vtxo::Vtxo::<bark::ark::vtxo::Full>::deserialize(&artifact.bytes)
                .map_err(|_| Error::receive_claim_invalid("invalid HTLC VTXO encoding"))?;
            if vtxo.serialize() != artifact.bytes
                || vtxo.id().to_bytes() != mutation.vtxo_id.to_bytes()
                || vtxo.amount().to_sat() != u64::from(mutation.amount)
                || vtxo.expiry_height() != mutation.expiry_height
            {
                return Err(Error::receive_claim_invalid(
                    "HTLC VTXO does not match transition metadata",
                ));
            }
            Ok(vtxo)
        })
        .collect::<Result<Vec<_>, Error>>()?;
    vtxos.sort_by_key(bark::ark::vtxo::Vtxo::id);
    if vtxos.is_empty() || vtxos.windows(2).any(|pair| pair[0].id() == pair[1].id()) {
        return Err(Error::receive_claim_invalid(
            "HTLC VTXOs are empty or contain duplicates",
        ));
    }
    let evidence = wallet
        .reconstruct_lightning_receive_htlc_evidence(plan, vtxos)
        .map_err(|_| Error::receive_claim_invalid("failed to reconstruct receive HTLC evidence"))?;
    let mut request = b"cdk/bark/receive-htlc-request/v1".to_vec();
    request.extend_from_slice(&transition.plan_operation_id.to_bytes());
    request.extend_from_slice(&intent.action_id.to_bytes());
    request.extend_from_slice(&intent.destination.index.to_be_bytes());
    request.extend_from_slice(&evidence.minimum_expiry.to_be_bytes());
    let current_result_hash = federation_bark_receive_htlc_package_hash(
        evidence.minimum_expiry,
        transition.request_hash,
        &transition.vtxo_transitions,
        &transition.artifacts,
    )
    .map_err(|_| Error::receive_claim_invalid("failed to hash receive HTLC package"))?;
    if transition.result_hash != current_result_hash
        || transition.request_hash != bark_digest(&request)?
    {
        return Err(Error::receive_claim_invalid(
            "receive HTLC request or result hash mismatch",
        ));
    }
    Ok(evidence)
}

pub(in crate::runtime) fn certified_receive_htlc_transition(
    plan: &FederationBarkActionPlan,
) -> Result<FederationBarkActionTransition, Error> {
    let certified = plan
        .certified_receive_htlcs()
        .ok_or(Error::receive_claim_invalid(
            "missing certified receive HTLCs on plan",
        ))?;
    let transition = FederationBarkActionTransition {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: plan.action_id,
        quote: plan.quote().map(str::to_string),
        phase: FederationBarkSemanticPhase::ReceiveHtlcsReady,
        actor: plan.actor,
        plan_operation_id: plan.predecessor_operation_id,
        predecessor_operation_id: plan.predecessor_operation_id,
        payment_hash: plan.payment_hash(),
        attempt: plan.attempt,
        signer_set: Vec::new(),
        request_hash: certified.request_hash,
        result_hash: certified.certificate.binding.evidence_digest,
        evidence_certificate: Some(Box::new(certified.certificate.clone())),
        resumed_round_attempt: None,
        external_id: receive_external_id(
            b"cdk/bark/receive-htlc-external/v1",
            plan.action_id,
            plan.predecessor_operation_id,
            plan.attempt,
        )?,
        artifacts: plan
            .artifacts
            .iter()
            .filter(|artifact| artifact.kind == FederationBarkArtifactKind::Vtxo)
            .cloned()
            .collect(),
        vtxo_transitions: certified.vtxo_transitions.clone(),
    };
    FederationBarkOperation::ActionTransition(transition.clone())
        .validate()
        .map_err(|_| {
            Error::receive_claim_invalid("certified receive HTLC transition failed validation")
        })?;
    Ok(transition)
}

pub(in crate::runtime) fn receive_htlc_transition(
    actor: MemberId,
    prepared_operation_id: FederationOperationId,
    intent: &FederationBarkReceiveIntent,
    evidence: &FederationLightningReceiveHtlcEvidence,
) -> Result<FederationBarkActionTransition, Error> {
    let mut artifacts = evidence
        .vtxos
        .iter()
        .map(|vtxo| bark_artifact(FederationBarkArtifactKind::Vtxo, vtxo.serialize()))
        .collect::<Result<Vec<_>, _>>()?;
    artifacts.sort();
    let mut vtxo_transitions = evidence
        .vtxos
        .iter()
        .map(|vtxo| {
            let bytes = vtxo.serialize();
            Ok(FederationBarkVtxoTransition {
                vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes())
                    .map_err(|_| Error::ReceiveObservationFailed)?,
                locator: intent.destination,
                amount: cdk_common::Amount::from(vtxo.amount().to_sat()),
                expiry_height: vtxo.expiry_height(),
                previous_state: None,
                new_state: FederationBarkVtxoState::Observed,
                artifact_hash: bark_digest(&bytes)?,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    vtxo_transitions.sort();
    let mut request = Vec::new();
    request.extend_from_slice(b"cdk/bark/receive-htlc-request/v1");
    request.extend_from_slice(&prepared_operation_id.to_bytes());
    request.extend_from_slice(&intent.action_id.to_bytes());
    request.extend_from_slice(&intent.destination.index.to_be_bytes());
    request.extend_from_slice(&evidence.minimum_expiry.to_be_bytes());
    let request_hash = bark_digest(&request)?;
    let result_hash = federation_bark_receive_htlc_package_hash(
        evidence.minimum_expiry,
        request_hash,
        &vtxo_transitions,
        &artifacts,
    )
    .map_err(|_| Error::ReceiveObservationFailed)?;
    Ok(FederationBarkActionTransition {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: intent.action_id,
        quote: Some(intent.quote.clone()),
        phase: FederationBarkSemanticPhase::ReceiveHtlcsReady,
        actor,
        plan_operation_id: prepared_operation_id,
        predecessor_operation_id: prepared_operation_id,
        payment_hash: Some(intent.payment_hash),
        attempt: 1,
        signer_set: Vec::new(),
        request_hash,
        result_hash,
        evidence_certificate: None,
        resumed_round_attempt: None,
        external_id: receive_external_id(
            b"cdk/bark/receive-htlc-external/v1",
            intent.action_id,
            prepared_operation_id,
            1,
        )?,
        artifacts,
        vtxo_transitions,
    })
}

pub(in crate::runtime) fn receive_preimage_disclosed_transition(
    actor: MemberId,
    accepted_plan: &FederationJournalEntry,
    intent: &FederationBarkReceiveIntent,
    plan: &FederationBarkActionPlan,
    claim: &FederationLightningReceiveClaimPlan,
    plan_commitment: FederationBarkDigest,
    custody_attempt: &AcceptedCustodyAttempt,
) -> Result<FederationBarkActionTransition, Error> {
    let mut artifacts = claim
        .input_vtxos
        .iter()
        .map(|vtxo| bark_artifact(FederationBarkArtifactKind::Vtxo, vtxo.serialize()))
        .collect::<Result<Vec<_>, _>>()?;
    artifacts.sort();
    let mut vtxo_transitions = claim
        .input_vtxos
        .iter()
        .map(|vtxo| {
            let bytes = vtxo.serialize();
            Ok(FederationBarkVtxoTransition {
                vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes())
                    .map_err(|_| Error::receive_claim_invalid("invalid input VTXO ID"))?,
                locator: intent.destination,
                amount: cdk_common::Amount::from(vtxo.amount().to_sat()),
                expiry_height: vtxo.expiry_height(),
                previous_state: Some(FederationBarkVtxoState::Reserved),
                new_state: FederationBarkVtxoState::PendingSpend,
                artifact_hash: bark_digest(&bytes)?,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    vtxo_transitions.sort();
    let mut result = Vec::new();
    result.extend_from_slice(b"cdk/bark/receive-preimage-disclosed/v1");
    result.extend_from_slice(&plan.action_id.to_bytes());
    result.extend_from_slice(&accepted_plan.operation_id.to_bytes());
    result.extend_from_slice(&intent.payment_hash.to_bytes());
    result.extend_from_slice(&custody_attempt.attempt.to_be_bytes());
    Ok(FederationBarkActionTransition {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: plan.action_id,
        quote: Some(intent.quote.clone()),
        phase: FederationBarkSemanticPhase::ReceivePreimageDisclosed,
        actor,
        plan_operation_id: accepted_plan.operation_id,
        predecessor_operation_id: custody_attempt.entry.operation_id,
        payment_hash: Some(intent.payment_hash),
        attempt: custody_attempt.attempt,
        signer_set: custody_attempt.signer_set.clone(),
        request_hash: plan_commitment,
        result_hash: bark_digest(&result)?,
        evidence_certificate: None,
        resumed_round_attempt: None,
        external_id: receive_external_id(
            b"cdk/bark/receive-preimage-external/v1",
            plan.action_id,
            accepted_plan.operation_id,
            plan.attempt,
        )?,
        artifacts,
        vtxo_transitions,
    })
}

pub(in crate::runtime) fn receive_claim_result(
    accepted_plan: &FederationJournalEntry,
    intent: &FederationBarkReceiveIntent,
    plan: &FederationBarkActionPlan,
    claim: &FederationLightningReceiveClaimPlan,
    outputs: Vec<bark::ark::vtxo::Vtxo<bark::ark::vtxo::Full>>,
    plan_commitment: FederationBarkDigest,
    custody_attempt: &AcceptedCustodyAttempt,
) -> Result<FederatedBarkReceiveClaimResult, Error> {
    let output = plan.output().ok_or(Error::receive_claim_invalid(
        "claim plan has no declared output",
    ))?;
    let mut artifacts = Vec::new();
    let mut input_transitions = Vec::new();
    for vtxo in &claim.input_vtxos {
        let bytes = vtxo.serialize();
        artifacts.push(bark_artifact(
            FederationBarkArtifactKind::Vtxo,
            bytes.clone(),
        )?);
        input_transitions.push(FederationBarkVtxoTransition {
            vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes())
                .map_err(|_| Error::receive_claim_invalid("invalid claim input VTXO ID"))?,
            locator: intent.destination,
            amount: cdk_common::Amount::from(vtxo.amount().to_sat()),
            expiry_height: vtxo.expiry_height(),
            previous_state: Some(FederationBarkVtxoState::PendingSpend),
            new_state: FederationBarkVtxoState::Spent,
            artifact_hash: bark_digest(&bytes)?,
        });
    }
    let mut output_transitions = Vec::new();
    let mut materialized_amount_sat = 0_u64;
    let mut result_bytes = Vec::new();
    result_bytes.extend_from_slice(b"cdk/bark/receive-claimed-result/v1");
    result_bytes.extend_from_slice(&plan_commitment.to_bytes());
    for vtxo in outputs {
        let bytes = vtxo.serialize();
        let amount = cdk_common::Amount::from(vtxo.amount().to_sat());
        materialized_amount_sat = materialized_amount_sat
            .checked_add(u64::from(amount))
            .ok_or(Error::receive_claim_invalid(
                "claimed output amount overflow",
            ))?;
        append_bounded_bytes(&mut result_bytes, &bytes)?;
        artifacts.push(bark_artifact(
            FederationBarkArtifactKind::Vtxo,
            bytes.clone(),
        )?);
        output_transitions.push(FederationBarkVtxoTransition {
            vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes())
                .map_err(|_| Error::receive_claim_invalid("invalid claimed output VTXO ID"))?,
            locator: output.locator,
            amount,
            expiry_height: vtxo.expiry_height(),
            previous_state: None,
            new_state: FederationBarkVtxoState::Spendable,
            artifact_hash: bark_digest(&bytes)?,
        });
    }
    if output_transitions.is_empty()
        || materialized_amount_sat < u64::from(intent.cashu_amount)
        || materialized_amount_sat > u64::from(output.amount)
    {
        return Err(Error::receive_claim_invalid(
            "claimed output amount outside accepted bounds",
        ));
    }
    artifacts.sort();
    artifacts.dedup();
    input_transitions.sort();
    output_transitions.sort();
    Ok(FederatedBarkReceiveClaimResult {
        plan_operation_id: accepted_plan.operation_id,
        custody_operation_id: custody_attempt.entry.operation_id,
        action_id: plan.action_id,
        quote: intent.quote.clone(),
        payment_hash: intent.payment_hash,
        attempt: custody_attempt.attempt,
        signer_set: custody_attempt.signer_set.clone(),
        input_transitions,
        output_transitions,
        artifacts,
        result_hash: bark_digest(&result_bytes)?,
        amount: cdk_common::Amount::from(materialized_amount_sat),
    })
}

pub(in crate::runtime) fn receive_claim_request_bytes(
    claim: &FederationLightningReceiveClaimPlan,
) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"cdk/bark/receive-claim-request/v1");
    bytes.extend_from_slice(&claim.action_id.to_bytes());
    bytes.extend_from_slice(&claim.payment_hash.to_vec());
    bytes.extend_from_slice(&claim.destination.locator.index.to_be_bytes());
    bytes.extend_from_slice(&claim.destination.public_key.serialize());
    bytes.extend_from_slice(&claim.amount.to_sat().to_be_bytes());
    bytes.extend_from_slice(&claim.minimum_expiry.to_be_bytes());
    bytes.extend_from_slice(&claim.custody_attempt.to_be_bytes());
    for vtxo in &claim.input_vtxos {
        let encoded = vtxo.serialize();
        bytes.extend_from_slice(&(encoded.len() as u64).to_be_bytes());
        bytes.extend_from_slice(&encoded);
    }
    bytes
}
