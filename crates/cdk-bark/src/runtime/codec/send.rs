//! Outgoing Lightning-send transition builders and binary evidence codecs.

use bark::ark::lightning::{PaymentHash, Preimage};
use bark::ark::mailbox::MailboxIdentifier;
use bark::ark::ProtocolEncoding;
use bark::federation::{
    FederationActionId, FederationLightningSendHtlcEvidence,
    FederationLightningSendRevocationEvidence, FederationRequestCommitment,
};
use cdk_common::federation::{FederationJournalEntry, MemberId};
use cdk_federation_bark::{
    federation_bark_send_succeeded_result_hash, validate_federation_bark_send_succeeded_result,
    FederationBarkActionId, FederationBarkActionPlan, FederationBarkActionTransition,
    FederationBarkArtifactKind, FederationBarkDigest, FederationBarkOperation,
    FederationBarkProjectionSnapshot, FederationBarkSemanticPhase,
    FederationBarkSendRevocationResult, FederationBarkVtxoId, FederationBarkVtxoState,
    FederationBarkVtxoTransition, FEDERATION_BARK_OPERATION_VERSION,
};

use super::{
    append_bounded_bytes, append_vtxos, bark_artifact, bark_digest, take_array, take_bounded,
    take_bytes, take_vtxos,
};
use crate::runtime::AcceptedCustodyAttempt;
use crate::Error;

pub(in crate::runtime) fn send_htlc_transition(
    actor: MemberId,
    accepted_plan: &FederationJournalEntry,
    plan: &FederationBarkActionPlan,
    projection: &FederationBarkProjectionSnapshot,
    evidence: &FederationLightningSendHtlcEvidence,
    plan_commitment: FederationBarkDigest,
    custody_attempt: &AcceptedCustodyAttempt,
) -> Result<FederationBarkActionTransition, Error> {
    let mut artifacts = Vec::new();
    let mut vtxo_transitions = Vec::new();
    for input in &plan.inputs {
        let record = projection
            .vtxos
            .iter()
            .find(|record| record.vtxo_id == input.vtxo_id)
            .ok_or(Error::SendExecutionFailed)?;
        if record.locator != input.locator
            || record.amount != input.amount
            || record.state != FederationBarkVtxoState::Reserved
            || record.reservation_action_id != Some(plan.action_id)
        {
            return Err(Error::SendExecutionFailed);
        }
        artifacts.push(record.artifact.clone());
        vtxo_transitions.push(FederationBarkVtxoTransition {
            vtxo_id: input.vtxo_id,
            locator: input.locator,
            amount: input.amount,
            expiry_height: record.expiry_height,
            previous_state: Some(FederationBarkVtxoState::Reserved),
            new_state: FederationBarkVtxoState::Spent,
            artifact_hash: record.artifact.hash,
        });
    }
    let output = plan.output().ok_or(Error::SendExecutionFailed)?;
    for (vtxos, new_state) in [
        (&evidence.htlc_vtxos, FederationBarkVtxoState::PendingSpend),
        (&evidence.change_vtxos, FederationBarkVtxoState::Spendable),
    ] {
        for vtxo in vtxos {
            let artifact = bark_artifact(FederationBarkArtifactKind::Vtxo, vtxo.serialize())?;
            vtxo_transitions.push(FederationBarkVtxoTransition {
                vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes())
                    .map_err(|_| Error::SendExecutionFailed)?,
                locator: output.locator,
                amount: cdk_common::Amount::from(vtxo.amount().to_sat()),
                expiry_height: vtxo.expiry_height(),
                previous_state: None,
                new_state,
                artifact_hash: artifact.hash,
            });
            artifacts.push(artifact);
        }
    }
    let result_artifact = bark_artifact(
        FederationBarkArtifactKind::ArkResult,
        send_htlc_result_bytes(evidence)?,
    )?;
    let result_hash = result_artifact.hash;
    artifacts.push(result_artifact);
    artifacts.sort();
    artifacts.dedup();
    vtxo_transitions.sort();
    Ok(FederationBarkActionTransition {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: plan.action_id,
        quote: plan.quote().map(str::to_string),
        phase: FederationBarkSemanticPhase::SendHtlcsCosigned,
        actor,
        plan_operation_id: accepted_plan.operation_id,
        predecessor_operation_id: custody_attempt.entry.operation_id,
        payment_hash: plan.payment_hash(),
        attempt: custody_attempt.attempt,
        signer_set: custody_attempt.signer_set.clone(),
        request_hash: plan_commitment,
        result_hash,
        evidence_certificate: None,
        resumed_round_attempt: None,
        external_id: plan.external_id,
        artifacts,
        vtxo_transitions,
    })
}

pub(in crate::runtime) fn payment_succeeded_transition(
    actor: MemberId,
    accepted_plan: &FederationJournalEntry,
    accepted_htlcs: &FederationJournalEntry,
    plan: &FederationBarkActionPlan,
    htlcs: &FederationBarkActionTransition,
    projection: &FederationBarkProjectionSnapshot,
    preimage: Preimage,
) -> Result<FederationBarkActionTransition, Error> {
    let proof = bark_artifact(
        FederationBarkArtifactKind::Proof,
        preimage.as_ref().to_vec(),
    )?;
    let preimage_bytes =
        <[u8; 32]>::try_from(preimage.as_ref()).map_err(|_| Error::SendExecutionFailed)?;
    let result_hash = federation_bark_send_succeeded_result_hash(
        plan.action_id,
        htlcs.result_hash,
        &preimage_bytes,
    )
    .map_err(|_| Error::SendExecutionFailed)?;
    let mut artifacts = vec![proof];
    let pending = projection
        .vtxos
        .iter()
        .filter(|record| {
            record.state == FederationBarkVtxoState::PendingSpend
                && record.reservation_action_id == Some(plan.action_id)
        })
        .collect::<Vec<_>>();
    if pending.is_empty() {
        return Err(Error::SendExecutionFailed);
    }
    let mut pending_amount = cdk_common::Amount::ZERO;
    let mut vtxo_transitions = Vec::with_capacity(pending.len());
    for record in pending {
        pending_amount = pending_amount
            .checked_add(record.amount)
            .ok_or(Error::SendExecutionFailed)?;
        artifacts.push(record.artifact.clone());
        vtxo_transitions.push(FederationBarkVtxoTransition {
            vtxo_id: record.vtxo_id,
            locator: record.locator,
            amount: record.amount,
            expiry_height: record.expiry_height,
            previous_state: Some(FederationBarkVtxoState::PendingSpend),
            new_state: FederationBarkVtxoState::Spent,
            artifact_hash: record.artifact.hash,
        });
    }
    if pending_amount
        != plan
            .external_amount()
            .checked_add(plan.fee_amount())
            .ok_or(Error::SendExecutionFailed)?
    {
        return Err(Error::SendExecutionFailed);
    }
    artifacts.sort();
    artifacts.dedup();
    vtxo_transitions.sort();
    Ok(FederationBarkActionTransition {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: plan.action_id,
        quote: plan.quote().map(str::to_string),
        phase: FederationBarkSemanticPhase::PaymentSucceeded,
        actor,
        plan_operation_id: accepted_plan.operation_id,
        predecessor_operation_id: accepted_htlcs.operation_id,
        payment_hash: plan.payment_hash(),
        attempt: htlcs.attempt,
        signer_set: htlcs.signer_set.clone(),
        request_hash: htlcs.result_hash,
        result_hash,
        evidence_certificate: None,
        resumed_round_attempt: None,
        external_id: plan.external_id,
        artifacts,
        vtxo_transitions,
    })
}

pub(in crate::runtime) fn revocation_completed_transition(
    actor: MemberId,
    accepted_plan: &FederationJournalEntry,
    plan: &FederationBarkActionPlan,
    projection: &FederationBarkProjectionSnapshot,
    evidence: &FederationLightningSendRevocationEvidence,
    plan_commitment: FederationBarkDigest,
    custody_attempt: &AcceptedCustodyAttempt,
) -> Result<FederationBarkActionTransition, Error> {
    let expected_commitment = FederationBarkOperation::ActionPlan(plan.clone())
        .commitment()
        .map_err(|_| Error::SendExecutionFailed)?;
    let expected_inputs = plan
        .inputs
        .iter()
        .map(|input| input.vtxo_id.to_bytes())
        .collect::<Vec<_>>();
    let evidence_inputs = evidence
        .input_vtxo_ids
        .iter()
        .map(|vtxo_id| vtxo_id.to_bytes())
        .collect::<Vec<_>>();
    if evidence.action_id.to_bytes() != plan.action_id.to_bytes()
        || evidence.request_commitment.to_bytes() != plan_commitment.to_bytes()
        || expected_commitment != plan_commitment
        || evidence.payment_hash.to_vec()
            != plan
                .payment_hash()
                .ok_or(Error::SendExecutionFailed)?
                .to_bytes()
        || evidence_inputs != expected_inputs
        || evidence.output_vtxos.is_empty()
    {
        return Err(Error::SendExecutionFailed);
    }
    let mut artifacts = Vec::new();
    let mut transitions = Vec::new();
    for input in &plan.inputs {
        let record = projection
            .vtxos
            .iter()
            .find(|record| record.vtxo_id == input.vtxo_id)
            .ok_or(Error::SendExecutionFailed)?;
        if record.state != FederationBarkVtxoState::Reserved
            || record.reservation_action_id != Some(plan.action_id)
            || record.locator != input.locator
            || record.amount != input.amount
        {
            return Err(Error::SendExecutionFailed);
        }
        artifacts.push(record.artifact.clone());
        transitions.push(FederationBarkVtxoTransition {
            vtxo_id: input.vtxo_id,
            locator: input.locator,
            amount: input.amount,
            expiry_height: record.expiry_height,
            previous_state: Some(FederationBarkVtxoState::Reserved),
            new_state: FederationBarkVtxoState::Spent,
            artifact_hash: record.artifact.hash,
        });
    }
    let output = plan.output().ok_or(Error::SendExecutionFailed)?;
    let mut recovered = cdk_common::Amount::ZERO;
    for vtxo in &evidence.output_vtxos {
        let artifact = bark_artifact(FederationBarkArtifactKind::Vtxo, vtxo.serialize())?;
        let amount = cdk_common::Amount::from(vtxo.amount().to_sat());
        recovered = recovered
            .checked_add(amount)
            .ok_or(Error::SendExecutionFailed)?;
        transitions.push(FederationBarkVtxoTransition {
            vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes())
                .map_err(|_| Error::SendExecutionFailed)?,
            locator: output.locator,
            amount,
            expiry_height: vtxo.expiry_height(),
            previous_state: None,
            new_state: FederationBarkVtxoState::Spendable,
            artifact_hash: artifact.hash,
        });
        artifacts.push(artifact);
    }
    if recovered != output.amount {
        return Err(Error::SendExecutionFailed);
    }
    let result_artifact = bark_artifact(
        FederationBarkArtifactKind::ArkResult,
        revocation_result_bytes(evidence)?,
    )?;
    let result_hash = result_artifact.hash;
    artifacts.push(result_artifact);
    artifacts.sort();
    artifacts.dedup();
    transitions.sort();
    Ok(FederationBarkActionTransition {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: plan.action_id,
        quote: plan.quote().map(str::to_string),
        phase: FederationBarkSemanticPhase::RevocationCompleted,
        actor,
        plan_operation_id: accepted_plan.operation_id,
        predecessor_operation_id: custody_attempt.entry.operation_id,
        payment_hash: plan.payment_hash(),
        attempt: custody_attempt.attempt,
        signer_set: custody_attempt.signer_set.clone(),
        request_hash: plan_commitment,
        result_hash,
        evidence_certificate: None,
        resumed_round_attempt: None,
        external_id: plan.external_id,
        artifacts,
        vtxo_transitions: transitions,
    })
}

fn revocation_result_bytes(
    evidence: &FederationLightningSendRevocationEvidence,
) -> Result<Vec<u8>, Error> {
    let payment_hash: [u8; 32] = evidence
        .payment_hash
        .to_vec()
        .try_into()
        .map_err(|_| Error::SendExecutionFailed)?;
    let input_vtxo_ids = evidence
        .input_vtxo_ids
        .iter()
        .map(|vtxo_id| {
            FederationBarkVtxoId::from_bytes(vtxo_id.to_bytes())
                .map_err(|_| Error::SendExecutionFailed)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let encoded = FederationBarkSendRevocationResult {
        action_id: FederationBarkActionId::from_bytes(evidence.action_id.to_bytes())
            .map_err(|_| Error::SendExecutionFailed)?,
        request_commitment: FederationBarkDigest::from_bytes(
            evidence.request_commitment.to_bytes(),
        )
        .map_err(|_| Error::SendExecutionFailed)?,
        payment_hash: FederationBarkDigest::from_bytes(payment_hash)
            .map_err(|_| Error::SendExecutionFailed)?,
        input_vtxo_ids,
        output_vtxos: evidence
            .output_vtxos
            .iter()
            .map(ProtocolEncoding::serialize)
            .collect(),
    };
    encoded.encode().map_err(|_| Error::SendExecutionFailed)
}

pub(in crate::runtime) fn revocation_evidence_from_transition(
    plan: &FederationBarkActionPlan,
    transition: &FederationBarkActionTransition,
) -> Result<FederationLightningSendRevocationEvidence, Error> {
    let mut results = transition
        .artifacts
        .iter()
        .filter(|artifact| artifact.kind == FederationBarkArtifactKind::ArkResult);
    let result = results.next().ok_or(Error::SendReconciliationFailed)?;
    if results.next().is_some()
        || result.hash != transition.result_hash
        || result.hash != bark_digest(&result.bytes)?
    {
        return Err(Error::SendReconciliationFailed);
    }
    let decoded = FederationBarkSendRevocationResult::decode(&result.bytes)
        .map_err(|_| Error::SendReconciliationFailed)?;
    let input_vtxo_ids = decoded
        .input_vtxo_ids
        .iter()
        .map(|vtxo_id| {
            bark::ark::VtxoId::from_slice(&vtxo_id.to_bytes())
                .map_err(|_| Error::SendReconciliationFailed)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let output_vtxos = decoded
        .output_vtxos
        .iter()
        .map(|encoded| {
            let vtxo = bark::ark::vtxo::Vtxo::deserialize(encoded)
                .map_err(|_| Error::SendReconciliationFailed)?;
            if vtxo.serialize() != *encoded {
                return Err(Error::SendReconciliationFailed);
            }
            Ok(vtxo)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let expected_commitment = FederationBarkOperation::ActionPlan(plan.clone())
        .commitment()
        .map_err(|_| Error::SendReconciliationFailed)?;
    let expected_inputs = plan
        .inputs
        .iter()
        .map(|input| input.vtxo_id)
        .collect::<Vec<_>>();
    if decoded.action_id != plan.action_id
        || decoded.request_commitment != expected_commitment
        || decoded.request_commitment != transition.request_hash
        || Some(decoded.payment_hash) != plan.payment_hash()
        || decoded.input_vtxo_ids != expected_inputs
        || output_vtxos.is_empty()
    {
        return Err(Error::SendReconciliationFailed);
    }
    let input_mutations = transition
        .vtxo_transitions
        .iter()
        .filter(|mutation| {
            mutation.previous_state == Some(FederationBarkVtxoState::Reserved)
                && mutation.new_state == FederationBarkVtxoState::Spent
        })
        .map(|mutation| mutation.vtxo_id)
        .collect::<Vec<_>>();
    if input_mutations != expected_inputs {
        return Err(Error::SendReconciliationFailed);
    }
    let output = plan.output().ok_or(Error::SendReconciliationFailed)?;
    let output_mutations = transition
        .vtxo_transitions
        .iter()
        .filter(|mutation| {
            mutation.previous_state.is_none()
                && mutation.new_state == FederationBarkVtxoState::Spendable
        })
        .collect::<Vec<_>>();
    if output_mutations.len() != output_vtxos.len()
        || transition.vtxo_transitions.len() != plan.inputs.len() + output_vtxos.len()
    {
        return Err(Error::SendReconciliationFailed);
    }
    let mut recovered = cdk_common::Amount::ZERO;
    for vtxo in &output_vtxos {
        let encoded = vtxo.serialize();
        let artifact_count = transition
            .artifacts
            .iter()
            .filter(|artifact| {
                artifact.kind == FederationBarkArtifactKind::Vtxo && artifact.bytes == encoded
            })
            .count();
        if artifact_count != 1 {
            return Err(Error::SendReconciliationFailed);
        }
        let vtxo_id = FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes())
            .map_err(|_| Error::SendReconciliationFailed)?;
        let amount = cdk_common::Amount::from(vtxo.amount().to_sat());
        let mutation = output_mutations
            .iter()
            .find(|mutation| mutation.vtxo_id == vtxo_id)
            .ok_or(Error::SendReconciliationFailed)?;
        if mutation.locator != output.locator
            || mutation.amount != amount
            || mutation.expiry_height != vtxo.expiry_height()
            || mutation.artifact_hash != bark_digest(&encoded)?
        {
            return Err(Error::SendReconciliationFailed);
        }
        recovered = recovered
            .checked_add(amount)
            .ok_or(Error::SendReconciliationFailed)?;
    }
    if recovered != output.amount {
        return Err(Error::SendReconciliationFailed);
    }
    Ok(FederationLightningSendRevocationEvidence {
        action_id: FederationActionId::from_bytes(decoded.action_id.to_bytes())
            .map_err(|_| Error::SendReconciliationFailed)?,
        request_commitment: FederationRequestCommitment::from_bytes(
            decoded.request_commitment.to_bytes(),
        )
        .map_err(|_| Error::SendReconciliationFailed)?,
        payment_hash: PaymentHash::from(decoded.payment_hash.to_bytes()),
        input_vtxo_ids,
        output_vtxos,
    })
}

fn send_htlc_result_bytes(
    evidence: &FederationLightningSendHtlcEvidence,
) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"cdk/bark/send-htlc-result/v1");
    bytes.extend_from_slice(&evidence.action_id.to_bytes());
    bytes.extend_from_slice(&evidence.request_commitment.to_bytes());
    bytes.extend_from_slice(&evidence.payment_hash.to_vec());
    append_bounded_bytes(&mut bytes, &evidence.mailbox_id.serialize())?;
    append_vtxos(&mut bytes, &evidence.htlc_vtxos, Error::SendExecutionFailed)?;
    append_vtxos(
        &mut bytes,
        &evidence.change_vtxos,
        Error::SendExecutionFailed,
    )?;
    Ok(bytes)
}

pub(in crate::runtime) fn send_htlc_evidence_from_transition(
    plan: &FederationBarkActionPlan,
    transition: &FederationBarkActionTransition,
) -> Result<FederationLightningSendHtlcEvidence, Error> {
    let mut result_artifacts = transition
        .artifacts
        .iter()
        .filter(|artifact| artifact.kind == FederationBarkArtifactKind::ArkResult);
    let result = result_artifacts
        .next()
        .ok_or(Error::SendReconciliationFailed)?;
    if result_artifacts.next().is_some()
        || result.hash != transition.result_hash
        || result.hash != bark_digest(&result.bytes)?
    {
        return Err(Error::SendReconciliationFailed);
    }
    let err = Error::SendReconciliationFailed;
    let mut bytes = result.bytes.as_slice();
    take_bytes(&mut bytes, b"cdk/bark/send-htlc-result/v1".len())
        .filter(|domain| *domain == b"cdk/bark/send-htlc-result/v1")
        .ok_or(err)?;
    let action_id = take_array::<32>(&mut bytes, err)?;
    let request_commitment = take_array::<32>(&mut bytes, err)?;
    let payment_hash = take_array::<32>(&mut bytes, err)?;
    if action_id != plan.action_id.to_bytes()
        || request_commitment
            != FederationBarkOperation::ActionPlan(plan.clone())
                .commitment()
                .map_err(|_| err)?
                .to_bytes()
        || payment_hash != plan.payment_hash().ok_or(err)?.to_bytes()
    {
        return Err(err);
    }
    let mailbox_bytes = take_bounded(&mut bytes, err)?;
    let mailbox_id = MailboxIdentifier::deserialize(mailbox_bytes).map_err(|_| err)?;
    let htlc_vtxos = take_vtxos(&mut bytes, err)?;
    let change_vtxos = take_vtxos(&mut bytes, err)?;
    if !bytes.is_empty() {
        return Err(err);
    }
    for vtxo in htlc_vtxos.iter().chain(change_vtxos.iter()) {
        let encoded = vtxo.serialize();
        let matches = transition
            .artifacts
            .iter()
            .filter(|artifact| {
                artifact.kind == FederationBarkArtifactKind::Vtxo && artifact.bytes == encoded
            })
            .count();
        if matches != 1 {
            return Err(err);
        }
    }
    Ok(FederationLightningSendHtlcEvidence {
        action_id: FederationActionId::from_bytes(action_id).map_err(|_| err)?,
        request_commitment: FederationRequestCommitment::from_bytes(request_commitment)
            .map_err(|_| err)?,
        payment_hash: PaymentHash::from(payment_hash),
        mailbox_id,
        htlc_vtxos,
        change_vtxos,
    })
}

pub(in crate::runtime) fn send_success_preimage(
    plan: &FederationBarkActionPlan,
    success: &FederationBarkActionTransition,
) -> Result<Preimage, Error> {
    validate_federation_bark_send_succeeded_result(plan, success)
        .map(Preimage::from)
        .map_err(|_| Error::SendReconciliationFailed)
}
